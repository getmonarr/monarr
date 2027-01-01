use monarr_db::WatchProgressRow;
use monarr_kernel::admission::{AdmissionPermit, SharedAdmissionController};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::process::{Child, Command};

/// Default maximum number of concurrent active HLS transcode sessions.
pub const DEFAULT_MAX_HLS_SESSIONS: usize = 2;

/// Default idle timeout before an HLS session is reaped and its producer stopped.
pub const DEFAULT_HLS_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Default per-session HLS directory disk cap (`128 MiB`).
pub const DEFAULT_MAX_HLS_SESSION_BYTES: u64 = 128 * 1024 * 1024;

/// Conservative per-session HLS disk cap (`64 MiB`) for constrained NAS targets.
pub const DEFAULT_NAS_MAX_HLS_SESSION_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum time an in-flight seek session may stay in `seeking = true` before defense-in-depth expiry.
const SEEK_MAX_DURATION: Duration = Duration::from_secs(30);

/// Return the recommended per-session HLS disk budget given an optional container memory limit.
pub const fn recommended_hls_session_bytes(memory_budget_bytes: Option<u64>) -> u64 {
    match memory_budget_bytes {
        Some(limit) if limit <= 512 * 1024 * 1024 => DEFAULT_NAS_MAX_HLS_SESSION_BYTES,
        _ => DEFAULT_MAX_HLS_SESSION_BYTES,
    }
}

static ACTIVE_HLS_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
// Managers can share a base directory during a config reload. Session names
// contain the process ID, so the sequence must also be process-wide.
static NEXT_HLS_ID: AtomicU64 = AtomicU64::new(1);

fn active_hls_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    ACTIVE_HLS_DIRS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn register_active_dir(dir: &Path) {
    if let Ok(mut g) = active_hls_dirs().lock() {
        g.insert(dir.to_path_buf());
    }
}

fn unregister_active_dir(dir: &Path) {
    if let Ok(mut g) = active_hls_dirs().lock() {
        g.remove(dir);
    }
}

struct ActiveDirGuard {
    dir: PathBuf,
    armed: bool,
}

impl ActiveDirGuard {
    fn new(dir: PathBuf) -> Self {
        register_active_dir(&dir);
        Self { dir, armed: true }
    }

    fn disarm(mut self) -> PathBuf {
        self.armed = false;
        self.dir.clone()
    }
}

impl Drop for ActiveDirGuard {
    fn drop(&mut self) {
        if self.armed {
            unregister_active_dir(&self.dir);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsError {
    CapacityExceeded { max: usize },
    InvalidSegment(String),
    SessionNotFound,
    Forbidden,
    InvalidSeek(String),
    SpawnFailed(String),
    EncoderFailed(String),
    Io(String),
}

impl std::fmt::Display for HlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CapacityExceeded { max } => {
                write!(
                    f,
                    "HLS transcode capacity exceeded (max {max} concurrent sessions)"
                )
            }
            Self::InvalidSegment(seg) => write!(f, "invalid HLS segment filename: {seg}"),
            Self::SessionNotFound => write!(f, "no active HLS session for media item"),
            Self::Forbidden => write!(f, "HLS session belongs to a different user"),
            Self::InvalidSeek(msg) => write!(f, "invalid HLS seek offset: {msg}"),
            Self::SpawnFailed(msg) => write!(f, "failed to spawn ffmpeg HLS transcode: {msg}"),
            Self::EncoderFailed(msg) => write!(f, "HLS encoder failed: {msg}"),
            Self::Io(msg) => write!(f, "HLS session I/O error: {msg}"),
        }
    }
}

impl std::error::Error for HlsError {}

#[derive(Debug, Clone)]
pub struct HlsStartOutcome {
    pub session_id: String,
    pub session_dir: PathBuf,
    pub position_secs: f64,
    pub actual_start_secs: f64,
    pub reused: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct StoppedPlayback {
    pub(crate) event_id: String,
    pub(crate) media_file_id: String,
    pub(crate) revision: Option<String>,
    pub(crate) progress: Option<WatchProgressRow>,
}

#[derive(Debug, Clone)]
pub(crate) struct ActiveSessionSnapshot {
    pub(crate) session_id: String,
    pub(crate) owner_uid: String,
    pub(crate) media_file_id: String,
    pub(crate) revision: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HlsSessionInfo {
    pub session_id: String,
    pub owner_uid: String,
    pub media_file_id: String,
    pub position_secs: f64,
    pub actual_start_secs: f64,
    pub running: bool,
}

/// Bounded wait for an FFmpeg admission slot before returning a clean capacity error.
const DEFAULT_ADMISSION_WAIT_TIMEOUT: Duration = Duration::from_millis(200);

/// Bounded wait for synchronous child reaping during drop.
const SYNC_CHILD_REAP_TIMEOUT: Duration = Duration::from_millis(100);

/// Bounded wait for asynchronous child reaping during session cleanup.
const ASYNC_CHILD_REAP_TIMEOUT: Duration = Duration::from_millis(250);

const MAX_STDERR_TAIL_BYTES: usize = 4096;

// Cover a typical long GOP plus some audio lookahead, well inside the rolling
// 60-second playlist. Never let a fast remux run to EOF and evict the start.
const HLS_HEAD_START_SECS: u32 = 8;

fn pace_hls_start(args: &mut Vec<String>, re: usize, native_burst: bool) {
    if native_burst {
        args.splice(
            re + 1..re + 1,
            [
                "-readrate_initial_burst".into(),
                HLS_HEAD_START_SECS.to_string(),
            ],
        );
    } else if args.windows(2).any(|p| p == ["-c:v", "copy"]) {
        // Older FFmpeg paces on the shifted input DTS. Offset the muxer clock
        // by exactly the opposite amount, preserving the original A/V timeline.
        // Never feed negative timestamps to a video encoder or a seek.
        let out = args.len() - 1;
        args.splice(
            out..out,
            ["-output_ts_offset".into(), HLS_HEAD_START_SECS.to_string()],
        );
        args.splice(
            re + 1..re + 1,
            ["-itsoffset".into(), format!("-{HLS_HEAD_START_SECS}")],
        );
    }
}

enum Producer {
    External(Child),
    Native(tokio::task::JoinHandle<std::io::Result<()>>),
}

impl Producer {
    fn start_kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::External(child) => child.start_kill(),
            Self::Native(task) => {
                task.abort();
                Ok(())
            }
        }
    }
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Self::External(child) => child.wait().await,
            Self::Native(task) => {
                task.await.map_err(std::io::Error::other)??;
                Ok(Default::default())
            }
        }
    }
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        match self {
            Self::External(child) => child.try_wait(),
            Self::Native(task) if !task.is_finished() => Ok(None),
            Self::Native(task) => {
                match std::pin::Pin::new(task).poll(&mut Context::from_waker(Waker::noop())) {
                    Poll::Pending => Ok(None),
                    Poll::Ready(result) => {
                        result.map_err(std::io::Error::other)??;
                        Ok(Some(Default::default()))
                    }
                }
            }
        }
    }
}

struct ActiveChild {
    child: Producer,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    _permit: Option<AdmissionPermit>,
}

impl Drop for ActiveChild {
    fn drop(&mut self) {
        if let Producer::Native(task) = &self.child {
            task.abort();
        }
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }
}

pub(crate) fn spawn_stderr_tail_collector(
    stderr: Option<tokio::process::ChildStderr>,
) -> (Arc<Mutex<Vec<u8>>>, Option<tokio::task::JoinHandle<()>>) {
    let tail = Arc::new(Mutex::new(Vec::new()));
    let Some(mut pipe) = stderr else {
        return (tail, None);
    };
    let buf_ref = Arc::clone(&tail);
    let task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt as _;
        let mut chunk = [0u8; 1024];
        loop {
            match pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf_ref.lock() {
                        guard.extend_from_slice(&chunk[..n]);
                        if guard.len() > MAX_STDERR_TAIL_BYTES {
                            let drop_n = guard.len() - MAX_STDERR_TAIL_BYTES;
                            guard.drain(..drop_n);
                        }
                    }
                }
            }
        }
    });
    (tail, Some(task))
}

pub(crate) fn format_encoder_stderr_tail(stderr_tail: &Arc<Mutex<Vec<u8>>>) -> String {
    let raw = match stderr_tail.lock() {
        Ok(guard) => String::from_utf8_lossy(&guard).into_owned(),
        Err(_) => return String::new(),
    };
    let clean = monarr_core::redact_embedded_urls(&raw)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    let snippet: String = clean
        .chars()
        .rev()
        .take(240)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if snippet.is_empty() {
        String::new()
    } else {
        format!(": {snippet}")
    }
}

/// Wait briefly for the spawned stderr collector to reach EOF after child exit
/// so failure diagnostics reliably include the stderr tail without holding locks.
pub(crate) async fn drain_and_format_encoder_stderr_tail(
    stderr_tail: &Arc<Mutex<Vec<u8>>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
) -> String {
    if let Some(mut handle) = stderr_task {
        if tokio::time::timeout(Duration::from_millis(250), &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
    }
    format_encoder_stderr_tail(stderr_tail)
}

struct HlsSession {
    native: Option<crate::fragmented::Request>,
    session_id: String,
    owner_uid: String,
    media_file_id: String,
    event_id: String,
    position_secs: f64,
    actual_start_secs: f64,
    latest_progress: Option<WatchProgressRow>,
    /// Verified revision read by the encoder. Never exposed to viewers.
    revision: Option<String>,
    /// Delivery variant key (`hls_ts:a0`, `hls_fmp4:a1`, etc.) to prevent stale segment reuse.
    variant_key: Option<String>,
    dir: PathBuf,
    child: Option<ActiveChild>,
    seeking: bool,
    last_accessed: Instant,
    cleaned_up: bool,
}

impl Drop for HlsSession {
    fn drop(&mut self) {
        if let Some(mut active) = self.child.take() {
            let _ = active.child.start_kill();
            drop(active);
        }
        if !self.cleaned_up {
            self.cleaned_up = true;
            let _ = std::fs::remove_dir_all(&self.dir);
            unregister_active_dir(&self.dir);
        }
    }
}

struct HlsSessionsState {
    sessions: HashMap<(String, String), HlsSession>,
    pending_spawns: usize,
}

struct HlsManagerInner {
    ffmpeg_bin: String,
    ffmpeg_prefix_args: Vec<String>,
    native_burst: tokio::sync::OnceCell<bool>,
    max_sessions: usize,
    idle_timeout: Duration,
    max_session_bytes: u64,
    base_dir: PathBuf,
    admission: Option<SharedAdmissionController>,
    state: Mutex<HlsSessionsState>,
}

struct PendingSpawnGuard {
    inner: Arc<HlsManagerInner>,
    active: bool,
}

impl PendingSpawnGuard {
    fn disarm_locked(&mut self, state: &mut HlsSessionsState) {
        if self.active {
            self.active = false;
            state.pending_spawns = state.pending_spawns.saturating_sub(1);
        }
    }
}

impl Drop for PendingSpawnGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            if let Ok(mut guard) = self.inner.state.lock() {
                guard.pending_spawns = guard.pending_spawns.saturating_sub(1);
            }
        }
    }
}

struct SeekSessionGuard {
    inner: Arc<HlsManagerInner>,
    key: (String, String),
    session_id: String,
    armed: bool,
}

impl SeekSessionGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SeekSessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let removed = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return;
            };
            let Some(cur) = guard.sessions.get_mut(&self.key) else {
                return;
            };
            if cur.session_id != self.session_id {
                return;
            }
            if cur.child.is_none() {
                guard.sessions.remove(&self.key)
            } else {
                cur.seeking = false;
                None
            }
        };
        if let Some(session) = removed {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(cleanup_sessions_async(vec![session]));
            } else {
                cleanup_sessions_sync(vec![session]);
            }
        }
    }
}

impl Drop for HlsManagerInner {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        let mut drained: Vec<HlsSession> = state.sessions.drain().map(|(_, s)| s).collect();
        if drained.is_empty() {
            return;
        }
        // Synchronously signal every owned child before any async cleanup is
        // scheduled, so executor teardown or unpolled tasks cannot orphan them.
        start_kill_all(&mut drained);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(cleanup_sessions_async(drained));
        } else {
            cleanup_sessions_sync(drained);
        }
    }
}

fn start_kill_all(sessions: &mut [HlsSession]) {
    for s in sessions {
        if let Some(active) = s.child.as_mut() {
            let _ = active.child.start_kill();
        }
    }
}

fn cleanup_sessions_sync(mut sessions: Vec<HlsSession>) {
    start_kill_all(&mut sessions);
    let deadline = Instant::now() + SYNC_CHILD_REAP_TIMEOUT;
    for mut s in sessions {
        if let Some(mut active) = s.child.take() {
            let _ = active.child.start_kill();
            loop {
                match active.child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            drop(active);
        }
        let _ = std::fs::remove_dir_all(&s.dir);
        unregister_active_dir(&s.dir);
        s.cleaned_up = true;
    }
}

async fn cleanup_sessions_async(mut sessions: Vec<HlsSession>) {
    start_kill_all(&mut sessions);
    for mut s in sessions {
        if let Some(mut active) = s.child.take() {
            let _ = active.child.start_kill();
            let _ = tokio::time::timeout(ASYNC_CHILD_REAP_TIMEOUT, active.child.wait()).await;
            drop(active);
        }
        let dir = s.dir.clone();
        let dir_for_unreg = dir.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await;
        unregister_active_dir(&dir_for_unreg);
        s.cleaned_up = true;
    }
}

/// Validates that an HLS segment filename is strictly a safe single filename
/// matching `^[A-Za-z0-9_.-]+\.(m3u8|ts|m4s)$` without `/`, `\`, `..`, or NUL.
pub fn validate_segment_name(name: &str) -> std::result::Result<&str, HlsError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
        || name.starts_with('.')
    {
        return Err(HlsError::InvalidSegment(name.to_string()));
    }

    let Some((stem, ext)) = name.rsplit_once('.') else {
        return Err(HlsError::InvalidSegment(name.to_string()));
    };

    if !matches!(ext, "m3u8" | "ts" | "m4s") {
        return Err(HlsError::InvalidSegment(name.to_string()));
    }

    if stem.is_empty()
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(HlsError::InvalidSegment(name.to_string()));
    }

    Ok(name)
}

