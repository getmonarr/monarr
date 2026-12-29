pub mod compat;
mod completion_hook;
mod confined;
mod consumer;
pub use consumer::NzbgetExportStatus;
mod consumer_export;
mod duplicate;
mod duplicate_decision;
mod encrypted_zip;
mod history;
mod hook_receipt;
#[cfg(test)]
mod hook_runtime_tests;
pub use encrypted_zip::ArchivePasswords;
pub mod handoff;
pub mod nntp;
pub mod owned_archive;
mod processing;
mod providers;
mod quota;
#[cfg(test)]
mod reservation_tests;
mod scheduler;
pub use scheduler::NativeGroupSchedule;
mod watch;
#[cfg(test)]
use providers::download_and_decode_segment;
use providers::download_and_decode_segment_with_quotas;
use quota::DailyQuota;
pub use quota::DailyQuotaStatus;
pub use watch::WatchStatus;
#[cfg(unix)]
mod worker;
#[cfg(unix)]
pub use worker::{serve_worker, serve_worker_with_cancel, worker_healthcheck};
pub mod yenc;

use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::{NntpServerConfig, UsenetConfig};
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, Module, ModuleId, MonarrError, MonarrEvent, Result,
    TransferAction, TransferBackend, TransferBackendKind, TransferFile, TransferInfo,
    TransferSource, TransferState, UsenetDuplicatePolicy, UsenetHistoryMark,
};
use monarr_db::Database;
use monarr_kernel::{AdmissionKind, SharedAdmissionController};
use nntp::{NntpClient, NntpError};
use quick_xml::events::Event as XmlEvent;
use quick_xml::{Reader, XmlVersion};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Instant;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
pub use yenc::decode_yenc;
use yenc::YencSegment;

const MAX_IN_FLIGHT_SEGMENTS: usize = 16;
const FILE_HOLD: &str = "files_paused";
const FILE_SCHEDULE: &str = "file_schedule";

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
    /// Optional NZB file date in Unix seconds. Earlier checkpoints lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posted_at: Option<i64>,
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
    parse_nzb_inner(&xml, false)
}

/// Common structural gate before handing NZB contents to any queue.
pub fn validate_nzb_bytes(raw: &[u8]) -> Result<NzbDocument> {
    let doc = parse_nzb_bytes(raw)?;
    if doc.files.is_empty()
        || doc.files.iter().any(|f| {
            f.segments.is_empty()
                || f.segments.iter().enumerate().any(|(i, segment)| {
                    segment.number as usize != i + 1
                        || nntp::normalize_message_id(&segment.message_id).is_err()
                })
        })
    {
        return Err(MonarrError::Parse(
            "NZB must contain files with complete, numbered segments".into(),
        ));
    }
    Ok(doc)
}

pub fn parse_nzb(xml: &str) -> Result<NzbDocument> {
    parse_nzb_inner(xml, true)
}

