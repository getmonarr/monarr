use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};

/// Default maximum number of concurrent active HLS transcode sessions.
pub const DEFAULT_MAX_HLS_SESSIONS: usize = 2;

/// Default idle timeout before an HLS session is reaped and its ffmpeg child killed.
pub const DEFAULT_HLS_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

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

struct HlsManagerInner {
    ffmpeg_bin: String,
    ffmpeg_prefix_args: Vec<String>,
    max_sessions: usize,
    idle_timeout: Duration,
    base_dir: PathBuf,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<(String, String), HlsSession>>,
}

impl Drop for HlsManagerInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.sessions.lock() {
            let drained: Vec<HlsSession> = guard.drain().map(|(_, s)| s).collect();
            drop(guard);
            cleanup_sessions_sync(drained);
        }
    }
}

fn cleanup_sessions_sync(sessions: Vec<HlsSession>) {
    for mut s in sessions {
        if let Some(mut child) = s.child.take() {
            let _ = child.start_kill();
            let _ = child.try_wait();
        }
        let _ = std::fs::remove_dir_all(&s.dir);
    }
}

async fn cleanup_sessions_async(sessions: Vec<HlsSession>) {
    for mut s in sessions {
        if let Some(mut child) = s.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        let dir = s.dir;
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&dir)).await;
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
        Self {
            inner: Arc::new(HlsManagerInner {
                ffmpeg_bin: ffmpeg_bin.into(),
                ffmpeg_prefix_args: prefix_args,
                max_sessions,
                idle_timeout,
                base_dir: base_dir.into(),
                next_id: AtomicU64::new(1),
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn max_sessions(&self) -> usize {
        self.inner.max_sessions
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
            Ok(child) => Ok((session_id, session_dir, child)),
            Err(e) => {
                let dir = session_dir.clone();
                let _ = tokio::fs::remove_dir_all(&dir).await;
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
        let (precheck, expired) = {
            let mut guard = self
                .inner
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);

            if let Some(existing) = guard.get_mut(&key) {
                if Self::is_child_alive(&mut existing.child) {
                    existing.last_accessed = now;
                    (
                        Some(Ok(HlsStartOutcome {
                            session_id: existing.session_id.clone(),
                            session_dir: existing.dir.clone(),
                            reused: true,
                        })),
                        expired,
                    )
                } else {
                    if let Some(dead) = guard.remove(&key) {
                        expired.push(dead);
                    }
                    if guard.len() >= self.inner.max_sessions {
                        (
                            Some(Err(HlsError::CapacityExceeded {
                                max: self.inner.max_sessions,
                            })),
                            expired,
                        )
                    } else {
                        (None, expired)
                    }
                }
            } else if guard.len() >= self.inner.max_sessions {
                (
                    Some(Err(HlsError::CapacityExceeded {
                        max: self.inner.max_sessions,
                    })),
                    expired,
                )
            } else {
                (None, expired)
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
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut discarded =
                Self::drain_expired_locked(&mut guard, now_commit, self.inner.idle_timeout);

            if let Some(existing) = guard.get_mut(&key) {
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
                    if let Some(dead) = guard.remove(&key) {
                        discarded.push(dead);
                    }
                    if guard.len() >= self.inner.max_sessions {
                        discarded.push(candidate);
                        (
                            Err(HlsError::CapacityExceeded {
                                max: self.inner.max_sessions,
                            }),
                            discarded,
                        )
                    } else {
                        guard.insert(key, candidate);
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
            } else if guard.len() >= self.inner.max_sessions {
                discarded.push(candidate);
                (
                    Err(HlsError::CapacityExceeded {
                        max: self.inner.max_sessions,
                    }),
                    discarded,
                )
            } else {
                guard.insert(key, candidate);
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
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);
            let res = if let Some(s) = guard.get_mut(&key) {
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
            let Ok(mut guard) = self.inner.sessions.lock() else {
                return Vec::new();
            };
            let expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);
            let infos = guard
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
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);
            let res = match guard.values_mut().find(|s| s.session_id == session_id) {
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

    /// Seek an active HLS session by `session_id` to `position_secs`, enforcing ownership by `owner_uid`.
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
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);
            let found_key = guard
                .iter()
                .find(|(_, s)| s.session_id == session_id)
                .map(|(k, s)| (k.clone(), s.owner_uid == owner_uid, s.media_file_id.clone()));

            match found_key {
                None => (Err(HlsError::SessionNotFound), expired),
                Some((_, false, _)) => (Err(HlsError::Forbidden), expired),
                Some((key, true, media_file_id)) => {
                    if let Some(old) = guard.remove(&key) {
                        expired.push(old);
                    }
                    (Ok((key, media_file_id)), expired)
                }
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
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut discarded =
                Self::drain_expired_locked(&mut guard, now_commit, self.inner.idle_timeout);
            if guard.len() >= self.inner.max_sessions {
                discarded.push(candidate);
                (
                    Err(HlsError::CapacityExceeded {
                        max: self.inner.max_sessions,
                    }),
                    discarded,
                )
            } else {
                if let Some(prev) = guard.insert(key, candidate) {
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
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let mut expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);
            let found_key = guard
                .iter()
                .find(|(_, s)| s.session_id == session_id)
                .map(|(k, s)| (k.clone(), s.owner_uid == owner_uid));
            match found_key {
                None => (Err(HlsError::SessionNotFound), expired),
                Some((_, false)) => (Err(HlsError::Forbidden), expired),
                Some((key, true)) => {
                    if let Some(removed) = guard.remove(&key) {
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
            let Ok(mut guard) = self.inner.sessions.lock() else {
                return 0;
            };
            Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout)
        };
        let count = expired.len();
        if count > 0 {
            cleanup_sessions_async(expired).await;
        }
        count
    }

    /// Return current active (non-expired) session count after reaping expired sessions.
    pub async fn active_count(&self) -> usize {
        let _ = self.reap_expired().await;
        self.inner.sessions.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Terminate all active HLS sessions and delete their temporary directories.
    pub async fn shutdown_all(&self) {
        let all: Vec<HlsSession> = {
            let Ok(mut guard) = self.inner.sessions.lock() else {
                return;
            };
            guard.drain().map(|(_, s)| s).collect()
        };
        cleanup_sessions_async(all).await;
    }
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
}