/// Boolean convenience wrapper around [`validate_segment_name`].
pub fn is_valid_hls_segment_name(name: &str) -> bool {
    validate_segment_name(name).is_ok()
}

/// Bounded manager for on-demand HLS sessions and their native or external producers.
#[derive(Clone)]
pub struct HlsSessionManager {
    inner: Arc<HlsManagerInner>,
}

impl HlsSessionManager {
    /// Create a new HLS session manager with default base directory in `std::env::temp_dir()`.
    pub fn new(ffmpeg_bin: impl Into<String>, max_sessions: usize, idle_timeout: Duration) -> Self {
        Self::with_base_dir(ffmpeg_bin, max_sessions, idle_timeout, std::env::temp_dir())
    }

    /// Create a new HLS session manager with a specific parent temp directory (useful for tests).
    pub fn with_base_dir(
        ffmpeg_bin: impl Into<String>,
        max_sessions: usize,
        idle_timeout: Duration,
        base_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::with_command_and_base_dir(
            ffmpeg_bin,
            Vec::new(),
            max_sessions,
            idle_timeout,
            base_dir,
        )
    }

    /// Create a new HLS session manager with fixed prefix arguments prepended before generated
    /// `ffmpeg` flags and a specific parent temp directory.
    pub fn with_command_and_base_dir(
        ffmpeg_bin: impl Into<String>,
        prefix_args: Vec<String>,
        max_sessions: usize,
        idle_timeout: Duration,
        base_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::with_command_base_dir_and_quota(
            ffmpeg_bin,
            prefix_args,
            max_sessions,
            idle_timeout,
            base_dir,
            DEFAULT_MAX_HLS_SESSION_BYTES,
        )
    }

    /// Create a new HLS session manager with explicit prefix arguments, parent directory, and
    /// per-session HLS disk quota in bytes.
    pub fn with_command_base_dir_and_quota(
        ffmpeg_bin: impl Into<String>,
        prefix_args: Vec<String>,
        max_sessions: usize,
        idle_timeout: Duration,
        base_dir: impl Into<PathBuf>,
        max_session_bytes: u64,
    ) -> Self {
        Self {
            inner: Arc::new(HlsManagerInner {
                ffmpeg_bin: ffmpeg_bin.into(),
                ffmpeg_prefix_args: prefix_args,
                native_burst: tokio::sync::OnceCell::new(),
                max_sessions,
                idle_timeout,
                max_session_bytes: max_session_bytes.max(1024),
                base_dir: base_dir.into(),
                admission: None,
                state: Mutex::new(HlsSessionsState {
                    sessions: HashMap::new(),
                    pending_spawns: 0,
                }),
            }),
        }
    }