fn parse_nzb_inner(xml: &str, check_len: bool) -> Result<NzbDocument> {
    if check_len && xml.len() > MAX_NZB_BYTES {
        return Err(MonarrError::Parse(format!(
            "NZB exceeds maximum raw size cap ({} > {MAX_NZB_BYTES} bytes)",
            xml.len()
        )));
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = true;
    let mut elements = Vec::<String>::new();
    let mut root_seen = false;
    let invalid = || MonarrError::Parse("invalid or incomplete NZB document".into());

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
                // Do not accept a complete-looking prefix of a partial
                // download, nested files, or articles hidden in metadata.
                let parent = elements.last().map(String::as_str);
                if elements.len() >= 32
                    || (elements.is_empty() && (root_seen || tag != "nzb"))
                    || (!elements.is_empty() && tag == "nzb")
                    || matches!(parent, Some("segment" | "group"))
                    || match tag.as_str() {
                        "file" => parent != Some("nzb"),
                        "groups" | "segments" => parent != Some("file"),
                        "segment" => parent != Some("segments"),
                        "group" => parent != Some("groups"),
                        _ => false,
                    }
                {
                    return Err(invalid());
                }
                root_seen = true;
                elements.push(tag.clone());
                cur_tag = tag.clone();
                if tag == "file" {
                    if files.len() >= MAX_NZB_FILES {
                        return Err(MonarrError::Parse(format!(
                            "NZB exceeds maximum file cap ({MAX_NZB_FILES})"
                        )));
                    }
                    let mut subject = String::new();
                    let mut poster = String::new();
                    let mut posted_at = None;
                    for attr in e.attributes() {
                        let attr = attr.map_err(|_| invalid())?;
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = attr
                            .normalized_value(XmlVersion::Implicit1_0)
                            .map(|s| s.into_owned())
                            .map_err(|_| invalid())?;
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
                        } else if k == "date" {
                            // This display hint must never block an otherwise valid
                            // job. Accept Unix seconds through the end of year 9999.
                            posted_at = v
                                .trim()
                                .parse::<i64>()
                                .ok()
                                .filter(|ts| (0..=253_402_300_799).contains(ts));
                        }
                    }
                    cur_file = Some(NzbFile {
                        subject,
                        poster,
                        posted_at,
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
                    for attr in e.attributes() {
                        let attr = attr.map_err(|_| invalid())?;
                        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                        let v = String::from_utf8_lossy(attr.value.as_ref());
                        if k == "number" {
                            number = v.trim().parse::<u32>().map_err(|_| invalid())?;
                            if number == 0 {
                                return Err(invalid());
                            }
                        } else if k == "bytes" {
                            bytes = v.trim().parse::<u64>().map_err(|_| invalid())?;
                        }
                    }
                    cur_seg = Some(NzbSegment {
                        number,
                        bytes,
                        message_id: String::new(),
                    });
                }
            }
            Ok(ref event @ (XmlEvent::Text(_) | XmlEvent::CData(_))) => {
                let text = String::from_utf8_lossy(event).trim().to_string();
                if elements.is_empty() && !text.is_empty() {
                    return Err(invalid());
                }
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
                if elements.is_empty() {
                    return Err(invalid());
                }
                let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                    ch.to_string()
                } else {
                    let raw = e.decode().unwrap_or_default();
                    quick_xml::escape::resolve_xml_entity(&raw)
                        .ok_or_else(invalid)?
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
                if elements.pop().as_deref() != Some(tag.as_str()) {
                    return Err(invalid());
                }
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
            Ok(XmlEvent::Eof) if root_seen && elements.is_empty() => break,
            Ok(XmlEvent::Eof) => return Err(invalid()),
            Ok(XmlEvent::Decl(_) | XmlEvent::DocType(_)) if root_seen => return Err(invalid()),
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

/// Volatile, credential-free health history for this configured server.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NntpServerStatus {
    pub name: String,
    pub last_success_at: Option<chrono::DateTime<Utc>>,
    pub last_success_age_secs: Option<i64>,
    pub last_failure_at: Option<chrono::DateTime<Utc>>,
    pub last_failure_class: Option<String>,
    pub auth_rejected: bool,
    #[serde(default)]
    pub body_wire_bytes: u64,
    #[serde(default)]
    pub missing_articles: u64,
    #[serde(default)]
    pub corrupt_articles: u64,
}

const NNTP_IDLE_SOCKET_TTL: std::time::Duration = std::time::Duration::from_secs(60);
const NNTP_BACKOFF_MIN_SECS: u64 = 2;
const NNTP_BACKOFF_MAX_SECS: u64 = 60;

#[derive(Default)]
struct ServerBackoffState {
    consecutive_transport_failures: u32,
    cooldown_until: Option<std::time::Instant>,
}

struct ServerPool {
    cfg: NntpServerConfig,
    semaphore: Arc<Semaphore>,
    quota: Option<Arc<DailyQuota>>,
    provider_quotas: Option<Arc<providers::ProviderQuotaLedger>>,
    pacer: Option<Arc<scheduler::BodyPacer>>,
    idle: Mutex<Vec<(NntpClient, std::time::Instant)>>,
    observed: std::sync::Mutex<NntpServerStatus>,
    backoff: std::sync::Mutex<ServerBackoffState>,
}

impl ServerPool {
    fn new(cfg: NntpServerConfig) -> Self {
        // Invalid user input is rejected by ensure_jobs_loaded before
        // dispatch, including values that would panic Semaphore::new.
        let permits = cfg.connections.clamp(1, Semaphore::MAX_PERMITS);
        Self {
            observed: std::sync::Mutex::new(NntpServerStatus {
                name: cfg.name.clone(),
                ..Default::default()
            }),
            cfg,
            semaphore: Arc::new(Semaphore::new(permits)),
            quota: None,
            provider_quotas: None,
            pacer: None,
            idle: Mutex::new(Vec::new()),
            backoff: std::sync::Mutex::new(ServerBackoffState::default()),
        }
    }

    pub(crate) fn is_in_transport_cooldown(&self) -> bool {
        let guard = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .cooldown_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    fn clear_transport_cooldown(&self) {
        let mut guard = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        guard.consecutive_transport_failures = 0;
        guard.cooldown_until = None;
    }

    fn record_transport_cooldown(&self) {
        let mut guard = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        guard.consecutive_transport_failures =
            guard.consecutive_transport_failures.saturating_add(1);
        let exp = guard
            .consecutive_transport_failures
            .saturating_sub(1)
            .min(5);
        let delay_secs = (NNTP_BACKOFF_MIN_SECS << exp).min(NNTP_BACKOFF_MAX_SECS);
        guard.cooldown_until =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(delay_secs));
    }

    fn history(&self) -> std::sync::MutexGuard<'_, NntpServerStatus> {
        self.observed.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn status(&self) -> NntpServerStatus {
        let mut status = self.history().clone();
        status.last_success_age_secs = status
            .last_success_at
            .map(|at| (Utc::now() - at).num_seconds().max(0));
        status
    }

    fn record_failure(&self, error: &NntpError) {
        let mut history = self.history();
        if history.auth_rejected {
            return;
        }
        let class = match error {
            NntpError::ArticleNotFound(_)
            | NntpError::QuotaExhausted
            | NntpError::ProviderQuotaExhausted
            | NntpError::QuotaUnavailable => return,
            NntpError::CredentialsUnavailable => "configuration",
            NntpError::AuthFailed(_) => "authentication",
            NntpError::Tls => "tls",
            NntpError::Protocol(_) => "protocol",
            NntpError::SegmentTooLarge { .. } => "size_limit",
            NntpError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut => "timeout",
            NntpError::Io(_) => "transport",
        };
        history.auth_rejected = matches!(
            error,
            NntpError::AuthFailed(_) | NntpError::CredentialsUnavailable
        );
        history.last_failure_at = Some(Utc::now());
        history.last_failure_class = Some(class.into());
        drop(history);
        let triggers_cooldown = match error {
            NntpError::Io(_) | NntpError::Tls => true,
            NntpError::Protocol(msg) => {
                msg.contains("(400)") || msg.contains("(502)") || msg.contains("(503)")
            }
            _ => false,
        };
        if triggers_cooldown {
            self.record_transport_cooldown();
        }
    }

    async fn connect(&self) -> std::result::Result<NntpClient, NntpError> {
        if self.history().auth_rejected {
            return Err(NntpError::AuthFailed("reload credentials".into()));
        }
        let result = NntpClient::connect(&self.cfg).await;
        match &result {
            Ok(_) => {
                self.history().last_success_at = Some(Utc::now());
                self.clear_transport_cooldown();
            }
            Err(err) => self.record_failure(err),
        }
        result
    }

    async fn request_body_at(
        &self,
        conn: &mut NntpClient,
        message_id: &str,
        cancel: &CancellationToken,
        now_override: Option<chrono::DateTime<Utc>>,
    ) -> std::result::Result<Option<Vec<u8>>, NntpError> {
        // Run pacer.wait() BEFORE acquiring provider/daily quota reservations so
        // waiting on bandwidth pacing never holds pending quota debits or stalls failover.
        let mut pacing = match &self.pacer {
            Some(pacer) => tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                r = pacer.wait() => Some(r?),
            },
            None => None,
        };
        let prov_res = match &self.provider_quotas {
            Some(ledger) => {
                let res = match now_override {
                    Some(now) => ledger.reserve_at(&self.cfg.name, || now, cancel).await?,
                    None => ledger.reserve(&self.cfg.name, cancel).await?,
                };
                match res {
                    providers::ProviderReserve::Unconstrained => None,
                    providers::ProviderReserve::Reserved(r) => Some(r),
                    providers::ProviderReserve::Cancelled => return Ok(None),
                }
            }
            None => None,
        };
        let reservation = match &self.quota {
            Some(quota) => match quota.reserve_with_cancel(cancel).await {
                Ok(Some(res)) => Some(res),
                Ok(None) => {
                    if let Some(res) = prov_res {
                        let _ = res.settle(0).await;
                    }
                    return Ok(None);
                }
                Err(err) => {
                    if let Some(res) = prov_res {
                        let _ = res.settle(0).await;
                    }
                    return Err(err);
                }
            },
            None => None,
        };
        let initial_pace = match &mut pacing {
            Some(permit) => permit.charge(nntp::MAX_BODY_WIRE_BYTES).await,
            None => Ok(()),
        };
        if let Err(err) = initial_pace {
            if let Some(res) = reservation {
                let _ = res.settle(0).await;
            }
            if let Some(res) = prov_res {
                let _ = res.settle(0).await;
            }
            return Err(err);
        }
        let mut wire = 0;
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(None),
            r = conn.fetch_body_counted(message_id, &mut wire) => r.map(Some).inspect_err(|e| self.record_failure(e)),
        };
        {
            let mut history = self.history();
            history.body_wire_bytes = history.body_wire_bytes.saturating_add(wire);
            if matches!(result, Err(NntpError::ArticleNotFound(_))) {
                history.missing_articles = history.missing_articles.saturating_add(1);
            }
        }
        let mut post_err: Option<NntpError> = None;
        if let Some(permit) = &mut pacing {
            if let Err(err) = permit.charge(wire).await {
                post_err = Some(err);
            }
        }
        if let Some(reservation) = reservation {
            if let Err(err) = reservation.settle(wire).await {
                post_err.get_or_insert(err);
            }
        }
        if let Some(res) = prov_res {
            if let Err(err) = res.settle(wire).await {
                post_err.get_or_insert(err);
            }
        }
        if let Some(err) = post_err {
            return Err(err);
        }
        result
    }

    // Provider selection owns exactly one slot for this request, including
    // a single reconnect if an idle connection turned stale.
    #[cfg(test)]
    async fn fetch_body_with_cancel(
        &self,
        message_id: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<Option<Vec<u8>>, NntpError> {
        self.fetch_body_with_cancel_at(message_id, cancel, None)
            .await
    }

    async fn fetch_body_with_cancel_at(
        &self,
        message_id: &str,
        cancel: &CancellationToken,
        now_override: Option<chrono::DateTime<Utc>>,
    ) -> std::result::Result<Option<Vec<u8>>, NntpError> {
        if self.history().auth_rejected {
            return Err(NntpError::AuthFailed(
                "credentials rejected, reload configuration".into(),
            ));
        }
        let mut expired = Vec::new();
        let mut client = {
            let mut guard = self.idle.lock().await;
            let mut picked = None;
            while let Some((cand, parked_at)) = guard.pop() {
                if parked_at.elapsed() <= NNTP_IDLE_SOCKET_TTL {
                    picked = Some(cand);
                    break;
                }
                expired.push(cand);
            }
            picked
        };
        drop(expired);
        let used_pooled = client.is_some();

        let mut conn = match client.take() {
            Some(c) => c,
            None => {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(None),
                    res = self.connect() => res?,
                }
            }
        };

        let mut result = self
            .request_body_at(&mut conn, message_id, cancel, now_override)
            .await;
        let reconnect_needed = match &result {
            Err(NntpError::Io(_)) => true,
            Err(NntpError::Protocol(msg)) => msg.contains("(400)") || msg.contains("(480)"),
            _ => false,
        };
        if used_pooled && reconnect_needed {
            drop(conn);
            conn = tokio::select! {
                _ = cancel.cancelled() => return Ok(None),
                res = self.connect() => res?,
            };
            result = self
                .request_body_at(&mut conn, message_id, cancel, now_override)
                .await;
        }
        if matches!(result, Ok(Some(_)) | Err(NntpError::ArticleNotFound(_))) {
            self.clear_transport_cooldown();
            self.return_idle(conn).await;
        }
        result
    }

    async fn return_idle(&self, client: NntpClient) {
        let max_idle = self.cfg.connections.max(1);
        let now = std::time::Instant::now();
        let mut expired = Vec::new();
        let mut guard = self.idle.lock().await;
        let mut idx = 0usize;
        while idx < guard.len() {
            if now.saturating_duration_since(guard[idx].1) > NNTP_IDLE_SOCKET_TTL {
                expired.push(guard.swap_remove(idx).0);
            } else {
                idx += 1;
            }
        }
        if guard.len() < max_idle {
            guard.push((client, now));
            drop(guard);
            drop(expired);
        } else {
            drop(guard);
            drop(expired);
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
    #[serde(default)]
    pub daily_quota: Option<DailyQuotaStatus>,
    #[serde(default)]
    pub watch: Option<WatchStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nzbget_export: Option<NzbgetExportStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sabnzbd_export: Option<NzbgetExportStatus>,
    pub persistence_enabled: bool,
    pub configured_servers: usize,
    #[serde(default)]
    pub servers: Vec<NntpServerStatus>,
    pub total_jobs: usize,
    pub queued_jobs: usize,
    pub active_jobs: usize,
    pub completed_jobs: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileState {
    // Loaded with the generation's schedule. Ordinary checkpoints must
    // never overwrite that schedule, including from an older daemon.
    #[serde(default, skip_serializing)]
    paused: bool,
    sanitized_name: Option<String>,
    expected_size: u64,
    downloaded_bytes: u64,
    total_segments: usize,
    completed_segments: usize,
    part_truncated: bool,
    finalized: bool,
    #[serde(default)]
    written_ranges: BTreeMap<u64, u64>,
    #[serde(default)]
    checks: BTreeMap<usize, (u64, u64, u32)>,
    #[serde(default)]
    expected_crc: Option<u32>,
    #[serde(default)]
    corrupt: bool,
    // Discovered during the existing full-file checksum pass. This is a
    // routing hint only. The worker must verify every PAR2 packet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    par2_header: bool,
    #[serde(default)]
    digest: Option<String>,
}

fn initial_file_states(doc: &NzbDocument) -> Vec<FileState> {
    doc.files
        .iter()
        .map(|file| FileState {
            expected_size: file
                .segments
                .iter()
                .fold(0u64, |n, s| n.saturating_add(s.bytes)),
            total_segments: file.segments.len(),
            ..Default::default()
        })
        .collect()
}

impl FileState {
    fn parity_input(&self, verify: bool) -> bool {
        (verify && self.finalized && self.par2_header)
            || self
                .sanitized_name
                .as_deref()
                .is_some_and(processing::parity)
    }

    // Check in NZB part order, independent of network completion order.
    // Disjoint ranges and valid per-part CRCs alone allow swapped pieces.
    fn verify_segment_order(&self) -> Result<()> {
        let invalid = || MonarrError::Parse("invalid yEnc segment order or coverage".into());
        let mut end = 0;
        for (index, (&segment, &(offset, size, _))) in self.checks.iter().enumerate() {
            if segment != index || offset != end || size == 0 {
                return Err(invalid());
            }
            end = offset.checked_add(size).ok_or_else(invalid)?;
        }
        if self.checks.len() != self.total_segments || end != self.expected_size {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedUsenetJob<'a> {
    info: Cow<'a, TransferInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duplicate: Option<Cow<'a, UsenetDuplicatePolicy>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_sab_priority: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog_binding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup: Option<duplicate::Backup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_backup: Option<duplicate::Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_mark: Option<UsenetHistoryMark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_hidden_at: Option<i64>,
    #[serde(default)]
    at_front: bool,
    #[serde(default)]
    schedule: scheduler::GroupSchedule,
    doc: Cow<'a, NzbDocument>,
    completed_segments: Cow<'a, BTreeSet<(usize, usize)>>,
    file_states: Cow<'a, [FileState]>,
    // Loaded from the queue generation. Checkpoint writes never reset order.
    #[serde(default, skip_serializing)]
    file_order: Option<Vec<usize>>,
    #[serde(default, skip_serializing)]
    group_slot: Option<monarr_db::UsenetGroupSlot>,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    verified_handoff: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    consumer: Option<consumer::Ticket>,
    #[serde(default)]
    promotion: Option<processing::Promotion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion_hook: Option<hook_receipt::Receipt>,
}

struct JobRecord {
    info: TransferInfo,
    duplicate: Option<UsenetDuplicatePolicy>,
    // Immutable provenance for ordinary, non-peer SAB submissions. Older
    // checkpoints lack this proof and remain outside SAB scheduling edits.
    initial_sab_priority: Option<i32>,
    catalog_binding_id: Option<String>,
    backup: Option<duplicate::Backup>,
    pending_backup: Option<duplicate::Target>,
    history_mark: Option<UsenetHistoryMark>,
    history_hidden_at: Option<i64>,
    at_front: bool,
    group_slot: Option<monarr_db::UsenetGroupSlot>,
    schedule: scheduler::GroupSchedule,
    space: scheduler::Space,
    doc: NzbDocument,
    completed_segments: BTreeSet<(usize, usize)>,
    file_states: Vec<FileState>,
    // File identity, part paths, checksums and holds always use manifest indices.
    file_order: Vec<usize>,
    // Live workers revisit skipped inputs after a committed move or resume.
    schedule_revision: u64,
    // Process-local only. A restored job has no running article tasks.
    active_articles: Arc<[AtomicUsize]>,
    generation: u64,
    verified_handoff: bool,
    consumer: Option<consumer::Ticket>,
    promotion: Option<processing::Promotion>,
    completion_hook: Option<hook_receipt::Receipt>,
    job_cancel: CancellationToken,
    done_notify: Arc<Notify>,
    retry_after: Option<chrono::DateTime<Utc>>,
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
    fn has_file_pauses(&self) -> bool {
        self.file_states.iter().any(|f| f.paused)
    }

    fn waiting_for_files(&self) -> bool {
        self.info.state == TransferState::Paused
            && self.info.client_state.as_deref() == Some(FILE_HOLD)
    }

    fn has_parity(&self, cfg: &UsenetConfig) -> bool {
        cfg.processing.enabled
            && cfg.verify_par2
            && self
                .file_states
                .iter()
                .any(|file| file.finalized && !file.corrupt && file.parity_input(cfg.verify_par2))
    }

    fn interrupted_verification(&self, cfg: &UsenetConfig) -> bool {
        // Only prepare_output sets this marker, after the provider pass and
        // all file holds have finished. Reconciliation retains checks for
        // invalidated ranges but removes them from the completed count.
        self.info.client_state.as_deref() == Some("verifying")
            && self.has_parity(cfg)
            && self.file_states.iter().all(|file| {
                !file.paused && (file.finalized || file.completed_segments == file.checks.len())
            })
    }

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
    cfg: UsenetConfig,
    processing_slots: Semaphore,
    network_slots: Arc<Semaphore>,
    watch: RwLock<WatchStatus>,
    quota: Option<Arc<DailyQuota>>,
    provider_quotas: Arc<providers::ProviderQuotaLedger>,
    pacer: Arc<scheduler::BodyPacer>,
    live_schedule: Mutex<scheduler::LiveScheduleState>,
    global_paused: AtomicBool,
    admission: std::sync::OnceLock<SharedAdmissionController>,
    events: std::sync::OnceLock<EventBus>,
    consumer_scope: std::sync::OnceLock<consumer::LiveScope>,
    archive_passwords: std::sync::OnceLock<Arc<dyn ArchivePasswords>>,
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
        let quota = cfg
            .daily_quota_bytes
            .map(|limit| Arc::new(DailyQuota::new(limit)));
        let provider_quotas = Arc::new(providers::ProviderQuotaLedger::default());
        let pacer = Arc::new(scheduler::BodyPacer::new(
            cfg.speed_limit_bytes_per_second.unwrap_or(0),
        ));
        let live_schedule = Mutex::new(scheduler::LiveScheduleState::with_base_speed(
            cfg.speed_limit_bytes_per_second,
        ));
        let servers = indexed
            .into_iter()
            .map(|(_, s)| {
                let mut pool = ServerPool::new(s.clone());
                pool.quota = quota.clone();
                pool.provider_quotas = Some(provider_quotas.clone());
                pool.pacer = Some(pacer.clone());
                Arc::new(pool)
            })
            .collect();
        Self {
            cfg: cfg.clone(),
            inner: Arc::new(EngineInner {
                cfg,
                processing_slots: Semaphore::new(1),
                network_slots: Arc::new(Semaphore::new(MAX_IN_FLIGHT_SEGMENTS)),
                watch: RwLock::new(WatchStatus::default()),
                quota,
                provider_quotas,
                pacer,
                live_schedule,
                global_paused: AtomicBool::new(false),
                admission: Default::default(),
                events: Default::default(),
                consumer_scope: Default::default(),
                archive_passwords: Default::default(),
                jobs: RwLock::new(BTreeMap::new()),
                servers,
                wake: Notify::new(),
                db: RwLock::new(None),
                jobs_loaded: AtomicBool::new(false),
                persist_lock: Mutex::new(()),
            }),
        }
    }

    pub fn with_admission(self, admission: SharedAdmissionController) -> Self {
        let _ = self.inner.admission.set(admission);
        self
    }

    /// Check the live permission again when a consumer job publishes its output.
    pub fn with_consumer_scope(
        self,
        scope: std::sync::Weak<RwLock<monarr_core::config::WebConfig>>,
    ) -> Self {
        let _ = self.inner.consumer_scope.set(scope);
        self
    }

    pub fn with_events(self, events: EventBus) -> Self {
        let _ = self.inner.events.set(events);
        self
    }

    pub fn with_archive_passwords(self, passwords: Arc<dyn ArchivePasswords>) -> Self {
        let _ = self.inner.archive_passwords.set(passwords);
        self
    }

    pub fn with_db(self, db: Database) -> Self {
        self.inner.provider_quotas.attach_db(Some(db.clone()));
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
        self.inner.provider_quotas.attach_db(Some(db.clone()));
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
        if !(1..=MAX_IN_FLIGHT_SEGMENTS).contains(&self.cfg.max_active_downloads)
            || self
                .cfg
                .servers
                .iter()
                .any(|s| !(1..=Semaphore::MAX_PERMITS).contains(&s.connections))
        {
            return Err(MonarrError::Policy(
                "native Usenet requires 1–16 active downloads and valid positive connection limits"
                    .into(),
            ));
        }
        scheduler::validate(&self.cfg)?;
        let db_opt = self.inner.db.read().await.clone();
        self.inner.pacer.load(db_opt.as_ref()).await?;
        if let Some(quota) = &self.inner.quota {
            quota.load(db_opt.as_ref()).await?;
        }
        if let Some(db) = db_opt {
            self.inner.provider_quotas.load_all(&db).await?;
            let mut sched =
                scheduler::LiveScheduleState::load(&db, self.cfg.speed_limit_bytes_per_second)
                    .await?;
            let (live_status, _, timed_expired) = sched.evaluate(Utc::now(), None);
            if timed_expired {
                let _ = sched.save(&db).await;
            }
            *self.inner.live_schedule.lock().await = sched;
            self.inner
                .pacer
                .set_rate(live_status.effective_speed_limit_bps);
            self.inner
                .global_paused
                .store(live_status.paused, AtomicOrdering::Release);
            db.migrate_native_usenet_jobs().await?;
            let rows = db.usenet_checkpoints("usenet").await?;
            let rows = rows
                .into_iter()
                .map(serde_json::from_value::<PersistedUsenetJob>)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| {
                    MonarrError::Database("invalid Usenet checkpoint, refusing to overwrite".into())
                })?;
            let mut claimed = BTreeSet::new();
            let mut ambiguous = BTreeSet::new();
            for row in rows.iter().filter(|r| r.generation == 0) {
                let root = normalize_with_existing_prefix(&row.info.save_path);
                for name in row
                    .file_states
                    .iter()
                    .filter_map(|f| f.sanitized_name.as_ref())
                {
                    let path = root.join(name.to_lowercase());
                    if !claimed.insert(path.clone()) {
                        ambiguous.insert(path);
                    }
                }
            }
            let mut jobs = self.inner.jobs.write().await;
            for row in rows {
                if jobs.contains_key(&row.info.id) {
                    continue;
                }
                let mut rec = JobRecord {
                    info: row.info.into_owned(),
                    duplicate: row.duplicate.map(Cow::into_owned),
                    initial_sab_priority: row.initial_sab_priority,
                    catalog_binding_id: row.catalog_binding_id,
                    backup: row.backup,
                    pending_backup: row.pending_backup,
                    history_mark: row.history_mark,
                    history_hidden_at: row.history_hidden_at,
                    at_front: row.at_front,
                    group_slot: row.group_slot,
                    schedule: row.schedule,
                    space: Default::default(),
                    doc: row.doc.into_owned(),
                    completed_segments: row.completed_segments.into_owned(),
                    file_order: row
                        .file_order
                        .unwrap_or_else(|| (0..row.file_states.len()).collect()),
                    schedule_revision: 0,
                    active_articles: article_counts(row.file_states.len()),
                    file_states: row.file_states.into_owned(),
                    generation: row.generation,
                    verified_handoff: row.verified_handoff,
                    consumer: row.consumer,
                    promotion: row.promotion,
                    completion_hook: row.completion_hook,
                    job_cancel: CancellationToken::new(),
                    done_notify: Arc::new(Notify::new()),
                    retry_after: None,
                    active: false,
                };
                let legacy = rec.generation == 0;
                let validated = if !duplicate::valid_record(&rec) {
                    Err(MonarrError::Policy(
                        "invalid Usenet duplicate ownership".into(),
                    ))
                } else if !legacy && rec.info.state == TransferState::Completed {
                    // Successfully processed jobs no longer depend on parity or
                    // retained raw files. Verify the durable output identities.
                    match db.usenet_import(&rec.info.id).await {
                        Ok(monarr_db::UsenetImport::Ready(info)) => {
                            rec.info = *info;
                            check_root(&self.cfg, &rec)
                        }
                        _ => Err(MonarrError::Policy(
                            "missing or changed Usenet output, check mount".into(),
                        )),
                    }
                } else {
                    reconcile_files(&self.cfg, &mut rec, &ambiguous).await
                };
                let validated = validated.and_then(|()| {
                    hook_receipt::validate_on_load(
                        rec.completion_hook.as_ref(),
                        rec.generation,
                        rec.info.state,
                        self.cfg.processing.completion_hook.as_ref(),
                    )
                });
                if let Err(err) = validated {
                    rec.info.state = TransferState::Error;
                    rec.info.tracker_status = Some(err.to_string());
                    rec.info.client_state = Some("held".into());
                    rec.info.files.clear();
                } else if rec.info.state == TransferState::Paused
                    && ((rec.info.client_state.as_deref() == Some(FILE_SCHEDULE)
                        && rec.has_file_pauses())
                        || (rec.info.client_state.as_deref() == Some(scheduler::TIME_HOLD)
                            && rec.schedule.resume_at.is_some()))
                {
                    rec.info.state = TransferState::Queued;
                    rec.info.client_state = None;
                } else if rec.info.state == TransferState::Downloading
                    || (rec.info.state == TransferState::Checking
                        && (self.cfg.processing.enabled
                            || rec.consumer.is_some()
                            || self.cfg.processing.completion_hook.is_some()))
                {
                    rec.info.state = TransferState::Queued;
                }
                rec.info.download_rate_bps = 0;
                if rec.info.client_state.as_deref() != Some("held")
                    && (legacy || rec.info.state != TransferState::Completed)
                {
                    checkpoint(&self.inner, &rec).await?;
                }
                jobs.insert(rec.info.id.clone(), rec);
            }
            duplicate::recover(&self.inner, &mut jobs).await?;
            self.inner.wake.notify_one();
        }
        self.inner.jobs_loaded.store(true, AtomicOrdering::Release);
        Ok(())
    }

    async fn daily_quota_status(&self) -> Option<DailyQuotaStatus> {
        self.inner
            .quota
            .as_ref()?
            .status(Utc::now().date_naive())
            .await
    }

    pub async fn status(&self) -> UsenetEngineStatus {
        let loaded = self.ensure_jobs_loaded().await.is_ok();
        let persistence_enabled = self.inner.db.read().await.is_some();
        let export_status = consumer::status(&self.inner, loaded && persistence_enabled).await;
        let (has_nzbget, has_sabnzbd) = match self
            .inner
            .consumer_scope
            .get()
            .and_then(std::sync::Weak::upgrade)
        {
            Some(live) => {
                let web = live.read().await;
                (
                    web.usenet_compat.nzbget_export.is_some(),
                    web.usenet_compat.sabnzbd_export.is_some(),
                )
            }
            None => (false, false),
        };
        let nzbget_export = export_status.filter(|_| has_nzbget);
        let sabnzbd_export = export_status.filter(|_| has_sabnzbd);
        let daily_quota = self.daily_quota_status().await;
        let watch = match &self.cfg.watch_dir {
            Some(_) => Some(self.inner.watch.read().await.clone()),
            None => None,
        };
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
            par2_repair: self.cfg.processing.enabled
                && self.cfg.verify_par2
                && self.cfg.processing.repair
                && processing::available(&self.cfg, &self.cfg.processing.par2_bin),
            archive_extract: self.cfg.processing.enabled
                && processing::available(&self.cfg, &self.cfg.processing.archive_bin),
            bandwidth_limit: self.inner.pacer.current_rate().is_some(),
            daily_quota,
            watch,
            nzbget_export,
            sabnzbd_export,
            persistence_enabled,
            configured_servers: self.inner.servers.len(),
            servers: self
                .inner
                .servers
                .iter()
                .map(|pool| pool.status())
                .collect(),
            total_jobs: jobs.len(),
            queued_jobs,
            active_jobs,
            completed_jobs,
        }
    }
}

// Called while holding the queue write lock. A remove, re-add or old worker
// cannot write an earlier checkpoint over a more recent one.
fn checkpoint_state(rec: &JobRecord) -> PersistedUsenetJob<'_> {
    checkpoint_with_info(rec, Cow::Borrowed(&rec.info))
}

fn checkpoint_with_info<'a>(
    rec: &'a JobRecord,
    mut info: Cow<'a, TransferInfo>,
) -> PersistedUsenetJob<'a> {
    // Older daemons do not understand per-file pauses. Make active jobs
    // with those holds appear paused to them on rollback. Only a reader
    // that recovered the individual flags may resume the unpaused inputs.
    if matches!(
        info.state,
        TransferState::Queued | TransferState::Downloading
    ) && rec.has_file_pauses()
    {
        info.to_mut().state = TransferState::Paused;
        info.to_mut().client_state = Some(FILE_SCHEDULE.into());
    } else if info.state == TransferState::Queued
        && info.client_state.is_none()
        && rec.schedule.resume_at.is_some_and(|at| at > Utc::now())
    {
        // A reader unaware of deadlines must not dispatch a future group.
        info.to_mut().state = TransferState::Paused;
        info.to_mut().client_state = Some(scheduler::TIME_HOLD.into());
    }
    PersistedUsenetJob {
        info,
        duplicate: rec.duplicate.as_ref().map(Cow::Borrowed),
        initial_sab_priority: rec.initial_sab_priority,
        catalog_binding_id: rec.catalog_binding_id.clone(),
        backup: rec.backup,
        pending_backup: rec
            .pending_backup
            .clone()
            .filter(|_| rec.info.client_state.as_deref() == Some("failed")),
        history_mark: rec.history_mark,
        history_hidden_at: rec.history_hidden_at,
        at_front: rec.at_front,
        schedule: rec.schedule,
        doc: Cow::Borrowed(&rec.doc),
        completed_segments: Cow::Borrowed(&rec.completed_segments),
        file_states: Cow::Borrowed(&rec.file_states),
        file_order: None,
        group_slot: None,
        generation: rec.generation,
        verified_handoff: rec.verified_handoff,
        consumer: rec.consumer.clone(),
        promotion: rec.promotion.clone(),
        completion_hook: rec.completion_hook.clone(),
    }
}

fn checkpoint_value(rec: &JobRecord) -> Result<serde_json::Value> {
    serde_json::to_value(checkpoint_state(rec)).map_err(|e| MonarrError::Database(e.to_string()))
}

async fn checkpoint(inner: &EngineInner, rec: &JobRecord) -> Result<()> {
    if let Some(db) = inner.db.read().await.as_ref() {
        if rec.info.state == TransferState::Downloading {
            db.save_native_usenet_progress(&rec.info, &checkpoint_state(rec))
                .await?;
        } else {
            db.save_usenet_job(&rec.info, &checkpoint_value(rec)?)
                .await?;
        }
    }
    Ok(())
}

async fn checkpoint_control(
    inner: &EngineInner,
    rec: &JobRecord,
    owner: Option<&monarr_db::UsenetQueueIdentity>,
) -> Result<()> {
    let Some(owner) = owner else {
        return checkpoint(inner, rec).await;
    };
    let db = inner.db.read().await.clone();
    let db = db.ok_or_else(|| MonarrError::Policy("missing queue database".into()))?;
    db.save_usenet_queue_control(&rec.info, &checkpoint_value(rec)?, owner, None)
        .await
}

fn job_directory(id: &str, generation: u64) -> String {
    format!(".monarr-nzb-{id}-{generation:016x}")
}

async fn create_job_dir(base: &Path, id: &str, generation: u64) -> Result<PathBuf> {
    let root = base.join(job_directory(id, generation));
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&root).await?;
    if root.canonicalize()? != root {
        return Err(MonarrError::Policy("redirected Usenet job root".into()));
    }
    Ok(root)
}

