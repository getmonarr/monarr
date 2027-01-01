use crate::lock_recover;
use crate::memory::{
    ContainerMemoryBudget, MemoryPressureLevel, MemoryPressureMonitor, MemoryReservationGuard,
    MemoryReservationPool, ScratchPool, ScratchReservationGuard, MIB,
};
use async_trait::async_trait;
use monarr_core::{ByteVerificationAdmission, ByteVerifyPermit, MonarrError, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

pub const BYTE_VERIFY_BUFFER_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionTier {
    Heavy,
    Medium,
    HlsRemux,
    ByteVerify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdmissionKind {
    /// Playback, live TV or recording (CPU/GPU FFmpeg video transcode).
    Ffmpeg,
    /// Zero-copy / native fragmented packet-copy HLS remux (decoupled from 1-permit FFmpeg).
    HlsRemux,
    /// Library conversion shares FFmpeg capacity at background priority.
    OfflineTranscode,
    Ytdlp,
    UsenetProcessing,
    SubtitleOcrOrTranscode,
    OverlayRender,
    TorrentVerify,
    ImageDecode,
    DiskProbe,
    Argon2Kdf,
    PolicySync,
    InodeWalk,
    DbMaintenance,
    LiveTvEpgImport,
    ByteVerify,
}

impl AdmissionKind {
    pub const ALL: [Self; 16] = [
        Self::Ffmpeg,
        Self::HlsRemux,
        Self::OfflineTranscode,
        Self::Ytdlp,
        Self::UsenetProcessing,
        Self::SubtitleOcrOrTranscode,
        Self::OverlayRender,
        Self::TorrentVerify,
        Self::ImageDecode,
        Self::DiskProbe,
        Self::Argon2Kdf,
        Self::PolicySync,
        Self::InodeWalk,
        Self::DbMaintenance,
        Self::LiveTvEpgImport,
        Self::ByteVerify,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::HlsRemux => "hls_remux",
            Self::OfflineTranscode => "offline_transcode",
            Self::Ytdlp => "ytdlp",
            Self::UsenetProcessing => "usenet_processing",
            Self::SubtitleOcrOrTranscode => "subtitle_ocr_or_transcode",
            Self::OverlayRender => "overlay_render",
            Self::TorrentVerify => "torrent_verify",
            Self::ImageDecode => "image_decode",
            Self::DiskProbe => "disk_probe",
            Self::Argon2Kdf => "argon2_kdf",
            Self::PolicySync => "policy_sync",
            Self::InodeWalk => "inode_walk",
            Self::DbMaintenance => "db_maintenance",
            Self::LiveTvEpgImport => "livetv_epg_import",
            Self::ByteVerify => "byte_verify",
        }
    }

    pub fn priority_class(self) -> &'static str {
        match self.priority() {
            Priority::Playback => "playback",
            Priority::Tracker => "tracker",
            Priority::Interactive => "interactive",
            Priority::Transfer => "transfer",
            Priority::Metadata => "metadata",
            Priority::Background => "background",
        }
    }

    pub fn estimated_memory_bytes(self) -> u64 {
        match self {
            Self::Ffmpeg => 36 * MIB,
            Self::OfflineTranscode => 40 * MIB,
            Self::UsenetProcessing => 32 * MIB,
            Self::SubtitleOcrOrTranscode => 28 * MIB,
            Self::Ytdlp => 20 * MIB,
            Self::Argon2Kdf => 19 * MIB,
            Self::HlsRemux | Self::TorrentVerify | Self::OverlayRender | Self::LiveTvEpgImport => {
                16 * MIB
            }
            Self::ImageDecode => 12 * MIB,
            Self::PolicySync | Self::DiskProbe | Self::InodeWalk | Self::DbMaintenance => 8 * MIB,
            Self::ByteVerify => BYTE_VERIFY_BUFFER_BYTES,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Ffmpeg => 0,
            Self::OfflineTranscode => 1,
            Self::Ytdlp => 2,
            Self::UsenetProcessing => 3,
            Self::SubtitleOcrOrTranscode => 4,
            Self::OverlayRender => 5,
            Self::TorrentVerify => 6,
            Self::ImageDecode => 7,
            Self::DiskProbe => 8,
            Self::Argon2Kdf => 9,
            Self::PolicySync => 10,
            Self::InodeWalk => 11,
            Self::DbMaintenance => 12,
            Self::LiveTvEpgImport => 13,
            Self::ByteVerify => 14,
            Self::HlsRemux => 15,
        }
    }

    fn priority(self) -> Priority {
        match self {
            Self::Ffmpeg | Self::HlsRemux => Priority::Playback,
            Self::TorrentVerify | Self::PolicySync => Priority::Tracker,
            Self::Argon2Kdf => Priority::Interactive,
            Self::Ytdlp | Self::UsenetProcessing => Priority::Transfer,
            Self::OverlayRender
            | Self::ImageDecode
            | Self::DiskProbe
            | Self::SubtitleOcrOrTranscode
            | Self::LiveTvEpgImport => Priority::Metadata,
            Self::OfflineTranscode | Self::InodeWalk | Self::DbMaintenance | Self::ByteVerify => {
                Priority::Background
            }
        }
    }

    pub fn tier(&self) -> AdmissionTier {
        match self {
            Self::Ffmpeg
            | Self::OfflineTranscode
            | Self::Ytdlp
            | Self::UsenetProcessing
            | Self::SubtitleOcrOrTranscode => AdmissionTier::Heavy,
            Self::HlsRemux => AdmissionTier::HlsRemux,
            Self::OverlayRender
            | Self::TorrentVerify
            | Self::ImageDecode
            | Self::DiskProbe
            | Self::Argon2Kdf
            | Self::PolicySync
            | Self::InodeWalk
            | Self::DbMaintenance
            | Self::LiveTvEpgImport => AdmissionTier::Medium,
            Self::ByteVerify => AdmissionTier::ByteVerify,
        }
    }
}

const CLASS_SLOT_COUNT: usize = 17;
const UNSPECIFIED_CLASS_IDX: usize = 16;

/// Wait, rejection, pressure, and recovery counters for a single admission work class.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AdmissionClassSnapshot {
    pub granted: u64,
    pub active: usize,
    pub waiting: usize,
    pub waits: u64,
    pub rejections: u64,
    pub pressure_rejections: u64,
    pub cancellations: u64,
    pub recoveries: u64,
}

#[derive(Debug, Default)]
struct ClassCounters {
    granted: AtomicU64,
    active: AtomicU64,
    waiting: AtomicU64,
    waits: AtomicU64,
    rejections: AtomicU64,
    pressure_rejections: AtomicU64,
    cancellations: AtomicU64,
    recoveries: AtomicU64,
    had_pressure_shed: AtomicBool,
}

