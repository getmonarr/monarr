use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::process::{Child, Command};

/// Default maximum number of concurrent active HLS transcode sessions.
pub const DEFAULT_MAX_HLS_SESSIONS: usize = 2;

/// Default idle timeout before an HLS session is reaped and its ffmpeg child killed.
pub const DEFAULT_HLS_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Default per-session HLS directory disk cap (`128 MiB`).
pub const DEFAULT_MAX_HLS_SESSION_BYTES: u64 = 128 * 1024 * 1024;

/// Conservative per-session HLS disk cap (`64 MiB`) for constrained NAS targets.
pub const DEFAULT_NAS_MAX_HLS_SESSION_BYTES: u64 = 64 * 1024 * 1024;

static ACTIVE_HLS_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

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
            Self::Io(msg) => write!(f, "HLS session I/O error: {msg}"),
        }
    }
}

impl std::error::Error for HlsError {}

#[derive(Debug, Clone)]
pub struct HlsStartOutcome {
    pub session_id: String,
    pub session_dir: PathBuf,
    pub reused: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HlsSessionInfo {
    pub session_id: String,
    pub owner_uid: String,
    pub media_file_id: String,
    pub position_secs: f64,
    pub running: bool,
}

struct HlsSession {
    session_id: String,
    owner_uid: String,
    media_file_id: String,
    position_secs: f64,
    dir: PathBuf,
    child: Option<Child>,
    last_accessed: Instant,
}

struct HlsSessionsState {
    sessions: HashMap<(String, String), HlsSession>,
    pending_spawns: usize,
}

struct HlsManagerInner {
    ffmpeg_bin: String,
    ffmpeg_prefix_args: Vec<String>,
    max_sessions: usize,
    idle_timeout: Duration,
    max_session_bytes: u64,
    base_dir: PathBuf,
    next_id: AtomicU64,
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

impl Drop for HlsManagerInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            let drained: Vec<HlsSession> = guard.sessions.drain().map(|(_, s)| s).collect();
            drop(guard);
            if drained.is_empty() {
                return;
            }
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(cleanup_sessions_async(drained));
            } else {
                cleanup_sessions_sync(drained);
            }
        }
    }
}

fn cleanup_sessions_sync(sessions: Vec<HlsSession>) {
    for mut s in sessions {
        if let Some(mut child) = s.child.take() {
            let _ = child.start_kill();
            let deadline = Instant::now() + Duration::from_millis(100);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&s.dir);
        unregister_active_dir(&s.dir);
    }
}