fn check_root(cfg: &UsenetConfig, rec: &JobRecord) -> Result<()> {
    let root = &rec.info.save_path;
    if root.canonicalize()? != *root
        || !root.starts_with(cfg.download_dir.canonicalize()?)
        || rec.info.id != rec.info.info_hash
        || rec.info.id.len() != 40
        || !rec.info.id.bytes().all(|c| c.is_ascii_hexdigit())
        || (rec.generation != 0
            && root.file_name().and_then(|n| n.to_str())
                != Some(&job_directory(&rec.info.id, rec.generation)))
    {
        return Err(MonarrError::Policy("untrusted Usenet job root".into()));
    }
    Ok(())
}

async fn reconcile_files(
    cfg: &UsenetConfig,
    rec: &mut JobRecord,
    ambiguous: &BTreeSet<PathBuf>,
) -> Result<()> {
    if rec.file_states.is_empty() || rec.file_states.len() != rec.doc.files.len() {
        return Err(MonarrError::Policy("invalid Usenet file checkpoint".into()));
    }
    if rec.generation == 0 {
        rec.info.save_path = rec.info.save_path.canonicalize()?;
    }
    check_root(cfg, rec)?;
    let root = &rec.info.save_path;
    let mut seen = BTreeSet::new();
    let mut downloaded = 0;
    for (idx, state) in rec.file_states.iter_mut().enumerate() {
        if state.total_segments != rec.doc.files[idx].segments.len() || state.total_segments == 0 {
            return Err(MonarrError::Policy(
                "invalid Usenet segment checkpoint".into(),
            ));
        }
        let Some(name) = &state.sanitized_name else {
            continue;
        };
        if &yenc::sanitize_filename(name)? != name
            || !seen.insert(name.to_lowercase())
            || (rec.generation == 0 && ambiguous.contains(&root.join(name.to_lowercase())))
        {
            return Err(MonarrError::Policy(
                "duplicate or invalid Usenet input name".into(),
            ));
        }
        if state.finalized {
            if state.completed_segments != state.total_segments
                || (0..state.total_segments).any(|i| !rec.completed_segments.contains(&(idx, i)))
            {
                return Err(MonarrError::Policy(
                    "incomplete finalized Usenet checkpoint".into(),
                ));
            }
            let path = root.join(name);
            if processing::regular(&path).await? != state.expected_size
                || state.downloaded_bytes != state.expected_size
            {
                return Err(MonarrError::Policy(
                    "finalized Usenet input has changed".into(),
                ));
            }
            if rec.info.state != TransferState::Completed || rec.generation == 0 {
                let (digest, _, par2_header) =
                    processing::input_hashes(&path, &rec.job_cancel).await?;
                state.par2_header = par2_header;
                if state.digest.as_ref().is_some_and(|d| d != &digest) {
                    return Err(MonarrError::Policy(
                        "finalized Usenet input digest changed".into(),
                    ));
                }
                state.digest = Some(digest);
            }
        } else {
            let part = part_file_path(root, &rec.info.id, idx, name);
            if root.join(name).try_exists()?
                && state.completed_segments == state.total_segments
                && state.digest.is_some()
            {
                state.verify_segment_order()?;
                let path = root.join(name);
                if processing::regular(&path).await? == state.expected_size {
                    let (digest, _, par2_header) =
                        processing::input_hashes(&path, &rec.job_cancel).await?;
                    if state.digest.as_ref() == Some(&digest) {
                        state.par2_header = par2_header;
                        state.finalized = true;
                        downloaded += state.downloaded_bytes;
                        continue;
                    }
                }
                return Err(MonarrError::Policy("untrusted Usenet rename target".into()));
            }
            state.written_ranges.clear();
            state.completed_segments = 0;
            state.downloaded_bytes = 0;
            rec.completed_segments.retain(|(i, _)| *i != idx);
            if part.try_exists()? {
                let len = processing::regular(&part).await?;
                let mut file = tokio::fs::File::open(&part).await?;
                for (&seg, &(offset, size, crc)) in &state.checks {
                    let Some(end) = offset.checked_add(size) else {
                        continue;
                    };
                    if seg >= state.total_segments
                        || size == 0
                        || size > yenc::MAX_YENC_DECODED_BYTES as u64
                        || end > len
                        || end > state.expected_size
                    {
                        continue;
                    }
                    let mut buf = vec![0u8; size as usize];
                    file.seek(SeekFrom::Start(offset)).await?;
                    file.read_exact(&mut buf).await?;
                    if yenc::crc32(&buf) == crc {
                        if state
                            .written_ranges
                            .range(..end)
                            .next_back()
                            .is_some_and(|(_, &previous_end)| previous_end > offset)
                        {
                            return Err(MonarrError::Policy(
                                "overlapping Usenet checkpoint ranges".into(),
                            ));
                        }
                        state.written_ranges.insert(offset, end);
                        rec.completed_segments.insert((idx, seg));
                        state.downloaded_bytes += size;
                        state.completed_segments += 1;
                    }
                }
                state.part_truncated = true;
            } else {
                state.part_truncated = false;
            }
        }
        downloaded += state.downloaded_bytes;
    }
    rec.info.downloaded_bytes = downloaded;
    if rec.info.client_state.as_deref() == Some("verifying") && !rec.interrupted_verification(cfg) {
        // A later checkpoint during the new network pass must not inherit
        // the old pass's permission to skip retrieval.
        rec.info.client_state = None;
    }
    if rec.generation == 0 {
        // Old checkpoints used a shared final path. Never assume that an
        // unchecksummed, shared archive belongs to this job.
        if rec.info.state == TransferState::Completed
            && !processing::requires_work(&rec.file_states, cfg.verify_par2)
        {
            rec.rebuild_transfer_files();
        } else if rec.info.state == TransferState::Completed
            || rec.file_states.iter().any(|f| f.finalized)
        {
            return Err(MonarrError::Policy(
                "legacy shared inputs require ownership review".into(),
            ));
        } else {
            // Legacy partial files have no segment checksums. Preserve the old
            // evidence in place and refetch untrusted ranges in the new root
            // only once normal dispatch is allowed (including explicit resume).
            rec.generation = rand::random::<u64>().max(1);
            rec.info.save_path = create_job_dir(root, &rec.info.id, rec.generation).await?;
            rec.completed_segments.clear();
            for state in &mut rec.file_states {
                *state = FileState {
                    total_segments: state.total_segments,
                    ..Default::default()
                };
            }
            rec.info.files.clear();
            rec.info.downloaded_bytes = 0;
            rec.info.progress = 0.0;
        }
    } else {
        rec.info.progress =
            (rec.completed_segments.len() as f64 / rec.total_segment_count() as f64).min(1.0);
        if rec.info.state == TransferState::Error {
            rec.info.files.clear();
        } else {
            rec.rebuild_transfer_files();
        }
    }
    Ok(())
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
        self.add_native(req, None, false, None, None, None).await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.control_native(info_hash, action, delete_policy, ControlGuard::Direct)
            .await
    }

    async fn remove_observed_transfer(
        &self,
        observed: &TransferInfo,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.control_native(
            &observed.info_hash,
            TransferAction::Remove,
            delete_policy,
            ControlGuard::Removal(observed),
        )
        .await
    }

    async fn health_check(&self) -> Result<()> {
        if self.inner.servers.is_empty() {
            return Err(MonarrError::Policy(
                "no native NNTP servers configured".into(),
            ));
        }
        for pool in &self.inner.servers {
            if pool.history().auth_rejected {
                return Err(MonarrError::Policy(
                    "NNTP credentials rejected, reload configuration".into(),
                ));
            }
            let probe = async {
                let _permit = pool
                    .semaphore
                    .acquire()
                    .await
                    .map_err(|_| NntpError::Protocol("server disabled".into()))?;
                let client = pool.connect().await?;
                client.quit().await;
                Ok::<_, NntpError>(())
            };
            match tokio::time::timeout(std::time::Duration::from_secs(15), probe).await {
                Ok(Ok(())) => {}
                Ok(Err(NntpError::AuthFailed(_) | NntpError::CredentialsUnavailable)) => {
                    return Err(MonarrError::Policy(
                        "NNTP credentials rejected, reload configuration".into(),
                    ));
                }
                failure => {
                    if failure.is_err() {
                        pool.record_failure(&NntpError::Io(std::io::ErrorKind::TimedOut.into()));
                    }
                    return Err(MonarrError::Transfer {
                        backend: "usenet".into(),
                        message: "NNTP probe failed, check connection and TLS".into(),
                    });
                }
            }
        }
        Ok(())
    }
}

enum ControlGuard<'a> {
    Direct,
    Queue(&'a monarr_db::UsenetQueueIdentity, &'a [String]),
    Removal(&'a TransferInfo),
    Operator(chrono::DateTime<Utc>),
}

impl UsenetEngine {
    async fn add_native(
        &self,
        req: AddTransferRequest,
        marker: Option<String>,
        verified_handoff: bool,
        consumer: Option<consumer::Ticket>,
        duplicate: Option<UsenetDuplicatePolicy>,
        initial_sab_priority: Option<i32>,
    ) -> Result<TransferInfo> {
        self.ensure_jobs_loaded().await?;
        if match (&consumer, &duplicate) {
            (Some(ticket), Some(policy)) => {
                !ticket.is_ordinary()
                    || !policy.valid()
                    || verified_handoff
                    || initial_sab_priority.is_some()
                    || req.usenet_binding_id.is_some()
                    || req.category.as_deref().is_none_or(str::is_empty)
                    || marker.as_deref() != Some(ticket.marker().as_str())
            }
            (Some(_), None) => false,
            (None, Some(policy)) => {
                !policy.valid()
                    || marker.is_some()
                    || verified_handoff
                    || initial_sab_priority.is_some()
                    || req.usenet_binding_id.is_some()
            }
            (None, None) => false,
        } {
            return Err(MonarrError::Policy(
                "invalid Usenet duplicate or consumer admission".into(),
            ));
        }
        let TransferSource::NzbBytes(raw) = req.source else {
            return Err(MonarrError::Transfer {
                backend: "usenet".into(),
                message: "usenet backend only accepts NZB sources".into(),
            });
        };
        let doc = validate_nzb_bytes(&raw)?;
        let id = monarr_core::usenet_job_id("usenet", &raw);

        let name = doc
            .files
            .first()
            .map(|f| f.subject.clone())
            .unwrap_or_else(|| id.clone());
        let file_states = initial_file_states(&doc);

        let mut jobs = self.inner.jobs.write().await;
        let db = self.inner.db.read().await.clone();
        if req.usenet_binding_id.is_some() && db.is_none() {
            return Err(MonarrError::Policy(
                "Usenet reservations require storage".into(),
            ));
        }
        tokio::fs::create_dir_all(&self.cfg.download_dir).await?;
        let root = self.cfg.download_dir.canonicalize()?;
        let base = match req.save_path {
            Some(ref p) => confine_save_path(&root, p)?,
            None => root.clone(),
        };
        if let Some(existing) = jobs.get(&id) {
            if existing.history_hidden_at.is_some() {
                return Err(MonarrError::Policy(
                    "NZB already retired by a good mark".into(),
                ));
            }
            if !consumer::same_owner(existing.consumer.as_ref(), consumer.as_ref())
                || existing.duplicate != duplicate
                || existing.initial_sab_priority != initial_sab_priority
                || existing.catalog_binding_id != req.usenet_binding_id
                || existing.info.category != req.category
                || existing.info.save_path.parent() != Some(base.as_path())
            {
                return Err(MonarrError::Policy(
                    "NZB already queued with a different owner, destination or category".into(),
                ));
            }
            // The content digest alone cannot authorize a replay. Check the
            // original binding as well as the current generation and owner
            // before returning any catalog job details to the caller.
            let owned = match db {
                Some(db) => {
                    db.owns_native_usenet_replay(&existing.info, req.usenet_binding_id)
                        .await?
                }
                None => req.usenet_binding_id.is_none(),
            };
            if !owned {
                return Err(MonarrError::Policy(
                    "Usenet reservation owner changed".into(),
                ));
            }
            return Ok(existing.info.clone());
        }
        if let Some(ticket) = &consumer {
            if jobs.values().any(|job| {
                job.consumer
                    .as_ref()
                    .is_some_and(|c| c.drone == ticket.drone)
            }) {
                return Err(MonarrError::Policy("consumer job already reserved".into()));
            }
        }
        let plan = duplicate::admit(
            &jobs,
            &id,
            req.category.as_deref(),
            duplicate.as_ref(),
            req.paused,
            consumer.as_ref().and_then(consumer::Ticket::ordinary_route),
        )?;
        tokio::fs::create_dir_all(&base).await?;
        if base.canonicalize()? != base || !base.starts_with(root) {
            return Err(MonarrError::Policy("redirected download directory".into()));
        }
        let generation = rand::random::<u64>().max(1);
        let save_path = create_job_dir(&base, &id, generation).await?;

        let mut info = TransferInfo {
            id: id.clone(),
            info_hash: id.clone(),
            name,
            backend: TransferBackendKind::Usenet,
            instance_id: self.instance_id().to_string(),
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

        if plan.backup.is_some() {
            duplicate::park_info(&mut info);
        } else if plan.good {
            info.state = TransferState::Paused;
            info.client_state = Some("dupe_good".into());
        }
        let initial_priority = consumer
            .as_ref()
            .map(|ticket| ticket.initial_priority)
            .or_else(|| duplicate.as_ref()?.initial_priority.map(|p| p.get()))
            .or(initial_sab_priority)
            .unwrap_or_default();
        let record = JobRecord {
            info: info.clone(),
            duplicate,
            initial_sab_priority,
            catalog_binding_id: req.usenet_binding_id.clone(),
            backup: plan.backup,
            pending_backup: None,
            history_mark: None,
            history_hidden_at: None,
            at_front: req.add_to_top_of_queue.unwrap_or(false),
            group_slot: None,
            schedule: scheduler::GroupSchedule {
                priority: initial_priority,
                resume_at: None,
            },
            space: Default::default(),
            doc,
            completed_segments: BTreeSet::new(),
            file_order: (0..file_states.len()).collect(),
            schedule_revision: 0,
            active_articles: article_counts(file_states.len()),
            file_states,
            generation,
            // A later settings change or a replay cannot expose local jobs,
            // unnamed uploads or jobs submitted before handoff was enabled.
            verified_handoff: verified_handoff && marker.is_some(),
            consumer,
            promotion: None,
            completion_hook: None,
            job_cancel: CancellationToken::new(),
            done_notify: Arc::new(Notify::new()),
            retry_after: None,
            active: false,
        };

        if let Some(db) = db {
            let checkpoint = checkpoint_value(&record)?;
            let reservation = match marker {
                None if !plan.park.is_empty() => {
                    db.reserve_native_usenet_winner(&info, &checkpoint, plan.snapshots(&jobs)?)
                        .await
                }
                Some(marker) if !plan.park.is_empty() => {
                    db.reserve_named_usenet_winner(
                        &info,
                        &checkpoint,
                        marker,
                        plan.snapshots(&jobs)?,
                    )
                    .await
                }
                Some(marker) => {
                    db.reserve_named_usenet_job(&info, &checkpoint, marker)
                        .await
                }
                None => {
                    db.reserve_usenet_submission(&info, &checkpoint, req.usenet_binding_id)
                        .await
                }
            };
            if !matches!(reservation, Ok(true)) {
                let _ = tokio::fs::remove_dir(&info.save_path).await;
                reservation?;
                return Err(MonarrError::Policy("Usenet job already reserved".into()));
            }
            plan.apply(&mut jobs);
        }
        jobs.insert(id, record);
        if info.state == TransferState::Queued {
            self.inner.wake.notify_one();
        }
        Ok(info)
    }

    /// Generation-scoped operator pause/resume for an inactive native group.
    pub async fn set_operator_pause(
        &self,
        hash: &str,
        added_at: chrono::DateTime<Utc>,
        paused: bool,
    ) -> Result<()> {
        self.ensure_jobs_loaded().await?;
        if self.inner.db.read().await.is_none() {
            return Err(MonarrError::Policy("group schedules require SQLite".into()));
        }
        let action = if paused {
            TransferAction::Pause
        } else {
            TransferAction::Resume
        };
        self.control_native(
            hash,
            action,
            DeletePolicy::TorrentOnly,
            ControlGuard::Operator(added_at),
        )
        .await
    }

    async fn control_native(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
        guard: ControlGuard<'_>,
    ) -> Result<()> {
        self.ensure_jobs_loaded().await?;
        let mut jobs = self.inner.jobs.write().await;
        let rec = jobs
            .get_mut(info_hash)
            .ok_or_else(|| MonarrError::NotFound("unknown Usenet job".into()))?;
        if let ControlGuard::Operator(added_at) = guard {
            if rec.info.added_at != added_at
                || rec.info.info_hash != info_hash
                || rec.generation == 0
            {
                return Err(MonarrError::NotFound(
                    "unknown native group generation".into(),
                ));
            }
        }
        if (rec.backup.is_some()
            || rec.info.client_state.as_deref() == Some("dupe_good")
            || rec.history_mark.is_some())
            && !matches!(action, TransferAction::Remove)
        {
            return Err(MonarrError::Policy("duplicate backup is not active".into()));
        }
        // Safe removal inventories files before taking the queue lock. A
        // redownload can reuse the hash but must never inherit that approval.
        let queue_guard = match guard {
            ControlGuard::Direct => None,
            ControlGuard::Queue(identity, categories) => Some((identity, categories)),
            ControlGuard::Removal(old) => {
                if old.added_at != rec.info.added_at
                    || old.save_path != rec.info.save_path
                    || old.backend != rec.info.backend
                    || old.instance_id != rec.info.instance_id
                    || old.id != rec.info.id
                    || old.info_hash != rec.info.info_hash
                {
                    return Err(MonarrError::Policy(
                        "Usenet job replaced before removal".into(),
                    ));
                }
                None
            }
            ControlGuard::Operator(_) => {
                if !rec.schedule_editable() {
                    return Err(MonarrError::Policy(
                        "schedule requires an inactive native group".into(),
                    ));
                }
                let expected_state = match action {
                    TransferAction::Pause => TransferState::Queued,
                    TransferAction::Resume => TransferState::Paused,
                    _ => {
                        return Err(MonarrError::Policy(
                            "unsupported native operator action".into(),
                        ))
                    }
                };
                if rec.info.state != expected_state {
                    return Err(MonarrError::Policy(
                        "operator action does not match current group state".into(),
                    ));
                }
                None
            }
        };
        if let Some((identity, categories)) = queue_guard {
            // Resolve the generation and category again under the same lock as
            // the state change. A delayed request may outlive a removal.
            if !compat::visible(&rec.info, identity, categories)
                || matches!(
                    rec.info.state,
                    TransferState::Completed | TransferState::Error
                )
                || !matches!(action, TransferAction::Pause | TransferAction::Resume)
            {
                return Err(MonarrError::NotFound("unknown active queue job".into()));
            }
        }
        let owner = queue_guard.map(|(identity, _)| identity);
        match action {
            TransferAction::Pause => {
                if !matches!(
                    rec.info.state,
                    TransferState::Completed | TransferState::Error
                ) {
                    let previous = (
                        rec.info.state,
                        rec.info.client_state.clone(),
                        rec.info.download_rate_bps,
                    );
                    if rec.waiting_for_files() {
                        rec.info.client_state = None;
                    }
                    rec.info.state = TransferState::Paused;
                    rec.info.download_rate_bps = 0;
                    if let Err(error) = checkpoint_control(&self.inner, rec, owner).await {
                        (
                            rec.info.state,
                            rec.info.client_state,
                            rec.info.download_rate_bps,
                        ) = previous;
                        return Err(error);
                    }
                    rec.job_cancel.cancel();
                }
            }
            TransferAction::Resume | TransferAction::Recheck => {
                let recheck = action == TransferAction::Recheck;
                if recheck && !rec.has_parity(&self.cfg) {
                    return Err(MonarrError::Policy(
                        "usenet Recheck unsupported without PAR2".into(),
                    ));
                }
                if rec.generation == 0 || rec.info.client_state.as_deref() == Some("held") {
                    return Err(MonarrError::Policy(
                        "untrusted Usenet checkpoint requires manual review".into(),
                    ));
                }
                hook_receipt::validate_on_load(
                    rec.completion_hook.as_ref(),
                    rec.generation,
                    rec.info.state,
                    self.cfg.processing.completion_hook.as_ref(),
                )?;
                if recheck
                    && (rec.active
                        || rec.info.state == TransferState::Completed
                        || rec.has_file_pauses())
                {
                    return Err(MonarrError::Policy(
                        "recheck requires an inactive, unimported job without paused files".into(),
                    ));
                }
                if recheck || matches!(rec.info.state, TransferState::Paused | TransferState::Error)
                {
                    check_root(&self.cfg, rec)?;
                    let previous = (
                        rec.info.state,
                        rec.info.client_state.clone(),
                        rec.info.tracker_status.take(),
                    );
                    rec.info.state = TransferState::Queued;
                    rec.info.client_state = if recheck {
                        Some("recheck".into())
                    } else if rec.interrupted_verification(&self.cfg) {
                        Some("verifying".into())
                    } else if matches!(
                        rec.info.client_state.as_deref(),
                        Some("failed" | "repair_exhausted")
                    ) {
                        Some("retrying".into())
                    } else {
                        None
                    };
                    rec.info.tracker_status = Some("queued".into());
                    if let Err(error) = checkpoint_control(&self.inner, rec, owner).await {
                        (
                            rec.info.state,
                            rec.info.client_state,
                            rec.info.tracker_status,
                        ) = previous;
                        return Err(error);
                    }
                    rec.pending_backup = None;
                    rec.retry_after = None;
                    rec.job_cancel = CancellationToken::new();
                    self.inner.wake.notify_one();
                }
            }
            TransferAction::Remove => {
                let generation = rec.generation;
                if rec.active {
                    let prev_state = rec.info.state;
                    rec.job_cancel.cancel();
                    rec.info.state = TransferState::Paused;
                    let done = rec.done_notify.clone();
                    let notified = done.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    drop(jobs);
                    if tokio::time::timeout(std::time::Duration::from_secs(15), notified)
                        .await
                        .is_err()
                    {
                        let mut jobs = self.inner.jobs.write().await;
                        if let Some(rec) = jobs
                            .get_mut(info_hash)
                            .filter(|r| r.generation == generation && r.active)
                        {
                            rec.info.state = prev_state;
                        }
                        return Err(MonarrError::Policy(
                            "Usenet worker still active, no files removed".into(),
                        ));
                    }
                    jobs = self.inner.jobs.write().await;
                }
                let rec = jobs
                    .get(info_hash)
                    .filter(|r| r.generation == generation && !r.active)
                    .ok_or_else(|| {
                        MonarrError::Policy("Usenet job changed during removal".into())
                    })?;
                if delete_policy != DeletePolicy::TorrentOnly {
                    check_root(&self.cfg, rec)?;
                    if generation == 0 || rec.info.client_state.as_deref() == Some("held") {
                        return Err(MonarrError::Policy(
                            "refusing cleanup of unowned Usenet inputs".into(),
                        ));
                    }
                }
                if let Some(db) = self.inner.db.read().await.as_ref() {
                    db.remove_usenet_job(info_hash).await?;
                }
                if let Some(rec) = jobs.remove(info_hash) {
                    cleanup_job_with_outputs(&rec, delete_policy).await;
                }
            }
        }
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
        "Native NNTP, yEnc and persistent NZB queue with optional confined PAR2 verification, repair and archive extraction"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        self.ensure_jobs_loaded().await?;
        debug!(servers = self.inner.servers.len(), "usenet module active");
        let mut workers = JoinSet::new();
        if self.cfg.watch_dir.is_some() {
            let engine = self.clone();
            let token = cancel.child_token();
            workers.spawn(async move { watch::run(engine, token).await });
        }

        loop {
            while workers.try_join_next().is_some() {}

            let schedule_delay = self.apply_autonomous_schedule_tick().await;
            let retry = self.dispatch_queued_jobs(&cancel, &mut workers).await;
            let sleep_for = retry.min(schedule_delay);

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.inner.wake.notified() => {}
                _ = tokio::time::sleep(sleep_for) => {}
                Some(_) = workers.join_next(), if !workers.is_empty() => {}
            }
        }

        while workers.join_next().await.is_some() {}
        Ok(())
    }
}