impl ClassCounters {
    fn on_granted(&self, pressure: MemoryPressureLevel) {
        self.granted.fetch_add(1, Ordering::Relaxed);
        self.active.fetch_add(1, Ordering::Relaxed);
        if pressure == MemoryPressureLevel::Normal
            && self.had_pressure_shed.swap(false, Ordering::AcqRel)
        {
            self.recoveries.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn on_pressure_shed(&self) {
        self.rejections.fetch_add(1, Ordering::Relaxed);
        self.pressure_rejections.fetch_add(1, Ordering::Relaxed);
        self.had_pressure_shed.store(true, Ordering::Release);
    }

    fn on_queue_rejection(&self) {
        self.rejections.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> AdmissionClassSnapshot {
        AdmissionClassSnapshot {
            granted: self.granted.load(Ordering::Relaxed),
            active: self.active.load(Ordering::Relaxed) as usize,
            waiting: self.waiting.load(Ordering::Relaxed) as usize,
            waits: self.waits.load(Ordering::Relaxed),
            rejections: self.rejections.load(Ordering::Relaxed),
            pressure_rejections: self.pressure_rejections.load(Ordering::Relaxed),
            cancellations: self.cancellations.load(Ordering::Relaxed),
            recoveries: self.recoveries.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
struct PermitStatsGuard(Arc<ClassCounters>);

impl Drop for PermitStatsGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AdmissionSnapshot {
    pub heavy_capacity: usize,
    pub medium_capacity: usize,
    pub hls_remux_capacity: usize,
    pub byte_verify_capacity: usize,
    pub heavy_waiting: usize,
    pub medium_waiting: usize,
    pub hls_remux_waiting: usize,
    pub byte_verify_waiting: usize,
    pub memory_pressure: MemoryPressureLevel,
    pub heavy_available: usize,
    pub medium_available: usize,
    pub hls_remux_available: usize,
    pub byte_verify_available: usize,
    pub ffmpeg_available: usize,
    pub overlay_render_available: usize,
    pub torrent_verify_available: usize,
    pub image_decode_available: usize,
    pub subtitle_transcode_available: usize,
    pub disk_probe_available: usize,
    pub inode_walk_available: usize,
    pub db_maintenance_available: usize,
    pub livetv_epg_import_available: usize,
    pub argon2_kdf_available: usize,
    pub policy_sync_available: usize,
    pub active_children: usize,
    pub child_limit: usize,
    pub child_rejections: u64,
    pub child_kills: u64,
    pub reserved_memory_bytes: u64,
    pub memory_reservation_limit_bytes: u64,
    pub memory_rejections: u64,
    pub reserved_scratch_bytes: u64,
    pub scratch_rejections: u64,
    pub active_scratch_devices: usize,
    pub total_waits: u64,
    pub total_rejections: u64,
    pub total_pressure_rejections: u64,
    pub total_cancellations: u64,
    pub total_recoveries: u64,
    pub soft_pressure_events: u64,
    pub hard_pressure_events: u64,
    pub pressure_recoveries: u64,
    pub by_class: BTreeMap<String, AdmissionClassSnapshot>,
}

#[derive(Debug)]
pub struct AdmissionPermit {
    _tier_permit: OwnedSemaphorePermit,
    _kind_permit: Option<OwnedSemaphorePermit>,
    // Decrement active stats before waking waiters so snapshot() sees updated active counts.
    _stats: PermitStatsGuard,
    // Fields drop in declaration order. Signal after both semaphores and stats release.
    _wake: WakeOnRelease,
}

// Hold back reserved queue entries for playback, tracker work and interactive use.
// A job ages one priority step every ten seconds. FIFO breaks ties, so even
// background jobs become eligible ahead of fresh arrivals within fifty seconds.
#[cfg(test)]
const MAX_WAITERS: usize = 128;
#[cfg(test)]
const RESERVED_WAITERS: usize = 8;
const AGE_SECONDS: u64 = 10;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Playback,
    Tracker,
    Interactive,
    Transfer,
    Metadata,
    Background,
}

fn should_shed_at_entry(priority: Priority, pressure: MemoryPressureLevel) -> bool {
    match pressure {
        MemoryPressureLevel::Normal => false,
        MemoryPressureLevel::Soft => priority == Priority::Background,
        MemoryPressureLevel::Hard => priority >= Priority::Transfer,
    }
}

fn pressure_code(pressure: MemoryPressureLevel) -> u8 {
    match pressure {
        MemoryPressureLevel::Normal => 0,
        MemoryPressureLevel::Soft => 1,
        MemoryPressureLevel::Hard => 2,
    }
}

struct Request {
    priority: Priority,
    queued_at: Instant,
    kind: Option<Arc<Semaphore>>,
    counters: Arc<ClassCounters>,
}

impl Request {
    fn rank(&self, now: Instant) -> u64 {
        (self.priority as u64)
            .saturating_sub(now.saturating_duration_since(self.queued_at).as_secs() / AGE_SECONDS)
    }
}

struct TierGate {
    slots: Arc<Semaphore>,
    capacity: usize,
    max_waiters: usize,
    reserved_waiters: usize,
    pending: Mutex<Vec<Arc<Request>>>,
    changed: Arc<Notify>,
}

// Removing a cancelled waiter must wake its successor even when neither
// request was holding a semaphore permit yet.
struct Ticket<'a> {
    gate: &'a TierGate,
    request: Arc<Request>,
    count_cancel_on_drop: bool,
    settled: bool,
}

impl Ticket<'_> {
    fn disarm_settled(&mut self) {
        self.settled = true;
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.request
            .counters
            .waiting
            .fetch_sub(1, Ordering::Relaxed);
        if self.count_cancel_on_drop && !self.settled {
            self.request
                .counters
                .cancellations
                .fetch_add(1, Ordering::Relaxed);
        }
        lock_recover(&self.gate.pending, "admission queue")
            .retain(|r| !Arc::ptr_eq(r, &self.request));
        self.gate.changed.notify_waiters();
    }
}

#[derive(Debug)]
struct WakeOnRelease(Arc<Notify>);

impl Drop for WakeOnRelease {
    fn drop(&mut self) {
        self.0.notify_waiters();
    }
}

impl TierGate {
    fn with_queue_bounds(capacity: usize, max_waiters: usize, reserved_waiters: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(capacity)),
            capacity,
            max_waiters: max_waiters.max(1),
            reserved_waiters: reserved_waiters.min(max_waiters.saturating_sub(1)),
            pending: Mutex::new(Vec::new()),
            changed: Arc::new(Notify::new()),
        }
    }

    fn register_with_cancel_tracking(
        &self,
        request: Request,
        track_cancel: bool,
    ) -> Result<Ticket<'_>> {
        let max = if request.priority <= Priority::Interactive {
            self.max_waiters
        } else {
            self.max_waiters.saturating_sub(self.reserved_waiters)
        };
        let request = Arc::new(request);
        {
            let mut pending = lock_recover(&self.pending, "admission queue");
            if pending.len() >= max {
                request.counters.on_queue_rejection();
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 1000,
                });
            }
            request.counters.waiting.fetch_add(1, Ordering::Relaxed);
            pending.push(request.clone());
        }
        self.changed.notify_waiters();
        Ok(Ticket {
            gate: self,
            request,
            count_cancel_on_drop: track_cancel,
            settled: false,
        })
    }

    #[cfg(test)]
    fn register(&self, request: Request) -> Result<Ticket<'_>> {
        self.register_with_cancel_tracking(request, false)
    }

    fn next(pending: &[Arc<Request>], now: Instant) -> Option<&Arc<Request>> {
        pending
            .iter()
            .filter(|r| {
                r.kind
                    .as_ref()
                    .is_none_or(|sem| sem.available_permits() != 0)
            })
            .min_by_key(|r| r.rank(now))
    }

    fn selected(&self, ticket: &Ticket<'_>) -> bool {
        let pending = lock_recover(&self.pending, "admission queue");
        Self::next(&pending, Instant::now()).is_some_and(|r| Arc::ptr_eq(r, &ticket.request))
    }

    fn can_grant_immediately(&self, request: &Request) -> bool {
        if self.slots.available_permits() == 0 {
            return false;
        }
        if request
            .kind
            .as_ref()
            .is_some_and(|sem| sem.available_permits() == 0)
        {
            return false;
        }
        let pending = lock_recover(&self.pending, "admission queue");
        let now = Instant::now();
        Self::next(&pending, now).is_none_or(|next| next.rank(now) > request.rank(now))
    }

    fn grant(
        &self,
        request: &Request,
        mut tier: OwnedSemaphorePermit,
        pressure: MemoryPressureLevel,
    ) -> Option<AdmissionPermit> {
        let pending = lock_recover(&self.pending, "admission queue");
        let now = Instant::now();
        if Self::next(&pending, now).is_some_and(|next| {
            !std::ptr::eq(next.as_ref(), request) && next.rank(now) <= request.rank(now)
        }) {
            return None;
        }
        match pressure {
            MemoryPressureLevel::Hard => return None,
            MemoryPressureLevel::Soft if self.capacity > 1 => {
                // Serialize this tier without revoking an active job. Never hold
                // the first slot while waiting for a second one.
                tier.merge(
                    self.slots
                        .clone()
                        .try_acquire_many_owned((self.capacity - 1) as u32)
                        .ok()?,
                );
            }
            _ => {}
        }
        let kind = match &request.kind {
            Some(sem) => Some(sem.clone().try_acquire_owned().ok()?),
            None => None,
        };
        request.counters.on_granted(pressure);
        Some(AdmissionPermit {
            _tier_permit: tier,
            _kind_permit: kind,
            _stats: PermitStatsGuard(Arc::clone(&request.counters)),
            _wake: WakeOnRelease(self.changed.clone()),
        })
    }

    async fn acquire(
        &self,
        request: Request,
        inner: &SharedAdmissionInner,
    ) -> Result<AdmissionPermit> {
        let pressure = inner.observe_pressure(inner.monitor.pressure_level());
        if should_shed_at_entry(request.priority, pressure) {
            request.counters.on_pressure_shed();
            return Err(MonarrError::RateLimited {
                retry_after_ms: if pressure == MemoryPressureLevel::Soft {
                    2000
                } else {
                    1000
                },
            });
        }
        if self.can_grant_immediately(&request) {
            if let Ok(tier) = self.slots.clone().try_acquire_owned() {
                if let Some(permit) = self.grant(&request, tier, pressure) {
                    return Ok(permit);
                }
            }
        }
        request.counters.waits.fetch_add(1, Ordering::Relaxed);
        let mut ticket = self.register_with_cancel_tracking(request, true)?;
        loop {
            // Register and enable notification BEFORE examining the queue so that
            // an intervening cancellation or release is never lost.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.selected(&ticket) {
                changed.await;
                continue;
            }
            let tier = tokio::select! {
                biased;
                _ = changed.as_mut() => continue,
                result = self.slots.clone().acquire_owned() =>
                    result.map_err(|_| MonarrError::Internal("tier admission semaphore closed".into()))?,
            };
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let pressure = inner.observe_pressure(inner.monitor.pressure_level());
            if pressure == MemoryPressureLevel::Hard
                || should_shed_at_entry(ticket.request.priority, pressure)
            {
                ticket.disarm_settled();
                ticket.request.counters.on_pressure_shed();
                return Err(MonarrError::RateLimited {
                    retry_after_ms: if pressure == MemoryPressureLevel::Soft {
                        2000
                    } else {
                        1000
                    },
                });
            }
            if let Some(permit) = self.grant(&ticket.request, tier, pressure) {
                ticket.disarm_settled();
                return Ok(permit);
            }
            // The pressure can improve without a job completing. Raw semaphore
            // users can also release capacity outside our notification path.
            if pressure == MemoryPressureLevel::Soft {
                tokio::select! {
                    _ = changed.as_mut() => {},
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                }
            }
            // The winning rank can change with age even if a raw semaphore
            // user released a slot without notifying the registered waiters.
            self.changed.notify_waiters();
        }
    }
}

/// Deterministic multi-resource specification for a single operation.
///
/// Acquisition strictly follows the global acyclic order:
/// 1. Kernel admission (`AdmissionKind` tier + kind semaphore)
/// 2. Bounded transient memory reservation (`MemoryReservationPool`)
/// 3. Device-ordered scratch reservations (`ScratchPool`, ordered by `dev_id`)
/// 4. Bounded child process permit (`ChildProcessTracker`)
#[derive(Debug, Clone)]
pub struct OperationResources {
    pub kind: AdmissionKind,
    pub memory_bytes: u64,
    pub scratch_targets: Vec<(PathBuf, u64)>,
    pub child_label: Option<String>,
}

impl OperationResources {
    pub fn new(kind: AdmissionKind) -> Self {
        Self {
            kind,
            memory_bytes: 0,
            scratch_targets: Vec::new(),
            child_label: None,
        }
    }

    pub fn with_memory_bytes(mut self, bytes: u64) -> Self {
        self.memory_bytes = bytes;
        self
    }

    pub fn with_default_memory(mut self) -> Self {
        self.memory_bytes = self.kind.estimated_memory_bytes();
        self
    }

    pub fn with_scratch(mut self, path: impl Into<PathBuf>, bytes: u64) -> Self {
        self.scratch_targets.push((path.into(), bytes));
        self
    }

    pub fn with_child_process(mut self, label: impl Into<String>) -> Self {
        self.child_label = Some(label.into());
        self
    }
}

#[derive(Debug)]
struct ChildProcessTracker {
    sem: Arc<Semaphore>,
    limit: usize,
    active_pids: Mutex<BTreeMap<u32, String>>,
    unnamed_permits: AtomicU64,
    rejections: AtomicU64,
    kills: AtomicU64,
    changed: Arc<Notify>,
}

impl ChildProcessTracker {
    fn new(limit: usize) -> Self {
        let cap = limit.max(1);
        Self {
            sem: Arc::new(Semaphore::new(cap)),
            limit: cap,
            active_pids: Mutex::new(BTreeMap::new()),
            unnamed_permits: AtomicU64::new(0),
            rejections: AtomicU64::new(0),
            kills: AtomicU64::new(0),
            changed: Arc::new(Notify::new()),
        }
    }