    /// Attach a shared admission controller so spawned FFmpeg encoders share the
    /// process-wide FFmpeg slot.
    pub fn with_admission(mut self, admission: SharedAdmissionController) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.admission = Some(admission);
            return self;
        }
        Self {
            inner: Arc::new(HlsManagerInner {
                ffmpeg_bin: self.inner.ffmpeg_bin.clone(),
                ffmpeg_prefix_args: self.inner.ffmpeg_prefix_args.clone(),
                native_burst: tokio::sync::OnceCell::new(),
                max_sessions: self.inner.max_sessions,
                idle_timeout: self.inner.idle_timeout,
                max_session_bytes: self.inner.max_session_bytes,
                base_dir: self.inner.base_dir.clone(),
                admission: Some(admission),
                state: Mutex::new(HlsSessionsState {
                    sessions: HashMap::new(),
                    pending_spawns: 0,
                }),
            }),
        }
    }

    pub fn max_sessions(&self) -> usize {
        self.inner.max_sessions
    }

    pub fn max_session_bytes(&self) -> u64 {
        self.inner.max_session_bytes
    }

    pub(crate) fn ffmpeg_bin_and_prefix(&self) -> (&str, &[String]) {
        (&self.inner.ffmpeg_bin, &self.inner.ffmpeg_prefix_args)
    }

    pub(crate) async fn acquire_ffmpeg_permit_for_stream(
        &self,
    ) -> std::result::Result<Option<AdmissionPermit>, HlsError> {
        self.acquire_ffmpeg_permit().await
    }

    pub(crate) async fn session_variant_for_user(
        &self,
        owner_uid: &str,
        session_id: &str,
    ) -> Option<String> {
        let guard = self.inner.state.lock().ok()?;
        guard
            .sessions
            .values()
            .find(|s| s.session_id == session_id && s.owner_uid == owner_uid)
            .and_then(|s| s.variant_key.clone())
    }

    fn is_child_alive(child: &mut Option<ActiveChild>) -> bool {
        let Some(active) = child.as_mut() else {
            return false;
        };
        match active.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                *child = None;
                false
            }
        }
    }

    fn drain_expired_locked(
        sessions: &mut HashMap<(String, String), HlsSession>,
        now: Instant,
        idle_timeout: Duration,
    ) -> Vec<HlsSession> {
        let mut expired_keys = Vec::new();
        for (k, s) in sessions.iter_mut() {
            let mut crashed = false;
            if let Some(active) = &mut s.child {
                match active.child.try_wait() {
                    Ok(Some(status)) => {
                        s.child = None;
                        if !status.success() {
                            crashed = true;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        s.child = None;
                        crashed = true;
                    }
                }
            }
            let idle_expired =
                !s.seeking && now.saturating_duration_since(s.last_accessed) >= idle_timeout;
            let seek_expired =
                s.seeking && now.saturating_duration_since(s.last_accessed) >= SEEK_MAX_DURATION;
            if crashed || idle_expired || seek_expired {
                expired_keys.push(k.clone());
            }
        }
        let mut expired = Vec::with_capacity(expired_keys.len());
        for k in expired_keys {
            if let Some(s) = sessions.remove(&k) {
                expired.push(s);
            }
        }
        expired
    }

    async fn acquire_ffmpeg_permit(
        &self,
    ) -> std::result::Result<Option<AdmissionPermit>, HlsError> {
        let Some(admission) = &self.inner.admission else {
            return Ok(None);
        };
        match tokio::time::timeout(DEFAULT_ADMISSION_WAIT_TIMEOUT, admission.acquire_ffmpeg()).await
        {
            Ok(Ok(permit)) => Ok(Some(permit)),
            Ok(Err(monarr_core::MonarrError::RateLimited { .. })) | Err(_) => {
                Err(HlsError::CapacityExceeded { max: 1 })
            }
            Ok(Err(err)) => Err(HlsError::Io(err.to_string())),
        }
    }

    async fn acquire_hls_remux_permit(
        &self,
    ) -> std::result::Result<Option<AdmissionPermit>, HlsError> {
        let Some(admission) = &self.inner.admission else {
            return Ok(None);
        };
        let cap = admission.memory_budget().hls_remux_slot_permits();
        match tokio::time::timeout(
            DEFAULT_ADMISSION_WAIT_TIMEOUT,
            admission.acquire_hls_remux(),
        )
        .await
        {
            Ok(Ok(permit)) => Ok(Some(permit)),
            Ok(Err(monarr_core::MonarrError::RateLimited { .. })) | Err(_) => {
                Err(HlsError::CapacityExceeded { max: cap })
            }
            Ok(Err(err)) => Err(HlsError::Io(err.to_string())),
        }
    }

    async fn spawn_session_dir_and_child(
        &self,
        mut input: Option<std::fs::File>,
        requested_pos_secs: f64,
        native: Option<(crate::fragmented::Request, f64)>,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<(String, PathBuf, f64, ActiveChild), HlsError> {
        let (prepared, mut permit) = if self.inner.ffmpeg_prefix_args.is_empty() {
            if let (Some(file), Some((req, start))) = (&mut input, native) {
                let candidate_permit = if req.encodes_video() {
                    self.acquire_ffmpeg_permit().await?
                } else {
                    self.acquire_hls_remux_permit().await?
                };
                match crate::fragmented::prepare(
                    file,
                    req,
                    start,
                    Some(self.inner.max_session_bytes),
                )
                .await
                .map_err(|e| HlsError::Io(e.to_string()))?
                {
                    Some(prep) => (Some(prep), candidate_permit),
                    None => {
                        if req.encodes_video() {
                            (None, candidate_permit)
                        } else {
                            drop(candidate_permit);
                            (None, self.acquire_ffmpeg_permit().await?)
                        }
                    }
                }
            } else {
                (None, self.acquire_ffmpeg_permit().await?)
            }
        } else {
            (None, self.acquire_ffmpeg_permit().await?)
        };
        let seq = NEXT_HLS_ID.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("monarr-hls-{}-{seq}", std::process::id());
        let session_dir = self.inner.base_dir.join(&session_id);
        let dir_guard = ActiveDirGuard::new(session_dir.clone());
        tokio::fs::create_dir_all(&self.inner.base_dir)
            .await
            .map_err(|e| HlsError::Io(e.to_string()))?;
        tokio::fs::create_dir(&session_dir)
            .await
            .map_err(|e| HlsError::Io(e.to_string()))?;
        if let Some(prepared) = prepared {
            let actual_start_secs = prepared.actual_start_secs();
            let task = tokio::spawn(prepared.write_hls(
                session_dir.clone(),
                self.inner.max_session_bytes,
                HLS_HEAD_START_SECS,
            ));
            let _ = dir_guard.disarm();
            return Ok((
                session_id,
                session_dir,
                actual_start_secs,
                ActiveChild {
                    child: Producer::Native(task),
                    stderr_tail: Default::default(),
                    stderr_task: None,
                    _permit: permit.take(),
                },
            ));
        }
        let output_m3u8 = session_dir.join("master.m3u8");
        let mut args = build_args(&output_m3u8);
        // Only probe a real, descriptor-backed FFmpeg launch. Hold the same
        // admission permit and cache the result for this configured executable.
        if input.is_some() && self.inner.ffmpeg_prefix_args.is_empty() {
            if let Some(re) = args.iter().position(|arg| arg == "-re") {
                let native = if let Some(&cached) = self.inner.native_burst.get() {
                    cached
                } else {
                    let mut probe = sanitized_command(&self.inner.ffmpeg_bin);
                    probe
                        .args(["-nostdin", "-readrate_initial_burst", "1", "-version"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true);
                    match tokio::time::timeout(Duration::from_secs(1), probe.status()).await {
                        Ok(Ok(status)) => {
                            let ok = status.success();
                            let _ = self.inner.native_burst.set(ok);
                            ok
                        }
                        _ => false,
                    }
                };
                pace_hls_start(&mut args, re, native);
            }
        }
        let mut cmd = sanitized_command(&self.inner.ffmpeg_bin);
        if !self.inner.ffmpeg_prefix_args.is_empty() {
            cmd.args(&self.inner.ffmpeg_prefix_args);
        }
        // A verified descriptor becomes the encoder's standard input, so the
        // encoder never reopens a path that may name other bytes by now.
        let stdin = input.map_or_else(Stdio::null, Stdio::from);
        match cmd
            .args(&args)
            .current_dir(&session_dir)
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(mut child) => {
                let (stderr_tail, stderr_task) = spawn_stderr_tail_collector(child.stderr.take());
                let _ = dir_guard.disarm();
                Ok((
                    session_id,
                    session_dir,
                    requested_pos_secs,
                    ActiveChild {
                        child: Producer::External(child),
                        stderr_tail,
                        stderr_task,
                        _permit: permit,
                    },
                ))
            }
            Err(e) => {
                drop(permit);
                let dir = session_dir.clone();
                let _ = tokio::fs::remove_dir_all(&dir).await;
                drop(dir_guard);
                Err(HlsError::SpawnFailed(e.to_string()))
            }
        }
    }

    /// Start a new HLS transcode session for `media_file_id` (default user) or reuse an existing live one.
    pub async fn start_or_reuse(
        &self,
        media_file_id: &str,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        self.start_or_reuse_for_user("default", media_file_id, build_args)
            .await
    }

    /// Start a new HLS transcode session isolated to `owner_uid` and `media_file_id`,
    /// or reuse an existing live session. Exited/crashed children are evicted and restarted.
    pub async fn start_or_reuse_for_user(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        self.start_session(owner_uid, media_file_id, 0.0, None, None, build_args)
            .await
    }

    /// Start a session whose encoder reads `input`, the open descriptor verified as
    /// `revision`, or reuse a live session for that same revision. A session for
    /// any other revision is released and never reused.
    pub async fn start_or_reuse_verified_for_user(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        revision: &str,
        input: std::fs::File,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        self.start_or_reuse_verified_at_for_user(
            owner_uid,
            media_file_id,
            0.0,
            revision,
            input,
            build_args,
        )
        .await
    }

    /// Start a verified session at `position_secs`, or reuse an existing live session
    /// for that same `revision` without disturbing its active stream or offset.
    pub async fn start_or_reuse_verified_at_for_user(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        position_secs: f64,
        revision: &str,
        input: std::fs::File,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        if revision.is_empty() {
            return Err(HlsError::Io(
                "verified HLS session requires a non-empty revision".into(),
            ));
        }
        self.start_session(
            owner_uid,
            media_file_id,
            position_secs,
            Some(revision),
            Some(input),
            build_args,
        )
        .await
    }

    /// Start a session whose encoder reads `input`, the open descriptor verified as
    /// `revision`, or reuse a live session for that same revision and delivery variant.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_or_reuse_verified_variant_at_for_user(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        position_secs: f64,
        revision: &str,
        variant_key: Option<&str>,
        input: std::fs::File,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        self.start_session_with_variant(
            owner_uid,
            media_file_id,
            position_secs,
            Some(revision),
            variant_key,
            Some(input),
            None,
            build_args,
        )
        .await
    }

    async fn start_session(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        position_secs: f64,
        revision: Option<&str>,
        input: Option<std::fs::File>,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        self.start_session_with_variant(
            owner_uid,
            media_file_id,
            position_secs,
            revision,
            None,
            input,
            None,
            build_args,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start_session_with_variant(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        position_secs: f64,
        revision: Option<&str>,
        variant_key: Option<&str>,
        input: Option<std::fs::File>,
        native: Option<crate::fragmented::Request>,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        if !position_secs.is_finite() || position_secs < 0.0 {
            return Err(HlsError::InvalidSeek(format!(
                "position_secs must be finite and >= 0 (got {position_secs})"
            )));
        }
        let position_secs = if position_secs == 0.0 {
            0.0
        } else {
            position_secs
        };
        let now = Instant::now();
        let key = (owner_uid.to_string(), media_file_id.to_string());
        let (precheck, expired, mut pending_guard) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut expired =
                Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout);

            if let Some(existing) = guard.sessions.get_mut(&key) {
                let same_variant = existing.native == native
                    && variant_key.is_none_or(|vk| existing.variant_key.as_deref() == Some(vk));
                if existing.seeking && existing.revision.as_deref() == revision && same_variant {
                    (
                        Some(Err(HlsError::CapacityExceeded {
                            max: self.inner.max_sessions,
                        })),
                        expired,
                        None,
                    )
                } else if existing.revision.as_deref() == revision
                    && same_variant
                    && Self::is_child_alive(&mut existing.child)
                {
                    existing.last_accessed = now;
                    (
                        Some(Ok(HlsStartOutcome {
                            session_id: existing.session_id.clone(),
                            session_dir: existing.dir.clone(),
                            position_secs: existing.position_secs,
                            actual_start_secs: existing.actual_start_secs,
                            reused: true,
                        })),
                        expired,
                        None,
                    )
                } else {
                    if let Some(dead) = guard.sessions.remove(&key) {
                        expired.push(dead);
                    }
                    if guard.sessions.len().saturating_add(guard.pending_spawns)
                        >= self.inner.max_sessions
                    {
                        (
                            Some(Err(HlsError::CapacityExceeded {
                                max: self.inner.max_sessions,
                            })),
                            expired,
                            None,
                        )
                    } else {
                        guard.pending_spawns += 1;
                        (
                            None,
                            expired,
                            Some(PendingSpawnGuard {
                                inner: Arc::clone(&self.inner),
                                active: true,
                            }),
                        )
                    }
                }
            } else if guard.sessions.len().saturating_add(guard.pending_spawns)
                >= self.inner.max_sessions
            {
                (
                    Some(Err(HlsError::CapacityExceeded {
                        max: self.inner.max_sessions,
                    })),
                    expired,
                    None,
                )
            } else {
                guard.pending_spawns += 1;
                (
                    None,
                    expired,
                    Some(PendingSpawnGuard {
                        inner: Arc::clone(&self.inner),
                        active: true,
                    }),
                )
            }
        };

        if !expired.is_empty() {
            cleanup_sessions_async(expired).await;
        }
        if let Some(outcome) = precheck {
            return outcome;
        }

        // Perform admission, directory creation and producer startup outside the sessions mutex.
        let (session_id, session_dir, actual_start_secs, child) = self
            .spawn_session_dir_and_child(
                input,
                position_secs,
                native.map(|req| (req, position_secs)),
                build_args,
            )
            .await?;
        let candidate = HlsSession {
            native,
            session_id: session_id.clone(),
            owner_uid: owner_uid.to_string(),
            media_file_id: media_file_id.to_string(),
            event_id: uuid::Uuid::new_v4().to_string(),
            position_secs,
            actual_start_secs,
            latest_progress: None,
            revision: revision.map(str::to_string),
            variant_key: variant_key.map(str::to_string),
            dir: session_dir.clone(),
            child: Some(child),
            seeking: false,
            last_accessed: Instant::now(),
            cleaned_up: false,
        };

        let (result, discarded) = {
            let now_commit = Instant::now();
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            if let Some(pg) = pending_guard.as_mut() {
                pg.disarm_locked(&mut guard);
            }
            let mut discarded = Self::drain_expired_locked(
                &mut guard.sessions,
                now_commit,
                self.inner.idle_timeout,
            );

            if let Some(existing) = guard.sessions.get_mut(&key) {
                let same_variant = existing.native == native
                    && variant_key.is_none_or(|vk| existing.variant_key.as_deref() == Some(vk));
                if existing.seeking && existing.revision.as_deref() == revision && same_variant {
                    discarded.push(candidate);
                    (
                        Err(HlsError::CapacityExceeded {
                            max: self.inner.max_sessions,
                        }),
                        discarded,
                    )
                } else if existing.revision.as_deref() == revision
                    && same_variant
                    && Self::is_child_alive(&mut existing.child)
                {
                    existing.last_accessed = now_commit;
                    let actual_position_secs = existing.position_secs;
                    let existing_actual_start = existing.actual_start_secs;
                    discarded.push(candidate);
                    (
                        Ok(HlsStartOutcome {
                            session_id: existing.session_id.clone(),
                            session_dir: existing.dir.clone(),
                            position_secs: actual_position_secs,
                            actual_start_secs: existing_actual_start,
                            reused: true,
                        }),
                        discarded,
                    )
                } else {
                    if let Some(dead) = guard.sessions.remove(&key) {
                        discarded.push(dead);
                    }
                    if guard.sessions.len() >= self.inner.max_sessions {
                        discarded.push(candidate);
                        (
                            Err(HlsError::CapacityExceeded {
                                max: self.inner.max_sessions,
                            }),
                            discarded,
                        )
                    } else {
                        guard.sessions.insert(key, candidate);
                        (
                            Ok(HlsStartOutcome {
                                session_id,
                                session_dir,
                                position_secs,
                                actual_start_secs,
                                reused: false,
                            }),
                            discarded,
                        )
                    }
                }
            } else if guard.sessions.len() >= self.inner.max_sessions {
                discarded.push(candidate);
                (
                    Err(HlsError::CapacityExceeded {
                        max: self.inner.max_sessions,
                    }),
                    discarded,
                )
            } else {
                guard.sessions.insert(key, candidate);
                (
                    Ok(HlsStartOutcome {
                        session_id,
                        session_dir,
                        position_secs,
                        actual_start_secs,
                        reused: false,
                    }),
                    discarded,
                )
            }
        };

        if !discarded.is_empty() {
            cleanup_sessions_async(discarded).await;
        }
        result
    }

    /// Resolve a validated segment path for an active HLS session (default user).
    pub async fn resolve_segment(
        &self,
        media_file_id: &str,
        segment: &str,
    ) -> std::result::Result<(PathBuf, bool), HlsError> {
        self.resolve_segment_for_user("default", media_file_id, segment)
            .await
    }

    /// Resolve a validated segment path for an active HLS session scoped to `owner_uid`.
    pub async fn resolve_segment_for_user(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        segment: &str,
    ) -> std::result::Result<(PathBuf, bool), HlsError> {
        self.resolve_segment_inner(owner_uid, media_file_id, segment, None)
            .await
    }

    /// Resolve a segment only while the session still serves the freshly verified
    /// `revision`. A session for other bytes is released and reported missing.
    pub async fn resolve_verified_segment_for_user(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        segment: &str,
        revision: &str,
    ) -> std::result::Result<(PathBuf, bool), HlsError> {
        self.resolve_segment_inner(owner_uid, media_file_id, segment, Some(revision))
            .await
    }

    async fn resolve_segment_inner(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        segment: &str,
        revision: Option<&str>,
    ) -> std::result::Result<(PathBuf, bool), HlsError> {
        let valid_seg = validate_segment_name(segment)?;
        let now = Instant::now();
        let key = (owner_uid.to_string(), media_file_id.to_string());
        struct PendingEncoderFailure {
            prefix: String,
            stderr_tail: Arc<Mutex<Vec<u8>>>,
            stderr_task: Option<tokio::task::JoinHandle<()>>,
        }
        let (res, pending_err, expired) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut expired: Vec<HlsSession> = Vec::new();
            let stale = revision.is_some_and(|current| {
                guard
                    .sessions
                    .get(&key)
                    .is_some_and(|s| s.revision.as_deref() != Some(current))
            });
            if stale {
                if let Some(s) = guard.sessions.remove(&key) {
                    expired.push(s);
                }
            }
            let (res, pending_err) = if let Some(s) = guard.sessions.get_mut(&key) {
                if now.duration_since(s.last_accessed) >= self.inner.idle_timeout {
                    if let Some(idle) = guard.sessions.remove(&key) {
                        expired.push(idle);
                    }
                    (Err(HlsError::SessionNotFound), None)
                } else {
                    s.last_accessed = now;
                    let mut failed_exit: Option<PendingEncoderFailure> = None;
                    let still_running = match s.child.as_mut() {
                        None => false,
                        Some(active) => match active.child.try_wait() {
                            Ok(None) => true,
                            Ok(Some(status)) => {
                                if !status.success() {
                                    failed_exit = Some(PendingEncoderFailure {
                                        prefix: format!("encoder exited abnormally ({status})"),
                                        stderr_tail: Arc::clone(&active.stderr_tail),
                                        stderr_task: active.stderr_task.take(),
                                    });
                                }
                                s.child = None;
                                false
                            }
                            Err(e) => {
                                failed_exit = Some(PendingEncoderFailure {
                                    prefix: format!("encoder wait error: {e}"),
                                    stderr_tail: Arc::clone(&active.stderr_tail),
                                    stderr_task: active.stderr_task.take(),
                                });
                                s.child = None;
                                false
                            }
                        },
                    };
                    if let Some(failure) = failed_exit {
                        if let Some(broken) = guard.sessions.remove(&key) {
                            expired.push(broken);
                        }
                        (Err(HlsError::SessionNotFound), Some(failure))
                    } else {
                        (Ok((s.dir.join(valid_seg), still_running)), None)
                    }
                }
            } else {
                (Err(HlsError::SessionNotFound), None)
            };
            expired.extend(Self::drain_expired_locked(
                &mut guard.sessions,
                now,
                self.inner.idle_timeout,
            ));
            (res, pending_err, expired)
        };
        if !expired.is_empty() {
            cleanup_sessions_async(expired).await;
        }
        if let Some(failure) = pending_err {
            let tail =
                drain_and_format_encoder_stderr_tail(&failure.stderr_tail, failure.stderr_task)
                    .await;
            return Err(HlsError::EncoderFailed(format!("{}{tail}", failure.prefix)));
        }
        res
    }

    /// Stop the session of `owner_uid` for `media_file_id` once its grant or
    /// revision is denied. Returns whether a session was released.
    pub async fn release_session_for_user(&self, owner_uid: &str, media_file_id: &str) -> bool {
        let released = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return false;
            };
            guard
                .sessions
                .remove(&(owner_uid.to_string(), media_file_id.to_string()))
        };
        let Some(session) = released else {
            return false;
        };
        cleanup_sessions_async(vec![session]).await;
        true
    }

    /// Immediately evict a broken/zero-byte HLS segment file and revoke its owning session
    /// so a failed or empty encoder write is never cached or served as `200 OK`.
    pub async fn revoke_broken_segment_for_user(
        &self,
        owner_uid: &str,
        media_file_id: &str,
        segment: &str,
    ) -> bool {
        let valid_seg = validate_segment_name(segment).ok();
        let released = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return false;
            };
            guard
                .sessions
                .remove(&(owner_uid.to_string(), media_file_id.to_string()))
        };
        let Some(session) = released else {
            return false;
        };
        if let Some(seg) = valid_seg {
            let _ = tokio::fs::remove_file(session.dir.join(seg)).await;
        }
        cleanup_sessions_async(vec![session]).await;
        true
    }

    /// Snapshot active HLS sessions without holding the session lock across external policy checks.
    pub(crate) fn snapshot_active_sessions(&self) -> Vec<ActiveSessionSnapshot> {
        let Ok(guard) = self.inner.state.lock() else {
            return Vec::new();
        };
        guard
            .sessions
            .values()
            .map(|s| ActiveSessionSnapshot {
                session_id: s.session_id.clone(),
                owner_uid: s.owner_uid.clone(),
                media_file_id: s.media_file_id.clone(),
                revision: s.revision.clone(),
            })
            .collect()
    }

    /// Close only the sessions whose `(owner_uid, media_file_id)` still map to the exact
    /// snapshotted `session_id`, preventing stale cancellation of newer sessions.
    pub(crate) async fn release_sessions_matching(
        &self,
        targets: &[(String, String, String)],
    ) -> usize {
        if targets.is_empty() {
            return 0;
        }
        let to_cleanup: Vec<HlsSession> = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return 0;
            };
            let mut removed = Vec::new();
            for (owner_uid, media_file_id, session_id) in targets {
                let key = (owner_uid.clone(), media_file_id.clone());
                if guard
                    .sessions
                    .get(&key)
                    .is_some_and(|s| s.session_id == *session_id)
                {
                    if let Some(session) = guard.sessions.remove(&key) {
                        removed.push(session);
                    }
                }
            }
            removed
        };
        let count = to_cleanup.len();
        if count > 0 {
            cleanup_sessions_async(to_cleanup).await;
        }
        count
    }

    /// List active HLS sessions belonging strictly to `owner_uid`.
    pub async fn list_sessions_for_user(&self, owner_uid: &str) -> Vec<HlsSessionInfo> {
        let now = Instant::now();
        let (infos, expired) = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return Vec::new();
            };
            let expired =
                Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout);
            let infos = guard
                .sessions
                .values_mut()
                .filter(|s| s.owner_uid == owner_uid)
                .map(|s| HlsSessionInfo {
                    session_id: s.session_id.clone(),
                    owner_uid: s.owner_uid.clone(),
                    media_file_id: s.media_file_id.clone(),
                    position_secs: s.position_secs,
                    actual_start_secs: s.actual_start_secs,
                    running: Self::is_child_alive(&mut s.child),
                })
                .collect();
            (infos, expired)
        };
        if !expired.is_empty() {
            cleanup_sessions_async(expired).await;
        }
        infos
    }

    /// Inspect an HLS session by `session_id`, enforcing ownership by `owner_uid`.
    pub async fn inspect_session_for_user(
        &self,
        owner_uid: &str,
        session_id: &str,
    ) -> std::result::Result<HlsSessionInfo, HlsError> {
        let now = Instant::now();
        let (res, expired) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let expired =
                Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout);
            let res = match guard
                .sessions
                .values_mut()
                .find(|s| s.session_id == session_id)
            {
                None => Err(HlsError::SessionNotFound),
                Some(s) if s.owner_uid != owner_uid => Err(HlsError::Forbidden),
                Some(s) => Ok(HlsSessionInfo {
                    session_id: s.session_id.clone(),
                    owner_uid: s.owner_uid.clone(),
                    media_file_id: s.media_file_id.clone(),
                    position_secs: s.position_secs,
                    actual_start_secs: s.actual_start_secs,
                    running: Self::is_child_alive(&mut s.child),
                }),
            };
            (res, expired)
        };
        if !expired.is_empty() {
            cleanup_sessions_async(expired).await;
        }
        res
    }

    /// Seek an active HLS session by `session_id` to `position_secs`, enforcing ownership by
    /// `owner_uid`. A session with a single admission permit retires its producer
    /// before the replacement starts. The old directory survives until commit.
    pub async fn seek_session_for_user(
        &self,
        owner_uid: &str,
        session_id: &str,
        position_secs: f64,
        build_args: impl FnOnce(&str, f64, &Path) -> Vec<String>,
    ) -> std::result::Result<HlsSessionInfo, HlsError> {
        self.seek_session(owner_uid, session_id, position_secs, None, None, build_args)
            .await
    }

    /// Seek with an encoder that reads `input`, the descriptor freshly verified as
    /// `revision`. A session started from other bytes is released instead.
    pub async fn seek_verified_session_for_user(
        &self,
        owner_uid: &str,
        session_id: &str,
        position_secs: f64,
        revision: &str,
        input: std::fs::File,
        build_args: impl FnOnce(&str, f64, &Path) -> Vec<String>,
    ) -> std::result::Result<HlsSessionInfo, HlsError> {
        if revision.is_empty() {
            return Err(HlsError::Io(
                "verified HLS session requires a non-empty revision".into(),
            ));
        }
        self.seek_session(
            owner_uid,
            session_id,
            position_secs,
            Some(revision),
            Some(input),
            build_args,
        )
        .await
    }

    async fn seek_session(
        &self,
        owner_uid: &str,
        session_id: &str,
        position_secs: f64,
        expected_revision: Option<&str>,
        input: Option<std::fs::File>,
        build_args: impl FnOnce(&str, f64, &Path) -> Vec<String>,
    ) -> std::result::Result<HlsSessionInfo, HlsError> {
        if !position_secs.is_finite() || position_secs < 0.0 {
            return Err(HlsError::InvalidSeek(format!(
                "position_secs must be finite and >= 0 (got {position_secs})"
            )));
        }
        let now = Instant::now();
        let has_admission = self.inner.admission.is_some();
        let (target_info, to_cleanup, retired_child, mut seek_guard) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut expired =
                Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout);
            let found_key = guard
                .sessions
                .iter()
                .find(|(_, s)| s.session_id == session_id)
                .map(|(k, s)| {
                    (
                        k.clone(),
                        s.owner_uid == owner_uid,
                        s.media_file_id.clone(),
                        s.revision.clone(),
                        s.seeking,
                    )
                });

            match found_key {
                None => (Err(HlsError::SessionNotFound), expired, None, None),
                Some((_, false, _, _, _)) => (Err(HlsError::Forbidden), expired, None, None),
                Some((key, true, _, current, _))
                    if match expected_revision {
                        Some(verified) => current.as_deref() != Some(verified),
                        None => current.is_some(),
                    } =>
                {
                    // The grant now names other bytes, or an unverified seek
                    // targeted a verified session. Stop the stale encoder.
                    if let Some(stale) = guard.sessions.remove(&key) {
                        expired.push(stale);
                    }
                    (Err(HlsError::SessionNotFound), expired, None, None)
                }
                Some((_, true, _, _, true)) => (
                    Err(HlsError::CapacityExceeded { max: 1 }),
                    expired,
                    None,
                    None,
                ),
                Some((key, true, media_file_id, current, false)) => {
                    // Mark `seeking` uniformly regardless of `has_admission` so concurrent
                    // seeks never race past `max_sessions`. Do not increment `pending_spawns`
                    // because this session already occupies its slot in `guard.sessions`.
                    let native = guard.sessions.get(&key).and_then(|s| s.native);
                    let retired = if let Some(s) = guard.sessions.get_mut(&key) {
                        s.seeking = true;
                        s.last_accessed = now;
                        if has_admission {
                            s.child.take()
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let sg = SeekSessionGuard {
                        inner: Arc::clone(&self.inner),
                        key: key.clone(),
                        session_id: session_id.to_string(),
                        armed: true,
                    };
                    (
                        Ok((key, media_file_id, current, native)),
                        expired,
                        retired,
                        Some(sg),
                    )
                }
            }
        };
        if !to_cleanup.is_empty() {
            cleanup_sessions_async(to_cleanup).await;
        }
        if let Some(mut active) = retired_child {
            let _ = active.child.start_kill();
            let _ = tokio::time::timeout(ASYNC_CHILD_REAP_TIMEOUT, active.child.wait()).await;
            drop(active);
        }
        let (key, media_file_id, revision, native) = target_info?;

        let (new_sid, new_dir, actual_start_secs, child) = match self
            .spawn_session_dir_and_child(
                input,
                position_secs,
                native.map(|req| (req, position_secs)),
                |out_m3u8| build_args(&media_file_id, position_secs, out_m3u8),
            )
            .await
        {
            Ok(spawned) => spawned,
            Err(err) => {
                if let Some(sg) = seek_guard.as_mut() {
                    sg.disarm();
                }
                self.abort_seek_locked(&key, session_id).await;
                return Err(err);
            }
        };
        let mut candidate = HlsSession {
            native,
            session_id: new_sid.clone(),
            owner_uid: owner_uid.to_string(),
            media_file_id: media_file_id.clone(),
            event_id: String::new(),
            position_secs,
            actual_start_secs,
            latest_progress: None,
            revision: revision.clone(),
            variant_key: None,
            dir: new_dir,
            child: Some(child),
            seeking: false,
            last_accessed: Instant::now(),
            cleaned_up: false,
        };

        let (res, discarded) = {
            let now_commit = Instant::now();
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            if let Some(sg) = seek_guard.as_mut() {
                sg.disarm();
            }
            let mut discarded = Self::drain_expired_locked(
                &mut guard.sessions,
                now_commit,
                self.inner.idle_timeout,
            );
            let still_matches = guard
                .sessions
                .get(&key)
                .is_some_and(|cur| cur.session_id == session_id && cur.revision == revision);
            if !still_matches {
                discarded.push(candidate);
                (Err(HlsError::SessionNotFound), discarded)
            } else {
                if let Some(prev) = guard.sessions.remove(&key) {
                    candidate.event_id = prev.event_id.clone();
                    candidate.latest_progress = prev.latest_progress.clone();
                    candidate.variant_key = prev.variant_key.clone();
                    discarded.push(prev);
                }
                guard.sessions.insert(key, candidate);
                let info = HlsSessionInfo {
                    session_id: new_sid,
                    owner_uid: owner_uid.to_string(),
                    media_file_id,
                    position_secs,
                    actual_start_secs,
                    running: true,
                };
                (Ok(info), discarded)
            }
        };
        if !discarded.is_empty() {
            cleanup_sessions_async(discarded).await;
        }
        res
    }

    async fn abort_seek_locked(&self, key: &(String, String), session_id: &str) {
        let removed = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return;
            };
            let Some(cur) = guard.sessions.get_mut(key) else {
                return;
            };
            if cur.session_id != session_id {
                return;
            }
            if cur.child.is_none() {
                guard.sessions.remove(key)
            } else {
                cur.seeking = false;
                None
            }
        };
        if let Some(session) = removed {
            cleanup_sessions_async(vec![session]).await;
        }
    }

    /// Record the latest persisted watch progress for an active, matching, non-expired session.
    /// Silently skips absent, mismatched, or expired sessions.
    pub(crate) fn note_progress(&self, profile: &str, row: &WatchProgressRow) {
        if profile != row.profile_name {
            return;
        }
        let now = Instant::now();
        let Ok(mut guard) = self.inner.state.lock() else {
            return;
        };
        let key = (profile.to_string(), row.media_file_id.clone());
        let Some(session) = guard.sessions.get_mut(&key) else {
            return;
        };
        let mut crashed = false;
        if let Some(active) = &mut session.child {
            match active.child.try_wait() {
                Ok(Some(status)) => {
                    session.child = None;
                    if !status.success() {
                        crashed = true;
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    session.child = None;
                    crashed = true;
                }
            }
        }
        if crashed
            || (!session.seeking
                && now.saturating_duration_since(session.last_accessed) >= self.inner.idle_timeout)
        {
            return;
        }
        session.latest_progress = Some(row.clone());
    }

    /// Atomically remove an active HLS session by `session_id` (enforcing ownership by
    /// `owner_uid`), clean up its process and directory, and return its stop metadata.
    pub(crate) async fn take_playback_for_stop(
        &self,
        owner_uid: &str,
        session_id: &str,
    ) -> std::result::Result<StoppedPlayback, HlsError> {
        let now = Instant::now();
        let (res, to_cleanup) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut expired =
                Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout);
            let found_key = guard
                .sessions
                .iter()
                .find(|(_, s)| s.session_id == session_id)
                .map(|(k, s)| (k.clone(), s.owner_uid == owner_uid));
            match found_key {
                None => (Err(HlsError::SessionNotFound), expired),
                Some((_, false)) => (Err(HlsError::Forbidden), expired),
                Some((key, true)) => {
                    if let Some(removed) = guard.sessions.remove(&key) {
                        let stopped = StoppedPlayback {
                            event_id: removed.event_id.clone(),
                            media_file_id: removed.media_file_id.clone(),
                            revision: removed.revision.clone(),
                            progress: removed.latest_progress.clone(),
                        };
                        expired.push(removed);
                        (Ok(stopped), expired)
                    } else {
                        (Err(HlsError::SessionNotFound), expired)
                    }
                }
            }
        };
        if !to_cleanup.is_empty() {
            cleanup_sessions_async(to_cleanup).await;
        }
        res
    }

    /// Terminate an active HLS session by `session_id`, enforcing ownership by `owner_uid`.
    pub async fn terminate_session_for_user(
        &self,
        owner_uid: &str,
        session_id: &str,
    ) -> std::result::Result<(), HlsError> {
        self.take_playback_for_stop(owner_uid, session_id)
            .await
            .map(|_| ())
    }

    /// Reap all idle-expired HLS sessions and return the count reaped.
    pub async fn reap_expired(&self) -> usize {
        let now = Instant::now();
        let expired = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return 0;
            };
            Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout)
        };
        let count = expired.len();
        if count > 0 {
            cleanup_sessions_async(expired).await;
        }
        count
    }

    /// Prune retired segments only. Stop an oversized rendition as a whole if
    /// even the advertised window cannot fit, without returning a broken playlist.
    pub async fn enforce_disk_quotas(&self) -> usize {
        let max_bytes = self.inner.max_session_bytes;
        let dirs: Vec<PathBuf> = {
            let Ok(guard) = self.inner.state.lock() else {
                return 0;
            };
            guard.sessions.values().map(|s| s.dir.clone()).collect()
        };
        if dirs.is_empty() {
            return 0;
        }
        let (removed, overflow) = tokio::task::spawn_blocking(move || {
            let mut count = 0;
            let mut overflow = HashSet::new();
            for dir in dirs {
                let (deleted, fits) = prune_session_dir_to_quota(&dir, max_bytes);
                count += deleted;
                if !fits {
                    overflow.insert(dir);
                }
            }
            (count, overflow)
        })
        .await
        .unwrap_or_default();
        if !overflow.is_empty() {
            let oversized = {
                let Ok(mut guard) = self.inner.state.lock() else {
                    return removed;
                };
                let keys: Vec<_> = guard
                    .sessions
                    .iter()
                    .filter(|(_, s)| overflow.contains(&s.dir))
                    .map(|(key, _)| key.clone())
                    .collect();
                keys.into_iter()
                    .filter_map(|key| guard.sessions.remove(&key))
                    .collect()
            };
            tracing::warn!(
                sessions = overflow.len(),
                max_bytes,
                "HLS window exceeded disk budget"
            );
            cleanup_sessions_async(oversized).await;
        }
        removed
    }

    /// Clean up stale `monarr-hls-*` orphan directories in `base_dir` left behind by crashed
    /// processes or dead PIDs while preserving live active session directories.
    pub async fn cleanup_orphan_dirs(&self) -> usize {
        let inner = Arc::clone(&self.inner);
        let base_dir = self.inner.base_dir.clone();
        let local_active: HashSet<PathBuf> = {
            let Ok(guard) = self.inner.state.lock() else {
                return 0;
            };
            guard.sessions.values().map(|s| s.dir.clone()).collect()
        };
        tokio::task::spawn_blocking(move || {
            let Ok(entries) = std::fs::read_dir(&base_dir) else {
                return 0;
            };
            let my_pid = std::process::id();
            let mut removed = 0usize;
            for ent in entries.flatten() {
                let path = ent.path();
                if !path.is_dir() {
                    continue;
                }
                let name = ent.file_name().to_string_lossy().to_string();
                if !name.starts_with("monarr-hls-") {
                    continue;
                }
                if local_active.contains(&path) {
                    continue;
                }
                let stale = match parse_hls_dir_pid_and_seq(&name) {
                    Some((pid, _)) if pid == my_pid => true,
                    Some((pid, _)) => !is_pid_alive(pid),
                    None => true,
                };
                if !stale {
                    continue;
                }
                // Re-check both local session state and global active dirs immediately before removal
                // (every live spawn registers in `active_hls_dirs()` before `create_dir_all`).
                let still_local = inner
                    .state
                    .lock()
                    .map(|g| g.sessions.values().any(|s| s.dir == path))
                    .unwrap_or(true);
                if still_local {
                    continue;
                }
                let still_global = active_hls_dirs()
                    .lock()
                    .map(|g| g.contains(&path))
                    .unwrap_or(true);
                if still_global {
                    continue;
                }
                if std::fs::remove_dir_all(&path).is_ok() {
                    removed += 1;
                }
            }
            removed
        })
        .await
        .unwrap_or(0)
    }

    /// A retention preview must not reap sessions or wait behind a spawn.
    pub(crate) fn retention_stream_hold(&self) -> bool {
        self.retention_session_count().is_none_or(|n| n != 0)
    }

    pub(crate) fn retention_session_count(&self) -> Option<usize> {
        self.inner
            .state
            .try_lock()
            .ok()
            .map(|state| state.pending_spawns.saturating_add(state.sessions.len()))
    }

    /// Return current active (non-expired) session count after reaping expired sessions.
    pub async fn active_count(&self) -> usize {
        let _ = self.reap_expired().await;
        self.inner
            .state
            .lock()
            .map(|g| g.sessions.len())
            .unwrap_or(0)
    }

    /// Terminate all active HLS sessions and delete their temporary directories.
    pub async fn shutdown_all(&self) {
        let all: Vec<HlsSession> = {
            let Ok(mut guard) = self.inner.state.lock() else {
                return;
            };
            guard.sessions.drain().map(|(_, s)| s).collect()
        };
        cleanup_sessions_async(all).await;
    }
}