/// Emit only after a failed checkpoint commits. Binding recovery and any
/// further release choice belong to catalog policy. This event never requests
/// torrent-specific cleanup or a blocklist entry.
pub fn terminal_failure_event(info: &TransferInfo) -> MonarrEvent {
    let reason = match info.client_state.as_deref() {
        Some("repair_exhausted") => "Usenet PAR2 repair exhausted available recovery blocks".into(),
        Some("failed") => info
            .tracker_status
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_bytes(&monarr_core::redact_embedded_urls(s), 240))
            .unwrap_or_else(|| "Usenet download failed. Inspect the queue before retrying".into()),
        Some("needs_attention") => info
            .tracker_status
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8_bytes(&monarr_core::redact_embedded_urls(s), 240))
            .unwrap_or_else(|| "Usenet job requires operator attention".into()),
        _ => "Usenet download failed. Inspect the queue before retrying".into(),
    };
    MonarrEvent::TransferFailed {
        info_hash: info.info_hash.clone(),
        catalog_item_id: None,
        node_ids: Vec::new(),
        kind: None,
        release_title: monarr_core::redact_embedded_urls(&info.name),
        category: info.category.clone(),
        verdict: "usenet_failed".into(),
        reason,
        should_blocklist: false,
        already_blocklisted: false,
        auto_retry: false,
        at: Utc::now(),
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

async fn run_download_job(
    inner: Arc<EngineInner>,
    job_id: String,
    job_cancel: CancellationToken,
    module_cancel: CancellationToken,
) {
    // A pause can precede the first poll of this worker. It must propagate
    // synchronously, even when the operator has already resumed the group.
    let combined_cancel = job_cancel.child_token();
    let mod_c = module_cancel.clone();
    let comb_c = combined_cancel.clone();
    let cancel_bridge = tokio::spawn(async move {
        tokio::select! {
            _ = mod_c.cancelled() => comb_c.cancel(),
            _ = comb_c.cancelled() => {}
        }
    });

    let result = async {
        let skip_fetch = {
            let guard = inner.jobs.read().await;
            let Some(rec) = guard.get(&job_id) else {
                return Ok(JobOutcome::Cancelled);
            };
            if module_cancel.is_cancelled()
                || combined_cancel.is_cancelled()
                || rec.info.state != TransferState::Downloading
            {
                return Ok(JobOutcome::Cancelled);
            }
            check_root(&inner.cfg, rec)?;
            rec.promotion.is_some()
                || rec.info.client_state.as_deref() == Some("recheck")
                || rec.interrupted_verification(&inner.cfg)
        };
        let mut deferred = BTreeSet::new();
        if !skip_fetch
            && matches!(
                execute_download_job(&inner, &job_id, &combined_cancel, &mut deferred).await?,
                JobOutcome::Cancelled
            )
        {
            return Ok(JobOutcome::Cancelled);
        }
        prepare_output(&inner, &job_id, &combined_cancel, &deferred).await
    }
    .await;
    let mut guard = inner.jobs.write().await;
    if let Some(rec) = guard.get_mut(&job_id) {
        rec.active = false;
        rec.info.download_rate_bps = 0;
        if job_cancel.is_cancelled()
            || module_cancel.is_cancelled()
            || matches!(result, Ok(JobOutcome::Cancelled))
        {
            if rec
                .completion_hook
                .as_ref()
                .is_some_and(hook_receipt::Receipt::is_claimed)
            {
                rec.info.state = TransferState::Error;
                rec.info.client_state = Some("needs_attention".into());
                rec.info.tracker_status =
                    Some("Usenet completion hook interrupted or cancelled".into());
            } else {
                if matches!(
                    rec.info.state,
                    TransferState::Downloading | TransferState::Checking
                ) {
                    rec.info.state = TransferState::Queued;
                }
                if rec.info.state == TransferState::Queued {
                    inner.wake.notify_one();
                }
            }
        } else {
            let result = match result {
                Ok(JobOutcome::Ready(files, Some(staged))) => {
                    consumer::commit(&inner, rec, staged, &module_cancel)
                        .await
                        .map(|()| JobOutcome::Ready(files, None))
                }
                other => other,
            };
            match result {
                Ok(JobOutcome::Ready(files, _)) if !files.is_empty() => {
                    rec.info.files = files;
                    rec.info.state = TransferState::Completed;
                    rec.info.completed_at = Some(Utc::now());
                    rec.info.progress = 1.0;
                    rec.info.client_state = Some("verified".into());
                    rec.info.tracker_status = Some("completed".into());
                }
                Err(MonarrError::RateLimited { retry_after_ms }) => {
                    let now = Utc::now();
                    let wait_ms = retry_after_ms.max(1_000);
                    let daily_blocked = match inner.quota.as_ref() {
                        Some(q) => q.status(now.date_naive()).await.is_some_and(|s| s.blocked),
                        None => false,
                    };
                    let active_names: Vec<String> = inner
                        .servers
                        .iter()
                        .filter(|s| !s.history().auth_rejected)
                        .map(|s| s.cfg.name.clone())
                        .collect();
                    let provider_blocked = inner
                        .provider_quotas
                        .earliest_reset_delay(&active_names, now)
                        .is_some()
                        || active_names
                            .iter()
                            .any(|n| inner.provider_quotas.is_exhausted_without_pending(n, now));
                    rec.info.state = TransferState::Queued;
                    rec.retry_after = Some(
                        now + chrono::Duration::milliseconds(
                            i64::try_from(wait_ms).unwrap_or(60_000),
                        ),
                    );
                    if daily_blocked {
                        rec.info.client_state = Some("daily_quota".into());
                        rec.info.tracker_status = Some("waiting for UTC daily NNTP quota".into());
                    } else if provider_blocked {
                        rec.info.client_state = Some("provider_quota".into());
                        rec.info.tracker_status =
                            Some("waiting for UTC NNTP provider quota reset".into());
                    } else {
                        rec.info.client_state = Some("rate_limited".into());
                        rec.info.tracker_status = Some("waiting for NNTP retry backoff".into());
                    }
                }
                Ok(JobOutcome::Pending(reason)) => {
                    rec.info.state = TransferState::Checking;
                    rec.info.client_state = Some("pending_unpack".into());
                    rec.info.tracker_status = Some(reason.into());
                }
                failed => {
                    // The provider loop exhausts eligible fills before returning
                    // missing articles or bad payloads. Auth, storage and helper
                    // failures remain recoverable holds and retain the binding.
                    let terminal = matches!(
                        &failed,
                        Err(MonarrError::NotFound(_) | MonarrError::Parse(_))
                    );
                    let repair_exhausted =
                        matches!(&failed, Err(MonarrError::InsufficientPar2Recovery))
                            && rec.duplicate.is_none()
                            && rec.consumer.is_none()
                            && !rec.verified_handoff;
                    let reason = truncate_utf8_bytes(
                        &failed
                            .err()
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| "no verified outputs".into()),
                        512,
                    );
                    warn!(
                        job_id=%job_id,
                        terminal,
                        repair_exhausted,
                        error=%reason,
                        "Usenet job stopped"
                    );
                    rec.info.state = TransferState::Error;
                    rec.info.client_state = Some(
                        if terminal {
                            "failed"
                        } else if repair_exhausted {
                            "repair_exhausted"
                        } else {
                            "needs_attention"
                        }
                        .into(),
                    );
                    rec.info.tracker_status = Some(reason);
                }
            }
        }
        let pending = duplicate::select(&guard, &job_id);
        let rec = guard.get_mut(&job_id).expect("worker holds the queue lock");
        rec.pending_backup = pending;
        if let Err(err) = checkpoint(&inner, rec).await {
            rec.pending_backup = None;
            warn!(job_id=%job_id, error=%err, "Usenet checkpoint failed");
            if let Some(ticket) = rec.consumer.as_mut() {
                ticket.discard_uncommitted();
            }
            rec.info.state = TransferState::Error;
            rec.info.completed_at = None;
            rec.info.client_state = Some("needs_attention".into());
            rec.info.tracker_status =
                Some("database checkpoint failed, retry after resolving storage".into());
        } else if rec.info.state == TransferState::Error
            && matches!(
                rec.info.client_state.as_deref(),
                Some("failed" | "repair_exhausted")
            )
        {
            if let Some(bus) = inner.events.get() {
                bus.publish(terminal_failure_event(&rec.info));
            }
        } else if rec.info.state == TransferState::Completed {
            if let (Some(bus), Some(file)) = (inner.events.get(), rec.info.files.first()) {
                bus.publish(MonarrEvent::TransferCompleted {
                    info_hash: rec.info.info_hash.clone(),
                    name: rec.info.name.clone(),
                    backend: TransferBackendKind::Usenet,
                    save_path: file.path.clone(),
                    at: Utc::now(),
                });
            }
        }
        rec.done_notify.notify_waiters();
    }
    if let Err(err) = duplicate::promote(&inner, &mut guard, &job_id).await {
        warn!(job_id=%job_id, error=%err, "Usenet backup promotion failed");
    }
    drop(guard);
    combined_cancel.cancel();
    let _ = cancel_bridge.await;
}