    fn active_count(&self) -> usize {
        let pids = lock_recover(&self.active_pids, "active child processes").len();
        pids + (self.unnamed_permits.load(Ordering::Relaxed) as usize)
    }

    fn active_list(&self) -> Vec<(u32, String)> {
        lock_recover(&self.active_pids, "active child processes")
            .iter()
            .map(|(&pid, lbl)| (pid, lbl.clone()))
            .collect()
    }
}

/// Drop-safe RAII permit bounding concurrent child helper processes.
#[derive(Debug)]
pub struct ChildProcessPermit {
    _sem_permit: OwnedSemaphorePermit,
    label: String,
    pid: Option<u32>,
    tracker: Arc<ChildProcessTracker>,
}

impl ChildProcessPermit {
    fn bind_pid(&mut self, pid: u32) {
        if self.pid.is_none() {
            self.tracker.unnamed_permits.fetch_sub(1, Ordering::Relaxed);
            lock_recover(&self.tracker.active_pids, "active child processes")
                .insert(pid, self.label.clone());
            self.pid = Some(pid);
        }
    }

    fn clear_pid(&mut self) {
        if let Some(pid) = self.pid.take() {
            lock_recover(&self.tracker.active_pids, "active child processes").remove(&pid);
            self.tracker.unnamed_permits.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for ChildProcessPermit {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            lock_recover(&self.tracker.active_pids, "active child processes").remove(&pid);
        } else {
            self.tracker.unnamed_permits.fetch_sub(1, Ordering::Relaxed);
        }
        self.tracker.changed.notify_waiters();
    }
}

/// Tracked OS child process bound to a `ChildProcessPermit` with deterministic kill-on-drop & reap.
#[derive(Debug)]
pub struct TrackedChild {
    child: Option<tokio::process::Child>,
    permit: Option<ChildProcessPermit>,
    tracker: Arc<ChildProcessTracker>,
}

impl TrackedChild {
    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(tokio::process::Child::id)
    }

    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        match child
            .try_wait()
            .map_err(|e| MonarrError::Internal(format!("child try_wait failed: {e}")))?
        {
            Some(status) => {
                self.child.take();
                if let Some(ref mut permit) = self.permit {
                    permit.clear_pid();
                }
                self.permit.take();
                Ok(Some(status))
            }
            None => Ok(None),
        }
    }

    pub async fn wait(&mut self) -> Result<std::process::ExitStatus> {
        let Some(mut child) = self.child.take() else {
            return Err(MonarrError::Internal("tracked child already reaped".into()));
        };
        let status = child
            .wait()
            .await
            .map_err(|e| MonarrError::Internal(format!("child wait failed: {e}")))?;
        if let Some(ref mut permit) = self.permit {
            permit.clear_pid();
        }
        self.permit.take();
        Ok(status)
    }

    pub async fn kill_and_reap(&mut self) -> Result<()> {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = child.wait().await;
            self.tracker.kills.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(ref mut permit) = self.permit {
            permit.clear_pid();
        }
        self.permit.take();
        Ok(())
    }

    pub async fn wait_with_cancel_and_timeout(
        &mut self,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<std::process::ExitStatus> {
        enum WaitOutcome {
            Exited(std::io::Result<std::process::ExitStatus>),
            Cancelled,
            TimedOut,
        }
        let outcome = {
            let Some(child) = self.child.as_mut() else {
                return Err(MonarrError::Internal("tracked child already reaped".into()));
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => WaitOutcome::Cancelled,
                _ = tokio::time::sleep(timeout) => WaitOutcome::TimedOut,
                res = child.wait() => WaitOutcome::Exited(res),
            }
        };
        match outcome {
            WaitOutcome::Exited(Ok(status)) => {
                self.child.take();
                if let Some(ref mut permit) = self.permit {
                    permit.clear_pid();
                }
                self.permit.take();
                Ok(status)
            }
            WaitOutcome::Exited(Err(e)) => {
                self.kill_and_reap().await?;
                Err(MonarrError::Internal(format!("child wait failed: {e}")))
            }
            WaitOutcome::Cancelled => {
                self.kill_and_reap().await?;
                Err(MonarrError::Internal(
                    "child process cancelled and killed".into(),
                ))
            }
            WaitOutcome::TimedOut => {
                self.kill_and_reap().await?;
                Err(MonarrError::Internal(format!(
                    "child process exceeded {} ms timeout and was killed",
                    timeout.as_millis()
                )))
            }
        }
    }
}

impl Drop for TrackedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = child.try_wait();
            self.tracker.kills.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(ref mut permit) = self.permit {
            permit.clear_pid();
        }
        self.permit.take();
    }
}

/// Single drop-safe RAII owner for an operation's kernel, memory, scratch, and child permits.
///
/// Field declaration order guarantees exact reverse release relative to acquisition order:
/// child -> scratch -> memory -> kernel admission (tier, kind, stats, wake).
#[derive(Debug)]
pub struct OperationLease {
    child_permit: Option<ChildProcessPermit>,
    scratch_guard: Option<ScratchReservationGuard>,
    memory_guard: Option<MemoryReservationGuard>,
    _admission_permit: AdmissionPermit,
}

impl OperationLease {
    pub fn take_child_permit(&mut self) -> Option<ChildProcessPermit> {
        self.child_permit.take()
    }

    pub fn reserved_memory_bytes(&self) -> u64 {
        self.memory_guard
            .as_ref()
            .map_or(0, MemoryReservationGuard::reserved_bytes)
    }

    pub fn reserved_scratch_bytes(&self) -> u64 {
        self.scratch_guard
            .as_ref()
            .map_or(0, ScratchReservationGuard::total_reserved_bytes)
    }
}

static SHARED_ADMISSION: OnceLock<SharedAdmissionController> = OnceLock::new();

/// Process-wide admission with per-kind and per-tier ceilings, bounded
/// priority queues and a final pressure check immediately before dispatch.
#[derive(Clone)]
pub struct SharedAdmissionController {
    inner: Arc<SharedAdmissionInner>,
}

struct SharedAdmissionInner {
    heavy: TierGate,
    medium: TierGate,
    hls_remux_tier: TierGate,
    byte_verify: TierGate,
    monitor: MemoryPressureMonitor,
    memory_pool: MemoryReservationPool,
    scratch_pool: ScratchPool,
    children: Arc<ChildProcessTracker>,
    classes: [Arc<ClassCounters>; CLASS_SLOT_COUNT],
    last_pressure: AtomicU8,
    soft_pressure_events: AtomicU64,
    hard_pressure_events: AtomicU64,
    pressure_recoveries: AtomicU64,
    ffmpeg: Arc<Semaphore>,
    hls_remux: Arc<Semaphore>,
    overlay_render: Arc<Semaphore>,
    torrent_verify: Arc<Semaphore>,
    image_decode: Arc<Semaphore>,
    subtitle_transcode: Arc<Semaphore>,
    disk_probe: Arc<Semaphore>,
    inode_walk: Arc<Semaphore>,
    db_maintenance: Arc<Semaphore>,
    livetv_epg_import: Arc<Semaphore>,
    argon2_kdf: Arc<Semaphore>,
    policy_sync: Arc<Semaphore>,
    byte_verify_background: Arc<Semaphore>,
}

impl SharedAdmissionInner {
    fn observe_pressure(&self, pressure: MemoryPressureLevel) -> MemoryPressureLevel {
        let next = pressure_code(pressure);
        loop {
            let prev = self.last_pressure.load(Ordering::Acquire);
            if prev == next {
                return pressure;
            }
            if self
                .last_pressure
                .compare_exchange(prev, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                match (prev, next) {
                    (_, 1) => {
                        self.soft_pressure_events.fetch_add(1, Ordering::Relaxed);
                    }
                    (_, 2) => {
                        self.hard_pressure_events.fetch_add(1, Ordering::Relaxed);
                    }
                    (1 | 2, 0) => {
                        self.pressure_recoveries.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
                return pressure;
            }
        }
    }

    fn counters_for(&self, kind: Option<AdmissionKind>) -> Arc<ClassCounters> {
        let idx = kind.map_or(UNSPECIFIED_CLASS_IDX, AdmissionKind::index);
        Arc::clone(&self.classes[idx])
    }
}

impl SharedAdmissionController {
    pub fn new(budget: &ContainerMemoryBudget) -> Self {
        let scratch = ScratchPool::new(budget.default_scratch_floor_bytes(), None);
        Self::with_scratch_pool(budget, scratch)
    }

    pub fn with_scratch_pool(budget: &ContainerMemoryBudget, scratch_pool: ScratchPool) -> Self {
        let mut budget = budget.clone();
        // Preserve the NAS safety ceilings even for a caller-supplied budget.
        budget.heavy_slot_permits = 1;
        budget.medium_slot_permits = if budget.constrained_256m {
            1
        } else {
            budget.medium_slot_permits.clamp(1, 2)
        };
        let medium_permits = budget.medium_slot_permits;
        let hls_remux_permits = budget.hls_remux_slot_permits();
        let byte_verify_permits = 2;
        let max_waiters = budget.max_queue_waiters();
        let reserved_waiters = budget.reserved_queue_waiters();
        let child_limit = budget.max_child_processes();
        let mem_limit = budget.max_reserved_memory_bytes();
        let classes = std::array::from_fn(|_| Arc::new(ClassCounters::default()));
        Self {
            inner: Arc::new(SharedAdmissionInner {
                heavy: TierGate::with_queue_bounds(
                    budget.heavy_slot_permits,
                    max_waiters,
                    reserved_waiters,
                ),
                medium: TierGate::with_queue_bounds(medium_permits, max_waiters, reserved_waiters),
                hls_remux_tier: TierGate::with_queue_bounds(
                    hls_remux_permits,
                    max_waiters,
                    reserved_waiters,
                ),
                byte_verify: TierGate::with_queue_bounds(
                    byte_verify_permits,
                    max_waiters,
                    reserved_waiters,
                ),
                monitor: MemoryPressureMonitor::new(budget),
                memory_pool: MemoryReservationPool::new(mem_limit),
                scratch_pool,
                children: Arc::new(ChildProcessTracker::new(child_limit)),
                classes,
                last_pressure: AtomicU8::new(0),
                soft_pressure_events: AtomicU64::new(0),
                hard_pressure_events: AtomicU64::new(0),
                pressure_recoveries: AtomicU64::new(0),
                ffmpeg: Arc::new(Semaphore::new(1)),
                hls_remux: Arc::new(Semaphore::new(hls_remux_permits)),
                overlay_render: Arc::new(Semaphore::new(1)),
                torrent_verify: Arc::new(Semaphore::new(medium_permits)),
                image_decode: Arc::new(Semaphore::new(medium_permits)),
                subtitle_transcode: Arc::new(Semaphore::new(1)),
                disk_probe: Arc::new(Semaphore::new(2)),
                inode_walk: Arc::new(Semaphore::new(1)),
                db_maintenance: Arc::new(Semaphore::new(1)),
                livetv_epg_import: Arc::new(Semaphore::new(1)),
                argon2_kdf: Arc::new(Semaphore::new(1)),
                policy_sync: Arc::new(Semaphore::new(1)),
                byte_verify_background: Arc::new(Semaphore::new(1)),
            }),
        }
    }

    pub fn detect() -> Self {
        Self::new(&ContainerMemoryBudget::detect())
    }

    /// Process-wide shared admission fallback for subsystems created without explicit injection.
    pub fn shared() -> Self {
        SHARED_ADMISSION.get_or_init(Self::detect).clone()
    }

    pub fn memory_budget(&self) -> &ContainerMemoryBudget {
        self.inner.monitor.budget()
    }

    pub fn memory_monitor(&self) -> &MemoryPressureMonitor {
        &self.inner.monitor
    }

    pub fn set_simulated_rss_bytes(&self, rss_bytes: Option<u64>) {
        self.inner.monitor.set_simulated_rss_bytes(rss_bytes);
        let _ = self
            .inner
            .observe_pressure(self.inner.monitor.pressure_level());
    }

    pub fn memory_pool(&self) -> &MemoryReservationPool {
        &self.inner.memory_pool
    }

    pub fn scratch_pool(&self) -> &ScratchPool {
        &self.inner.scratch_pool
    }

    pub fn tracked_child_pids(&self) -> Vec<(u32, String)> {
        self.inner.children.active_list()
    }

    pub fn heavy_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.inner.heavy.slots)
    }

