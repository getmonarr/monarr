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
    SpawnFailed(String),
    Io(String),
}

impl std::fmt::Display for HlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CapacityExceeded { max } => {
                write!(f, "HLS transcode capacity exceeded (max {max} concurrent sessions)")
            }
            Self::InvalidSegment(seg) => write!(f, "invalid HLS segment filename: {seg}"),
            Self::SessionNotFound => write!(f, "no active HLS session for media item"),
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

struct HlsSession {
    session_id: String,
    dir: PathBuf,
    child: Option<Child>,
    last_accessed: Instant,
}

struct HlsManagerInner {
    ffmpeg_bin: String,
    max_sessions: usize,
    idle_timeout: Duration,
    base_dir: PathBuf,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<String, HlsSession>>,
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
        Self {
            inner: Arc::new(HlsManagerInner {
                ffmpeg_bin: ffmpeg_bin.into(),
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

    fn drain_expired_locked(
        sessions: &mut HashMap<String, HlsSession>,
        now: Instant,
        idle_timeout: Duration,
    ) -> Vec<HlsSession> {
        let mut expired_keys = Vec::new();
        for (k, s) in sessions.iter_mut() {
            if let Some(child) = &mut s.child {
                if let Ok(Some(_)) = child.try_wait() {
                    s.child = None;
                }
            }
            if now.saturating_duration_since(s.last_accessed) >= idle_timeout {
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

    /// Start a new HLS transcode session for `media_file_id` or reuse an existing active one.
    pub async fn start_or_reuse(
        &self,
        media_file_id: &str,
        build_args: impl FnOnce(&Path) -> Vec<String>,
    ) -> std::result::Result<HlsStartOutcome, HlsError> {
        let now = Instant::now();
        let (result, expired) = {
            let mut guard = self
                .inner
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);

            if let Some(existing) = guard.get_mut(media_file_id) {
                existing.last_accessed = now;
                let outcome = HlsStartOutcome {
                    session_id: existing.session_id.clone(),
                    session_dir: existing.dir.clone(),
                    reused: true,
                };
                (Ok(outcome), expired)
            } else if guard.len() >= self.inner.max_sessions {
                (
                    Err(HlsError::CapacityExceeded {
                        max: self.inner.max_sessions,
                    }),
                    expired,
                )
            } else {
                let seq = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
                let session_id = format!("monarr-hls-{}-{seq}", std::process::id());
                let session_dir = self.inner.base_dir.join(&session_id);
                if let Err(e) = std::fs::create_dir_all(&session_dir) {
                    (Err(HlsError::Io(e.to_string())), expired)
                } else {
                    let output_m3u8 = session_dir.join("master.m3u8");
                    let args = build_args(&output_m3u8);
                    match Command::new(&self.inner.ffmpeg_bin)
                        .args(&args)
                        .current_dir(&session_dir)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                    {
                        Ok(child) => {
                            let outcome = HlsStartOutcome {
                                session_id: session_id.clone(),
                                session_dir: session_dir.clone(),
                                reused: false,
                            };
                            guard.insert(
                                media_file_id.to_string(),
                                HlsSession {
                                    session_id,
                                    dir: session_dir,
                                    child: Some(child),
                                    last_accessed: now,
                                },
                            );
                            (Ok(outcome), expired)
                        }
                        Err(e) => {
                            let _ = std::fs::remove_dir_all(&session_dir);
                            (Err(HlsError::SpawnFailed(e.to_string())), expired)
                        }
                    }
                }
            }
        };

        if !expired.is_empty() {
            cleanup_sessions_async(expired).await;
        }
        result
    }

    /// Resolve a validated segment path for an active HLS session and refresh its idle timer.
    pub async fn resolve_segment(
        &self,
        media_file_id: &str,
        segment: &str,
    ) -> std::result::Result<(PathBuf, bool), HlsError> {
        let valid_seg = validate_segment_name(segment)?;
        let now = Instant::now();
        let (res, expired) = {
            let mut guard = self
                .inner
                .sessions
                .lock()
                .map_err(|_| HlsError::Io("HLS session lock poisoned".into()))?;
            let expired = Self::drain_expired_locked(&mut guard, now, self.inner.idle_timeout);
            let res = if let Some(s) = guard.get_mut(media_file_id) {
                s.last_accessed = now;
                let still_running = s.child.is_some();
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
        self.inner
            .sessions
            .lock()
            .map(|g| g.len())
            .unwrap_or(0)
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
}