enum JobOutcome {
    Downloaded,
    Cancelled,
    Pending(&'static str),
    Ready(Vec<TransferFile>, Option<consumer_export::Staged>),
}

async fn prepare_output(
    inner: &EngineInner,
    id: &str,
    cancel: &CancellationToken,
    deferred: &BTreeSet<usize>,
) -> Result<JobOutcome> {
    let cfg = &inner.cfg;
    let (root, states, promotion, direct) = {
        let mut jobs = inner.jobs.write().await;
        let Some(rec) = jobs.get_mut(id) else {
            return Ok(JobOutcome::Cancelled);
        };
        if rec.job_cancel.is_cancelled()
            || cancel.is_cancelled()
            || rec.info.state != TransferState::Downloading
        {
            return Ok(JobOutcome::Cancelled);
        }
        check_root(cfg, rec)?;
        // A resume can race a worker that already skipped the file. Start
        // another pass before treating any missing articles as PAR2 gaps.
        if deferred.iter().any(|&idx| !rec.file_states[idx].paused) {
            return Ok(JobOutcome::Cancelled);
        }
        if rec.has_file_pauses() {
            rec.info.state = TransferState::Paused;
            rec.info.client_state = Some(FILE_HOLD.into());
            rec.info.tracker_status = Some("waiting for paused files".into());
            return Ok(JobOutcome::Cancelled);
        }
        let hook_expected =
            cfg.processing.completion_hook.is_some() || rec.completion_hook.is_some();
        let direct = if rec.promotion.is_none()
            && !processing::requires_work(&rec.file_states, cfg.verify_par2)
        {
            rec.rebuild_transfer_files();
            for file in &rec.info.files {
                if processing::regular(&file.path).await? != file.size_bytes {
                    return Err(MonarrError::Policy("changed Usenet output".into()));
                }
            }
            if rec.consumer.is_none() && !hook_expected {
                return Ok(JobOutcome::Ready(rec.info.files.clone(), None));
            }
            Some(rec.info.files.clone())
        } else {
            None
        };
        if direct.is_none() && !cfg.processing.enabled {
            rec.info.state = TransferState::Checking;
            return Ok(JobOutcome::Pending("processing disabled, inputs retained"));
        }
        if direct.is_none() && rec.promotion.is_none() {
            if let Some(reason) = processing::unavailable(cfg, &rec.file_states) {
                rec.info.state = TransferState::Checking;
                return Ok(JobOutcome::Pending(reason));
            }
        }
        rec.info.state = TransferState::Checking;
        rec.info.client_state = Some("verifying".into());
        rec.info.files.clear();
        rec.info.download_rate_bps = 0;
        checkpoint(inner, rec).await?;
        (
            rec.info.save_path.clone(),
            rec.file_states.clone(),
            rec.promotion.clone(),
            direct,
        )
    };
    inner.wake.notify_one();
    let _permit = tokio::select! {
        _ = cancel.cancelled() => return Ok(JobOutcome::Cancelled),
        res=inner.processing_slots.acquire() => res.map_err(|_|MonarrError::Policy("processing disabled".into()))?,
    };
    // Only the active scratch lease may compete for the shared heavy slot.
    // Network downloads and external queue polling remain independently live.
    let _admission = if let Some(controller) = inner.admission.get() {
        let mut delay = std::time::Duration::ZERO;
        loop {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(JobOutcome::Cancelled),
                permit = controller.acquire(AdmissionKind::UsenetProcessing) => permit,
            };
            match result {
                Ok(permit) => break Some(permit),
                // A full queue or transient memory pressure must not turn a
                // downloaded job into a manual recovery operation.
                Err(MonarrError::RateLimited { retry_after_ms }) => {
                    delay = delay
                        .saturating_mul(2)
                        .max(std::time::Duration::from_millis(retry_after_ms.max(100)))
                        .min(std::time::Duration::from_secs(60));
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(JobOutcome::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                Err(err) => return Err(err),
            }
        }
    } else {
        None
    };
    let task = async {
        let files = if let Some(files) = direct {
            files
        } else {
            let promotion = if let Some(staged) = promotion {
                staged
            } else {
                if !scheduler::recheck_space(inner, id, None).await {
                    return Ok(JobOutcome::Cancelled);
                }
                let staged = processing::prepare_with_passwords(
                    cfg,
                    &root,
                    id,
                    &states,
                    cancel,
                    inner.archive_passwords.get().map(Arc::as_ref),
                )
                .await?;
                let mut jobs = inner.jobs.write().await;
                let Some(rec) = jobs.get_mut(id) else {
                    return Ok(JobOutcome::Cancelled);
                };
                if rec.info.state != TransferState::Checking || cancel.is_cancelled() {
                    return Ok(JobOutcome::Cancelled);
                }
                rec.promotion = Some(staged.clone());
                rec.info.client_state = Some("publishing".into());
                checkpoint(inner, rec).await?;
                staged
            };
            promotion.finish(&root, cancel).await?
        };
        if !files.is_empty() && !run_completion_hook(inner, id, &files, cancel).await? {
            return Ok(JobOutcome::Cancelled);
        }
        let staged = consumer::stage(inner, id, &files, cancel).await?;
        Ok(JobOutcome::Ready(files, staged))
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(cfg.processing.timeout_secs.clamp(1, 86400)),
        task,
    )
    .await
    .map_err(|_| MonarrError::Policy("Usenet processing timed out".into()))?
}

async fn run_completion_hook(
    inner: &EngineInner,
    id: &str,
    files: &[TransferFile],
    cancel: &CancellationToken,
) -> Result<bool> {
    let total_files = files.len();
    let total_bytes = files
        .iter()
        .fold(0u64, |acc, file| acc.saturating_add(file.size_bytes));
    let Some(hook_cfg) = inner.cfg.processing.completion_hook.as_ref() else {
        let jobs = inner.jobs.read().await;
        let Some(rec) = jobs.get(id) else {
            return Ok(false);
        };
        if !rec.active
            || rec.job_cancel.is_cancelled()
            || cancel.is_cancelled()
            || rec.info.state != TransferState::Checking
        {
            if rec
                .completion_hook
                .as_ref()
                .is_some_and(hook_receipt::Receipt::is_claimed)
            {
                return Err(MonarrError::Policy(
                    "Usenet completion hook claim lost".into(),
                ));
            }
            return Ok(false);
        }
        if rec.completion_hook.is_some() {
            return Err(MonarrError::Policy(
                "Usenet completion hook configuration revoked".into(),
            ));
        }
        return Ok(true);
    };
    if !completion_hook::valid_config(hook_cfg) {
        return Err(MonarrError::Policy(
            "invalid Usenet completion hook configuration".into(),
        ));
    }
    if inner.db.read().await.is_none() {
        return Err(MonarrError::Policy(
            "Usenet completion hook requires durable database".into(),
        ));
    }
    let digest = hook_receipt::config_digest(hook_cfg);

    let generation = {
        let mut jobs = inner.jobs.write().await;
        let Some(rec) = jobs.get_mut(id) else {
            return Ok(false);
        };
        if !rec.active
            || rec.job_cancel.is_cancelled()
            || cancel.is_cancelled()
            || rec.info.state != TransferState::Checking
        {
            if rec
                .completion_hook
                .as_ref()
                .is_some_and(hook_receipt::Receipt::is_claimed)
            {
                return Err(MonarrError::Policy(
                    "Usenet completion hook claim lost".into(),
                ));
            }
            return Ok(false);
        }
        check_root(&inner.cfg, rec)?;
        if let Some(existing) = rec.completion_hook.as_ref() {
            if existing.matches_completed(rec.generation, &digest, total_files, total_bytes) {
                return Ok(true);
            }
            return Err(MonarrError::Policy(
                "Usenet completion hook claim is uncertain or changed".into(),
            ));
        }
        let generation = rec.generation;
        rec.completion_hook = Some(hook_receipt::Receipt::claimed(
            generation,
            digest.clone(),
            total_files,
            total_bytes,
        ));
        if inner.db.read().await.is_none() {
            return Err(MonarrError::Policy(
                "Usenet completion hook requires durable database".into(),
            ));
        }
        checkpoint(inner, rec).await?;
        generation
    };

    match completion_hook::run_classified(hook_cfg, total_files, total_bytes, cancel).await {
        Ok(()) => {}
        Err(completion_hook::HookRunError::PreStart(cause)) => {
            warn!(job_id = %id, cause = %cause, "Usenet completion hook pre-start failure");
            let mut jobs = inner.jobs.write().await;
            let Some(rec) = jobs.get_mut(id) else {
                return Err(MonarrError::Policy(
                    "Usenet completion hook claim lost".into(),
                ));
            };
            if !rec.active
                || rec.generation != generation
                || rec.job_cancel.is_cancelled()
                || cancel.is_cancelled()
                || rec.info.state != TransferState::Checking
                || !rec.completion_hook.as_ref().is_some_and(|r| {
                    r.matches_claimed(generation, &digest, total_files, total_bytes)
                })
            {
                return Err(MonarrError::Policy(
                    "Usenet completion hook claim lost".into(),
                ));
            }
            let previous = (
                rec.completion_hook.clone(),
                rec.info.state,
                rec.info.client_state.clone(),
                rec.info.tracker_status.clone(),
            );
            let err = MonarrError::Policy("Usenet completion hook failed to start".into());
            rec.completion_hook = None;
            rec.info.state = TransferState::Error;
            rec.info.client_state = Some("needs_attention".into());
            rec.info.tracker_status = Some(err.to_string());
            let checkpoint_res = async {
                let value = checkpoint_value(rec)?;
                let db = inner.db.read().await.clone().ok_or_else(|| {
                    MonarrError::Policy("Usenet completion hook requires durable database".into())
                })?;
                db.save_usenet_job(&rec.info, &value).await
            }
            .await;
            if let Err(checkpoint_err) = checkpoint_res {
                (
                    rec.completion_hook,
                    rec.info.state,
                    rec.info.client_state,
                    rec.info.tracker_status,
                ) = previous;
                return Err(checkpoint_err);
            }
            return Err(err);
        }
        Err(completion_hook::HookRunError::Uncertain(cause)) => {
            warn!(job_id = %id, cause = %cause, "Usenet completion hook uncertain failure");
            return Err(MonarrError::Policy("Usenet completion hook failed".into()));
        }
    }

    {
        let mut jobs = inner.jobs.write().await;
        let Some(rec) = jobs.get_mut(id) else {
            return Err(MonarrError::Policy(
                "Usenet completion hook claim lost after execution".into(),
            ));
        };
        if !rec.active
            || rec.generation != generation
            || rec.job_cancel.is_cancelled()
            || cancel.is_cancelled()
            || rec.info.state != TransferState::Checking
            || !rec
                .completion_hook
                .as_ref()
                .is_some_and(|r| r.matches_claimed(generation, &digest, total_files, total_bytes))
        {
            return Err(MonarrError::Policy(
                "Usenet completion hook claim lost after execution".into(),
            ));
        }
        let mut completed_receipt = rec
            .completion_hook
            .clone()
            .expect("verified claimed receipt");
        completed_receipt.mark_completed();
        let mut persisted = checkpoint_state(rec);
        persisted.completion_hook = Some(completed_receipt.clone());
        let value =
            serde_json::to_value(persisted).map_err(|e| MonarrError::Database(e.to_string()))?;
        let db = inner.db.read().await.clone().ok_or_else(|| {
            MonarrError::Policy("Usenet completion hook requires durable database".into())
        })?;
        db.save_usenet_job(&rec.info, &value).await?;
        rec.completion_hook = Some(completed_receipt);
    }
    Ok(true)
}

struct SegmentTaskResult {
    file_idx: usize,
    seg_idx: usize,
    segment_crc: u32,
    decoded: YencSegment,
}

fn article_counts(files: usize) -> Arc<[AtomicUsize]> {
    (0..files).map(|_| AtomicUsize::new(0)).collect()
}

// Dropping the future on cancellation or shutdown must also release its count.
struct ActiveArticle(Arc<[AtomicUsize]>, usize);

impl ActiveArticle {
    fn start(counts: &Arc<[AtomicUsize]>, index: usize) -> Self {
        counts[index].fetch_add(1, AtomicOrdering::Relaxed);
        Self(Arc::clone(counts), index)
    }
}

impl Drop for ActiveArticle {
    fn drop(&mut self) {
        self.0[self.1].fetch_sub(1, AtomicOrdering::Relaxed);
    }
}

async fn execute_download_job(
    inner: &Arc<EngineInner>,
    job_id: &str,
    cancel: &CancellationToken,
    deferred: &mut BTreeSet<usize>,
) -> Result<JobOutcome> {
    let (save_path, mut revision, file_count, total_segments) = {
        let guard = inner.jobs.read().await;
        let Some(rec) = guard.get(job_id) else {
            return Ok(JobOutcome::Cancelled);
        };
        (
            rec.info.save_path.clone(),
            rec.schedule_revision,
            rec.doc.files.len(),
            rec.total_segment_count(),
        )
    };

    let file_locks: Vec<Arc<Mutex<()>>> =
        (0..file_count).map(|_| Arc::new(Mutex::new(()))).collect();
    let total_conns = inner
        .servers
        .iter()
        .fold(0usize, |n, s| n.saturating_add(s.cfg.connections));
    let max_in_flight = total_conns.clamp(1, MAX_IN_FLIGHT_SEGMENTS);

    let servers = inner.servers.clone();
    let mut join_set = JoinSet::new();
    // Keep one cursor per input instead of cloning up to 250,000 article IDs.
    // Moves only change which cursor we advance next. An article already in
    // flight or attempted during this pass must never be enqueued twice.
    let mut next_segment = vec![0; file_count];
    let mut position = 0;
    let session_start = Instant::now();
    let mut session_bytes = 0u64;
    let mut quota_wait = None;

    loop {
        // Admit a bounded batch against the current schedule. In-flight
        // articles may finish. A file pause never cancels a sibling's work.
        let jobs = inner.jobs.read().await;
        let Some(rec) = jobs.get(job_id) else {
            return Ok(JobOutcome::Cancelled);
        };
        if rec.info.state != TransferState::Downloading || cancel.is_cancelled() {
            return Ok(JobOutcome::Cancelled);
        }
        if revision != rec.schedule_revision {
            revision = rec.schedule_revision;
            position = 0;
        }
        while quota_wait.is_none()
            && join_set.len() < max_in_flight
            && position < file_count
            && !cancel.is_cancelled()
        {
            let file_idx = rec.file_order[position];
            let seg_idx = next_segment[file_idx];
            let Some(segment) = rec.doc.files[file_idx].segments.get(seg_idx) else {
                position += 1;
                continue;
            };
            if rec.file_states[file_idx].paused {
                position += 1;
                continue;
            }
            next_segment[file_idx] += 1;
            if rec.completed_segments.contains(&(file_idx, seg_idx)) {
                continue;
            }
            if servers.is_empty() {
                return Err(MonarrError::Transfer {
                    backend: "usenet".into(),
                    message: "no NNTP servers configured".into(),
                });
            }
            let msg_id = segment.message_id.clone();
            let servers_cloned = servers.clone();
            let quotas_cloned = Arc::clone(&inner.provider_quotas);
            let seg_cancel = cancel.clone();
            let counts = Arc::clone(&rec.active_articles);
            let slots = Arc::clone(&inner.network_slots);
            join_set.spawn(async move {
                // Keep the global permit through the positional write and
                // checkpoint, bounding decoded results waiting for disk.
                let permit = tokio::select! {
                    biased;
                    _ = seg_cancel.cancelled() => return (file_idx, Ok(None), None),
                    permit = slots.acquire_owned() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return (file_idx, Err(MonarrError::Policy("NNTP admission unavailable".into())), None),
                    }
                };
                let _article = ActiveArticle::start(&counts, file_idx);
                let result = download_and_decode_segment_with_quotas(
                    &servers_cloned,
                    &quotas_cloned,
                    file_idx,
                    seg_idx,
                    &msg_id,
                    None,
                    &seg_cancel,
                )
                .await;
                (file_idx, result, Some(permit))
            });
        }
        if join_set.is_empty() {
            if let Some(wait) = quota_wait {
                return Err(wait);
            }
            // A file skipped at first may have been resumed and fully fetched
            // during this pass. Only unvisited segments still require deferral.
            for (i, file) in rec.doc.files.iter().enumerate() {
                if next_segment[i] < file.segments.len() {
                    deferred.insert(i);
                }
            }
            break;
        }
        drop(jobs);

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

        let (idx, task_res, _network_permit) = join_res.map_err(|e| {
            MonarrError::Internal(format!("usenet segment worker panicked or cancelled: {e}"))
        })?;
        if task_res.is_err()
            && inner
                .jobs
                .read()
                .await
                .get(job_id)
                .is_some_and(|r| r.file_states[idx].paused)
        {
            deferred.insert(idx);
            continue;
        }

        let seg_out = match task_res {
            Ok(Some(segment)) => segment,
            Ok(None) => return Ok(JobOutcome::Cancelled),
            Err(wait @ MonarrError::RateLimited { .. }) => {
                // Drain already paid-for sibling articles before yielding.
                quota_wait = Some(wait);
                continue;
            }
            // A gap is represented by an absent segment and its absent range.
            // Keep fetching independent files, including recovery volumes.
            // An article that no provider has intact is a gap as well.
            Err(MonarrError::NotFound(_) | MonarrError::Parse(_))
                if inner.cfg.processing.enabled && inner.cfg.verify_par2 =>
            {
                continue
            }
            Err(err) => return Err(err),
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
        {
            let _disk_guard = file_lock.lock().await;

            // Check if job was removed or cancelled while waiting for disk lock.
            let (need_truncate, needs_identity, expected_name, remaining_file_bytes) = {
                let guard = inner.jobs.read().await;
                let Some(rec) = guard.get(job_id) else {
                    return Ok(JobOutcome::Cancelled);
                };
                let fs = &rec.file_states[file_idx];
                let end = offset
                    .checked_add(write_len)
                    .ok_or_else(|| MonarrError::Parse("invalid yEnc file offset".into()))?;
                // Unconditionally enforce per-file and cumulative per-job size caps
                // even when post-processing is disabled (prevents sparse-file bombs).
                let cumulative_size =
                    rec.file_states
                        .iter()
                        .enumerate()
                        .try_fold(0u64, |sum, (i, other)| {
                            let sz = if i == file_idx {
                                decoded.file_size
                            } else {
                                other.expected_size
                            };
                            sum.checked_add(sz)
                        });
                if write_len == 0
                    || decoded.name.starts_with(".monarr.")
                    || decoded
                        .part
                        .is_some_and(|part| part as usize != seg_idx + 1)
                    || decoded.file_size > inner.cfg.processing.max_output_bytes
                    || cumulative_size
                        .is_none_or(|total| total > inner.cfg.processing.max_output_bytes)
                    || (fs.expected_crc.is_some()
                        && decoded.crc32.is_some()
                        && fs.expected_crc != decoded.crc32)
                    || (fs.sanitized_name.is_none()
                        && rec.file_states.iter().any(|other| {
                            other
                                .sanitized_name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(&decoded.name))
                        }))
                    || end > decoded.file_size
                    || decoded
                        .total_parts
                        .is_some_and(|n| n as usize != fs.total_segments)
                    || (fs.completed_segments > 0 && fs.expected_size != decoded.file_size)
                    || fs
                        .written_ranges
                        .range(..end)
                        .next_back()
                        .is_some_and(|(_, &prev_end)| prev_end > offset)
                    || (fs.completed_segments + 1 == fs.total_segments
                        && fs.downloaded_bytes.checked_add(write_len) != Some(decoded.file_size))
                {
                    return Err(MonarrError::Parse(
                        "incomplete or overlapping yEnc segments".into(),
                    ));
                }
                if let Some(ref existing_name) = fs.sanitized_name {
                    if existing_name != &decoded.name {
                        return Err(MonarrError::Parse(format!(
                            "yEnc filename mismatch across segments: {:?} vs {:?}",
                            existing_name, decoded.name
                        )));
                    }
                }
                let remaining = decoded
                    .file_size
                    .saturating_sub(fs.downloaded_bytes)
                    .max(write_len);
                (
                    !fs.part_truncated && fs.completed_segments == 0,
                    fs.completed_segments == 0,
                    decoded.name.clone(),
                    remaining,
                )
            };

            let part_path = part_file_path(&save_path, job_id, file_idx, &expected_name);
            let actual = Some((file_idx, decoded.file_size));
            if !scheduler::recheck_space(inner, job_id, actual).await {
                return Ok(JobOutcome::Cancelled);
            }
            processing::check_space(&save_path, remaining_file_bytes)?;
            // Commit the part identity before creating the file. A crash
            // after the very first sync but before its article row then
            // leaves a known, uncredited range that can safely be refetched.
            // The first save of a resumed run also advances the binding.
            if needs_identity || session_bytes == 0 {
                if need_truncate {
                    for path in [&part_path, &save_path.join(&expected_name)] {
                        match tokio::fs::symlink_metadata(path).await {
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => return Err(err.into()),
                            Ok(_) => {
                                return Err(MonarrError::Policy(
                                    "unclaimed Usenet file already exists".into(),
                                ))
                            }
                        }
                    }
                }
                let mut jobs = inner.jobs.write().await;
                let Some(rec) = jobs.get_mut(job_id) else {
                    return Ok(JobOutcome::Cancelled);
                };
                if cancel.is_cancelled() || rec.info.state != TransferState::Downloading {
                    return Ok(JobOutcome::Cancelled);
                }
                let fs = &mut rec.file_states[file_idx];
                fs.sanitized_name = Some(expected_name.clone());
                fs.expected_size = decoded.file_size;
                checkpoint(inner, rec).await?;
            }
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

            {
                let fs = &mut rec.file_states[file_idx];
                fs.sanitized_name = Some(expected_name);
                fs.expected_size = decoded.file_size;
                fs.part_truncated = true;
                fs.expected_crc = fs.expected_crc.or(decoded.crc32);
                if rec.completed_segments.insert((file_idx, seg_idx)) {
                    fs.checks
                        .insert(seg_idx, (offset, write_len, seg_out.segment_crc));
                    fs.written_ranges.insert(offset, offset + write_len);
                    fs.completed_segments += 1;
                    fs.downloaded_bytes = fs.downloaded_bytes.saturating_add(write_len);
                    rec.info.downloaded_bytes = rec.info.downloaded_bytes.saturating_add(write_len);
                }
            }

            rec.info.download_rate_bps = rate_bps;
            rec.info.progress =
                (rec.completed_segments.len() as f64 / total_segments as f64).min(1.0);
            rec.rebuild_transfer_files();

            // A pause can win the lock while the write above is syncing.
            let file = &rec.file_states[file_idx];
            if rec.info.state != TransferState::Downloading || cancel.is_cancelled() {
                checkpoint(inner, rec).await?;
            } else if let Some(db) = inner.db.read().await.as_ref() {
                db.save_native_usenet_article(
                    &rec.info,
                    monarr_db::NativeUsenetArticle {
                        path_generation: rec.generation,
                        file_index: file_idx,
                        segment_index: seg_idx,
                        offset,
                        size: write_len,
                        crc32: seg_out.segment_crc,
                        expected_crc: file.expected_crc,
                    },
                )
                .await?;
            }
        }
    }
    for idx in 0..file_count {
        if cancel.is_cancelled() {
            return Ok(JobOutcome::Cancelled);
        }
        let (name, size, expected_crc) = {
            let jobs = inner.jobs.read().await;
            let Some(rec) = jobs.get(job_id) else {
                return Ok(JobOutcome::Cancelled);
            };
            let state = &rec.file_states[idx];
            if state.paused {
                deferred.insert(idx);
                continue;
            }
            if state.finalized || state.total_segments != state.completed_segments {
                continue;
            }
            state.verify_segment_order()?;
            (
                state
                    .sanitized_name
                    .clone()
                    .ok_or_else(|| MonarrError::Policy("missing Usenet file identity".into()))?,
                state.expected_size,
                state.expected_crc,
            )
        };
        let part = part_file_path(&save_path, job_id, idx, &name);
        if processing::regular(&part).await? != size {
            return Err(MonarrError::Parse("incomplete yEnc output".into()));
        }
        let (digest, crc, par2_header) = processing::input_hashes(&part, cancel).await?;
        let corrupt = expected_crc.is_some_and(|v| v != crc);
        if corrupt && !(inner.cfg.processing.enabled && inner.cfg.verify_par2) {
            return Err(MonarrError::Parse("full-file yEnc CRC mismatch".into()));
        }
        let mut jobs = inner.jobs.write().await;
        let Some(rec) = jobs.get_mut(job_id) else {
            return Ok(JobOutcome::Cancelled);
        };
        if cancel.is_cancelled() || rec.info.state != TransferState::Downloading {
            return Ok(JobOutcome::Cancelled);
        }
        check_root(&inner.cfg, rec)?;
        if rec.file_states[idx].paused {
            deferred.insert(idx);
            continue;
        }
        rec.file_states[idx].digest = Some(digest);
        rec.file_states[idx].corrupt = corrupt;
        rec.file_states[idx].par2_header = par2_header;
        checkpoint(inner, rec).await?;
        processing::publish_unique(&part, &save_path.join(&name))?;
        let state = &mut rec.file_states[idx];
        state.finalized = true;
        state.written_ranges.clear();
        state.checks.clear();
        rec.rebuild_transfer_files();
        checkpoint(inner, rec).await?;
    }
    Ok(JobOutcome::Downloaded)
}

async fn write_segment_at_offset(
    part_path: &Path,
    offset: u64,
    data: &[u8],
    truncate_first: bool,
) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.create_new(truncate_first).write(true);
    #[cfg(unix)]
    opts.mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let mut file = opts.open(part_path).await?;
    let write_res: Result<()> = async {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = file.metadata().await?;
            if !m.is_file() || m.nlink() != 1 {
                return Err(MonarrError::Policy(
                    "refusing to modify shared or irregular partial file".into(),
                ));
            }
        }
        file.seek(SeekFrom::Start(offset)).await?;
        file.write_all(data).await?;
        file.flush().await?;
        file.sync_data().await?;
        Ok(())
    }
    .await;
    if let Err(err) = write_res {
        drop(file);
        if truncate_first {
            // Do not leave a newly created .part file behind on segment 0 error
            // (e.g. ENOSPC), which would permanently wedge in-process Resume.
            let _ = tokio::fs::remove_file(part_path).await;
        }
        return Err(err);
    }
    Ok(())
}