    pub fn medium_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.inner.medium.slots)
    }

    pub fn byte_verify_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.inner.byte_verify.slots)
    }

    pub fn hls_remux_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.inner.hls_remux_tier.slots)
    }

    fn gate(&self, tier: AdmissionTier) -> &TierGate {
        match tier {
            AdmissionTier::Heavy => &self.inner.heavy,
            AdmissionTier::Medium => &self.inner.medium,
            AdmissionTier::HlsRemux => &self.inner.hls_remux_tier,
            AdmissionTier::ByteVerify => &self.inner.byte_verify,
        }
    }

    fn request(&self, kind: Option<AdmissionKind>) -> Request {
        Request {
            priority: kind.map_or(Priority::Transfer, AdmissionKind::priority),
            kind: kind.and_then(|k| self.kind_semaphore(k)),
            queued_at: Instant::now(),
            counters: self.inner.counters_for(kind),
        }
    }

    pub async fn acquire_heavy(&self) -> Result<AdmissionPermit> {
        self.inner
            .heavy
            .acquire(self.request(None), &self.inner)
            .await
    }

    pub async fn acquire_medium(&self) -> Result<AdmissionPermit> {
        self.inner
            .medium
            .acquire(self.request(None), &self.inner)
            .await
    }

    pub async fn acquire(&self, kind: AdmissionKind) -> Result<AdmissionPermit> {
        self.gate(kind.tier())
            .acquire(self.request(Some(kind)), &self.inner)
            .await
    }

    pub fn try_acquire(&self, kind: AdmissionKind) -> Option<AdmissionPermit> {
        let req = self.request(Some(kind));
        let pressure = self
            .inner
            .observe_pressure(self.inner.monitor.pressure_level());
        if should_shed_at_entry(req.priority, pressure) || pressure == MemoryPressureLevel::Hard {
            req.counters.on_pressure_shed();
            return None;
        }
        let gate = self.gate(kind.tier());
        let tier = gate.slots.clone().try_acquire_owned().ok()?;
        gate.grant(&req, tier, pressure)
    }

    pub fn try_acquire_child_permit(&self, label: impl Into<String>) -> Result<ChildProcessPermit> {
        let tracker = &self.inner.children;
        let Ok(sem_permit) = tracker.sem.clone().try_acquire_owned() else {
            tracker.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(MonarrError::RateLimited {
                retry_after_ms: 500,
            });
        };
        tracker.unnamed_permits.fetch_add(1, Ordering::Relaxed);
        Ok(ChildProcessPermit {
            _sem_permit: sem_permit,
            label: label.into(),
            pid: None,
            tracker: Arc::clone(tracker),
        })
    }

    pub async fn acquire_child_permit(
        &self,
        label: impl Into<String>,
        cancel: &CancellationToken,
    ) -> Result<ChildProcessPermit> {
        let tracker = &self.inner.children;
        if cancel.is_cancelled() {
            return Err(MonarrError::Internal("child acquisition cancelled".into()));
        }
        let sem_permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(MonarrError::Internal("child acquisition cancelled".into()));
            }
            res = tracker.sem.clone().acquire_owned() => {
                res.map_err(|_| MonarrError::Internal("child semaphore closed".into()))?
            }
        };
        tracker.unnamed_permits.fetch_add(1, Ordering::Relaxed);
        Ok(ChildProcessPermit {
            _sem_permit: sem_permit,
            label: label.into(),
            pid: None,
            tracker: Arc::clone(tracker),
        })
    }

    pub fn spawn_tracked_command(
        &self,
        mut permit: ChildProcessPermit,
        mut cmd: tokio::process::Command,
    ) -> Result<TrackedChild> {
        cmd.kill_on_drop(true);
        let child = cmd
            .spawn()
            .map_err(|e| MonarrError::Internal(format!("failed to spawn helper child: {e}")))?;
        if let Some(pid) = child.id() {
            permit.bind_pid(pid);
        }
        Ok(TrackedChild {
            child: Some(child),
            permit: Some(permit),
            tracker: Arc::clone(&self.inner.children),
        })
    }

    /// Acquire kernel admission, bounded memory, device-ordered scratch, and optional child slot
    /// in strict canonical order, rolling back earlier guards automatically on error or cancel.
    pub async fn acquire_operation_with_cancel(
        &self,
        spec: OperationResources,
        cancel: &CancellationToken,
    ) -> Result<OperationLease> {
        let class_counters = self.inner.counters_for(Some(spec.kind));
        if cancel.is_cancelled() {
            class_counters.cancellations.fetch_add(1, Ordering::Relaxed);
            return Err(MonarrError::Internal(
                "operation admission cancelled".into(),
            ));
        }
        let admission_permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                class_counters.cancellations.fetch_add(1, Ordering::Relaxed);
                return Err(MonarrError::Internal("operation admission cancelled".into()));
            }
            res = self.acquire(spec.kind) => res?,
        };
        let memory_guard = if spec.memory_bytes > 0 {
            Some(self.inner.memory_pool.try_reserve(spec.memory_bytes)?)
        } else {
            None
        };
        let scratch_guard = if !spec.scratch_targets.is_empty() {
            let refs: Vec<(&std::path::Path, u64)> = spec
                .scratch_targets
                .iter()
                .map(|(p, b)| (p.as_path(), *b))
                .collect();
            Some(self.inner.scratch_pool.reserve_many(&refs)?)
        } else {
            None
        };
        let child_permit = if let Some(label) = spec.child_label {
            match self.acquire_child_permit(label, cancel).await {
                Ok(p) => Some(p),
                Err(e) => {
                    class_counters.cancellations.fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
            }
        } else {
            None
        };
        Ok(OperationLease {
            child_permit,
            scratch_guard,
            memory_guard,
            _admission_permit: admission_permit,
        })
    }

    pub async fn acquire_operation(&self, spec: OperationResources) -> Result<OperationLease> {
        let cancel = CancellationToken::new();
        self.acquire_operation_with_cancel(spec, &cancel).await
    }

    pub fn try_acquire_operation(&self, spec: &OperationResources) -> Result<OperationLease> {
        let counters = self.inner.counters_for(Some(spec.kind));
        let pressure = self
            .inner
            .observe_pressure(self.inner.monitor.pressure_level());
        if should_shed_at_entry(spec.kind.priority(), pressure)
            || pressure == MemoryPressureLevel::Hard
        {
            counters.on_pressure_shed();
            return Err(MonarrError::RateLimited {
                retry_after_ms: 1000,
            });
        }
        let admission_permit = self.try_acquire(spec.kind).ok_or_else(|| {
            counters.on_queue_rejection();
            MonarrError::RateLimited {
                retry_after_ms: 500,
            }
        })?;
        let memory_guard = if spec.memory_bytes > 0 {
            Some(self.inner.memory_pool.try_reserve(spec.memory_bytes)?)
        } else {
            None
        };
        let scratch_guard = if !spec.scratch_targets.is_empty() {
            let refs: Vec<(&std::path::Path, u64)> = spec
                .scratch_targets
                .iter()
                .map(|(p, b)| (p.as_path(), *b))
                .collect();
            Some(self.inner.scratch_pool.reserve_many(&refs)?)
        } else {
            None
        };
        let child_permit = match &spec.child_label {
            Some(label) => Some(self.try_acquire_child_permit(label.clone())?),
            None => None,
        };
        Ok(OperationLease {
            child_permit,
            scratch_guard,
            memory_guard,
            _admission_permit: admission_permit,
        })
    }

    pub async fn acquire_ffmpeg(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::Ffmpeg).await
    }

    pub async fn acquire_hls_remux(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::HlsRemux).await
    }

    pub async fn acquire_offline_transcode(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::OfflineTranscode).await
    }

    pub async fn acquire_overlay_render(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::OverlayRender).await
    }

    pub async fn acquire_torrent_verify(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::TorrentVerify).await
    }

    pub async fn acquire_image_decode(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::ImageDecode).await
    }

    pub async fn acquire_subtitle_transcode(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::SubtitleOcrOrTranscode).await
    }

    pub async fn acquire_disk_probe(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::DiskProbe).await
    }

    pub async fn acquire_livetv_epg_import(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::LiveTvEpgImport).await
    }

    pub async fn acquire_argon2_kdf(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::Argon2Kdf).await
    }

    pub async fn acquire_policy_sync(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::PolicySync).await
    }

    pub fn snapshot(&self) -> AdmissionSnapshot {
        let memory_pressure = self
            .inner
            .observe_pressure(self.inner.monitor.pressure_level());
        let mem_snap = self.inner.memory_pool.snapshot();
        let scratch_snap = self.inner.scratch_pool.snapshot();
        let mut by_class = BTreeMap::new();
        let mut total_waits = 0u64;
        let mut total_rejections = 0u64;
        let mut total_pressure_rejections = 0u64;
        let mut total_cancellations = 0u64;
        let mut total_recoveries = 0u64;

        for kind in AdmissionKind::ALL {
            let snap = self.inner.classes[kind.index()].snapshot();
            total_waits = total_waits.saturating_add(snap.waits);
            total_rejections = total_rejections.saturating_add(snap.rejections);
            total_pressure_rejections =
                total_pressure_rejections.saturating_add(snap.pressure_rejections);
            total_cancellations = total_cancellations.saturating_add(snap.cancellations);
            total_recoveries = total_recoveries.saturating_add(snap.recoveries);
            by_class.insert(kind.as_str().to_string(), snap);
        }
        let unspec = self.inner.classes[UNSPECIFIED_CLASS_IDX].snapshot();
        if unspec.granted > 0 || unspec.waits > 0 || unspec.rejections > 0 || unspec.active > 0 {
            total_waits = total_waits.saturating_add(unspec.waits);
            total_rejections = total_rejections.saturating_add(unspec.rejections);
            total_pressure_rejections =
                total_pressure_rejections.saturating_add(unspec.pressure_rejections);
            total_cancellations = total_cancellations.saturating_add(unspec.cancellations);
            total_recoveries = total_recoveries.saturating_add(unspec.recoveries);
            by_class.insert("unspecified".to_string(), unspec);
        }

        let child_rejections = self.inner.children.rejections.load(Ordering::Relaxed);
        let child_kills = self.inner.children.kills.load(Ordering::Relaxed);
        total_rejections = total_rejections
            .saturating_add(child_rejections)
            .saturating_add(mem_snap.rejections)
            .saturating_add(scratch_snap.rejections);

        AdmissionSnapshot {
            heavy_capacity: self.inner.heavy.capacity,
            medium_capacity: self.inner.medium.capacity,
            hls_remux_capacity: self.inner.hls_remux_tier.capacity,
            byte_verify_capacity: self.inner.byte_verify.capacity,
            memory_pressure,
            heavy_waiting: lock_recover(&self.inner.heavy.pending, "heavy admission queue").len(),
            medium_waiting: lock_recover(&self.inner.medium.pending, "medium admission queue")
                .len(),
            hls_remux_waiting: lock_recover(
                &self.inner.hls_remux_tier.pending,
                "hls_remux admission queue",
            )
            .len(),
            byte_verify_waiting: lock_recover(
                &self.inner.byte_verify.pending,
                "byte_verify admission queue",
            )
            .len(),
            heavy_available: self.inner.heavy.slots.available_permits(),
            medium_available: self.inner.medium.slots.available_permits(),
            hls_remux_available: self.inner.hls_remux_tier.slots.available_permits(),
            byte_verify_available: self.inner.byte_verify.slots.available_permits(),
            ffmpeg_available: self.inner.ffmpeg.available_permits(),
            overlay_render_available: self.inner.overlay_render.available_permits(),
            torrent_verify_available: self.inner.torrent_verify.available_permits(),
            image_decode_available: self.inner.image_decode.available_permits(),
            subtitle_transcode_available: self.inner.subtitle_transcode.available_permits(),
            disk_probe_available: self.inner.disk_probe.available_permits(),
            inode_walk_available: self.inner.inode_walk.available_permits(),
            db_maintenance_available: self.inner.db_maintenance.available_permits(),
            livetv_epg_import_available: self.inner.livetv_epg_import.available_permits(),
            argon2_kdf_available: self.inner.argon2_kdf.available_permits(),
            policy_sync_available: self.inner.policy_sync.available_permits(),
            active_children: self.inner.children.active_count(),
            child_limit: self.inner.children.limit,
            child_rejections,
            child_kills,
            reserved_memory_bytes: mem_snap.reserved_bytes,
            memory_reservation_limit_bytes: mem_snap.limit_bytes,
            memory_rejections: mem_snap.rejections,
            reserved_scratch_bytes: scratch_snap.total_reserved_bytes,
            scratch_rejections: scratch_snap.rejections,
            active_scratch_devices: scratch_snap.active_devices,
            total_waits,
            total_rejections,
            total_pressure_rejections,
            total_cancellations,
            total_recoveries,
            soft_pressure_events: self.inner.soft_pressure_events.load(Ordering::Relaxed),
            hard_pressure_events: self.inner.hard_pressure_events.load(Ordering::Relaxed),
            pressure_recoveries: self.inner.pressure_recoveries.load(Ordering::Relaxed),
            by_class,
        }
    }

    fn kind_semaphore(&self, kind: AdmissionKind) -> Option<Arc<Semaphore>> {
        match kind {
            AdmissionKind::Ffmpeg | AdmissionKind::OfflineTranscode => {
                Some(Arc::clone(&self.inner.ffmpeg))
            }
            AdmissionKind::HlsRemux => Some(Arc::clone(&self.inner.hls_remux)),
            AdmissionKind::OverlayRender => Some(Arc::clone(&self.inner.overlay_render)),
            AdmissionKind::TorrentVerify => Some(Arc::clone(&self.inner.torrent_verify)),
            AdmissionKind::ImageDecode => Some(Arc::clone(&self.inner.image_decode)),
            AdmissionKind::SubtitleOcrOrTranscode => {
                Some(Arc::clone(&self.inner.subtitle_transcode))
            }
            AdmissionKind::DiskProbe => Some(Arc::clone(&self.inner.disk_probe)),
            AdmissionKind::InodeWalk => Some(Arc::clone(&self.inner.inode_walk)),
            AdmissionKind::DbMaintenance => Some(Arc::clone(&self.inner.db_maintenance)),
            AdmissionKind::LiveTvEpgImport => Some(Arc::clone(&self.inner.livetv_epg_import)),
            AdmissionKind::Argon2Kdf => Some(Arc::clone(&self.inner.argon2_kdf)),
            AdmissionKind::PolicySync => Some(Arc::clone(&self.inner.policy_sync)),
            AdmissionKind::Ytdlp | AdmissionKind::UsenetProcessing | AdmissionKind::ByteVerify => {
                None
            }
        }
    }
}