fn parse_hls_dir_pid_and_seq(name: &str) -> Option<(u32, u64)> {
    let rest = name.strip_prefix("monarr-hls-")?;
    let (pid_part, seq_part) = rest.split_once('-')?;
    let pid = pid_part.parse::<u32>().ok()?;
    let seq = seq_part.parse::<u64>().ok()?;
    Some((pid, seq))
}

pub(crate) fn sanitized_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    cmd.env("LC_ALL", "C");
    for key in [
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "TZ",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "LIBVA_DRIVER_NAME",
        "LIBVA_DRIVERS_PATH",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if Path::new("/proc/self").exists() {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    #[cfg(unix)]
    {
        monarr_core::process::is_alive(pid)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn prune_session_dir_to_quota(dir: &Path, max_bytes: u64) -> (usize, bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, true);
    };
    let mut segs: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0u64;
    for ent in entries.flatten() {
        let p = ent.path();
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "ts" | "m4s"))
        {
            if let Ok(m) = ent.metadata() {
                let sz = m.len();
                let mt = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                total = total.saturating_add(sz);
                segs.push((p, sz, mt));
            }
        }
    }
    if total <= max_bytes {
        return (0, true);
    }
    // Read after listing files. FFmpeg publishes complete playlists with a
    // rename. A newer segment may be awaiting inclusion in the next playlist.
    let Ok(playlist) = std::fs::read_to_string(dir.join("master.m3u8")) else {
        return (0, false);
    };
    let mut media_advertised: HashSet<PathBuf> = playlist
        .lines()
        .map(str::trim)
        .filter_map(|line| {
            if line.is_empty() {
                return None;
            }
            if !line.starts_with('#') {
                return Some(dir.join(line));
            }
            None
        })
        .collect();
    for map_line in playlist.lines().map(str::trim) {
        let Some(after_map) = map_line.strip_prefix("#EXT-X-MAP:") else {
            continue;
        };
        let Some(uri_part) = after_map
            .split(',')
            .find_map(|kv| kv.trim().strip_prefix("URI="))
        else {
            continue;
        };
        let unquoted = uri_part.trim().trim_matches('"');
        if let Ok(seg) = validate_segment_name(unquoted) {
            media_advertised.remove(&dir.join(seg));
        }
    }
    let mut protected = media_advertised.clone();
    for init_name in ["init.m4s", "init.mp4"] {
        let init_path = dir.join(init_name);
        media_advertised.remove(&init_path);
        protected.insert(init_path);
    }
    // Also protect any explicit #EXT-X-MAP target referenced in master.m3u8.
    for map_line in playlist.lines().map(str::trim) {
        if let Some(after_map) = map_line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri_part) = after_map
                .split(',')
                .find_map(|kv| kv.trim().strip_prefix("URI="))
            {
                if let Ok(seg) = validate_segment_name(uri_part.trim().trim_matches('"')) {
                    protected.insert(dir.join(seg));
                }
            }
        }
    }
    let oldest_active = segs
        .iter()
        .filter(|(p, _, _)| media_advertised.contains(p))
        .map(|(_, _, mt)| *mt)
        .min();
    segs.sort_by_key(|(_, _, mt)| *mt);
    let mut removed = 0usize;
    for (p, sz, modified) in segs {
        if total <= max_bytes {
            break;
        }
        if protected.contains(&p) || oldest_active.is_some_and(|first| modified >= first) {
            continue;
        }
        if std::fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(sz);
            removed += 1;
        }
    }
    (removed, total <= max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn hls_head_start_keeps_pacing_and_balances_legacy_timestamps() {
        for codec in ["copy", "libx264"] {
            let args = ["-re", "-i", "/dev/fd/0", "-c:v", codec, "master.m3u8"]
                .map(String::from)
                .to_vec();
            let mut native = args.clone();
            pace_hls_start(&mut native, 0, true);
            assert_eq!(native[..4], ["-re", "-readrate_initial_burst", "8", "-i"]);
            assert_eq!(native[4..], args[2..]);

            let mut legacy = args.clone();
            pace_hls_start(&mut legacy, 0, false);
            if codec == "copy" {
                assert_eq!(legacy[..4], ["-re", "-itsoffset", "-8", "-i"]);
                assert_eq!(legacy[7..], ["-output_ts_offset", "8", "master.m3u8"]);
            } else {
                assert_eq!(legacy, args);
            }
        }
    }

    #[test]
    fn validates_segment_filenames_strictly() {
        assert!(is_valid_hls_segment_name("master.m3u8"));
        assert!(is_valid_hls_segment_name("segment_001.ts"));
        assert!(is_valid_hls_segment_name("chunk-12.m4s"));
        assert!(is_valid_hls_segment_name("video.0.ts"));

        assert!(!is_valid_hls_segment_name(""));
        assert!(!is_valid_hls_segment_name(".."));
        assert!(!is_valid_hls_segment_name("../master.m3u8"));
        assert!(!is_valid_hls_segment_name("sub/seg.ts"));
        assert!(!is_valid_hls_segment_name("sub\\seg.ts"));
        assert!(!is_valid_hls_segment_name("seg..ts"));
        assert!(!is_valid_hls_segment_name("seg\0.ts"));
        assert!(!is_valid_hls_segment_name(".m3u8"));
        assert!(!is_valid_hls_segment_name("movie.mkv"));
        assert!(!is_valid_hls_segment_name("seg.ts.bak"));
    }

    #[tokio::test]
    async fn enforces_max_sessions_and_reaps_idle_sessions() {
        let base = tempdir().unwrap();
        let mgr = HlsSessionManager::with_base_dir(
            "/bin/sleep",
            2,
            Duration::from_millis(60),
            base.path(),
        );

        let s1 = mgr
            .start_or_reuse("v1", |_| vec!["30".into()])
            .await
            .unwrap();
        assert!(!s1.reused);
        assert!(s1.session_dir.exists());

        let s1_reused = mgr
            .start_or_reuse("v1", |_| vec!["30".into()])
            .await
            .unwrap();
        assert!(s1_reused.reused);
        assert_eq!(s1_reused.session_id, s1.session_id);

        let s2 = mgr
            .start_or_reuse("v2", |_| vec!["30".into()])
            .await
            .unwrap();
        assert!(!s2.reused);
        assert!(s2.session_dir.exists());

        let err = mgr
            .start_or_reuse("v3", |_| vec!["30".into()])
            .await
            .unwrap_err();
        assert!(matches!(err, HlsError::CapacityExceeded { max: 2 }));

        tokio::time::sleep(Duration::from_millis(80)).await;
        let s3 = mgr
            .start_or_reuse("v3", |_| vec!["30".into()])
            .await
            .unwrap();
        assert!(!s3.reused);
        assert!(!s1.session_dir.exists());
        assert!(!s2.session_dir.exists());

        mgr.shutdown_all().await;
        assert!(!s3.session_dir.exists());
    }

    #[tokio::test]
    async fn evicts_and_restarts_crashed_hls_child_instead_of_reusing() {
        let base = tempdir().unwrap();
        let script_dir = tempdir().unwrap();
        let marker = script_dir.path().join("stay_alive");
        // Run via system `/bin/sh -c` instead of writing a newly-created executable script on disk,
        // avoiding macOS first-exec verification latency under parallel workspace load.
        let mock_script = format!(
            "if [ ! -f \"{}\" ]; then exit 0; fi; exec sleep 30",
            marker.display()
        );

        let mgr =
            HlsSessionManager::with_base_dir("/bin/sh", 1, Duration::from_secs(60), base.path());

        let first = mgr
            .start_or_reuse("v_crash", |_| vec!["-c".into(), mock_script.clone()])
            .await
            .unwrap();
        assert!(!first.reused);

        // Wait deterministically until the first child process has exited.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let info = mgr
                .inspect_session_for_user("default", &first.session_id)
                .await
                .unwrap();
            if !info.running {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for mock ffmpeg child to exit"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Now allow the restarted ffmpeg child to stay alive.
        std::fs::write(&marker, b"1").unwrap();

        // Even with max_sessions=1 and a long idle timeout, start_or_reuse must detect the
        // exited child via try_wait(), evict the dead session, clean up its dir, and restart.
        let second = mgr
            .start_or_reuse("v_crash", |_| vec!["-c".into(), mock_script.clone()])
            .await
            .unwrap();
        assert!(!second.reused);
        assert_ne!(second.session_id, first.session_id);
        assert!(!first.session_dir.exists());
        assert!(second.session_dir.exists());

        // Subsequent call while alive reuses the healthy restarted session.
        let third = mgr
            .start_or_reuse("v_crash", |_| vec!["-c".into(), mock_script.clone()])
            .await
            .unwrap();
        assert!(third.reused);
        assert_eq!(third.session_id, second.session_id);

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn isolates_hls_sessions_strictly_by_owner_uid() {
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 4, Duration::from_secs(60), base.path());

        let alice_s = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        let bob_s = mgr
            .start_or_reuse_for_user("bob", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        assert_ne!(alice_s.session_id, bob_s.session_id);

        assert_eq!(mgr.list_sessions_for_user("alice").await.len(), 1);
        assert_eq!(mgr.list_sessions_for_user("bob").await.len(), 1);

        // Bob cannot inspect, seek, or terminate Alice's session
        assert_eq!(
            mgr.inspect_session_for_user("bob", &alice_s.session_id)
                .await
                .unwrap_err(),
            HlsError::Forbidden
        );
        assert_eq!(
            mgr.seek_session_for_user(
                "bob",
                &alice_s.session_id,
                42.0,
                |_, _, _| vec!["30".into()]
            )
            .await
            .unwrap_err(),
            HlsError::Forbidden
        );
        assert_eq!(
            mgr.terminate_session_for_user("bob", &alice_s.session_id)
                .await
                .unwrap_err(),
            HlsError::Forbidden
        );

        // Alice can inspect, seek, and terminate her own session
        let inspected = mgr
            .inspect_session_for_user("alice", &alice_s.session_id)
            .await
            .unwrap();
        assert_eq!(inspected.owner_uid, "alice");
        let sought = mgr
            .seek_session_for_user("alice", &alice_s.session_id, 120.0, |_, _, _| {
                vec!["30".into()]
            })
            .await
            .unwrap();
        assert_eq!(sought.position_secs, 120.0);
        mgr.terminate_session_for_user("alice", &sought.session_id)
            .await
            .unwrap();
        assert!(mgr.list_sessions_for_user("alice").await.is_empty());
        assert_eq!(mgr.list_sessions_for_user("bob").await.len(), 1);

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn seek_session_is_atomic_and_preserves_original_on_spawn_failure() {
        let base = tempdir().unwrap();
        let flag_dir = tempdir().unwrap();

        // To test spawn() error directly (not post-exec exit), use a symlink to /bin/sleep that we remove!
        let bin_link = flag_dir.path().join("mock-ffmpeg-bin");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/bin/sleep", &bin_link).unwrap();

        let mgr = HlsSessionManager::with_base_dir(
            bin_link.to_string_lossy().to_string(),
            1,
            Duration::from_secs(60),
            base.path(),
        );
        let s1 = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();

        // Remove binary so next spawn fails with SpawnFailed!
        std::fs::remove_file(&bin_link).unwrap();
        let seek_err = mgr
            .seek_session_for_user("alice", &s1.session_id, 55.0, |_, _, _| vec!["30".into()])
            .await
            .unwrap_err();
        assert!(matches!(seek_err, HlsError::SpawnFailed(_)));

        // Original session MUST still exist, remain running, and stay at position 0.0!
        let still_alive = mgr
            .inspect_session_for_user("alice", &s1.session_id)
            .await
            .unwrap();
        assert_eq!(still_alive.session_id, s1.session_id);
        assert!(still_alive.running);
        assert!(s1.session_dir.exists());

        // Restore binary and seek at full max_sessions=1 capacity -> 1-for-1 atomic replacement succeeds!
        #[cfg(unix)]
        std::os::unix::fs::symlink("/bin/sleep", &bin_link).unwrap();
        let s2 = mgr
            .seek_session_for_user("alice", &s1.session_id, 99.0, |_, _, _| vec!["30".into()])
            .await
            .unwrap();
        assert_ne!(s2.session_id, s1.session_id);
        assert_eq!(s2.position_secs, 99.0);
        assert!(!s1.session_dir.exists());
        let (s2_manifest, s2_running) = mgr
            .resolve_segment_for_user("alice", "mf1", "master.m3u8")
            .await
            .unwrap();
        assert!(s2_running);
        assert!(s2_manifest.parent().unwrap().exists());

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn pending_spawns_guard_blocks_concurrent_capacity_burst() {
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 1, Duration::from_secs(60), base.path());

        assert!(!mgr.retention_stream_hold());
        let (r1, r2) = tokio::join!(
            mgr.start_or_reuse_for_user("alice", "mf_a", |_| vec!["30".into()]),
            mgr.start_or_reuse_for_user("bob", "mf_b", |_| vec!["30".into()]),
        );

        let oks = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
        let cap_errs = [&r1, &r2]
            .iter()
            .filter(|r| matches!(r, Err(HlsError::CapacityExceeded { max: 1 })))
            .count();
        assert_eq!(oks, 1);
        assert_eq!(cap_errs, 1);
        assert_eq!(mgr.active_count().await, 1);
        assert!(mgr.retention_stream_hold());

        mgr.shutdown_all().await;
        assert!(!mgr.retention_stream_hold());
    }

    #[tokio::test]
    async fn cleanup_orphan_dirs_and_enforce_disk_quotas_prune_stale_files() {
        let base = tempdir().unwrap();
        let mgr = HlsSessionManager::with_command_base_dir_and_quota(
            "/bin/sleep",
            Vec::new(),
            2,
            Duration::from_secs(60),
            base.path(),
            1024,
        );

        // Create orphan dirs + an unrelated dir (which must never be touched).
        let orphan1 = base.path().join("monarr-hls-999999-1");
        let orphan2 = base
            .path()
            .join(format!("monarr-hls-{}-9999", std::process::id()));
        let unrelated = base.path().join("other-dir");
        std::fs::create_dir_all(&orphan1).unwrap();
        std::fs::create_dir_all(&orphan2).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(orphan1.join("seg.ts"), b"old").unwrap();

        let active = mgr
            .start_or_reuse_for_user("alice", "mf_q", |_| vec!["30".into()])
            .await
            .unwrap();

        let reaped = mgr.cleanup_orphan_dirs().await;
        assert_eq!(reaped, 2);
        assert!(!orphan1.exists());
        assert!(!orphan2.exists());
        assert!(unrelated.exists());
        assert!(active.session_dir.exists());

        // Populate active session dir with >1024 bytes of .ts segments + master.m3u8.
        std::fs::write(
            active.session_dir.join("master.m3u8"),
            b"#EXTM3U\n#EXTINF:2.0,\nseg_001.ts\n",
        )
        .unwrap();
        std::fs::write(active.session_dir.join("seg_000.ts"), vec![1u8; 700]).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(active.session_dir.join("seg_001.ts"), vec![2u8; 700]).unwrap();

        let pruned = mgr.enforce_disk_quotas().await;
        assert_eq!(pruned, 1);
        assert!(active.session_dir.join("master.m3u8").exists());
        assert!(!active.session_dir.join("seg_000.ts").exists());
        assert!(active.session_dir.join("seg_001.ts").exists());

        std::fs::write(active.session_dir.join("seg_002.ts"), vec![3u8; 700]).unwrap();
        std::fs::write(
            active.session_dir.join("master.m3u8"),
            b"#EXTM3U\n#EXTINF:2.0,\nseg_001.ts\n#EXTINF:2.0,\nseg_002.ts\n",
        )
        .unwrap();
        assert_eq!(
            prune_session_dir_to_quota(&active.session_dir, 1024),
            (0, false)
        );
        assert!(active.session_dir.join("seg_001.ts").exists());
        assert!(active.session_dir.join("seg_002.ts").exists());
        mgr.enforce_disk_quotas().await;
        assert_eq!(mgr.active_count().await, 0);
        assert!(!active.session_dir.exists());

        mgr.shutdown_all().await;
    }

    #[test]
    fn drop_without_runtime_reaps_child_and_removes_session_dir() {
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 1, Duration::from_secs(60), base.path());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = rt
            .block_on(mgr.start_or_reuse("mf_drop", |_| vec!["30".into()]))
            .unwrap();
        assert!(outcome.session_dir.exists());
        drop(rt);
        // Drop mgr outside any active Tokio runtime -> exercises cleanup_sessions_sync bounded loop.
        drop(mgr);
        assert!(!outcome.session_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn drop_during_runtime_teardown_kills_child_and_cleans_dir_and_permit() {
        use monarr_kernel::memory::{ContainerMemoryBudget, MIB};

        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * MIB,
        )));
        let base = tempdir().unwrap();
        let pid_dir = tempdir().unwrap();
        let pid_file = pid_dir.path().join("dummy.pid");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (session_dir, pid) = rt.block_on(async {
            let mgr = HlsSessionManager::with_base_dir(
                "/bin/sh",
                1,
                Duration::from_secs(60),
                base.path(),
            )
            .with_admission(ctrl.clone());
            let script = format!("echo $$ > \"{}\"; exec sleep 30", pid_file.display());
            let outcome = mgr
                .start_or_reuse("mf_teardown", |_| vec!["-c".into(), script])
                .await
                .unwrap();
            assert!(outcome.session_dir.exists());
            assert_eq!(ctrl.snapshot().ffmpeg_available, 0);

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let pid = loop {
                if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                    if raw.ends_with('\n') {
                        if let Ok(parsed) = raw.trim().parse::<u32>() {
                            break parsed;
                        }
                    }
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for dummy HLS child PID"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            assert!(is_pid_alive(pid));

            // Hold the last HlsSessionManager in a spawned task so it is dropped during runtime teardown.
            tokio::spawn(async move {
                let _held = mgr;
                std::future::pending::<()>().await;
            });

            (outcome.session_dir, pid)
        });

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(rt);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("runtime drop timed out while tearing down HLS manager");

        assert!(!session_dir.exists());
        assert_eq!(ctrl.snapshot().ffmpeg_available, 1);
        assert!(!active_hls_dirs().lock().unwrap().contains(&session_dir));

        // With its runtime gone nothing reaps the child, so once killed it stays a zombie of
        // this process, and `is_pid_alive` counts zombies as alive.
        let still_running = |pid: u32| {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&out.stdout);
            !matches!(stat.trim().chars().next(), None | Some('Z'))
        };
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        while still_running(pid) {
            assert!(
                Instant::now() < kill_deadline,
                "dummy HLS child process {pid} survived runtime teardown"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verified_sessions_read_bound_input_and_never_reuse_another_revision() {
        let base = tempdir().unwrap();
        let src = tempdir().unwrap();
        let media = src.path().join("verified.bin");
        std::fs::write(&media, b"verified").unwrap();
        let open = || std::fs::File::open(&media).unwrap();
        let encoder = || vec!["-c".to_string(), "cat > seg.ts; exec sleep 30".to_string()];
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sh", 2, Duration::from_secs(60), base.path());

        let first = mgr
            .start_or_reuse_verified_for_user("alice", "mf", "r1", open(), |_| encoder())
            .await
            .unwrap();
        // Replace the path before the encoder reads. It must keep the bound bytes.
        std::fs::remove_file(&media).unwrap();
        std::fs::write(&media, b"replaced").unwrap();
        let segment = first.session_dir.join("seg.ts");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while std::fs::read(&segment).ok().as_deref() != Some(&b"verified"[..]) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "encoder never copied its bound input"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        let reused = mgr
            .start_or_reuse_verified_for_user("alice", "mf", "r1", open(), |_| encoder())
            .await
            .unwrap();
        assert!(reused.reused);
        assert_eq!(reused.session_id, first.session_id);

        let second = mgr
            .start_or_reuse_verified_for_user("alice", "mf", "r2", open(), |_| encoder())
            .await
            .unwrap();
        assert!(!second.reused);
        assert_ne!(second.session_id, first.session_id);
        assert!(!first.session_dir.exists());
        assert!(mgr
            .resolve_verified_segment_for_user("alice", "mf", "seg.ts", "r2")
            .await
            .is_ok());

        assert_eq!(
            mgr.seek_verified_session_for_user(
                "alice",
                &second.session_id,
                5.0,
                "r1",
                open(),
                |_, _, _| encoder()
            )
            .await
            .unwrap_err(),
            HlsError::SessionNotFound
        );
        assert!(mgr.list_sessions_for_user("alice").await.is_empty());
        assert!(!second.session_dir.exists());
        mgr.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_source_swap_before_start_reuse_and_seek_preserves_verified_bytes() {
        let base = tempdir().unwrap();
        let src = tempdir().unwrap();
        let media = src.path().join("swap.bin");
        std::fs::write(&media, b"source-v1").unwrap();
        let encoder = || vec!["-c".to_string(), "cat > seg.ts; exec sleep 30".to_string()];
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sh", 2, Duration::from_secs(60), base.path());

        let wait_for_segment_bytes = |dir: PathBuf, expected: &'static [u8]| async move {
            let segment = dir.join("seg.ts");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while std::fs::read(&segment).ok().as_deref() != Some(expected) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for encoder output {expected:?} in {}",
                    segment.display()
                );
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        };

        // 1. Open verified descriptor, then swap path on disk before encoder start.
        let file_v1 = std::fs::File::open(&media).unwrap();
        std::fs::remove_file(&media).unwrap();
        std::fs::write(&media, b"swapped-v2").unwrap();

        let s1 = mgr
            .start_or_reuse_verified_for_user("alice", "mf", "rev-1", file_v1, |_| encoder())
            .await
            .unwrap();
        assert!(!s1.reused);
        wait_for_segment_bytes(s1.session_dir.clone(), b"source-v1").await;

        // 2. Reuse with matching revision preserves the active v1 session;
        //    mismatched revision after swap evicts s1 and starts a fresh v2 session.
        let file_v2_unused = std::fs::File::open(&media).unwrap();
        let reused = mgr
            .start_or_reuse_verified_for_user("alice", "mf", "rev-1", file_v2_unused, |_| encoder())
            .await
            .unwrap();
        assert!(reused.reused);
        assert_eq!(reused.session_id, s1.session_id);
        assert_eq!(
            std::fs::read(s1.session_dir.join("seg.ts")).unwrap(),
            b"source-v1"
        );

        let file_v2 = std::fs::File::open(&media).unwrap();
        let s2 = mgr
            .start_or_reuse_verified_for_user("alice", "mf", "rev-2", file_v2, |_| encoder())
            .await
            .unwrap();
        assert!(!s2.reused);
        assert_ne!(s2.session_id, s1.session_id);
        assert!(!s1.session_dir.exists());
        wait_for_segment_bytes(s2.session_dir.clone(), b"swapped-v2").await;

        // 3. Mismatched grant on seek releases the session instead of reusing/seeking stale bytes.
        std::fs::remove_file(&media).unwrap();
        std::fs::write(&media, b"swapped-v3").unwrap();
        let file_v3 = std::fs::File::open(&media).unwrap();
        assert_eq!(
            mgr.seek_verified_session_for_user(
                "alice",
                &s2.session_id,
                10.0,
                "rev-3",
                file_v3,
                |_, _, _| encoder()
            )
            .await
            .unwrap_err(),
            HlsError::SessionNotFound
        );
        assert!(!s2.session_dir.exists());
        assert!(mgr.list_sessions_for_user("alice").await.is_empty());

        // 4. Valid seek with a bound descriptor after path swap preserves the verified source.
        std::fs::remove_file(&media).unwrap();
        std::fs::write(&media, b"swapped-v2").unwrap();
        let file_v2_start = std::fs::File::open(&media).unwrap();
        let file_v2_seek = std::fs::File::open(&media).unwrap();
        let s3 = mgr
            .start_or_reuse_verified_for_user("alice", "mf", "rev-2", file_v2_start, |_| encoder())
            .await
            .unwrap();
        wait_for_segment_bytes(s3.session_dir.clone(), b"swapped-v2").await;

        std::fs::remove_file(&media).unwrap();
        std::fs::write(&media, b"swapped-v3").unwrap();
        let s4 = mgr
            .seek_verified_session_for_user(
                "alice",
                &s3.session_id,
                25.0,
                "rev-2",
                file_v2_seek,
                |_, _, _| encoder(),
            )
            .await
            .unwrap();
        assert_ne!(s4.session_id, s3.session_id);
        assert_eq!(s4.position_secs, 25.0);
        assert!(!s3.session_dir.exists());

        let sessions = mgr.list_sessions_for_user("alice").await;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, s4.session_id);
        let (seg_path, running) = mgr
            .resolve_verified_segment_for_user("alice", "mf", "seg.ts", "rev-2")
            .await
            .unwrap();
        assert!(running);
        wait_for_segment_bytes(seg_path.parent().unwrap().to_path_buf(), b"swapped-v2").await;

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn admission_acquire_reap_release_on_normal_exit_and_failed_start() {
        use monarr_kernel::memory::{ContainerMemoryBudget, MIB};

        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * MIB,
        )));
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sh", 2, Duration::from_secs(60), base.path())
                .with_admission(ctrl.clone());

        let s1 = mgr
            .start_or_reuse("v_eof", |_| {
                vec![
                    "-c".into(),
                    "printf '#EXTM3U\\n' > master.m3u8; exit 0".into(),
                ]
            })
            .await
            .unwrap();
        assert!(!s1.reused);

        // Wait deterministically for normal EOF child exit and reap.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let info = mgr
                .inspect_session_for_user("default", &s1.session_id)
                .await
                .unwrap();
            if !info.running {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for normal-exit mock ffmpeg"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // Permit must be released on normal EOF reap even while playlist/session remains servable.
        let snap = ctrl.snapshot();
        assert_eq!(snap.ffmpeg_available, 1);
        assert_eq!(snap.heavy_available, 1);
        let (playlist, still_running) = mgr.resolve_segment("v_eof", "master.m3u8").await.unwrap();
        assert!(!still_running);
        assert!(playlist.exists());

        // Failed spawn must also release the acquired permit immediately.
        let base_bad = tempdir().unwrap();
        let mgr_bad = HlsSessionManager::with_base_dir(
            "/nonexistent/monarr-missing-ffmpeg",
            2,
            Duration::from_secs(60),
            base_bad.path(),
        )
        .with_admission(ctrl.clone());
        let err = mgr_bad
            .start_or_reuse("v_fail", |_| vec!["30".into()])
            .await
            .unwrap_err();
        assert!(matches!(err, HlsError::SpawnFailed(_)));
        let snap_after_fail = ctrl.snapshot();
        assert_eq!(snap_after_fail.ffmpeg_available, 1);
        assert_eq!(snap_after_fail.heavy_available, 1);

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn admission_seek_and_stop_release_single_ffmpeg_slot() {
        use monarr_kernel::memory::{ContainerMemoryBudget, MIB};

        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * MIB,
        )));
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 2, Duration::from_secs(60), base.path())
                .with_admission(ctrl.clone());

        let s1 = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        assert_eq!(ctrl.snapshot().ffmpeg_available, 0);

        // Reuse existing live session without acquiring a second FFmpeg slot.
        let reused = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        assert!(reused.reused);
        assert_eq!(reused.session_id, s1.session_id);
        assert_eq!(ctrl.snapshot().ffmpeg_available, 0);

        // Unauthorized seek must not retire Alice's running child.
        assert_eq!(
            mgr.seek_session_for_user("bob", &s1.session_id, 10.0, |_, _, _| vec!["30".into()])
                .await
                .unwrap_err(),
            HlsError::Forbidden
        );
        assert!(
            mgr.inspect_session_for_user("alice", &s1.session_id)
                .await
                .unwrap()
                .running
        );

        // Authorized seek retires old child before acquiring/spawning replacement on the single slot.
        let s2 = mgr
            .seek_session_for_user("alice", &s1.session_id, 45.0, |_, _, _| vec!["30".into()])
            .await
            .unwrap();
        assert_ne!(s2.session_id, s1.session_id);
        assert_eq!(s2.position_secs, 45.0);
        assert!(!s1.session_dir.exists());
        assert_eq!(ctrl.snapshot().ffmpeg_available, 0);

        mgr.terminate_session_for_user("alice", &s2.session_id)
            .await
            .unwrap();
        let snap = ctrl.snapshot();
        assert_eq!(snap.ffmpeg_available, 1);
        assert_eq!(snap.heavy_available, 1);
    }

    #[tokio::test]
    async fn admission_contention_with_offline_transcode_and_second_hls() {
        use monarr_kernel::memory::{ContainerMemoryBudget, MIB};

        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            1024 * MIB,
        )));
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 2, Duration::from_secs(60), base.path())
                .with_admission(ctrl.clone());

        let offline = ctrl.acquire_offline_transcode().await.unwrap();
        let blocked = mgr
            .start_or_reuse("v_blocked", |_| vec!["30".into()])
            .await
            .unwrap_err();
        assert!(matches!(blocked, HlsError::CapacityExceeded { .. }));
        drop(offline);

        // Bounded queue succeeds when offline transcode releases promptly.
        let offline_brief = ctrl.acquire_offline_transcode().await.unwrap();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(offline_brief);
        });
        let s1 = mgr
            .start_or_reuse("v1", |_| vec!["30".into()])
            .await
            .unwrap();
        releaser.await.unwrap();
        assert!(!s1.reused);
        assert_eq!(ctrl.snapshot().ffmpeg_available, 0);

        // Second concurrent HLS session hits clean capacity error on single shared slot.
        let second_err = mgr
            .start_or_reuse("v2", |_| vec!["30".into()])
            .await
            .unwrap_err();
        assert!(matches!(second_err, HlsError::CapacityExceeded { .. }));

        mgr.shutdown_all().await;
        let snap = ctrl.snapshot();
        assert_eq!(snap.ffmpeg_available, 1);
        assert_eq!(snap.heavy_available, 1);
    }

    fn test_progress_row(
        profile: &str,
        media_file_id: &str,
        position_secs: f64,
    ) -> WatchProgressRow {
        WatchProgressRow {
            media_file_id: media_file_id.to_string(),
            profile_name: profile.to_string(),
            position_secs,
            duration_secs: 600.0,
            completed: false,
            updated_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn note_progress_updates_matching_active_session_and_skips_wrong_or_expired() {
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 2, Duration::from_secs(60), base.path());

        // Absent session is silently skipped.
        mgr.note_progress("alice", &test_progress_row("alice", "mf1", 12.0));

        let s1 = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();

        // Mismatched profile / owner / media_file_id are silently skipped.
        mgr.note_progress("bob", &test_progress_row("alice", "mf1", 20.0));
        mgr.note_progress("bob", &test_progress_row("bob", "mf1", 25.0));
        mgr.note_progress("alice", &test_progress_row("alice", "mf_other", 30.0));

        // Matching active session captures the latest persisted progress.
        let expected = test_progress_row("alice", "mf1", 42.5);
        mgr.note_progress("alice", &expected);

        // Non-owner cannot take the session.
        assert_eq!(
            mgr.take_playback_for_stop("bob", &s1.session_id)
                .await
                .unwrap_err(),
            HlsError::Forbidden
        );

        let stopped = mgr
            .take_playback_for_stop("alice", &s1.session_id)
            .await
            .unwrap();
        assert_eq!(stopped.media_file_id, "mf1");
        assert!(uuid::Uuid::parse_str(&stopped.event_id).is_ok());
        assert_eq!(stopped.revision, None);
        let captured = stopped.progress.expect("expected noted progress");
        assert_eq!(captured.media_file_id, expected.media_file_id);
        assert_eq!(captured.profile_name, expected.profile_name);
        assert_eq!(captured.position_secs, expected.position_secs);
        assert!(!s1.session_dir.exists());

        // Expired session skips note_progress and cannot be taken.
        let exp_base = tempdir().unwrap();
        let exp_mgr = HlsSessionManager::with_base_dir(
            "/bin/sleep",
            2,
            Duration::from_millis(30),
            exp_base.path(),
        );
        let s_exp = exp_mgr
            .start_or_reuse_for_user("alice", "mf_exp", |_| vec!["30".into()])
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        exp_mgr.note_progress("alice", &test_progress_row("alice", "mf_exp", 99.0));
        assert_eq!(
            exp_mgr
                .take_playback_for_stop("alice", &s_exp.session_id)
                .await
                .unwrap_err(),
            HlsError::SessionNotFound
        );

        exp_mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn seek_preserves_event_id_and_progress_while_restart_mints_new_event_id() {
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 2, Duration::from_secs(60), base.path());

        let s1 = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        mgr.note_progress("alice", &test_progress_row("alice", "mf1", 88.0));

        let s2 = mgr
            .seek_session_for_user("alice", &s1.session_id, 120.0, |_, _, _| vec!["30".into()])
            .await
            .unwrap();
        assert_ne!(s2.session_id, s1.session_id);

        let stopped1 = mgr
            .take_playback_for_stop("alice", &s2.session_id)
            .await
            .unwrap();
        assert_eq!(
            stopped1.progress.as_ref().map(|p| p.position_secs),
            Some(88.0)
        );

        // Restarting for the same user/media mints a new unique event_id and does not infer stale progress.
        let s3 = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        let stopped2 = mgr
            .take_playback_for_stop("alice", &s3.session_id)
            .await
            .unwrap();
        assert_ne!(stopped2.event_id, stopped1.event_id);
        assert!(stopped2.progress.is_none());

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn concurrent_take_playback_for_stop_succeeds_exactly_once() {
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 2, Duration::from_secs(60), base.path());

        let s1 = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        mgr.note_progress("alice", &test_progress_row("alice", "mf1", 55.0));

        let (r1, r2) = tokio::join!(
            mgr.take_playback_for_stop("alice", &s1.session_id),
            mgr.take_playback_for_stop("alice", &s1.session_id),
        );

        let oks: Vec<StoppedPlayback> = [r1, r2].into_iter().filter_map(Result::ok).collect();
        assert_eq!(oks.len(), 1);
        assert_eq!(
            oks[0].progress.as_ref().map(|p| p.position_secs),
            Some(55.0)
        );
        assert!(!s1.session_dir.exists());
        assert_eq!(mgr.active_count().await, 0);

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn release_sessions_matching_ignores_stale_session_id_after_replacement() {
        let base = tempdir().unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 2, Duration::from_secs(60), base.path());

        let s1 = mgr
            .start_or_reuse_for_user("alice", "mf1", |_| vec!["30".into()])
            .await
            .unwrap();
        let snap = mgr.snapshot_active_sessions();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].session_id, s1.session_id);

        // Replace s1 with a newer session s2 under the same (owner_uid, media_file_id) key.
        let s2 = mgr
            .seek_session_for_user("alice", &s1.session_id, 10.0, |_, _, _| vec!["30".into()])
            .await
            .unwrap();
        assert_ne!(s2.session_id, s1.session_id);

        // Stale release targeting s1 must NOT cancel s2.
        let released_stale = mgr
            .release_sessions_matching(&[(
                "alice".to_string(),
                "mf1".to_string(),
                s1.session_id.clone(),
            )])
            .await;
        assert_eq!(released_stale, 0);
        let current = mgr
            .inspect_session_for_user("alice", &s2.session_id)
            .await
            .unwrap();
        assert!(current.running);

        // Release targeting s2 closes it cleanly.
        let released_current = mgr
            .release_sessions_matching(&[(
                "alice".to_string(),
                "mf1".to_string(),
                s2.session_id.clone(),
            )])
            .await;
        assert_eq!(released_current, 1);
        assert_eq!(mgr.active_count().await, 0);

        mgr.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn start_at_offset_preserves_offset_across_reuse_and_rejects_invalid() {
        let base = tempdir().unwrap();
        let src = tempdir().unwrap();
        let media = src.path().join("resume.bin");
        std::fs::write(&media, b"resume-bytes").unwrap();
        let open = || std::fs::File::open(&media).unwrap();
        let mgr =
            HlsSessionManager::with_base_dir("/bin/sleep", 2, Duration::from_secs(60), base.path());

        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = mgr
                .start_or_reuse_verified_at_for_user("alice", "mf", bad, "r1", open(), |_| {
                    vec!["30".into()]
                })
                .await
                .unwrap_err();
            assert!(matches!(err, HlsError::InvalidSeek(_)));
        }
        assert_eq!(mgr.active_count().await, 0);

        let started = mgr
            .start_or_reuse_verified_at_for_user("alice", "mf", 42.5, "r1", open(), |_| {
                vec!["30".into()]
            })
            .await
            .unwrap();
        assert!(!started.reused);
        assert_eq!(started.position_secs, 42.5);

        let reused = mgr
            .start_or_reuse_verified_at_for_user("alice", "mf", 0.0, "r1", open(), |_| {
                vec!["30".into()]
            })
            .await
            .unwrap();
        assert!(reused.reused);
        assert_eq!(reused.session_id, started.session_id);
        assert_eq!(reused.position_secs, 42.5);

        let sought = mgr
            .seek_verified_session_for_user(
                "alice",
                &started.session_id,
                90.0,
                "r1",
                open(),
                |_, _, _| vec!["30".into()],
            )
            .await
            .unwrap();
        let replayed = mgr
            .start_or_reuse_verified_at_for_user("alice", "mf", 10.0, "r1", open(), |_| {
                vec!["30".into()]
            })
            .await
            .unwrap();
        assert!(replayed.reused);
        assert_eq!(replayed.session_id, sought.session_id);
        assert_eq!(replayed.position_secs, 90.0);

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn p15b_failed_encoder_and_zero_byte_segment_revoke_session_and_clean_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = HlsSessionManager::with_base_dir(
            "/bin/sh",
            2,
            Duration::from_secs(60),
            dir.path().to_path_buf(),
        );

        // 1. Non-zero encoder exit is detected on resolve and immediately evicts the session.
        let crashed = mgr
            .start_or_reuse_for_user("alice", "mf-crash", |_| vec!["-c".into(), "exit 1".into()])
            .await
            .unwrap();
        let crashed_dir = crashed.session_dir.clone();
        // Wait briefly for `/bin/sh -c exit 1` to finish.
        let mut saw_err = None;
        for _ in 0..40 {
            match mgr
                .resolve_segment_for_user("alice", "mf-crash", "master.m3u8")
                .await
            {
                Err(e) => {
                    saw_err = Some(e);
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        assert!(
            matches!(saw_err, Some(HlsError::EncoderFailed(_))),
            "expected EncoderFailed on non-zero encoder exit, got {saw_err:?}"
        );
        assert_eq!(mgr.active_count().await, 0);
        assert!(!crashed_dir.exists());

        // 2. Explicit broken/zero-byte segment revocation removes the 0-byte file and evicts the session.
        let zero = mgr
            .start_or_reuse_for_user("alice", "mf-zero", |_| vec!["-c".into(), "sleep 30".into()])
            .await
            .unwrap();
        let zero_seg = zero.session_dir.join("seg000.ts");
        std::fs::write(&zero_seg, b"").unwrap();
        assert!(zero_seg.exists());
        assert!(
            mgr.revoke_broken_segment_for_user("alice", "mf-zero", "seg000.ts")
                .await
        );
        assert!(!zero_seg.exists());
        assert!(!zero.session_dir.exists());
        assert_eq!(mgr.active_count().await, 0);
        assert!(matches!(
            mgr.resolve_segment_for_user("alice", "mf-zero", "seg000.ts")
                .await,
            Err(HlsError::SessionNotFound)
        ));

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn p15b_encoder_stderr_device_loss_captured_and_fmp4_init_segment_preserved_under_quota()
    {
        let dir = tempdir().unwrap();
        let mgr = HlsSessionManager::with_base_dir(
            "/bin/sh",
            2,
            Duration::from_secs(60),
            dir.path().to_path_buf(),
        );

        let crashed = mgr
            .start_or_reuse_for_user("alice", "mf-device-loss", |_| {
                vec![
                    "-c".into(),
                    "echo 'vaapi device /dev/dri/renderD128 unavailable' >&2; exit 2".into(),
                ]
            })
            .await
            .unwrap();
        let crashed_dir = crashed.session_dir.clone();
        let mut saw_err = None;
        for _ in 0..40 {
            match mgr
                .resolve_segment_for_user("alice", "mf-device-loss", "master.m3u8")
                .await
            {
                Err(e) => {
                    saw_err = Some(e);
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        match saw_err {
            Some(HlsError::EncoderFailed(msg)) => {
                assert!(msg.contains("vaapi device"), "missing stderr tail: {msg}");
            }
            other => panic!("expected EncoderFailed with stderr detail, got {other:?}"),
        }
        assert_eq!(mgr.active_count().await, 0);
        assert!(!crashed_dir.exists());

        // Quota pruning preserves #EXT-X-MAP init.m4s even when older than evicted chunks.
        let fmp4_dir = dir.path().join("fmp4-quota");
        std::fs::create_dir_all(&fmp4_dir).unwrap();
        let init = fmp4_dir.join("init.m4s");
        let old_seg = fmp4_dir.join("seg_000.m4s");
        let active_seg = fmp4_dir.join("seg_001.m4s");
        std::fs::write(&init, vec![1u8; 64]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&old_seg, vec![2u8; 256]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&active_seg, vec![3u8; 64]).unwrap();
        std::fs::write(
            fmp4_dir.join("master.m3u8"),
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.m4s\"\n#EXTINF:2.0,\nseg_001.m4s\n",
        )
        .unwrap();

        let (removed, under_cap) = prune_session_dir_to_quota(&fmp4_dir, 200);
        assert_eq!(removed, 1);
        assert!(under_cap);
        assert!(init.exists(), "fMP4 init segment must never be pruned");
        assert!(!old_seg.exists());
        assert!(active_seg.exists());

        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn seek_session_cancellation_cleans_up_seeking_state_and_releases_hold() {
        let base = tempdir().unwrap();
        let adm = SharedAdmissionController::new(
            &monarr_kernel::memory::ContainerMemoryBudget::from_cgroup_limit(Some(
                1024 * monarr_kernel::memory::MIB,
            )),
        );
        // Slow `-readrate_initial_burst` probe makes `seek_verified_session_for_user`
        // reliably yield mid-await inside `spawn_session_dir_and_child` after setting `s.seeking = true`.
        let bin = base.path().join("slow-probe-ffmpeg.sh");
        std::fs::write(
            &bin,
            "#!/bin/sh\nif [ \"$2\" = \"-readrate_initial_burst\" ]; then sleep 0.5; exit 0; fi\nexec sleep 30\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }
        let mgr = HlsSessionManager::with_base_dir(
            bin.to_string_lossy().to_string(),
            1,
            Duration::from_secs(60),
            base.path(),
        )
        .with_admission(adm);

        let rev_file1 = base.path().join("in1.mkv");
        std::fs::write(&rev_file1, b"abc").unwrap();
        let fd1 = std::fs::File::open(&rev_file1).unwrap();
        // Initial start has no `-re`, so it skips the slow probe and launches fast.
        let s1 = mgr
            .start_or_reuse_verified_for_user("alice", "mf1", "rev1", fd1, |_| vec![])
            .await
            .unwrap();
        assert_eq!(mgr.active_count().await, 1);
        assert!(mgr.retention_stream_hold());

        // Seek includes `-re`, so it yields mid-await on the 0.5s probe while `s.seeking = true`.
        let fd2 = std::fs::File::open(&rev_file1).unwrap();
        let seek_fut = mgr.seek_verified_session_for_user(
            "alice",
            &s1.session_id,
            42.0,
            "rev1",
            fd2,
            |_, _, _| vec!["-re".into(), "out.m3u8".into()],
        );
        let cancelled = tokio::select! {
            _ = seek_fut => false,
            _ = tokio::time::sleep(Duration::from_millis(50)) => true,
        };
        assert!(cancelled, "expected seek future to be dropped mid-await");
        // SeekSessionGuard drops synchronously; allow background reap to drop the admission permit.
        assert_eq!(mgr.active_count().await, 0);
        assert!(!mgr.retention_stream_hold());
        tokio::time::sleep(Duration::from_millis(50)).await;

        let fd3 = std::fs::File::open(&rev_file1).unwrap();
        let s2 = mgr
            .start_or_reuse_verified_for_user("alice", "mf1", "rev1", fd3, |_| vec![])
            .await
            .expect("fresh start after cancelled seek must succeed");
        assert!(!s2.reused);
        mgr.shutdown_all().await;
    }

    #[tokio::test]
    async fn concurrent_variant_start_never_returns_mismatched_variant() {
        let base = tempdir().unwrap();
        let in_file = base.path().join("v.mkv");
        std::fs::write(&in_file, b"abc").unwrap();
        let mgr = HlsSessionManager::with_command_and_base_dir(
            "sh",
            vec!["-c".into(), "sleep 0.05; exec sleep 30".into()],
            2,
            Duration::from_secs(60),
            base.path(),
        );
        let fd_a = std::fs::File::open(&in_file).unwrap();
        let fd_b = std::fs::File::open(&in_file).unwrap();
        let (res_a, res_b) = tokio::join!(
            mgr.start_or_reuse_verified_variant_at_for_user(
                "alice",
                "mf-var",
                0.0,
                "rev1",
                Some("hls_ts:a0"),
                fd_a,
                |_| vec![],
            ),
            mgr.start_or_reuse_verified_variant_at_for_user(
                "alice",
                "mf-var",
                0.0,
                "rev1",
                Some("hls_fmp4:a1"),
                fd_b,
                |_| vec![],
            )
        );
        let a = res_a.unwrap();
        let b = res_b.unwrap();
        assert!(
            !(a.reused && b.reused),
            "both concurrent different-variant starts must not claim reuse"
        );
        assert_ne!(
            a.session_id, b.session_id,
            "concurrent starts with different variants must never return the same session_id"
        );
        let sessions = mgr.list_sessions_for_user("alice").await;
        assert_eq!(sessions.len(), 1);
        let active_variant = mgr
            .session_variant_for_user("alice", &sessions[0].session_id)
            .await;
        assert!(
            matches!(
                active_variant.as_deref(),
                Some("hls_ts:a0") | Some("hls_fmp4:a1")
            ),
            "unexpected variant: {active_variant:?}"
        );
        mgr.shutdown_all().await;
    }

    #[test]
    fn recommended_hls_session_bytes_uses_nas_cap_when_constrained() {
        assert_eq!(
            recommended_hls_session_bytes(Some(256 * 1024 * 1024)),
            DEFAULT_NAS_MAX_HLS_SESSION_BYTES
        );
        assert_eq!(
            recommended_hls_session_bytes(Some(512 * 1024 * 1024)),
            DEFAULT_NAS_MAX_HLS_SESSION_BYTES
        );
        assert_eq!(
            recommended_hls_session_bytes(Some(2 * 1024 * 1024 * 1024)),
            DEFAULT_MAX_HLS_SESSION_BYTES
        );
        assert_eq!(
            recommended_hls_session_bytes(None),
            DEFAULT_MAX_HLS_SESSION_BYTES
        );
    }

    #[tokio::test]
    async fn native_burst_probe_timeout_does_not_latch_false() {
        let base = tempdir().unwrap();
        let hang = base.path().join("probe_hangs");
        std::fs::write(&hang, b"").unwrap();
        let bin = base.path().join("mock-ffmpeg.sh");
        // The test, not the script, decides which probe hangs. A script that
        // recorded its own first run could be killed before it got that far.
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--warm\" ]; then exit 0; fi\nif [ \"$1\" = \"-nostdin\" ] && [ \"$2\" = \"-readrate_initial_burst\" ] && [ ! -f \"{}\" ]; then exit 0; fi\nexec sleep 30\n",
            hang.display()
        );
        std::fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
        }
        // macOS can take over a second to start a new script for the first time,
        // which is longer than the probe allows. Spend that delay here.
        assert!(Command::new(&bin)
            .arg("--warm")
            .status()
            .await
            .unwrap()
            .success());
        let in_file = base.path().join("src.mkv");
        std::fs::write(&in_file, b"abc").unwrap();

        let mgr = HlsSessionManager::with_base_dir(
            bin.to_string_lossy().to_string(),
            2,
            Duration::from_secs(60),
            base.path(),
        );
        // First launch times out on the 1s probe -> must NOT latch `OnceCell` to false.
        let fd1 = std::fs::File::open(&in_file).unwrap();
        mgr.start_or_reuse_verified_for_user("alice", "mf-p1", "rev1", fd1, |_| {
            vec!["-re".into(), "out.m3u8".into()]
        })
        .await
        .unwrap();
        assert!(mgr.inner.native_burst.get().is_none());

        // Second launch completes the probe cleanly -> latches true!
        std::fs::remove_file(&hang).unwrap();
        let fd2 = std::fs::File::open(&in_file).unwrap();
        mgr.start_or_reuse_verified_for_user("bob", "mf-p2", "rev2", fd2, |_| {
            vec!["-re".into(), "out.m3u8".into()]
        })
        .await
        .unwrap();
        assert_eq!(mgr.inner.native_burst.get(), Some(&true));
        mgr.shutdown_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p1_04a_sanitized_command_scrubs_vault_and_auth_env_vars() {
        let out = sanitized_command("/usr/bin/env")
            .output()
            .await
            .expect("spawn /usr/bin/env");
        assert!(out.status.success());
        let env_text = String::from_utf8_lossy(&out.stdout);
        for line in env_text.lines() {
            let key = line.split('=').next().unwrap_or("");
            assert!(
                !key.starts_with("MONARR_"),
                "unexpected MONARR_* variable leaked to child: {key}"
            );
            assert_ne!(key, "MONARR_VAULT_KEY");
            assert_ne!(key, "MONARR_AUTH_TOKEN");
        }
        assert!(env_text.lines().any(|l| l == "LC_ALL=C"));
    }
}