async fn remove_owned_file(path: &Path, delete_policy: DeletePolicy) {
    let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
        return;
    };
    if meta.is_dir() {
        return;
    }
    match delete_policy {
        DeletePolicy::ForceDelete => {
            let _ = tokio::fs::remove_file(path).await;
        }
        DeletePolicy::SafeHardlink => {
            if !meta.file_type().is_symlink() && !has_multiple_hardlinks_meta(&meta) {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
        DeletePolicy::TorrentOnly => {}
    }
}

async fn cleanup_owned_subdir(root: &Path, delete_policy: DeletePolicy) {
    let Ok(meta) = tokio::fs::symlink_metadata(root).await else {
        return;
    };
    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    let mut dirs = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(mut rd) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        dirs.push(dir);
        while let Ok(Some(entry)) = rd.next_entry().await {
            let path = entry.path();
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_dir() && !ft.is_symlink() {
                stack.push(path);
            } else {
                remove_owned_file(&path, delete_policy).await;
            }
        }
    }
    for dir in dirs.into_iter().rev() {
        let _ = tokio::fs::remove_dir(&dir).await;
    }
}

async fn remove_empty_dirs_under(root: &Path, stop_at: &Path) {
    let mut cur = root.to_path_buf();
    while cur.starts_with(stop_at) && cur != stop_at {
        if tokio::fs::remove_dir(&cur).await.is_err() {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent.to_path_buf();
    }
}

async fn cleanup_job_with_outputs(rec: &JobRecord, delete_policy: DeletePolicy) {
    if delete_policy == DeletePolicy::TorrentOnly {
        return;
    }
    let save_path = &rec.info.save_path;
    cleanup_job_files(&rec.tracked_paths(), delete_policy).await;

    let mut candidate_dirs = BTreeSet::new();
    if let Some(promo) = &rec.promotion {
        for dir in promo.output_dirs(save_path) {
            candidate_dirs.insert(dir);
        }
    }
    for file in &rec.info.files {
        if let Ok(rel) = file.path.strip_prefix(save_path) {
            let mut has_traversal = false;
            for comp in rel.components() {
                if matches!(
                    comp,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                ) {
                    has_traversal = true;
                    break;
                }
            }
            if !has_traversal {
                // Verify no intermediate directory is a symlink before unlinking output.
                let mut cur = save_path.clone();
                let mut symlink_free = true;
                if let Some(parent) = rel.parent() {
                    for comp in parent.components() {
                        cur.push(comp);
                        match tokio::fs::symlink_metadata(&cur).await {
                            Ok(m) if m.file_type().is_dir() && !m.file_type().is_symlink() => {}
                            _ => {
                                symlink_free = false;
                                break;
                            }
                        }
                    }
                    if symlink_free && cur.starts_with(save_path) && cur != *save_path {
                        candidate_dirs.insert(cur);
                    }
                }
                if symlink_free {
                    remove_owned_file(&file.path, delete_policy).await;
                }
            }
        }
    }

    // Collect any verified-* / .stage-* directories owned under save_path (e.g. partial unpacks).
    if let Ok(mut rd) = tokio::fs::read_dir(save_path).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if (s.starts_with("verified-") || s.starts_with(".stage-"))
                && entry
                    .file_type()
                    .await
                    .is_ok_and(|ft| ft.is_dir() && !ft.is_symlink())
            {
                candidate_dirs.insert(entry.path());
            }
        }
    }

    for dir in candidate_dirs.into_iter().rev() {
        cleanup_owned_subdir(&dir, delete_policy).await;
        remove_empty_dirs_under(&dir, save_path).await;
    }
    let _ = tokio::fs::remove_dir(save_path).await;
}

async fn cleanup_job_files(paths: &[(PathBuf, PathBuf)], delete_policy: DeletePolicy) {
    if delete_policy == DeletePolicy::TorrentOnly {
        return;
    }
    for (part_path, final_path) in paths {
        let _ = tokio::fs::remove_file(part_path).await;
        remove_owned_file(final_path, delete_policy).await;
    }
}

#[cfg(unix)]
fn has_multiple_hardlinks_meta(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1
}