/// Drop-safe leaf-tier lease holding a `1 MiB` memory reservation and `ByteVerify` slot.
#[derive(Debug)]
struct ByteVerifyLease {
    _memory_guard: MemoryReservationGuard,
    _admission_permit: AdmissionPermit,
}

impl Default for SharedAdmissionController {
    fn default() -> Self {
        Self::detect()
    }
}

#[async_trait]
impl ByteVerificationAdmission for SharedAdmissionController {
    async fn acquire_byte_verify(&self, interactive: bool) -> Result<ByteVerifyPermit> {
        let (priority, wait_timeout) = if interactive {
            (Priority::Interactive, Duration::from_secs(60))
        } else {
            (Priority::Background, Duration::from_secs(15))
        };
        let mut req = self.request(Some(AdmissionKind::ByteVerify));
        req.priority = priority;
        if !interactive {
            // Cap background byte verification at 1 slot so interactive/import
            // verification always retains dedicated headroom on the 2-slot tier.
            req.kind = Some(Arc::clone(&self.inner.byte_verify_background));
        }
        let admission_permit = tokio::time::timeout(
            wait_timeout,
            self.inner.byte_verify.acquire(req, &self.inner),
        )
        .await
        .map_err(|_| MonarrError::Policy("byte verification capacity exhausted".into()))??;
        let memory_guard = self
            .inner
            .memory_pool
            .try_reserve(BYTE_VERIFY_BUFFER_BYTES)?;
        Ok(Box::new(ByteVerifyLease {
            _memory_guard: memory_guard,
            _admission_permit: admission_permit,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MIB;

    #[tokio::test]
    async fn mixed_saturation_preserves_active_work_and_drains_by_age_and_priority() {
        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            256 * MIB,
        )));
        let active = ctrl.try_acquire(AdmissionKind::OfflineTranscode).unwrap();
        let disk = ctrl.try_acquire(AdmissionKind::DiskProbe).unwrap();
        // Age a conversion to playback rank without sleeping. The active
        // encode still owns FFmpeg, so a repair can queue for the heavy slot.
        let mut old = ctrl.request(Some(AdmissionKind::OfflineTranscode));
        old.queued_at -= Duration::from_secs(5 * AGE_SECONDS);
        let mut aged = Box::pin(ctrl.inner.heavy.acquire(old, &ctrl.inner));
        let mut repair = Box::pin(ctrl.acquire(AdmissionKind::UsenetProcessing));
        let mut fresh = Box::pin(ctrl.acquire(AdmissionKind::Ytdlp));
        let mut playback = Box::pin(ctrl.acquire_ffmpeg());
        let mut scan = Box::pin(ctrl.acquire(AdmissionKind::InodeWalk));
        let mut tracker = Box::pin(ctrl.acquire_torrent_verify());
        tokio::select! {
            biased;
            _ = &mut aged => panic!("preempted active conversion"),
            _ = &mut repair => panic!("repair exceeded heavy ceiling"),
            _ = &mut fresh => panic!("transfer exceeded heavy ceiling"),
            _ = &mut playback => panic!("playback preempted active conversion"),
            _ = &mut scan => panic!("scan exceeded medium ceiling"),
            _ = &mut tracker => panic!("verification preempted disk probe"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(ctrl.snapshot().heavy_waiting, 4);
        drop(repair);
        assert_eq!(ctrl.snapshot().heavy_waiting, 3);
        assert_eq!(ctrl.snapshot().medium_waiting, 2);

        drop(disk);
        let verifying = tokio::select! {
            biased;
            _ = &mut scan => panic!("scan preceded tracker obligation"),
            p = &mut tracker => p.unwrap(),
            _ = std::future::ready(()) => panic!("tracker blocked by unrelated heavy work"),
        };
        assert_eq!(ctrl.snapshot().ffmpeg_available, 0);
        assert_eq!(ctrl.snapshot().heavy_available, 0);
        drop(active);
        let encoding = tokio::select! {
            biased;
            _ = &mut fresh => panic!("new transfer overtook aged work"),
            _ = &mut playback => panic!("new playback overtook an aged equal-rank request"),
            p = &mut aged => p.unwrap(),
            _ = std::future::ready(()) => panic!("cancelled repair stranded the queue"),
        };
        drop(encoding);
        let playing = tokio::select! {
            biased;
            _ = &mut fresh => panic!("transfer preceded playback"),
            p = &mut playback => p.unwrap(),
            _ = std::future::ready(()) => panic!("playback blocked"),
        };
        drop((playing, verifying));
        assert!(ctrl.try_acquire(AdmissionKind::OfflineTranscode).is_none());
        tokio::select! {
            biased;
            result = async { tokio::try_join!(fresh, scan) } => drop(result.unwrap()),
            _ = std::future::ready(()) => panic!("remaining work did not drain"),
        }
        let done = ctrl.snapshot();
        assert_eq!((done.heavy_waiting, done.medium_waiting), (0, 0));
        assert_eq!((done.heavy_available, done.medium_available), (1, 1));
        assert_eq!(
            (
                done.ffmpeg_available,
                done.torrent_verify_available,
                done.inode_walk_available
            ),
            (1, 1, 1)
        );
    }

    #[tokio::test]
    async fn playback_passes_queued_transfers_and_cancellation_frees_the_queue() {
        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * MIB,
        )));
        let held = ctrl.acquire(AdmissionKind::UsenetProcessing).await.unwrap();
        let mut conversion = Box::pin(ctrl.acquire_offline_transcode());
        let mut subtitle = Box::pin(ctrl.acquire_subtitle_transcode());
        let mut transfer = Box::pin(ctrl.acquire(AdmissionKind::Ytdlp));
        let mut playback = Box::pin(ctrl.acquire_ffmpeg());
        // Poll just once in reverse priority order without introducing sleeps.
        tokio::select! {
            biased;
            _ = &mut conversion => panic!("occupied heavy tier"),
            _ = &mut subtitle => panic!("occupied heavy tier"),
            _ = &mut transfer => panic!("occupied heavy tier"),
            _ = &mut playback => panic!("occupied heavy tier"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(ctrl.snapshot().heavy_waiting, 4);
        drop(transfer);
        assert_eq!(ctrl.snapshot().heavy_waiting, 3);
        drop(held);
        assert!(ctrl.try_acquire(AdmissionKind::Ytdlp).is_none());
        let playing = tokio::select! {
            biased;
            _ = &mut conversion => panic!("offline conversion preceded playback"),
            _ = &mut subtitle => panic!("background subtitle preceded playback"),
            result = &mut playback => result.unwrap(),
            _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("playback starved"),
        };
        drop(playing);
        let permit = tokio::select! {
            biased;
            _ = &mut conversion => panic!("offline conversion preceded subtitle work"),
            result = &mut subtitle => result.unwrap(),
            _ = tokio::time::sleep(Duration::from_secs(1)) => panic!("subtitle work starved"),
        };
        drop(permit);
        let encoding = tokio::time::timeout(Duration::from_secs(1), conversion)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ctrl.snapshot().ffmpeg_available, 0);
        assert!(ctrl.try_acquire(AdmissionKind::Ffmpeg).is_none());
        drop(encoding);
        assert_eq!(ctrl.snapshot().ffmpeg_available, 1);
        assert_eq!(ctrl.snapshot().heavy_waiting, 0);
        assert_eq!(ctrl.snapshot().heavy_available, 1);
    }

    #[test]
    fn queue_reserves_capacity_and_ages_background_work() {
        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(None));
        let gate = &ctrl.inner.medium;
        let tickets: Vec<_> = (0..(MAX_WAITERS - RESERVED_WAITERS))
            .map(|_| {
                gate.register(ctrl.request(Some(AdmissionKind::DbMaintenance)))
                    .unwrap()
            })
            .collect();
        assert!(matches!(
            gate.register(ctrl.request(Some(AdmissionKind::InodeWalk))),
            Err(MonarrError::RateLimited { .. })
        ));
        let tracker = gate
            .register(ctrl.request(Some(AdmissionKind::PolicySync)))
            .unwrap();
        assert!(gate.selected(&tracker));
        let later = Instant::now() + Duration::from_secs(5 * AGE_SECONDS);
        let pending = gate.pending.lock().unwrap();
        let next = TierGate::next(&pending, later).unwrap();
        assert!(Arc::ptr_eq(next, &tickets[0].request));
    }