async fn cleanup_sessions_async(sessions: Vec<HlsSession>) {
    for mut s in sessions {
        if let Some(mut child) = s.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        let dir = s.dir;
        let dir_for_unreg = dir.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await;
        unregister_active_dir(&dir_for_unreg);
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

/// Bounded manager for on-demand `ffmpeg` HLS transcoding sessions.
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
                max_sessions,
                idle_timeout,
                max_session_bytes: max_session_bytes.max(1024),
                base_dir: base_dir.into(),
                next_id: AtomicU64::new(1),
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

    fn is_child_alive(child: &mut Option<Child>) -> bool {
        let Some(c) = child.as_mut() else {
            return false;
        };
        match c.try_wait() {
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
            if let Some(child) = &mut s.child {
                match child.try_wait() {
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
            if crashed || now.saturating_duration_since(s.last_accessed) >= idle_timeout {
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

    async fn spawn_session_dir_and_child(
        &self,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<(String, PathBuf, Child), HlsError> {
        let seq = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("monarr-hls-{}-{seq}", std::process::id());
        let session_dir = self.inner.base_dir.join(&session_id);
        let dir_guard = ActiveDirGuard::new(session_dir.clone());
        tokio::fs::create_dir_all(&session_dir)
            .await
            .map_err(|e| HlsError::Io(e.to_string()))?;
        let output_m3u8 = session_dir.join("master.m3u8");
        let args = build_args(&output_m3u8);
        let mut cmd = Command::new(&self.inner.ffmpeg_bin);
        if !self.inner.ffmpeg_prefix_args.is_empty() {
            cmd.args(&self.inner.ffmpeg_prefix_args);
        }
        match cmd
            .args(&args)
            .current_dir(&session_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => {
                let _ = dir_guard.disarm();
                Ok((session_id, session_dir, child))
            }
            Err(e) => {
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
                if Self::is_child_alive(&mut existing.child) {
                    existing.last_accessed = now;
                    (
                        Some(Ok(HlsStartOutcome {
                            session_id: existing.session_id.clone(),
                            session_dir: existing.dir.clone(),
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

        // Perform filesystem directory creation and ffmpeg spawn outside the sessions mutex.
        let (session_id, session_dir, child) = self.spawn_session_dir_and_child(build_args).await?;
        let candidate = HlsSession {
            session_id: session_id.clone(),
            owner_uid: owner_uid.to_string(),
            media_file_id: media_file_id.to_string(),
            position_secs: 0.0,
            dir: session_dir.clone(),
            child: Some(child),
            last_accessed: Instant::now(),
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
                if Self::is_child_alive(&mut existing.child) {
                    existing.last_accessed = now_commit;
                    discarded.push(candidate);
                    (
                        Ok(HlsStartOutcome {
                            session_id: existing.session_id.clone(),
                            session_dir: existing.dir.clone(),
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
        let valid_seg = validate_segment_name(segment)?;
        let now = Instant::now();
        let key = (owner_uid.to_string(), media_file_id.to_string());
        let (res, expired) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let expired =
                Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout);
            let res = if let Some(s) = guard.sessions.get_mut(&key) {
                s.last_accessed = now;
                let still_running = Self::is_child_alive(&mut s.child);
                Ok((s.dir.join(valid_seg), still_running))
            } else {
                Err(HlsError::SessionNotFound)
            };
            (res, expired)
        };
        if !expired.is_empty() {
            cleanup_sessions_async(expired).await;
        }
        res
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
    /// `owner_uid`. Uses atomic spawn-before-evict so active playback stays intact if ffmpeg fails.
    pub async fn seek_session_for_user(
        &self,
        owner_uid: &str,
        session_id: &str,
        position_secs: f64,
        build_args: impl FnOnce(&str, f64, &Path) -> Vec<String>,
    ) -> std::result::Result<HlsSessionInfo, HlsError> {
        if !position_secs.is_finite() || position_secs < 0.0 {
            return Err(HlsError::InvalidSeek(format!(
                "position_secs must be finite and >= 0 (got {position_secs})"
            )));
        }
        let now = Instant::now();
        let (target_info, to_cleanup) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let expired =
                Self::drain_expired_locked(&mut guard.sessions, now, self.inner.idle_timeout);
            let found_key = guard
                .sessions
                .iter()
                .find(|(_, s)| s.session_id == session_id)
                .map(|(k, s)| (k.clone(), s.owner_uid == owner_uid, s.media_file_id.clone()));

            match found_key {
                None => (Err(HlsError::SessionNotFound), expired),
                Some((_, false, _)) => (Err(HlsError::Forbidden), expired),
                Some((key, true, media_file_id)) => (Ok((key, media_file_id)), expired),
            }
        };
        if !to_cleanup.is_empty() {
            cleanup_sessions_async(to_cleanup).await;
        }
        let (key, media_file_id) = target_info?;

        let (new_sid, new_dir, child) = self
            .spawn_session_dir_and_child(|out_m3u8| {
                build_args(&media_file_id, position_secs, out_m3u8)
            })
            .await?;
        let candidate = HlsSession {
            session_id: new_sid.clone(),
            owner_uid: owner_uid.to_string(),
            media_file_id: media_file_id.clone(),
            position_secs,
            dir: new_dir,
            child: Some(child),
            last_accessed: Instant::now(),
        };

        let (res, discarded) = {
            let now_commit = Instant::now();
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut discarded = Self::drain_expired_locked(
                &mut guard.sessions,
                now_commit,
                self.inner.idle_timeout,
            );
            let still_matches = guard
                .sessions
                .get(&key)
                .is_some_and(|cur| cur.session_id == session_id);
            if !still_matches {
                discarded.push(candidate);
                (Err(HlsError::SessionNotFound), discarded)
            } else {
                if let Some(prev) = guard.sessions.insert(key, candidate) {
                    discarded.push(prev);
                }
                let info = HlsSessionInfo {
                    session_id: new_sid,
                    owner_uid: owner_uid.to_string(),
                    media_file_id,
                    position_secs,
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

    /// Terminate an active HLS session by `session_id`, enforcing ownership by `owner_uid`.
    pub async fn terminate_session_for_user(
        &self,
        owner_uid: &str,
        session_id: &str,
    ) -> std::result::Result<(), HlsError> {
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
                        expired.push(removed);
                    }
                    (Ok(()), expired)
                }
            }
        };
        if !to_cleanup.is_empty() {
            cleanup_sessions_async(to_cleanup).await;
        }
        res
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

    /// Enforce `max_session_bytes` disk quota across all active HLS session directories by
    /// pruning oldest `.ts` / `.m4s` segment files first. Returns total segment files deleted.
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
        tokio::task::spawn_blocking(move || {
            dirs.into_iter()
                .map(|dir| prune_session_dir_to_quota(&dir, max_bytes))
                .sum()
        })
        .await
        .unwrap_or(0)
    }

    /// Clean up stale `monarr-hls-*` orphan directories in `base_dir` left behind by crashed
    /// processes or dead PIDs while preserving live active session directories.
    pub async fn cleanup_orphan_dirs(&self) -> usize {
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
            let global_active: HashSet<PathBuf> = active_hls_dirs()
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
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
                if local_active.contains(&path) || global_active.contains(&path) {
                    continue;
                }
                let stale = match parse_hls_dir_pid(&name) {
                    Some(pid) if pid == my_pid => true,
                    Some(pid) => !is_pid_alive(pid),
                    None => true,
                };
                if stale && std::fs::remove_dir_all(&path).is_ok() {
                    removed += 1;
                }
            }
            removed
        })
        .await
        .unwrap_or(0)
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

fn parse_hls_dir_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("monarr-hls-")?;
    let (pid_part, _) = rest.split_once('-')?;
    pid_part.parse::<u32>().ok()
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
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|st| st.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn prune_session_dir_to_quota(dir: &Path, max_bytes: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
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
        return 0;
    }
    segs.sort_by_key(|(_, _, mt)| *mt);
    let mut removed = 0usize;
    for (p, sz, _) in segs {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(sz);
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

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

        mgr.shutdown_all().await;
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
        std::fs::write(active.session_dir.join("master.m3u8"), b"#EXTM3U\n").unwrap();
        std::fs::write(active.session_dir.join("seg_000.ts"), vec![1u8; 700]).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(active.session_dir.join("seg_001.ts"), vec![2u8; 700]).unwrap();

        let pruned = mgr.enforce_disk_quotas().await;
        assert_eq!(pruned, 1);
        assert!(active.session_dir.join("master.m3u8").exists());
        assert!(!active.session_dir.join("seg_000.ts").exists());
        assert!(active.session_dir.join("seg_001.ts").exists());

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
}