#[cfg(not(unix))]
fn has_multiple_hardlinks_meta(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(all(test, unix))]
#[allow(dead_code)]
async fn has_multiple_hardlinks(path: &Path) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(meta) => has_multiple_hardlinks_meta(&meta),
        Err(_) => false,
    }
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

    mod real_tools_test {
        include!("real_tools_test.rs");
    }

    mod provider_tests {
        include!("provider_tests.rs");

        mod scheduler_tests {
            include!("scheduler_tests.rs");
        }
    }

    type ArticleMap = HashMap<String, Vec<u8>>;

    pub(super) async fn spawn_mock_nntp_server(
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

    pub(super) fn make_yenc_part(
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

    pub(super) fn make_nzb(subject: &str, segments: &[(u32, usize, &str)]) -> Vec<u8> {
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

    pub(super) async fn wait_for_state(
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
    fn nzb_file_dates_survive_checkpoint_roundtrips_and_invalid_dates_are_optional() {
        let raw = make_nzb("clip.mkv", &[(1, 12, "clip@test")]);
        let xml = String::from_utf8(raw).unwrap();
        for (attr, expected) in [
            ("", None),
            (r#"date="1700000000""#, Some(1_700_000_000)),
            (r#"date="not-a-time""#, None),
            (r#"date="-1""#, None),
            (r#"date="1700000000000""#, None),
            (r#"date="18446744073709551615""#, None),
        ] {
            let input = xml.replace("<file ", &format!("<file {attr} "));
            let doc = validate_nzb_bytes(input.as_bytes()).unwrap();
            assert_eq!(doc.files[0].posted_at, expected);
            let encoded = serde_json::to_value(&doc).unwrap();
            assert_eq!(
                encoded["files"][0].get("posted_at").is_some(),
                expected.is_some()
            );
            let restored: NzbDocument = serde_json::from_value(encoded).unwrap();
            assert_eq!(restored.files[0].posted_at, expected);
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
            ..Default::default()
        };

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let engine = UsenetEngine::new(cfg).with_events(events);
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
        assert_eq!(done.files[0].path, done.save_path.join("sample.bin"));
        let server = engine.status().await.servers.remove(0);
        assert!(server.last_success_at.is_some());
        assert!(server.last_failure_class.is_none());
        assert_eq!(done.files[0].size_bytes, data.len() as u64);
        assert_eq!(done.files[0].progress, 1.0);
        assert!(matches!(
            rx.try_recv().unwrap(),
            MonarrEvent::TransferCompleted { info_hash, save_path, .. }
                if info_hash == done.info_hash && save_path == done.files[0].path
        ));

        let on_disk = tokio::fs::read(done.save_path.join("sample.bin"))
            .await
            .unwrap();
        assert_eq!(on_disk, data);
        assert!(!done.save_path.join("sample.bin.part").exists());

        mod_cancel.cancel();
        stop.cancel();
        let _ = mod_handle.await;
    }

    #[tokio::test]
    async fn zero_based_yenc_assembles_in_part_order_and_rejects_swapped_ranges() {
        let dir = tempdir().unwrap();
        let mut articles = HashMap::new();
        for (id, part, begin, chunk) in [
            ("first@test", 1, 0, b"abc".as_slice()),
            ("second@test", 2, 3, b"def"),
            ("third@test", 3, 6, b"ghi"),
            ("last@test", 4, 9, b"jk"),
            ("wrong2@test", 2, 6, b"def"),
            ("wrong3@test", 3, 3, b"ghi"),
        ] {
            let mut body = format!(
                "=ybegin part={part} total=4 line=128 size={} name=sample.bin\r\n=ypart begin={begin} end={}\r\n",
                chunk.len(), begin + chunk.len()
            )
            .into_bytes();
            body.extend_from_slice(&encode_yenc_bytes(chunk, 128));
            body.extend_from_slice(
                format!("=yend size=11 part={part} pcrc32={:08x}\r\n", crc32(chunk)).as_bytes(),
            );
            articles.insert(id.into(), body);
        }
        let (port, _, _, stop) = spawn_mock_nntp_server(articles, None).await;
        let engine = UsenetEngine::new(UsenetConfig {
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
            ..Default::default()
        });
        let cancel = CancellationToken::new();
        let run = engine.clone();
        let token = cancel.clone();
        let task = tokio::spawn(async move { run.run(token).await });
        for (second, third, expected) in [
            ("second@test", "third@test", TransferState::Completed),
            ("wrong2@test", "wrong3@test", TransferState::Error),
        ] {
            let nzb = make_nzb(
                "Sample",
                &[
                    (1, 3, "first@test"),
                    (2, 3, second),
                    (3, 3, third),
                    (4, 2, "last@test"),
                ],
            );
            let source = TransferSource::NzbBytes(nzb);
            let job = engine
                .add_transfer(AddTransferRequest::from_source(source))
                .await
                .unwrap();
            let result = wait_for_state(&engine, &job.id, expected).await;
            let file = result.save_path.join("sample.bin");
            if result.state == TransferState::Completed {
                assert_eq!(tokio::fs::read(file).await.unwrap(), b"abcdefghijk");
            } else {
                assert!(!file.exists());
                let error = result.tracker_status.unwrap();
                assert!(error.contains("yEnc segment order"), "{error}");
            }
        }
        cancel.cancel();
        stop.cancel();
        task.await.unwrap().unwrap();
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
            ..Default::default()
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
            tokio::fs::read(done.save_path.join("fill.bin"))
                .await
                .unwrap(),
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
            ..Default::default()
        };

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let engine = UsenetEngine::new(cfg).with_events(events);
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
        assert_eq!(err_crc.client_state.as_deref(), Some("failed"));
        assert!(
            matches!(rx.try_recv().unwrap(), MonarrEvent::TransferFailed {
            info_hash, auto_retry: false, should_blocklist: false, ..
        } if info_hash == added_crc.id)
        );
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
    async fn live_file_order_changes_dispatch_without_replaying_admitted_articles() {
        use monarr_core::{
            config::{UsenetCompatConfig, UsenetQueueDriver::Nzbget},
            UsenetFileMove, UsenetQueueCommand as Cmd,
        };
        let dir = tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let engine = UsenetEngine::new_with_db(
            UsenetConfig {
                download_dir: dir.path().into(),
                verify_par2: false,
                servers: vec![NntpServerConfig {
                    name: "fixture".into(),
                    host: "127.0.0.1".into(),
                    port: listener.local_addr().unwrap().port(),
                    use_tls: false,
                    username: None,
                    password: None,
                    connections: 1,
                    priority: 0,
                }],
                ..Default::default()
            },
            Database::open_in_memory().unwrap(),
        );
        let scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            categories: vec!["movies".into()],
            ..Default::default()
        };
        let mut xml = String::from("<nzb>");
        for i in 1..=4 {
            xml.push_str(&format!(r#"<file poster="p" subject="part{i}.mkv"><groups><group>alt.test</group></groups><segments><segment bytes="8" number="1">{i}@test</segment></segments></file>"#));
        }
        xml.push_str("</nzb>");
        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(xml.into_bytes()));
        req.category = Some("movies".into());
        let job = engine.add_transfer(req).await.unwrap();
        let holds = |paused| Cmd::ToggleFiles {
            ids: [1].into(),
            paused,
        };
        let top = |id| Cmd::MoveFiles {
            group: None,
            ids: vec![id],
            movement: UsenetFileMove::Top,
        };
        let command = |cmd| engine.queue_command(Nzbget, cmd, &scope);
        assert_eq!(command(holds(true)).await.unwrap()["result"], true);
        let mut workers = JoinSet::new();
        let token = CancellationToken::new();
        // Pause after dispatch but before the worker's first poll.
        engine.dispatch_queued_jobs(&token, &mut workers).await;
        engine
            .control_transfer(&job.id, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        workers.join_next().await.unwrap().unwrap();
        assert_eq!(
            engine.get_transfer(&job.id).await.unwrap().unwrap().state,
            TransferState::Paused
        );
        engine
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        engine.dispatch_queued_jobs(&token, &mut workers).await;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let (socket, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = socket.into_split();
            let mut lines = BufReader::new(reader).lines();
            writer.write_all(b"200 ready\r\n").await.unwrap();
            for id in [2u8, 1, 4, 3] {
                let line = lines.next_line().await.unwrap().unwrap();
                assert_eq!(line, format!("BODY <{id}@test>"));
                if id == 2 {
                    let summary = command(Cmd::Status).await.unwrap();
                    assert_eq!(summary["result"]["RemainingSizeLo"], 24);
                    assert_eq!(summary["result"]["ServerStandBy"], false);
                    let groups = command(Cmd::List {
                        history: false,
                        start: 0,
                        limit: 1,
                        filters: Default::default(),
                    })
                    .await
                    .unwrap();
                    assert_eq!(groups["result"][0]["ActiveDownloads"], 1);
                    assert_eq!(groups["result"][0]["Parameters"], serde_json::json!([]));
                    // The skipped file was already first, so moving it to the
                    // top alone cannot invalidate a worker's scheduling cursor.
                    assert_eq!(command(top(1)).await.unwrap()["result"], true);
                    assert_eq!(command(holds(false)).await.unwrap()["result"], true);
                    assert_eq!(
                        command(Cmd::Status).await.unwrap()["result"]["RemainingSizeLo"],
                        32
                    );
                } else if id == 1 {
                    assert_eq!(command(top(4)).await.unwrap()["result"], true);
                }
                writer
                    .write_all(format!("222 0 <{id}@test> body\r\n").as_bytes())
                    .await
                    .unwrap();
                let body = make_yenc_part(&format!("part{id}.mkv"), 8, 1, 1, 1, &[id; 8]);
                writer.write_all(&body).await.unwrap();
                writer.write_all(b".\r\n").await.unwrap();
            }
            workers.join_next().await.unwrap().unwrap();
        })
        .await
        .unwrap();
        // One pass suffices even though the first file was initially deferred.
        let done = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(done.state, TransferState::Completed);
        for id in 1u8..=4 {
            assert_eq!(
                std::fs::read(done.save_path.join(format!("part{id}.mkv"))).unwrap(),
                [id; 8]
            );
        }
    }

    #[tokio::test]
    async fn file_pauses_survive_restart_without_overriding_group_pause_or_importing_early() {
        use monarr_core::{
            config::{UsenetCompatConfig, UsenetQueueDriver::Nzbget},
            UsenetQueueCommand as Cmd,
        };
        let dir = tempdir().unwrap();
        let mut xml = String::from("<nzb>");
        let mut articles = HashMap::new();
        for i in 1..=3 {
            let name = format!("part{i}.mkv");
            // The first decoded article corrects a low estimate from the NZB.
            let estimate = if i == 1 { 3 } else { 8 };
            xml.push_str(&format!(
                r#"<file poster="fixture" subject="{name}"><groups><group>alt.test</group></groups><segments><segment bytes="{estimate}" number="1">{i}@test</segment></segments></file>"#
            ));
            articles.insert(
                format!("{i}@test"),
                make_yenc_part(&name, 8, 1, 1, 1, &[i; 8]),
            );
        }
        xml.push_str("</nzb>");
        let (port, calls, _, stop) = spawn_mock_nntp_server(articles, None).await;
        let cfg = UsenetConfig {
            download_dir: dir.path().join("dl"),
            verify_par2: false,
            servers: vec![NntpServerConfig {
                name: "fixture".into(),
                host: "127.0.0.1".into(),
                port,
                use_tls: false,
                username: None,
                password: None,
                connections: 1,
                priority: 0,
            }],
            ..Default::default()
        };
        let db = Database::open_in_memory().unwrap();
        let scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            categories: vec!["movies".into()],
            ..Default::default()
        };
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(xml.into_bytes()));
        req.paused = true;
        req.category = Some("movies".into());
        let job = engine.add_transfer(req).await.unwrap();
        let files = || Cmd::Files {
            group: None,
            range: None,
        };
        let rows = engine.queue_command(Nzbget, files(), &scope).await.unwrap();
        let [a, b, c] = [0, 1, 2].map(|i| rows["result"][i]["ID"].as_i64().unwrap() as i32);
        let edit = |ids: &[i32], paused| Cmd::ToggleFiles {
            ids: ids.iter().copied().collect(),
            paused,
        };
        let mut revoked = scope.clone();
        revoked.categories.clear();
        let move_top = |ids: Vec<i32>| Cmd::MoveFiles {
            group: None,
            ids,
            movement: monarr_core::UsenetFileMove::Top,
        };
        for (ids, grant) in [(vec![c, c + 1], &scope), (vec![c], &revoked)] {
            assert_eq!(
                engine
                    .queue_command(Nzbget, move_top(ids), grant)
                    .await
                    .unwrap()["result"],
                false
            );
        }
        assert_eq!(
            engine.queue_command(Nzbget, files(), &scope).await.unwrap(),
            rows
        );
        assert_eq!(
            engine
                .queue_command(Nzbget, move_top(vec![c]), &scope)
                .await
                .unwrap()["result"],
            true
        );
        for (ids, grant) in [(&[a, c + 1][..], &scope), (&[a], &revoked)] {
            assert_eq!(
                engine
                    .queue_command(Nzbget, edit(ids, true), grant)
                    .await
                    .unwrap()["result"],
                false
            );
        }
        for _ in 0..2 {
            assert_eq!(
                engine
                    .queue_command(Nzbget, edit(&[b, c], true), &scope)
                    .await
                    .unwrap()["result"],
                true
            );
        }
        engine
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        // Older readers must see a safe group pause, even during an active
        // download. The current reader restores just the individual holds.
        let raw = db
            .usenet_checkpoints("usenet")
            .await
            .unwrap()
            .pop()
            .unwrap();
        let persisted: PersistedUsenetJob = serde_json::from_value(raw).unwrap();
        assert_eq!(persisted.info.state, TransferState::Paused);
        assert_eq!(persisted.file_order.as_deref(), Some(&[2, 0, 1][..]));
        drop(engine);
        // Phase 8 rewrites every nonterminal checkpoint at startup and
        // drops unrecognized fields. Neither it nor a rejected edit of
        // another generation can erase the per-file schedule.
        let old = serde_json::to_value(&persisted).unwrap();
        assert!(old["file_states"][1].get("paused").is_none());
        assert!(old.get("file_order").is_none());
        db.save_usenet_job(&persisted.info, &old).await.unwrap();
        let group_id = rows["result"][0]["NZBID"].as_i64().unwrap() as i32;
        let mut owner = db
            .native_queue_identities(monarr_db::UsenetQueueLookup::Id(group_id))
            .await
            .unwrap()
            .pop()
            .unwrap();
        owner.id = 0;
        assert!(db
            .save_usenet_queue_control(
                &persisted.info,
                &serde_json::json!({}),
                &owner,
                Some(vec![]),
            )
            .await
            .is_err());
        owner.id = group_id;
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let start = |runner: UsenetEngine| {
            let cancel = CancellationToken::new();
            let child = cancel.clone();
            (cancel, tokio::spawn(async move { runner.run(child).await }))
        };
        let (cancel, worker) = start(engine.clone());
        let waiting = wait_for_state(&engine, &job.id, TransferState::Paused).await;
        assert_eq!(waiting.client_state.as_deref(), Some(FILE_HOLD));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(job.save_path.join("part1.mkv").is_file());
        let ordered = engine.queue_command(Nzbget, files(), &scope).await.unwrap();
        assert_eq!(
            [0, 1, 2].map(|i| ordered["result"][i]["ID"].as_i64().unwrap() as i32),
            [c, a, b]
        );
        assert_eq!(
            [0, 1, 2].map(|i| ordered["result"][i]["Paused"].as_bool().unwrap()),
            [true, false, true]
        );
        assert_eq!(
            engine
                .queue_command(Nzbget, move_top(vec![b, a]), &scope)
                .await
                .unwrap()["result"],
            false
        );
        assert_eq!(
            engine.queue_command(Nzbget, files(), &scope).await.unwrap(),
            ordered
        );
        let groups = Cmd::List {
            history: false,
            start: 0,
            limit: 10,
            filters: Default::default(),
        };
        let view = engine.queue_command(Nzbget, groups, &scope).await.unwrap();
        assert_eq!(view["result"][0]["FileSizeLo"], 24);
        assert_eq!(view["result"][0]["RemainingSizeLo"], 16);
        assert_eq!(view["result"][0]["PausedSizeLo"], 16);
        assert_eq!(view["result"][0]["RemainingFileCount"], 2);
        cancel.cancel();
        worker.await.unwrap().unwrap();
        drop(engine);

        // Simulate an operator resuming in Phase 8 and interrupting it
        // after the first file finished despite its Phase 9 hold.
        let old = db
            .usenet_checkpoints("usenet")
            .await
            .unwrap()
            .pop()
            .unwrap();
        db.save_usenet_queue_control(&waiting, &old, &owner, Some(vec![0, 1, 2]))
            .await
            .unwrap();
        let engine = UsenetEngine::new_with_db(cfg, db);
        let (cancel, worker) = start(engine.clone());
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(&[a], false), &scope)
                .await
                .unwrap()["result"],
            true
        );
        wait_for_state(&engine, &job.id, TransferState::Paused).await;
        // With its hold released, a finished file invalidates the whole batch.
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(&[a, b], false), &scope)
                .await
                .unwrap()["result"],
            false
        );
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(&[b], false), &scope)
                .await
                .unwrap()["result"],
            true
        );
        let waiting = wait_for_state(&engine, &job.id, TransferState::Paused).await;
        assert_eq!(waiting.downloaded_bytes, 16);
        engine
            .control_transfer(&job.id, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(&[c], false), &scope)
                .await
                .unwrap()["result"],
            true
        );
        let held = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(held.state, TransferState::Paused);
        assert_ne!(held.client_state.as_deref(), Some(FILE_HOLD));
        engine
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let done = wait_for_state(&engine, &job.id, TransferState::Completed).await;
        assert_eq!(done.files.len(), 3);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(&[a], true), &scope)
                .await
                .unwrap()["result"],
            false
        );
        cancel.cancel();
        worker.await.unwrap().unwrap();
        stop.cancel();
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
            ..Default::default()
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
        assert!(part_file_path(&added.save_path, &added.id, 0, "lifecycle.bin").exists());
        assert!(!added.save_path.join("lifecycle.bin.part").exists());

        allow_p2.store(true, Ordering::SeqCst);
        engine
            .control_transfer(&added.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();

        let done = wait_for_state(&engine, &added.id, TransferState::Completed).await;
        assert_eq!(done.downloaded_bytes, data.len() as u64);
        assert_eq!(
            tokio::fs::read(done.save_path.join("lifecycle.bin"))
                .await
                .unwrap(),
            data
        );

        engine
            .control_transfer(&added.id, TransferAction::Remove, DeletePolicy::ForceDelete)
            .await
            .unwrap();
        assert!(engine.get_transfer(&added.id).await.unwrap().is_none());
        assert!(!done.save_path.join("lifecycle.bin").exists());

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
            ..Default::default()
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
            tokio::fs::read(done.save_path.join("capped.bin"))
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
            ..Default::default()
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

        let a_part = part_file_path(&added_a.save_path, &added_a.id, 0, "shared.bin");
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
        let done_b = wait_for_state(&engine, &added_b.id, TransferState::Completed).await;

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
        assert_ne!(done_a.save_path, done_b.save_path);
        assert_eq!(
            tokio::fs::read(done_b.save_path.join("shared.bin"))
                .await
                .unwrap(),
            b"CCCC"
        );
        assert_eq!(
            tokio::fs::read(done_a.save_path.join("shared.bin"))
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
        for invalid in [
            b"<nzb/>".to_vec(),
            make_nzb("Missing", &[(2, 4, "s2@test")]),
        ] {
            let result = engine
                .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                    invalid,
                )))
                .await;
            assert!(matches!(result, Err(MonarrError::Parse(_))));
        }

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
    async fn paused_legacy_partial_keeps_evidence_and_migrates_only_once() {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let cfg = UsenetConfig {
            download_dir: root.clone(),
            ..Default::default()
        };
        let id = "a".repeat(40);
        let part = part_file_path(&root, &id, 0, "clip.mkv");
        tokio::fs::write(&part, b"first").await.unwrap();
        let row = serde_json::json!({
            "info": TransferInfo {
                id: id.clone(),
                info_hash: id.clone(),
                instance_id: "usenet".into(),
                backend: TransferBackendKind::Usenet,
                state: TransferState::Paused,
                downloaded_bytes: 5,
                save_path: root.clone(),
                ..Default::default()
            },
            "doc": parse_nzb_bytes(&make_nzb("Clip", &[(1, 5, "1@test"), (2, 5, "2@test")])).unwrap(),
            "completed_segments": [[0,0]],
            "file_states": [{
                "sanitized_name": "clip.mkv", "expected_size": 10, "downloaded_bytes": 5,
                "total_segments": 2, "completed_segments": 1, "part_truncated": true, "finalized": false
            }]
        });
        let db = Database::open(&root.join("db.sqlite")).unwrap();
        let snapshot = serde_json::json!([row]);
        db.set_kv(USENET_JOBS_KV_KEY, &snapshot).await.unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let job = engine.get_transfer(&id).await.unwrap().unwrap();
        assert_eq!(job.state, TransferState::Paused);
        assert_eq!(job.downloaded_bytes, 0);
        assert_eq!(job.save_path.parent(), Some(root.as_path()));
        assert_eq!(tokio::fs::read(&part).await.unwrap(), b"first");
        assert!(db.get_kv(USENET_JOBS_KV_KEY).await.unwrap().is_none());
        assert_eq!(
            db.get_kv("usenet.jobs.backup.v1").await.unwrap(),
            Some(snapshot)
        );
        let restarted = UsenetEngine::new_with_db(cfg, db);
        let second = restarted.get_transfer(&id).await.unwrap().unwrap();
        assert_eq!(second.save_path, job.save_path);
        assert_eq!(second.state, TransferState::Paused);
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
            ..Default::default()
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
        assert_eq!(err_state.client_state.as_deref(), Some("failed"));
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
            ..Default::default()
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
        let on_disk = tokio::fs::read(done.save_path.join("resume.bin"))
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

    #[tokio::test]
    async fn completion_hook_persisted_job_roundtrip_and_uncertain_claim_held_on_restart() {
        let dir = tempdir().unwrap();
        let hook_cfg = monarr_core::config::UsenetCompletionHookConfig {
            executable: PathBuf::from("/usr/local/bin/monarr-hook"),
            sha256: "b".repeat(64),
            timeout_ms: 500,
        };
        let mut cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
            ..Default::default()
        };
        cfg.processing.completion_hook = Some(hook_cfg.clone());
        let db = Database::open_in_memory().unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        let nzb = make_nzb("Hook Persist", &[(1, 4, "hp1@test")]);
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        let raw_none = db
            .usenet_checkpoints("usenet")
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(raw_none.get("completion_hook").is_none());

        let mut persisted: PersistedUsenetJob = serde_json::from_value(raw_none).unwrap();
        persisted.info.to_mut().state = TransferState::Checking;
        persisted.info.to_mut().client_state = Some("verifying".into());
        persisted.completion_hook = Some(hook_receipt::Receipt::claimed(
            persisted.generation,
            hook_receipt::config_digest(&hook_cfg),
            1,
            4,
        ));
        let encoded = serde_json::to_value(&persisted).unwrap();
        assert!(encoded.get("completion_hook").is_some());
        let roundtripped: PersistedUsenetJob = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(roundtripped.completion_hook, persisted.completion_hook);

        db.save_usenet_job(&persisted.info, &encoded).await.unwrap();
        drop(engine);

        let restarted = UsenetEngine::new_with_db(cfg, db);
        let reloaded = restarted.get_transfer(&added.id).await.unwrap().unwrap();
        assert_eq!(reloaded.state, TransferState::Error);
        assert_eq!(reloaded.client_state.as_deref(), Some("held"));
        assert_eq!(restarted.status().await.queued_jobs, 0);
    }

    #[tokio::test]
    async fn completion_hook_invalid_config_holds_job_without_auto_retry() {
        let dir = tempdir().unwrap();
        let data = b"HOOK";
        let p1 = make_yenc_part("hook.bin", data.len(), 1, 1, 1, data);
        let mut articles = HashMap::new();
        articles.insert("h1@test".into(), p1);
        let (port, _calls, _conns, stop) = spawn_mock_nntp_server(articles, None).await;

        let mut cfg = UsenetConfig {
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
            ..Default::default()
        };
        let bad_sha = "c".repeat(64);
        cfg.processing.completion_hook = Some(monarr_core::config::UsenetCompletionHookConfig {
            executable: PathBuf::from("relative/hook"),
            sha256: bad_sha.clone(),
            timeout_ms: 500,
        });

        let engine = UsenetEngine::new(cfg);
        let mod_cancel = CancellationToken::new();
        let eng_run = engine.clone();
        let run_tok = mod_cancel.clone();
        let mod_handle = tokio::spawn(async move { eng_run.run(run_tok).await });

        let nzb = make_nzb("Invalid Hook", &[(1, data.len(), "h1@test")]);
        let added = engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb,
            )))
            .await
            .unwrap();

        let err = wait_for_state(&engine, &added.id, TransferState::Error).await;
        assert_eq!(err.client_state.as_deref(), Some("needs_attention"));
        let status = err.tracker_status.as_deref().unwrap_or("");
        assert!(!status.contains("relative/hook"));
        assert!(!status.contains(&bad_sha));
        assert_eq!(engine.status().await.queued_jobs, 0);

        mod_cancel.cancel();
        stop.cancel();
        let _ = mod_handle.await;
    }

    #[tokio::test]
    async fn completion_hook_requires_live_db_and_resume_refuses_uncertain_or_changed_hook() {
        let dir = tempdir().unwrap();
        let hook_cfg = monarr_core::config::UsenetCompletionHookConfig {
            executable: PathBuf::from("/usr/local/bin/monarr-hook"),
            sha256: "b".repeat(64),
            timeout_ms: 500,
        };
        let mut cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
            ..Default::default()
        };
        cfg.processing.completion_hook = Some(hook_cfg.clone());

        // 1. run_completion_hook must fail closed when no durable DB is attached.
        let no_db_engine = UsenetEngine::new(cfg.clone());
        let nzb = make_nzb("No DB Hook", &[(1, 4, "ndb1@test")]);
        let added = no_db_engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        {
            let mut jobs = no_db_engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&added.id).unwrap();
            rec.active = true;
            rec.info.state = TransferState::Checking;
        }
        let files = vec![TransferFile {
            index: 0,
            path: added.save_path.join("hook.bin"),
            size_bytes: 4,
            verified_bytes: 4,
            progress: 1.0,
            priority: monarr_core::TransferFilePriority::Normal,
        }];
        let err = run_completion_hook(
            &no_db_engine.inner,
            &added.id,
            &files,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(ref m) if m.contains("durable database")),
            "unexpected error: {err:?}"
        );
        assert!(no_db_engine
            .inner
            .jobs
            .read()
            .await
            .get(&added.id)
            .unwrap()
            .completion_hook
            .is_none());

        // 2. control_native Resume must refuse claimed/uncertain receipt before reopening.
        let db = Database::open_in_memory().unwrap();
        let engine = UsenetEngine::new_with_db(cfg.clone(), db);
        let nzb2 = make_nzb("Resume Hook", &[(1, 4, "rh1@test")]);
        let job = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb2),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job.id).unwrap();
            rec.info.state = TransferState::Error;
            rec.info.client_state = Some("needs_attention".into());
            rec.completion_hook = Some(hook_receipt::Receipt::claimed(
                rec.generation,
                hook_receipt::config_digest(&hook_cfg),
                1,
                4,
            ));
        }
        let claimed_err = engine
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(matches!(claimed_err, MonarrError::Policy(_)));
        assert_eq!(
            engine.get_transfer(&job.id).await.unwrap().unwrap().state,
            TransferState::Error
        );

        // 3. control_native Resume must refuse changed configured executable.
        let mut changed_cfg = hook_cfg.clone();
        changed_cfg.executable = PathBuf::from("/usr/local/bin/monarr-hook-v2");
        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job.id).unwrap();
            let mut completed = hook_receipt::Receipt::claimed(
                rec.generation,
                hook_receipt::config_digest(&changed_cfg),
                1,
                4,
            );
            completed.mark_completed();
            rec.completion_hook = Some(completed);
        }
        let changed_err = engine
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(matches!(changed_err, MonarrError::Policy(_)));

        // 4. control_native Resume must refuse withdrawn completion hook config.
        let mut cfg_no_hook = cfg;
        cfg_no_hook.processing.completion_hook = None;
        let withdrawn_engine =
            UsenetEngine::new_with_db(cfg_no_hook, Database::open_in_memory().unwrap());
        let nzb3 = make_nzb("Withdrawn Hook", &[(1, 4, "wh1@test")]);
        let job3 = withdrawn_engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb3),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        {
            let mut jobs = withdrawn_engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job3.id).unwrap();
            rec.info.state = TransferState::Error;
            let mut completed = hook_receipt::Receipt::claimed(
                rec.generation,
                hook_receipt::config_digest(&hook_cfg),
                1,
                4,
            );
            completed.mark_completed();
            rec.completion_hook = Some(completed);
        }
        let withdrawn_err = withdrawn_engine
            .control_transfer(&job3.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(matches!(withdrawn_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn completion_hook_prestart_checkpoint_uses_canonical_policy_status_and_allows_resume() {
        let dir = tempdir().unwrap();
        let hook_cfg = monarr_core::config::UsenetCompletionHookConfig {
            executable: dir.path().join("missing-hook-bin"),
            sha256: "d".repeat(64),
            timeout_ms: 500,
        };
        let mut cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            verify_par2: false,
            ..Default::default()
        };
        cfg.processing.completion_hook = Some(hook_cfg);
        let db = Database::open_in_memory().unwrap();
        let engine = UsenetEngine::new_with_db(cfg, db.clone());
        let nzb = make_nzb("PreStart Hook", &[(1, 4, "ps1@test")]);
        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&added.id).unwrap();
            rec.active = true;
            rec.info.state = TransferState::Checking;
        }
        let files = vec![TransferFile {
            index: 0,
            path: added.save_path.join("hook.bin"),
            size_bytes: 4,
            verified_bytes: 4,
            progress: 1.0,
            priority: monarr_core::TransferFilePriority::Normal,
        }];
        let err = run_completion_hook(&engine.inner, &added.id, &files, &CancellationToken::new())
            .await
            .unwrap_err();
        let expected_status =
            MonarrError::Policy("Usenet completion hook failed to start".into()).to_string();
        assert_eq!(err.to_string(), expected_status);
        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&added.id).unwrap();
            rec.active = false;
            assert!(rec.completion_hook.is_none());
            assert_eq!(rec.info.state, TransferState::Error);
            assert_eq!(rec.info.client_state.as_deref(), Some("needs_attention"));
            assert_eq!(
                rec.info.tracker_status.as_deref(),
                Some(expected_status.as_str())
            );
        }
        let raw = db
            .usenet_checkpoints("usenet")
            .await
            .unwrap()
            .pop()
            .unwrap();
        let persisted: PersistedUsenetJob = serde_json::from_value(raw).unwrap();
        assert!(persisted.completion_hook.is_none());
        assert_eq!(persisted.info.state, TransferState::Error);
        assert_eq!(
            persisted.info.tracker_status.as_deref(),
            Some(expected_status.as_str())
        );

        engine
            .control_transfer(&added.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        assert_eq!(
            engine.get_transfer(&added.id).await.unwrap().unwrap().state,
            TransferState::Queued
        );
    }

    #[tokio::test]
    async fn usn01_rejects_sparse_yenc_bomb_and_cumulative_cap_under_default_config() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut lines = BufReader::new(r).lines();
            w.write_all(b"200 ready\r\n").await.unwrap();
            let _ = lines.next_line().await.unwrap();
            // 2-byte yEnc segment claiming an 8 EiB file size.
            let body = b"=ybegin part=1 total=1 line=128 size=9223372036854775807 name=bomb.bin\r\n=ypart begin=9223372036854775806 end=9223372036854775807\r\nr\x93\r\n=yend size=2 part=1\r\n";
            w.write_all(b"222 0 <bomb@test>\r\n").await.unwrap();
            w.write_all(body).await.unwrap();
            w.write_all(b".\r\n").await.unwrap();
            let _ = lines.next_line().await;
        });

        let dir = tempdir().unwrap();
        let cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            servers: vec![NntpServerConfig {
                name: "s".into(),
                host: "127.0.0.1".into(),
                port,
                use_tls: false,
                username: None,
                password: None,
                connections: 1,
                priority: 0,
            }],
            ..Default::default()
        };
        assert!(!cfg.processing.enabled);
        let engine = UsenetEngine::new(cfg);
        let nzb = make_nzb("bomb", &[(1, 2, "bomb@test")]);
        let job = engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb,
            )))
            .await
            .unwrap();
        engine
            .inner
            .jobs
            .write()
            .await
            .get_mut(&job.id)
            .unwrap()
            .info
            .state = TransferState::Downloading;
        let cancel = CancellationToken::new();
        let mut deferred = BTreeSet::new();
        let err = execute_download_job(&engine.inner, &job.id, &cancel, &mut deferred)
            .await
            .err()
            .expect("bomb must fail");
        assert!(
            matches!(err, MonarrError::Parse(_)),
            "unexpected err: {err}"
        );
        let entries: Vec<_> = std::fs::read_dir(&job.save_path)
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        assert!(entries.is_empty(), "bomb must not create any .part file");

        // Cumulative cap check: 2 files claiming 800B each under max_output_bytes = 1024.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener2.accept().await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut lines = BufReader::new(r).lines();
            w.write_all(b"200 ready\r\n").await.unwrap();
            for _ in 0..2 {
                let Ok(Some(line)) = lines.next_line().await else {
                    break;
                };
                if line.contains("f1@test") {
                    let payload = vec![b'x'; 800];
                    let enc = yenc::encode_yenc_bytes(&payload, 128);
                    let mut body =
                        format!("=ybegin line=128 size={} name=f1.bin\r\n", payload.len())
                            .into_bytes();
                    body.extend_from_slice(&enc);
                    body.extend_from_slice(
                        format!("\r\n=yend size={}\r\n", payload.len()).as_bytes(),
                    );
                    w.write_all(b"222 0 <f1@test>\r\n").await.unwrap();
                    w.write_all(&body).await.unwrap();
                    w.write_all(b".\r\n").await.unwrap();
                } else if line.contains("f2@test") {
                    let payload = vec![b'y'; 800];
                    let enc = yenc::encode_yenc_bytes(&payload, 128);
                    let mut body =
                        format!("=ybegin line=128 size={} name=f2.bin\r\n", payload.len())
                            .into_bytes();
                    body.extend_from_slice(&enc);
                    body.extend_from_slice(
                        format!("\r\n=yend size={}\r\n", payload.len()).as_bytes(),
                    );
                    w.write_all(b"222 0 <f2@test>\r\n").await.unwrap();
                    w.write_all(&body).await.unwrap();
                    w.write_all(b".\r\n").await.unwrap();
                } else {
                    break;
                }
            }
        });
        let mut cfg2 = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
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
            ..Default::default()
        };
        cfg2.processing.max_output_bytes = 1024;
        let engine2 = UsenetEngine::new(cfg2);
        let nzb2 = br#"<nzb><file subject="f1" poster="p"><groups><group>alt.t</group></groups><segments><segment bytes="800" number="1">f1@test</segment></segments></file><file subject="f2" poster="p"><groups><group>alt.t</group></groups><segments><segment bytes="800" number="1">f2@test</segment></segments></file></nzb>"#.to_vec();
        let job2 = engine2
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb2,
            )))
            .await
            .unwrap();
        engine2
            .inner
            .jobs
            .write()
            .await
            .get_mut(&job2.id)
            .unwrap()
            .info
            .state = TransferState::Downloading;
        let err2 = execute_download_job(&engine2.inner, &job2.id, &cancel, &mut deferred)
            .await
            .err()
            .expect("cumulative cap must fail");
        assert!(
            matches!(err2, MonarrError::Parse(_)),
            "unexpected err2: {err2}"
        );
        let has_f2 = std::fs::read_dir(&job2.save_path)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("f2.bin"));
        assert!(
            !has_f2,
            "file 2 .part must not be created past cumulative cap"
        );
    }

    #[tokio::test]
    async fn usn02_exhausted_primary_quota_plus_fill_430_backs_off_without_spin() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let fill_hits = Arc::new(AtomicUsize::new(0));
        let fill_hits_srv = Arc::clone(&fill_hits);
        let fill_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fill_port = fill_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = fill_listener.accept().await {
                let hits = Arc::clone(&fill_hits_srv);
                tokio::spawn(async move {
                    let (r, mut w) = socket.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let _ = w.write_all(b"200 fill ready\r\n").await;
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.starts_with("BODY ") {
                            hits.fetch_add(1, AtomicOrdering::SeqCst);
                            let _ = w.write_all(b"430 missing\r\n").await;
                        } else if line.starts_with("QUIT") {
                            break;
                        }
                    }
                });
            }
        });

        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("usn02.db")).unwrap();
        let cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            daily_quota_bytes: Some(nntp::MAX_BODY_WIRE_BYTES * 4),
            servers: vec![
                NntpServerConfig {
                    name: "Primary".into(),
                    host: "127.0.0.1".into(),
                    port: 1,
                    use_tls: false,
                    username: None,
                    password: None,
                    connections: 1,
                    priority: 0,
                },
                NntpServerConfig {
                    name: "Fill".into(),
                    host: "127.0.0.1".into(),
                    port: fill_port,
                    use_tls: false,
                    username: None,
                    password: None,
                    connections: 1,
                    priority: 1,
                },
            ],
            ..Default::default()
        };
        let engine = UsenetEngine::new_with_db(cfg, db.clone());
        engine
            .set_provider_quota_policies(vec![compat::ProviderQuotaPolicy {
                provider_name: "primary".into(),
                window: compat::QuotaWindow::Daily,
                limit_bytes: nntp::MAX_BODY_WIRE_BYTES,
            }])
            .await
            .unwrap();
        assert!(engine
            .inner
            .provider_quotas
            .try_charge("Primary", 10, Utc::now()));
        engine.inner.provider_quotas.save(&db).await.unwrap();

        let nzb = make_nzb("spin-check", &[(1, 16, "spin@test")]);
        let job = engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb,
            )))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let runner = {
            let eng = engine.clone();
            let c = cancel.clone();
            tokio::spawn(async move { eng.run(c).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        cancel.cancel();
        let _ = runner.await;

        assert_eq!(
            fill_hits.load(AtomicOrdering::SeqCst),
            1,
            "fill server must only receive 1 BODY within 500ms backoff window"
        );
        let info = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(info.state, TransferState::Queued);
        assert_eq!(
            info.client_state.as_deref(),
            Some("provider_quota"),
            "must attribute provider quota rather than daily_quota (USN-22)"
        );
    }

    #[tokio::test]
    async fn usn03_remove_cleans_verified_outputs_and_respects_safe_hardlink() {
        let dir = tempdir().unwrap();
        let cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let engine = UsenetEngine::new(cfg);

        // Case 1: ForceDelete removes raw inputs, verified-*, .stage-*, and save_path.
        let nzb1 = make_nzb("clean-force", &[(1, 4, "cf1@test")]);
        let job1 = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb1),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        let verified_dir1 = job1.save_path.join("verified-0123456789abcdef");
        let stage_dir1 = job1.save_path.join(".stage-abc123");
        std::fs::create_dir_all(&verified_dir1).unwrap();
        std::fs::create_dir_all(&stage_dir1).unwrap();
        let media1 = verified_dir1.join("movie.mkv");
        std::fs::write(&media1, b"mkv!").unwrap();
        std::fs::write(stage_dir1.join("tmp.bin"), b"tmp").unwrap();
        std::fs::write(job1.save_path.join("raw.rar"), b"rar").unwrap();
        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job1.id).unwrap();
            rec.file_states[0].sanitized_name = Some("raw.rar".into());
            rec.info.files = vec![TransferFile {
                index: 0,
                path: media1.clone(),
                size_bytes: 4,
                verified_bytes: 4,
                progress: 1.0,
                priority: monarr_core::TransferFilePriority::Normal,
            }];
        }
        engine
            .control_transfer(&job1.id, TransferAction::Remove, DeletePolicy::ForceDelete)
            .await
            .unwrap();
        assert!(
            !job1.save_path.exists(),
            "ForceDelete must remove save_path"
        );

        // Case 2: SafeHardlink removes raw inputs while preserving nlink > 1 output.
        let nzb2 = make_nzb("clean-link", &[(1, 4, "cl2@test")]);
        let job2 = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb2),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();
        let verified_dir2 = job2.save_path.join("verified-fedcba9876543210");
        std::fs::create_dir_all(&verified_dir2).unwrap();
        let media2 = verified_dir2.join("movie.mkv");
        let ext_link = dir.path().join("library-movie.mkv");
        let raw2 = job2.save_path.join("raw2.rar");
        std::fs::write(&media2, b"mkv!").unwrap();
        std::fs::hard_link(&media2, &ext_link).unwrap();
        std::fs::write(&raw2, b"rar").unwrap();
        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job2.id).unwrap();
            rec.file_states[0].sanitized_name = Some("raw2.rar".into());
            rec.info.files = vec![TransferFile {
                index: 0,
                path: media2.clone(),
                size_bytes: 4,
                verified_bytes: 4,
                progress: 1.0,
                priority: monarr_core::TransferFilePriority::Normal,
            }];
        }
        engine
            .control_transfer(&job2.id, TransferAction::Remove, DeletePolicy::SafeHardlink)
            .await
            .unwrap();
        assert!(
            !raw2.exists(),
            "SafeHardlink must remove unshared raw input"
        );
        assert!(
            media2.exists(),
            "SafeHardlink must preserve hardlinked output"
        );
        assert!(ext_link.exists(), "external hardlink must remain intact");
    }

    #[tokio::test]
    async fn usn06_usn07_usn21_segment_cleanup_stale_400_reconnect_and_nzb_parsing() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // USN-06: failing write on newly created segment 0 unlinks .part file.
        let dir = tempdir().unwrap();
        let part = dir.path().join("seg0.part");
        let err = write_segment_at_offset(&part, u64::MAX, b"hi", true)
            .await
            .unwrap_err();
        let _ = err;
        assert!(!part.exists(), "failed segment 0 write must unlink .part");

        // USN-07: pooled socket returning 400 Idle timeout reconnects and retries once.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (s1, _) = listener.accept().await.unwrap();
            let (r1, mut w1) = s1.into_split();
            let mut l1 = BufReader::new(r1).lines();
            w1.write_all(b"200 ready\r\n").await.unwrap();
            let _ = l1.next_line().await.unwrap();
            w1.write_all(b"222 0 <warm@test>\r\nhello\r\n.\r\n")
                .await
                .unwrap();
            let _ = l1.next_line().await.unwrap();
            w1.write_all(b"400 Idle timeout\r\n").await.unwrap();

            let (s2, _) = listener.accept().await.unwrap();
            let (r2, mut w2) = s2.into_split();
            let mut l2 = BufReader::new(r2).lines();
            w2.write_all(b"200 ready\r\n").await.unwrap();
            let _ = l2.next_line().await.unwrap();
            w2.write_all(b"222 0 <next@test>\r\nfresh\r\n.\r\n")
                .await
                .unwrap();
        });
        let pool = ServerPool::new(NntpServerConfig {
            name: "pooled".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        });
        let cancel = CancellationToken::new();
        assert_eq!(
            pool.fetch_body_with_cancel("warm@test", &cancel)
                .await
                .unwrap(),
            Some(b"hello\n".to_vec())
        );
        assert_eq!(
            pool.fetch_body_with_cancel("next@test", &cancel)
                .await
                .unwrap(),
            Some(b"fresh\n".to_vec())
        );

        // USN-21: Latin-1 NZB within raw 32 MiB cap parses even when UTF-8 expands > 32 MiB;
        // invalid bytes attribute rejected.
        let bad_bytes = br#"<nzb><file subject="a" poster="b"><groups><group>alt.test</group></groups><segments><segment bytes="-5" number="1">a@test</segment></segments></file></nzb>"#;
        assert!(parse_nzb_bytes(bad_bytes).is_err());

        let mut latin1 = Vec::with_capacity(18 * 1024 * 1024);
        latin1.extend_from_slice(br#"<nzb><!--"#);
        latin1.resize(latin1.len() + 17 * 1024 * 1024, 0xA0);
        latin1.extend_from_slice(br#"--><file subject="lat" poster="p"><groups><group>alt.t</group></groups><segments><segment bytes="10" number="1">l@test</segment></segments></file></nzb>"#);
        let doc = parse_nzb_bytes(&latin1).unwrap();
        assert_eq!(doc.files.len(), 1);
        assert_eq!(doc.total_bytes, 10);

        // USN-14: tracker_status helper truncates safely to <= 512 bytes.
        let big = "é".repeat(400);
        let truncated = truncate_utf8_bytes(&big, 512);
        assert!(truncated.len() <= 512);
    }

    #[tokio::test]
    async fn repair_exhausted_allows_retry_and_recheck_while_guarding_held() {
        let dir = tempdir().unwrap();
        let mut cfg = UsenetConfig {
            download_dir: dir.path().to_path_buf(),
            verify_par2: true,
            ..Default::default()
        };
        cfg.processing.enabled = true;
        let db = Database::open_in_memory().unwrap();
        let engine = UsenetEngine::new_with_db(cfg, db);
        let nzb = make_nzb("Repair Exhausted", &[(1, 4, "re1@test")]);
        let job = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::NzbBytes(nzb),
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(Vec::new()))
            })
            .await
            .unwrap();

        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job.id).unwrap();
            rec.info.state = TransferState::Error;
            rec.info.client_state = Some("repair_exhausted".into());
        }
        let no_par2_err = engine
            .control_transfer(&job.id, TransferAction::Recheck, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(
            matches!(no_par2_err, MonarrError::Policy(ref m) if m == "usenet Recheck unsupported without PAR2"),
            "unexpected Recheck error without PAR2: {no_par2_err:?}"
        );

        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job.id).unwrap();
            rec.file_states[0].sanitized_name = Some("set.par2".into());
            rec.file_states[0].finalized = true;
        }
        engine
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let resumed = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(resumed.state, TransferState::Queued);
        assert_eq!(resumed.client_state.as_deref(), Some("retrying"));

        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job.id).unwrap();
            rec.info.state = TransferState::Error;
            rec.info.client_state = Some("repair_exhausted".into());
        }
        engine
            .control_transfer(&job.id, TransferAction::Recheck, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let rechecked = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(rechecked.state, TransferState::Queued);
        assert_eq!(rechecked.client_state.as_deref(), Some("recheck"));

        {
            let mut jobs = engine.inner.jobs.write().await;
            let rec = jobs.get_mut(&job.id).unwrap();
            rec.info.state = TransferState::Error;
            rec.info.client_state = Some("held".into());
        }
        for action in [TransferAction::Resume, TransferAction::Recheck] {
            let err = engine
                .control_transfer(&job.id, action, DeletePolicy::TorrentOnly)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(ref m) if m.contains("manual review")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn an_undecodable_article_is_a_gap_only_when_par2_can_repair_it() {
        let whole = make_yenc_part("clip.bin", 8, 1, 2, 1, b"GOOD");
        let cut = whole.windows(6).position(|w| w == b"=yend ").unwrap();
        let articles = HashMap::from([
            ("cut@test".to_string(), whole[..cut].to_vec()),
            (
                "ok@test".to_string(),
                make_yenc_part("clip.bin", 8, 2, 2, 5, b"DATA"),
            ),
        ]);
        let (port, _calls, _conns, stop) = spawn_mock_nntp_server(articles, None).await;
        for par2 in [false, true] {
            let dir = tempdir().unwrap();
            let mut cfg = UsenetConfig {
                servers: vec![NntpServerConfig {
                    name: "local".into(),
                    host: "127.0.0.1".into(),
                    port,
                    use_tls: false,
                    username: None,
                    password: None,
                    connections: 1,
                    priority: 0,
                }],
                download_dir: dir.path().to_path_buf(),
                verify_par2: par2,
                ..Default::default()
            };
            cfg.processing.enabled = par2;
            let engine = UsenetEngine::new_with_db(cfg, Database::open_in_memory().unwrap());
            let nzb = make_nzb("Clip", &[(1, 4, "cut@test"), (2, 4, "ok@test")]);
            let job = engine
                .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                    nzb,
                )))
                .await
                .unwrap();
            let cancel = CancellationToken::new();
            let worker = tokio::spawn({
                let (engine, cancel) = (engine.clone(), cancel.clone());
                async move { engine.run(cancel).await }
            });
            let failed = wait_for_state(&engine, &job.id, TransferState::Error).await;
            let status = failed.tracker_status.unwrap_or_default();
            // With PAR2 the download goes on and ends at the repair step instead.
            assert_eq!(status.contains("=yend"), !par2, "{status}");
            if par2 {
                assert_eq!(failed.downloaded_bytes, 4);
            }
            cancel.cancel();
            let _ = worker.await;
        }
        stop.cancel();
    }
}