    #[test]
    fn pressure_limits_new_jobs_and_normal_capacity_recovers() {
        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(None));
        let gate = &ctrl.inner.medium;
        let request = ctrl.request(Some(AdmissionKind::DbMaintenance));
        let grant = |pressure| {
            let tier = gate.slots.clone().try_acquire_owned().ok()?;
            gate.grant(&request, tier, pressure)
        };
        assert!(grant(MemoryPressureLevel::Hard).is_none());
        let active = grant(MemoryPressureLevel::Soft).unwrap();
        assert_eq!(gate.slots.available_permits(), 0);
        drop(active);
        let recovered = grant(MemoryPressureLevel::Normal).unwrap();
        assert_eq!(gate.slots.available_permits(), 1);
        drop(recovered);
        assert_eq!(gate.slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn two_tier_admission_enforces_256m_mutual_exclusion() {
        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            256 * MIB,
        )));
        let snap0 = ctrl.snapshot();
        assert_eq!(snap0.heavy_available, 1);
        assert_eq!(snap0.medium_available, 1);

        let p_heavy = ctrl.try_acquire(AdmissionKind::Ffmpeg).unwrap();
        assert!(ctrl.try_acquire(AdmissionKind::Ytdlp).is_none());

        let p_med = ctrl.try_acquire(AdmissionKind::OverlayRender).unwrap();
        assert!(ctrl.try_acquire(AdmissionKind::TorrentVerify).is_none());

        drop(p_heavy);
        drop(p_med);
        assert!(ctrl.try_acquire(AdmissionKind::TorrentVerify).is_some());

        // LiveTvEpgImport uses MediumSlot and is mutually exclusive with Argon2Kdf & OverlayRender.
        let p_epg = ctrl.try_acquire(AdmissionKind::LiveTvEpgImport).unwrap();
        assert!(ctrl.try_acquire(AdmissionKind::Argon2Kdf).is_none());
        assert!(ctrl.try_acquire(AdmissionKind::OverlayRender).is_none());
        drop(p_epg);
        assert!(ctrl.try_acquire(AdmissionKind::Argon2Kdf).is_some());
    }

    struct TempScratchDir(PathBuf);
    impl Drop for TempScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_temp_dir(tag: &str) -> TempScratchDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "monarr-adm-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        TempScratchDir(p)
    }

    fn assert_all_released(ctrl: &SharedAdmissionController) {
        let s = ctrl.snapshot();
        assert_eq!(s.heavy_waiting, 0, "heavy_waiting leaked");
        assert_eq!(s.medium_waiting, 0, "medium_waiting leaked");
        assert_eq!(s.byte_verify_waiting, 0, "byte_verify_waiting leaked");
        assert_eq!(
            s.heavy_available, s.heavy_capacity,
            "heavy_available leaked"
        );
        assert_eq!(
            s.medium_available, s.medium_capacity,
            "medium_available leaked"
        );
        assert_eq!(
            s.hls_remux_available, s.hls_remux_capacity,
            "hls_remux_available leaked"
        );
        assert_eq!(
            s.byte_verify_available, s.byte_verify_capacity,
            "byte_verify_available leaked"
        );
        assert_eq!(s.ffmpeg_available, 1, "ffmpeg_available leaked");
        assert_eq!(s.argon2_kdf_available, 1, "argon2_kdf_available leaked");
        assert_eq!(s.policy_sync_available, 1, "policy_sync_available leaked");
        assert_eq!(
            s.torrent_verify_available, s.medium_capacity,
            "torrent_verify_available leaked"
        );
        assert_eq!(s.active_children, 0, "active_children leaked");
        assert!(
            ctrl.tracked_child_pids().is_empty(),
            "orphaned tracked child PIDs remain: {:?}",
            ctrl.tracked_child_pids()
        );
        assert_eq!(s.reserved_memory_bytes, 0, "reserved_memory_bytes leaked");
        assert_eq!(s.reserved_scratch_bytes, 0, "reserved_scratch_bytes leaked");
        assert_eq!(s.active_scratch_devices, 0, "active_scratch_devices leaked");
        for (class_name, class_snap) in &s.by_class {
            assert_eq!(class_snap.active, 0, "{class_name} still active");
            assert_eq!(class_snap.waiting, 0, "{class_name} still waiting");
        }
    }

    async fn run_w05_profile_stress(budget: ContainerMemoryBudget) {
        use tokio::sync::Notify;

        let dir = make_temp_dir(if budget.constrained_256m {
            "256m"
        } else {
            "install"
        });
        let staging_a = dir.0.join("staging_a");
        let staging_b = dir.0.join("staging_b");
        std::fs::create_dir_all(&staging_a).unwrap();
        std::fs::create_dir_all(&staging_b).unwrap();

        let scratch = ScratchPool::new(0, Some(256 * MIB));
        let ctrl = SharedAdmissionController::with_scratch_pool(&budget, scratch);
        let max_medium = budget.medium_slot_permits.max(1);
        let max_children = budget.max_child_processes();

        // Phase 1: Overlap password checks (Argon2Kdf), cross-seed verification (TorrentVerify),
        // policy sync (PolicySync), and queued background work while tracking concurrency & deadlines.
        let bg_blocker = ctrl.acquire(AdmissionKind::DbMaintenance).await.unwrap();
        let kdf_active = Arc::new(AtomicU64::new(0));
        let kdf_peak = Arc::new(AtomicU64::new(0));
        let med_active = Arc::new(AtomicU64::new(0));
        let med_peak = Arc::new(AtomicU64::new(0));

        let kdf_task = {
            let ctrl = ctrl.clone();
            let kdf_active = Arc::clone(&kdf_active);
            let kdf_peak = Arc::clone(&kdf_peak);
            let med_active = Arc::clone(&med_active);
            let med_peak = Arc::clone(&med_peak);
            tokio::spawn(async move {
                let _lease = ctrl
                    .acquire_operation(
                        OperationResources::new(AdmissionKind::Argon2Kdf)
                            .with_memory_bytes(19 * MIB),
                    )
                    .await
                    .unwrap();
                let cur_kdf = kdf_active.fetch_add(1, Ordering::SeqCst) + 1;
                kdf_peak.fetch_max(cur_kdf, Ordering::SeqCst);
                let cur_med = med_active.fetch_add(1, Ordering::SeqCst) + 1;
                med_peak.fetch_max(cur_med, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                kdf_active.fetch_sub(1, Ordering::SeqCst);
                med_active.fetch_sub(1, Ordering::SeqCst);
            })
        };
        let kdf2_task = {
            let ctrl = ctrl.clone();
            let kdf_active = Arc::clone(&kdf_active);
            let kdf_peak = Arc::clone(&kdf_peak);
            let med_active = Arc::clone(&med_active);
            let med_peak = Arc::clone(&med_peak);
            tokio::spawn(async move {
                let _lease = ctrl
                    .acquire_operation(
                        OperationResources::new(AdmissionKind::Argon2Kdf)
                            .with_memory_bytes(19 * MIB),
                    )
                    .await
                    .unwrap();
                let cur_kdf = kdf_active.fetch_add(1, Ordering::SeqCst) + 1;
                kdf_peak.fetch_max(cur_kdf, Ordering::SeqCst);
                let cur_med = med_active.fetch_add(1, Ordering::SeqCst) + 1;
                med_peak.fetch_max(cur_med, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                kdf_active.fetch_sub(1, Ordering::SeqCst);
                med_active.fetch_sub(1, Ordering::SeqCst);
            })
        };
        let verify_task = {
            let ctrl = ctrl.clone();
            let staging_a = staging_a.clone();
            let med_active = Arc::clone(&med_active);
            let med_peak = Arc::clone(&med_peak);
            tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_secs(2);
                let _lease = ctrl
                    .acquire_operation(
                        OperationResources::new(AdmissionKind::TorrentVerify)
                            .with_memory_bytes(16 * MIB)
                            .with_scratch(&staging_a, 32 * MIB),
                    )
                    .await
                    .unwrap();
                assert!(Instant::now() <= deadline, "tracker verify deadline missed");
                let cur_med = med_active.fetch_add(1, Ordering::SeqCst) + 1;
                med_peak.fetch_max(cur_med, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                med_active.fetch_sub(1, Ordering::SeqCst);
            })
        };
        let sync_task = {
            let ctrl = ctrl.clone();
            let med_active = Arc::clone(&med_active);
            let med_peak = Arc::clone(&med_peak);
            tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_secs(2);
                let _lease = ctrl
                    .acquire_operation(
                        OperationResources::new(AdmissionKind::PolicySync)
                            .with_memory_bytes(8 * MIB),
                    )
                    .await
                    .unwrap();
                assert!(Instant::now() <= deadline, "policy sync deadline missed");
                let cur_med = med_active.fetch_add(1, Ordering::SeqCst) + 1;
                med_peak.fetch_max(cur_med, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(15)).await;
                med_active.fetch_sub(1, Ordering::SeqCst);
            })
        };

        // Yield briefly so waiters register and waits counter advances cleanly.
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(bg_blocker);
        tokio::try_join!(kdf_task, kdf2_task, verify_task, sync_task).unwrap();
        assert_eq!(
            kdf_peak.load(Ordering::SeqCst),
            1,
            "Argon2id must always serialize at most 1 concurrent KDF"
        );
        assert!(
            med_peak.load(Ordering::SeqCst) as usize <= max_medium,
            "Medium concurrency {} exceeded budget {}",
            med_peak.load(Ordering::SeqCst),
            max_medium
        );

        // Phase 2: Overlap HLS playback, recording, PAR2 repair, and offline FFmpeg simulation
        // with real child helper processes, waiting cancellation, active child kill + restart.
        let offline_done = Arc::new(AtomicU64::new(0));
        let hls_blocker = ctrl
            .acquire_operation(
                OperationResources::new(AdmissionKind::Ffmpeg)
                    .with_memory_bytes(32 * MIB)
                    .with_scratch(&staging_a, 16 * MIB)
                    .with_child_process("hls-live"),
            )
            .await
            .unwrap();

        // Queued waiting offline FFmpeg job, later cancelled while waiting.
        let waiting_cancel = CancellationToken::new();
        let waiting_cancel_task = {
            let ctrl = ctrl.clone();
            let cancel = waiting_cancel.clone();
            tokio::spawn(async move {
                ctrl.acquire_operation_with_cancel(
                    OperationResources::new(AdmissionKind::OfflineTranscode)
                        .with_memory_bytes(36 * MIB),
                    &cancel,
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            while ctrl.snapshot().heavy_waiting == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        waiting_cancel.cancel();
        assert!(waiting_cancel_task.await.unwrap().is_err());

        // Now launch recording + PAR2 + offline FFmpeg simulation sequentially gated behind Heavy,
        // overlapping child processes, and simulate kill + restart on the PAR2 child helper.
        drop(hls_blocker);

        let par2_started = Arc::new(Notify::new());
        let par2_cancel = CancellationToken::new();
        let par2_resumable_queue = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        let par2_task = {
            let ctrl = ctrl.clone();
            let staging_a = staging_a.clone();
            let staging_b = staging_b.clone();
            let par2_started = Arc::clone(&par2_started);
            let par2_cancel = par2_cancel.clone();
            let resumable = Arc::clone(&par2_resumable_queue);
            tokio::spawn(async move {
                let mut lease = ctrl
                    .acquire_operation_with_cancel(
                        OperationResources::new(AdmissionKind::UsenetProcessing)
                            .with_memory_bytes(32 * MIB)
                            .with_scratch(&staging_a, 32 * MIB)
                            .with_scratch(&staging_b, 16 * MIB)
                            .with_child_process("par2-repair"),
                        &par2_cancel,
                    )
                    .await
                    .unwrap();
                let child_permit = lease.take_child_permit().unwrap();
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", "sleep 10"]);
                let mut child = ctrl.spawn_tracked_command(child_permit, cmd).unwrap();
                let pid = child.id().expect("spawned child must have pid");
                assert!(!ctrl.tracked_child_pids().is_empty());
                assert!(ctrl.snapshot().active_children <= max_children);
                par2_started.notify_one();

                let res = child
                    .wait_with_cancel_and_timeout(Duration::from_secs(5), &par2_cancel)
                    .await;
                assert!(res.is_err(), "cancelled child must report termination");
                // Re-enqueue accepted resumable job before releasing lease.
                lock_recover(&resumable, "resumable queue").push("par2-job-1");
                drop(lease);
                pid
            })
        };

        par2_started.notified().await;
        // Concurrent DVR recording playback permit queues cleanly behind active PAR2 and completes.
        let dvr_task = {
            let ctrl = ctrl.clone();
            tokio::spawn(async move {
                let t0 = Instant::now();
                let mut lease = ctrl
                    .acquire_operation(
                        OperationResources::new(AdmissionKind::Ffmpeg)
                            .with_memory_bytes(32 * MIB)
                            .with_scratch(&staging_b, 16 * MIB)
                            .with_child_process("dvr-remux"),
                    )
                    .await
                    .unwrap();
                let child_permit = lease.take_child_permit().unwrap();
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-c", "true"]);
                let mut child = ctrl.spawn_tracked_command(child_permit, cmd).unwrap();
                let status = child.wait().await.unwrap();
                assert!(status.success());
                assert!(
                    t0.elapsed() < Duration::from_secs(2),
                    "DVR/playback exceeded deadline"
                );
            })
        };

        // Trigger active PAR2 child kill!
        par2_cancel.cancel();
        let killed_pid = par2_task.await.unwrap();
        assert!(
            !ctrl
                .tracked_child_pids()
                .iter()
                .any(|(pid, _)| *pid == killed_pid),
            "killed child PID {killed_pid} must be reaped and removed"
        );
        dvr_task.await.unwrap();

        // Phase 3: Restart the killed resumable PAR2 job, plus offline FFmpeg under pressure!
        let restarted = lock_recover(&par2_resumable_queue, "resumable queue")
            .pop()
            .expect("killed resumable PAR2 job must not be lost");
        assert_eq!(restarted, "par2-job-1");
        let restart_lease = ctrl
            .acquire_operation(
                OperationResources::new(AdmissionKind::UsenetProcessing)
                    .with_memory_bytes(24 * MIB)
                    .with_scratch(&staging_a, 16 * MIB),
            )
            .await
            .unwrap();
        drop(restart_lease);

        // Push Soft pressure: new background OfflineTranscode must be shed while preserving resumable queue.
        ctrl.set_simulated_rss_bytes(Some(budget.soft_rss_bytes + 1024));
        let shed_offline = ctrl.acquire_offline_transcode().await;
        assert!(matches!(shed_offline, Err(MonarrError::RateLimited { .. })));

        // Interactive & Playback stay protected under Soft pressure!
        let live_ok = ctrl.acquire_ffmpeg().await.unwrap();
        drop(live_ok);
        let auth_ok = ctrl.acquire_argon2_kdf().await.unwrap();
        drop(auth_ok);

        // Escalate to Hard pressure briefly, then recover to Normal and complete OfflineTranscode.
        ctrl.set_simulated_rss_bytes(Some(budget.hard_rss_bytes + 1024));
        assert!(matches!(
            ctrl.acquire(AdmissionKind::DbMaintenance).await,
            Err(MonarrError::RateLimited { .. })
        ));
        ctrl.set_simulated_rss_bytes(Some(16 * MIB));
        let resumed_offline = ctrl.acquire_offline_transcode().await.unwrap();
        offline_done.fetch_add(1, Ordering::SeqCst);
        drop(resumed_offline);
        assert_eq!(offline_done.load(Ordering::SeqCst), 1);

        let snap = ctrl.snapshot();
        assert!(snap.total_waits >= 1, "expected recorded waits");
        assert!(
            snap.total_rejections >= 2,
            "expected pressure shedding rejections"
        );
        assert!(snap.total_pressure_rejections >= 2);
        assert!(
            snap.total_cancellations >= 1,
            "expected queued cancellation count"
        );
        assert!(snap.child_kills >= 1, "expected killed child count");
        assert!(snap.soft_pressure_events >= 1);
        assert!(snap.hard_pressure_events >= 1);
        assert!(snap.pressure_recoveries >= 1);
        assert!(snap.total_recoveries >= 1);
        assert!(
            snap.by_class["offline_transcode"].recoveries >= 1,
            "expected offline_transcode recovery after pressure shed"
        );
        assert_all_released(&ctrl);
    }

    #[tokio::test]
    async fn w05_profile_256m_bounds_overlap_cancellation_kill_and_pressure_recovery() {
        run_w05_profile_stress(ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB))).await;
    }

    #[tokio::test]
    async fn w05_profile_installation_bounds_overlap_cancellation_kill_and_pressure_recovery() {
        run_w05_profile_stress(ContainerMemoryBudget::from_cgroup_limit(Some(2048 * MIB))).await;
    }

    #[tokio::test]
    async fn w05_queue_bounds_protect_playback_and_tracker_work_on_both_profiles() {
        for budget in [
            ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB)),
            ContainerMemoryBudget::from_cgroup_limit(Some(2048 * MIB)),
        ] {
            let ctrl = SharedAdmissionController::new(&budget);
            let non_reserved_cap = budget.max_queue_waiters() - budget.reserved_queue_waiters();
            let gate = &ctrl.inner.medium;
            let tickets: Vec<_> = (0..non_reserved_cap)
                .map(|_| {
                    gate.register(ctrl.request(Some(AdmissionKind::DbMaintenance)))
                        .unwrap()
                })
                .collect();
            assert!(matches!(
                gate.register(ctrl.request(Some(AdmissionKind::InodeWalk))),
                Err(MonarrError::RateLimited { .. })
            ));
            let tracker_ticket = gate
                .register(ctrl.request(Some(AdmissionKind::TorrentVerify)))
                .unwrap();
            assert!(gate.selected(&tracker_ticket));
            drop(tracker_ticket);
            drop(tickets);
            assert!(ctrl.snapshot().by_class["inode_walk"].rejections >= 1);
            assert_all_released(&ctrl);
        }
    }

    #[tokio::test]
    async fn w05_byte_verification_admission_prioritizes_interactive_and_fails_closed_under_saturation(
    ) {
        for budget in [
            ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB)),
            ContainerMemoryBudget::from_cgroup_limit(Some(2048 * MIB)),
        ] {
            let ctrl = SharedAdmissionController::new(&budget);
            let gate: &dyn ByteVerificationAdmission = &ctrl;

            // Normal pressure allows concurrent interactive & background verification and reserves
            // 1 MiB per worker cleanly, while capping background at 1 slot so interactive retains headroom.
            assert_eq!(BYTE_VERIFY_BUFFER_BYTES, 1024 * 1024);
            assert_eq!(ctrl.snapshot().byte_verify_capacity, 2);
            let background = gate.acquire_byte_verify(false).await.unwrap();
            let mut second_bg = Box::pin(gate.acquire_byte_verify(false));
            tokio::select! {
                biased;
                _ = &mut second_bg => panic!("second background byte_verify exceeded 1-slot background cap"),
                _ = std::future::ready(()) => {}
            }
            let interactive = gate.acquire_byte_verify(true).await.unwrap();
            drop(second_bg);
            let snap = ctrl.snapshot();
            assert_eq!(snap.byte_verify_available, snap.byte_verify_capacity - 2);
            assert_eq!(snap.reserved_memory_bytes, 2 * BYTE_VERIFY_BUFFER_BYTES);
            assert_eq!(snap.by_class["byte_verify"].active, 2);
            drop(background);
            drop(interactive);
            assert_all_released(&ctrl);

            // Deadlock freedom under Heavy -> Medium -> ByteVerify ordering even on 256 MiB mutual exclusion.
            let heavy_hold = ctrl.acquire(AdmissionKind::OfflineTranscode).await.unwrap();
            let medium_hold = ctrl.acquire(AdmissionKind::InodeWalk).await.unwrap();
            if budget.constrained_256m {
                assert!(ctrl.try_acquire(AdmissionKind::DiskProbe).is_none());
            }
            let bv_while_busy_i = gate.acquire_byte_verify(true).await.unwrap();
            let bv_while_busy_b = gate.acquire_byte_verify(false).await.unwrap();
            drop(bv_while_busy_b);
            drop(bv_while_busy_i);
            drop(medium_hold);
            drop(heavy_hold);
            assert_all_released(&ctrl);

            // Soft pressure sheds background verification while keeping interactive protected (serialized).
            ctrl.set_simulated_rss_bytes(Some(budget.soft_rss_bytes + 1024));
            assert!(matches!(
                gate.acquire_byte_verify(false).await,
                Err(MonarrError::RateLimited { .. })
            ));
            let interactive_under_soft = gate.acquire_byte_verify(true).await.unwrap();
            drop(interactive_under_soft);

            // Hard pressure fails closed on both background and interactive verification.
            ctrl.set_simulated_rss_bytes(Some(budget.hard_rss_bytes + 1024));
            assert!(matches!(
                gate.acquire_byte_verify(false).await,
                Err(MonarrError::RateLimited { .. })
            ));
            assert!(matches!(
                gate.acquire_byte_verify(true).await,
                Err(MonarrError::RateLimited { .. })
            ));

            // Queue saturation on dedicated byte_verify tier rejects background while preserving
            // reserved waiters for interactive work until the full queue fills.
            ctrl.set_simulated_rss_bytes(Some(16 * MIB));
            let held_slots = ctrl.snapshot().byte_verify_capacity;
            let mut active_permits = Vec::with_capacity(held_slots);
            for _ in 0..held_slots {
                active_permits.push(gate.acquire_byte_verify(true).await.unwrap());
            }
            assert_eq!(ctrl.snapshot().byte_verify_available, 0);
            assert_eq!(
                ctrl.snapshot().reserved_memory_bytes,
                (held_slots as u64) * BYTE_VERIFY_BUFFER_BYTES
            );

            let non_reserved_cap = budget.max_queue_waiters() - budget.reserved_queue_waiters();
            let reserved_cap = budget.reserved_queue_waiters();
            let mut non_reserved_tickets = Vec::with_capacity(non_reserved_cap);
            for _ in 0..non_reserved_cap {
                non_reserved_tickets.push(
                    ctrl.inner
                        .byte_verify
                        .register(ctrl.request(Some(AdmissionKind::ByteVerify)))
                        .unwrap(),
                );
            }
            assert!(matches!(
                gate.acquire_byte_verify(false).await,
                Err(MonarrError::RateLimited { .. })
            ));
            let mut reserved_tickets = Vec::with_capacity(reserved_cap);
            for _ in 0..reserved_cap {
                let mut req = ctrl.request(Some(AdmissionKind::ByteVerify));
                req.priority = Priority::Interactive;
                reserved_tickets.push(ctrl.inner.byte_verify.register(req).unwrap());
            }
            assert!(matches!(
                gate.acquire_byte_verify(true).await,
                Err(MonarrError::RateLimited { .. })
            ));
            drop(active_permits);
            assert!(ctrl.inner.byte_verify.selected(&reserved_tickets[0]));
            drop(reserved_tickets);
            drop(non_reserved_tickets);
            assert_all_released(&ctrl);

            // Memory-pool exhaustion fails closed without leaking the byte_verify slot.
            let limit = ctrl.snapshot().memory_reservation_limit_bytes;
            let mem_blocker = ctrl
                .memory_pool()
                .try_reserve(limit - BYTE_VERIFY_BUFFER_BYTES / 2)
                .unwrap();
            assert!(matches!(
                gate.acquire_byte_verify(true).await,
                Err(MonarrError::RateLimited { .. })
            ));
            drop(mem_blocker);
            assert_all_released(&ctrl);
        }
    }

    #[tokio::test]
    async fn cds05_tier_gate_notified_enabled_before_wait_never_loses_wakeup() {
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(2048 * MIB));
        let ctrl = Arc::new(SharedAdmissionController::new(&budget));
        let gate = &ctrl.inner.heavy;

        // Deterministic regression for Notify::notified() enabling before checking state:
        let notify = Arc::new(Notify::new());
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        notify.notify_waiters();
        tokio::time::timeout(Duration::from_millis(50), notified)
            .await
            .expect("enabled Notified future must observe notify_waiters fired before first poll");

        // Concurrent stress across many acquire/release cycles on a 1-slot gate.
        let held = ctrl.acquire(AdmissionKind::Ffmpeg).await.unwrap();
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let c = Arc::clone(&ctrl);
            tasks.push(tokio::spawn(async move {
                let p = c.acquire(AdmissionKind::Ffmpeg).await.unwrap();
                tokio::task::yield_now().await;
                drop(p);
            }));
        }
        tokio::task::yield_now().await;
        drop(held);
        let joined = tokio::time::timeout(Duration::from_secs(5), async {
            for t in tasks {
                t.await.unwrap();
            }
        })
        .await;
        assert!(joined.is_ok(), "TierGate::acquire lost a wakeup and hung");
        assert_eq!(gate.pending.lock().unwrap().len(), 0);
        assert_all_released(&ctrl);
    }

    #[tokio::test]
    async fn hls_remux_decoupled_from_ffmpeg_heavy_slot_with_bounded_concurrency() {
        for (limit, expected_cap) in [(Some(256 * MIB), 2usize), (Some(1024 * MIB), 4usize)] {
            let budget = ContainerMemoryBudget::from_cgroup_limit(limit);
            assert_eq!(budget.hls_remux_slot_permits(), expected_cap);
            let ctrl = SharedAdmissionController::new(&budget);

            // Occupy the 1-permit Heavy/Ffmpeg slot (simulating a CPU video transcode or background job).
            let heavy_ffmpeg = ctrl.acquire_ffmpeg().await.unwrap();
            assert_eq!(ctrl.snapshot().ffmpeg_available, 0);
            assert_eq!(ctrl.snapshot().heavy_available, 0);

            // Multiple concurrent 0%-CPU HlsRemux streams proceed immediately without stalling behind Ffmpeg.
            let mut remux_permits = Vec::with_capacity(expected_cap);
            for _ in 0..expected_cap {
                let p = tokio::time::timeout(Duration::from_millis(50), ctrl.acquire_hls_remux())
                    .await
                    .expect("HlsRemux must not block behind Ffmpeg")
                    .unwrap();
                remux_permits.push(p);
            }
            assert_eq!(ctrl.snapshot().hls_remux_available, 0);
            assert_eq!(ctrl.snapshot().by_class["hls_remux"].active, expected_cap);
            assert!(ctrl.try_acquire(AdmissionKind::HlsRemux).is_none());

            drop(remux_permits);
            drop(heavy_ffmpeg);
            assert_all_released(&ctrl);
        }
    }
}
