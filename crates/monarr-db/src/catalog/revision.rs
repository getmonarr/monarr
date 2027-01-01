//! Independent evidence of the bytes bound to a media mapping. All file I/O,
//! including the first digest, runs off the database actor and async executor.
use super::{build_media_file, map_raw_media_file, Database, MediaFileEntry, IDENTITY_HOLD};
use monarr_core::{MonarrError, Result};
use ring::digest::{Context, SHA256};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

mod audit;
mod recent;
mod transfer_badges;
pub use recent::InodeWatch;
pub(crate) use recent::Recent;

#[derive(Clone)]
pub struct Revision {
    pub(super) digest: Vec<u8>,
    pub(super) token: String,
}

fn db_error(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

impl Revision {
    pub fn sha256(&self) -> String {
        use std::fmt::Write;
        self.digest
            .iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    }

    /// Immediately before commit, check that the just-hashed file is still
    /// at this path with the same identity and complete change stamp.
    pub fn check_current(&self, file: &MediaFileEntry) -> Result<()> {
        let meta = file.path.symlink_metadata()?;
        if !matches_entry(&meta, file) || stamp(&meta) != self.token {
            return Err(MonarrError::Policy(
                "media revision changed before commit".into(),
            ));
        }
        Ok(())
    }

    // New mappings establish a baseline. Existing mappings can refresh only
    // the stat shortcut, never their digest, even during concurrent rescans.
    pub fn record(&self, conn: &Connection, id: &str) -> Result<()> {
        let changed = conn.execute(
            "INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES (?1,?2,?3)
             ON CONFLICT(media_file_id) DO UPDATE SET stat_token = excluded.stat_token
             WHERE media_file_revisions.sha256 = excluded.sha256",
            params![id, self.digest, self.token],
        ).map_err(db_error)?;
        if changed == 0 {
            return Err(MonarrError::Policy("media revision conflict".into()));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn stamp(meta: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.mtime(),
        meta.mtime_nsec()
    )
}

#[cfg(not(unix))]
fn stamp(meta: &Metadata) -> String {
    format!("{}:{:?}", meta.len(), meta.modified().ok())
}

#[cfg(unix)]
fn open_regular(file: &MediaFileEntry) -> Option<File> {
    use rustix::fs::{open, Mode, OFlags};
    open(
        &file.path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()
    .map(File::from)
}

#[cfg(not(unix))]
fn open_regular(file: &MediaFileEntry) -> Option<File> {
    File::open(&file.path).ok()
}

#[cfg(target_os = "linux")]
fn advise_dontneed(file: &File) {
    let _ = rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed);
}

#[cfg(not(target_os = "linux"))]
fn advise_dontneed(_: &File) {}

enum Observation {
    Changed,
    Present(Revision, File),
}

struct CallerCancelOnDrop(Arc<AtomicBool>);

impl Drop for CallerCancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

// Badge checks are bounded stat/identity comparisons. They must not wait
// behind full movie hashes or grant admission to any byte-reading mode.
fn badge_admission() -> Arc<dyn monarr_core::ByteVerificationAdmission> {
    static GATE: std::sync::OnceLock<Arc<dyn monarr_core::ByteVerificationAdmission>> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| Arc::new(crate::actor::StandaloneByteVerifyGate::default()))
        .clone()
}

async fn run_byte_verify_blocking<F, T>(
    gate: Arc<dyn monarr_core::ByteVerificationAdmission>,
    interactive: bool,
    work: F,
) -> Result<T>
where
    F: FnOnce(&AtomicBool) -> T + Send + 'static,
    T: Send + 'static,
{
    let permit = gate.acquire_byte_verify(interactive).await?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_guard = CallerCancelOnDrop(Arc::clone(&cancelled));
    let worker_cancel = Arc::clone(&cancelled);
    let result = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let _worker_exit = test_hooks::WorkerExitGuard;
        let _permit = permit;
        work(&worker_cancel)
    })
    .await
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    drop(cancel_guard);
    Ok(result)
}

#[cfg(test)]
mod test_hooks {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex, OnceLock};
    use tokio::sync::Notify;

    struct PauseBarrier {
        entered: Arc<Notify>,
        exited: Arc<Notify>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
        observed_cancel: Arc<AtomicBool>,
    }

    static COUNTS: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

    pub(super) fn count(path: &Path, len: usize) {
        if let Some(bytes) = COUNTS
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|counts| counts.get_mut(path))
        {
            *bytes += len as u64;
        }
    }

    pub(super) fn measure(path: &Path) -> u64 {
        COUNTS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(path.to_path_buf(), 0)
            .unwrap_or(0)
    }

    static BARRIERS: OnceLock<Mutex<HashMap<PathBuf, PauseBarrier>>> = OnceLock::new();

    thread_local! {
        static PENDING_WORKER_EXITS: RefCell<Vec<Arc<Notify>>> = const { RefCell::new(Vec::new()) };
    }

    fn map() -> &'static Mutex<HashMap<PathBuf, PauseBarrier>> {
        BARRIERS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) struct WorkerExitGuard;

    impl Drop for WorkerExitGuard {
        fn drop(&mut self) {
            PENDING_WORKER_EXITS.with(|exits| {
                for notify in exits.borrow_mut().drain(..) {
                    notify.notify_waiters();
                }
            });
        }
    }

    pub(super) struct TestBarrierHandle {
        path: PathBuf,
        pub(super) entered: Arc<Notify>,
        pub(super) exited: Arc<Notify>,
        pub(super) observed_cancel: Arc<AtomicBool>,
        release_tx: Option<mpsc::Sender<()>>,
    }

    impl TestBarrierHandle {
        pub(super) fn release(&mut self) {
            if let Some(tx) = self.release_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    impl Drop for TestBarrierHandle {
        fn drop(&mut self) {
            self.release();
            map()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.path);
        }
    }

    pub(super) fn arm(path: PathBuf) -> TestBarrierHandle {
        let (tx, rx) = mpsc::channel();
        let entered = Arc::new(Notify::new());
        let exited = Arc::new(Notify::new());
        let observed_cancel = Arc::new(AtomicBool::new(false));
        map().lock().unwrap_or_else(|e| e.into_inner()).insert(
            path.clone(),
            PauseBarrier {
                entered: Arc::clone(&entered),
                exited: Arc::clone(&exited),
                release: Mutex::new(Some(rx)),
                observed_cancel: Arc::clone(&observed_cancel),
            },
        );
        TestBarrierHandle {
            path,
            entered,
            exited,
            observed_cancel,
            release_tx: Some(tx),
        }
    }

    pub(super) fn maybe_wait(path: &Path, cancelled: &AtomicBool) {
        let rx_and_notifies = {
            let mut guard = map().lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.get_mut(path) else {
                return;
            };
            let Some(rx) = entry
                .release
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            else {
                return;
            };
            (
                Arc::clone(&entry.entered),
                Arc::clone(&entry.exited),
                Arc::clone(&entry.observed_cancel),
                rx,
            )
        };
        let (entered, exited, observed_cancel, rx) = rx_and_notifies;
        PENDING_WORKER_EXITS.with(|exits| exits.borrow_mut().push(exited));
        entered.notify_waiters();
        let _ = rx.recv();
        observed_cancel.store(cancelled.load(Ordering::Acquire), Ordering::SeqCst);
    }
}

fn matches_entry(meta: &Metadata, file: &MediaFileEntry) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.dev(), meta.ino()) != (file.dev, file.ino) {
            return false;
        }
    }
    meta.is_file() && meta.len() != 0 && meta.len() == file.size_bytes
}

fn precise_identity(meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.dev() != 0 && meta.ino() != 0 && meta.ctime() > 0 && meta.ctime_nsec() > 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

const ORIGINAL_CTIME_SETTLE_SECS: i64 = 5;

fn ctime_is_settled(meta: &Metadata, now_secs: i64, min_age_secs: i64) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        precise_identity(meta) && now_secs.saturating_sub(meta.ctime()) >= min_age_secs
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, now_secs, min_age_secs);
        false
    }
}

fn ctime_settled(meta: &Metadata, min_age_secs: i64) -> bool {
    ctime_is_settled(meta, chrono::Utc::now().timestamp(), min_age_secs)
}

fn original_stat_matches_baseline(
    file: &MediaFileEntry,
    baseline: &Revision,
    min_ctime_age_secs: i64,
) -> bool {
    if baseline.digest.len() != 32 {
        return false;
    }
    let Ok(meta) = file.path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() || !matches_entry(&meta, file) || !ctime_settled(&meta, min_ctime_age_secs) {
        return false;
    }
    let token = stamp(&meta);
    if token != baseline.token {
        return false;
    }
    let Some(handle) = open_regular(file) else {
        return false;
    };
    let (Ok(named), Ok(opened)) = (file.path.symlink_metadata(), handle.metadata()) else {
        return false;
    };
    matches_entry(&named, file)
        && matches_entry(&opened, file)
        && stamp(&named) == token
        && stamp(&opened) == token
        && ctime_settled(&opened, min_ctime_age_secs)
}

#[derive(Clone, Copy)]
enum Check<'a> {
    // Explicit integrity checks and general descriptor opens always read all bytes.
    Full,
    // Only a recent, continuously watched local full read can satisfy this.
    Verified(&'a Revision),
    // Passive discovery and metadata listings only. Never primes Recent.
    Inventory(&'a Revision),
    // Metadata only. Drift hides the candidate without reading or updating a file.
    Badge(&'a Revision),
}

// Missing, inaccessible and racing paths are inconclusive. Compare both names
// and descriptor stamps even when no media bytes are needed.
fn observe_cancellable(
    file: &MediaFileEntry,
    cancelled: &AtomicBool,
    check: Check<'_>,
    recent: Option<&Recent>,
) -> Option<Observation> {
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let meta = file.path.symlink_metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if !matches_entry(&meta, file) {
        return Some(Observation::Changed);
    }
    let token = stamp(&meta);
    let mut handle = open_regular(file)?;
    let stable = |handle: &File| -> Option<()> {
        let named = file.path.symlink_metadata().ok()?;
        let opened = handle.metadata().ok()?;
        (!cancelled.load(Ordering::Acquire)
            && matches_entry(&named, file)
            && matches_entry(&opened, file)
            && stamp(&opened) == token
            && stamp(&named) == token)
            .then_some(())
    };
    stable(&handle)?;
    let precise = precise_identity(&meta);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let _reading = match (check, recent) {
        (Check::Verified(_), Some(cache)) if precise => Some(cache.begin(&token, cancelled)?),
        _ => None,
    };
    if let Check::Badge(expected) = check {
        if !precise || expected.token != token || expected.digest.len() != 32 {
            return None;
        }
        stable(&handle)?;
        return Some(Observation::Present(expected.clone(), handle));
    }
    if let Check::Verified(expected) | Check::Inventory(expected) = check {
        if precise
            && expected.token == token
            && expected.digest.len() == 32
            && (matches!(check, Check::Inventory(_)) || recent.is_some_and(|r| r.lookup(expected)))
        {
            if matches!(check, Check::Verified(_)) {
                advise_dontneed(&handle);
            }
            stable(&handle)?;
            return Some(Observation::Present(expected.clone(), handle));
        }
    }
    advise_dontneed(&handle);
    let watch = recent
        .filter(|_| precise)
        .and_then(|_| recent::Watch::start(&handle));
    stable(&handle)?;
    let phase = match check {
        Check::Full => "installed_verify",
        Check::Verified(_) | Check::Inventory(_) | Check::Badge(_) => "reverify",
    };
    let progress = monarr_core::ByteVerifyProgressGuard::start(
        phase,
        file.dev,
        file.ino,
        meta.len(),
        file.source_info_hash.as_deref(),
    );
    let mut context = Context::new(&SHA256);
    let mut remaining = meta.len();
    let mut buffer = vec![0; remaining.min(1024 * 1024) as usize];
    while remaining > 0 {
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        let len = remaining.min(buffer.len() as u64) as usize;
        handle.read_exact(&mut buffer[..len]).ok()?;
        context.update(&buffer[..len]);
        remaining -= len as u64;
        progress.advance(len as u64);
        #[cfg(test)]
        {
            test_hooks::count(&file.path, len);
            test_hooks::maybe_wait(&file.path, cancelled);
        }
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
    }
    advise_dontneed(&handle);
    drop(progress);
    handle.rewind().ok()?;
    let digest = context.finish().as_ref().to_vec();
    stable(&handle)?;
    let revision = Revision {
        digest,
        token: token.clone(),
    };
    if let (Some(recent), Some(watch)) = (recent, watch) {
        if !watch.clean() {
            return None;
        }
        recent.remember(&revision, watch);
    }
    Some(Observation::Present(revision, handle))
}

/// Non-hashing fast path for multi-file pages. Returns `Ok(obs)` when the
/// outcome is settled by metadata or a clean `Recent` watch with zero byte
/// reads, or `Err(())` when this individual file requires a per-file byte-read
/// permit.
fn observe_fast_cancellable(
    file: &MediaFileEntry,
    cancelled: &AtomicBool,
    check: Check<'_>,
    recent: Option<&Recent>,
    keep_handle: bool,
) -> std::result::Result<Option<Observation>, ()> {
    if cancelled.load(Ordering::Acquire) {
        return Ok(None);
    }
    let Some(meta) = file.path.symlink_metadata().ok() else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    if !matches_entry(&meta, file) {
        return Ok(Some(Observation::Changed));
    }
    if matches!(check, Check::Full) {
        return Err(());
    }
    let token = stamp(&meta);
    let Some(handle) = open_regular(file) else {
        return Ok(None);
    };
    let is_stable = || -> bool {
        let Some(named) = file.path.symlink_metadata().ok() else {
            return false;
        };
        let Some(opened) = handle.metadata().ok() else {
            return false;
        };
        !cancelled.load(Ordering::Acquire)
            && matches_entry(&named, file)
            && matches_entry(&opened, file)
            && stamp(&opened) == token
            && stamp(&named) == token
    };
    if !is_stable() {
        return Ok(None);
    }
    let precise = precise_identity(&meta);
    match check {
        Check::Full => Err(()),
        Check::Badge(expected) => {
            if !precise || expected.token != token || expected.digest.len() != 32 || !is_stable() {
                return Ok(None);
            }
            Ok(Some(Observation::Present(expected.clone(), handle)))
        }
        Check::Inventory(expected) => {
            if precise && expected.token == token && expected.digest.len() == 32 {
                if !is_stable() {
                    return Ok(None);
                }
                return Ok(Some(Observation::Present(expected.clone(), handle)));
            }
            Err(())
        }
        Check::Verified(expected) => {
            if precise && expected.token == token && expected.digest.len() == 32 {
                if recent.is_some_and(|r| r.is_reading(&token)) {
                    return Err(());
                }
                if recent.is_some_and(|r| r.lookup(expected)) {
                    if keep_handle {
                        advise_dontneed(&handle);
                    }
                    if !is_stable() {
                        return Ok(None);
                    }
                    return Ok(Some(Observation::Present(expected.clone(), handle)));
                }
            }
            Err(())
        }
    }
}

pub(super) struct Captured {
    pub(super) file: MediaFileEntry,
    pub(super) previous: Option<String>,
    pub(super) baseline: Option<Revision>,
    pub(super) revision: Option<Revision>,
}

struct VerifiedMediainfoWrite {
    file: MediaFileEntry,
    now: String,
    json: String,
    fingerprint: String,
}

#[derive(Clone, Copy)]
enum PageMode {
    Open,
    Playback,
    Single,
    Bulk,
    Inventory,
    Badge,
}

impl MediaFileEntry {
    /// Don't decorate a row that was replaced between listing and verification.
    pub fn is_monarr_verified(&self, verified: &HashMap<String, Self>) -> bool {
        verified.get(&self.id).is_some_and(|other| {
            self.catalog_item_id == other.catalog_item_id
                && self.path == other.path
                && self.dev == other.dev
                && self.ino == other.ino
                && self.size_bytes == other.size_bytes
                && self.imported_at == other.imported_at
                && self.source_info_hash == other.source_info_hash
        })
    }
}

impl Database {
    /// Capture before entering the publication transaction, routing through any
    /// live runtime admission controller or falling back to the standalone gate.
    pub async fn capture_media_revision(file: &MediaFileEntry) -> Result<Revision> {
        Self::capture_revision_with_gate(
            file,
            crate::actor::resolve_capture_byte_verify_gate(),
            None,
        )
        .await
    }

    /// Capture an on-disk media revision through this database's active byte-verification
    /// admission controller.
    pub async fn capture_file_revision(&self, file: &MediaFileEntry) -> Result<Revision> {
        Self::capture_revision_with_gate(
            file,
            self.byte_verify_admission_arc(),
            Some(self.actor.recent_revisions.clone()),
        )
        .await
    }

    /// Adopt an already-computed SHA-256 digest from an atomic staging publication
    /// with zero redundant disk byte reads when `O_NOFOLLOW` `fstat`/`lstat` confirms
    /// `(dev, ino, size, mtime)` is unchanged across installation and any active
    /// `content_watch` remains clean. Returns `None` on any metadata drift or race so
    /// the caller falls back to a full `capture_file_revision` read.
    pub fn adopt_staged_file_revision(
        &self,
        file: &MediaFileEntry,
        sha256_hex: &str,
        expected_stat: (u64, u64, u64, (i64, i64)),
        content_watch: Option<&InodeWatch>,
    ) -> Option<Revision> {
        if sha256_hex.len() != 64 {
            return None;
        }
        let mut digest = Vec::with_capacity(32);
        for chunk in sha256_hex.as_bytes().as_chunks::<2>().0 {
            let s = std::str::from_utf8(chunk).ok()?;
            digest.push(u8::from_str_radix(s, 16).ok()?);
        }
        if content_watch.is_some_and(|w| !w.clean()) {
            return None;
        }
        let named_before = file.path.symlink_metadata().ok()?;
        if !named_before.is_file() || !matches_entry(&named_before, file) {
            return None;
        }
        let token = stamp(&named_before);
        let handle = open_regular(file)?;
        let opened = handle.metadata().ok()?;
        let named_after = file.path.symlink_metadata().ok()?;
        if !matches_entry(&opened, file)
            || !matches_entry(&named_after, file)
            || stamp(&opened) != token
            || stamp(&named_after) != token
        {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let actual = (
                opened.dev(),
                opened.ino(),
                opened.len(),
                (opened.mtime(), opened.mtime_nsec()),
            );
            if actual != expected_stat {
                return None;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = expected_stat;
            return None;
        }
        let watch = precise_identity(&opened)
            .then(|| recent::Watch::start(&handle))
            .flatten();
        if content_watch.is_some_and(|w| !w.clean()) {
            return None;
        }
        let recheck_opened = handle.metadata().ok()?;
        let recheck_named = file.path.symlink_metadata().ok()?;
        if stamp(&recheck_opened) != token || stamp(&recheck_named) != token {
            return None;
        }
        let revision = Revision { digest, token };
        if let Some(watch) = watch {
            if !watch.clean() {
                return None;
            }
            self.actor.recent_revisions.remember(&revision, watch);
        }
        Some(revision)
    }

    async fn load_file_baseline(&self, file_id: &str) -> Result<Option<Revision>> {
        let id = file_id.to_owned();
        self.with_conn_background(move |conn| {
            conn.query_row(
                "SELECT sha256, stat_token FROM media_file_revisions WHERE media_file_id=?1",
                params![id],
                |r| {
                    Ok(Revision {
                        digest: r.get(0)?,
                        token: r.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(db_error)
        })
        .await
    }

    /// Verify a kept replacement copy against its recorded baseline SHA-256.
    /// Reuses an active, clean in-process kernel watch (`Recent`) with zero byte
    /// reads, and otherwise hashes the full file through `ByteVerificationAdmission`.
    pub async fn verify_kept_file_revision(
        &self,
        file: &MediaFileEntry,
        expected_sha256: &str,
    ) -> Result<Revision> {
        let Some(baseline) = self.load_file_baseline(&file.id).await? else {
            return Err(MonarrError::Policy(
                "The kept copy has no matching recorded checksum.".into(),
            ));
        };
        if baseline.digest.len() != 32 || !baseline.sha256().eq_ignore_ascii_case(expected_sha256) {
            return Err(MonarrError::Policy(
                "The kept copy has no matching recorded checksum.".into(),
            ));
        }
        let file = file.clone();
        let expected = expected_sha256.to_owned();
        let recent = self.actor.recent_revisions.clone();
        let obs =
            run_byte_verify_blocking(self.byte_verify_admission_arc(), true, move |cancelled| {
                observe_cancellable(&file, cancelled, Check::Verified(&baseline), Some(&recent))
            })
            .await?;
        match obs {
            Some(Observation::Present(revision, _))
                if revision.sha256().eq_ignore_ascii_case(&expected) =>
            {
                Ok(revision)
            }
            Some(Observation::Present(_, _)) => Err(MonarrError::Policy(
                "The kept copy contents no longer match its recorded checksum.".into(),
            )),
            _ => Err(MonarrError::Policy(
                "The kept copy could not be verified on disk.".into(),
            )),
        }
    }

    /// Verify an original file scheduled for deletion. When the live `O_NOFOLLOW`
    /// descriptor matches the recorded 32-byte baseline's exact `stat_token` and
    /// `ctime` has settled at least 5 seconds in the past, skip full re-hashing
    /// (zero byte reads, zero `byte_verify` permits). Otherwise fall back to full
    /// SHA-256 verification via `verify_kept_file_revision`.
    pub async fn verify_original_for_deletion(
        &self,
        file: &MediaFileEntry,
        expected_sha256: &str,
    ) -> Result<Revision> {
        let Some(baseline) = self.load_file_baseline(&file.id).await? else {
            return Err(MonarrError::Policy(
                "The original file has no matching recorded checksum.".into(),
            ));
        };
        if baseline.digest.len() != 32 || !baseline.sha256().eq_ignore_ascii_case(expected_sha256) {
            return Err(MonarrError::Policy(
                "The original file has no matching recorded checksum.".into(),
            ));
        }
        let file_check = file.clone();
        let baseline_check = baseline.clone();
        let settled_match = tokio::task::spawn_blocking(move || {
            original_stat_matches_baseline(&file_check, &baseline_check, ORIGINAL_CTIME_SETTLE_SECS)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
        if settled_match {
            return Ok(baseline);
        }
        self.verify_kept_file_revision(file, expected_sha256)
            .await
            .map_err(|_| {
                MonarrError::Policy(
                    "The original file contents no longer match its recorded checksum.".into(),
                )
            })
    }

    /// Verify only the proposed episode pair. Unlike opening a managed file,
    /// reviewing a preference may never change an owner or create a baseline.
    pub async fn check_episode_preference_revision(
        &self,
        file: &MediaFileEntry,
        expected: Option<&str>,
    ) -> Result<Option<Revision>> {
        let row = file.clone();
        let baseline = self
            .with_conn_background(move |conn| {
                let scope = super::RestrictedInodeScope::load(conn)?;
                let Some(path) = row.path.to_str() else {
                    return Ok(None);
                };
                if scope.is_restricted(path, row.dev as i64, row.ino as i64) {
                    return Ok(None);
                }
                conn.query_row(
                    "SELECT r.sha256, r.stat_token FROM media_files f
                 JOIN catalog_items c ON c.id=f.catalog_item_id
                 LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
                 WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3
                 AND f.dev=?4 AND f.ino=?5 AND f.size_bytes=?6
                 AND f.superseded=0 AND c.kind='tv'",
                    params![
                        row.id,
                        row.catalog_item_id,
                        path,
                        row.dev as i64,
                        row.ino as i64,
                        row.size_bytes as i64
                    ],
                    |r| match r.get::<_, Option<Vec<u8>>>(0)? {
                        Some(digest) => Ok(Some(Revision {
                            digest,
                            token: r.get(1)?,
                        })),
                        None => Ok(None),
                    },
                )
                .optional()
                .map_err(db_error)
            })
            .await?;
        let Some(baseline) = baseline else {
            return Ok(None);
        };
        if baseline.as_ref().map(Revision::sha256).as_deref() != expected {
            return Ok(None);
        }
        let file = file.clone();
        let recent = self.actor.recent_revisions.clone();
        run_byte_verify_blocking(self.byte_verify_admission_arc(), false, move |cancelled| {
            let check = baseline.as_ref().map_or(Check::Full, Check::Verified);
            match observe_cancellable(&file, cancelled, check, Some(&recent)) {
                Some(Observation::Present(proof, _))
                    if baseline.is_none_or(|r| r.digest == proof.digest) =>
                {
                    Some(proof)
                }
                _ => None,
            }
        })
        .await
    }

    async fn capture_revision_with_gate(
        file: &MediaFileEntry,
        gate: Arc<dyn monarr_core::ByteVerificationAdmission>,
        recent: Option<Arc<Recent>>,
    ) -> Result<Revision> {
        let file = file.clone();
        run_byte_verify_blocking(gate, true, move |cancelled| {
            match observe_cancellable(&file, cancelled, Check::Full, recent.as_deref()) {
                Some(Observation::Present(revision, _)) => Ok(revision),
                _ => Err(MonarrError::Policy("media revision unavailable".into())),
            }
        })
        .await?
    }

    pub(super) async fn capture_revisions(
        &self,
        files: Vec<MediaFileEntry>,
        discovery: bool,
    ) -> Result<Vec<Captured>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        const METADATA_LOOKUP_CHUNK_SIZE: usize = 1_000;
        let mut batch = Vec::with_capacity(files.len());
        let mut files_iter = files.into_iter();
        while files_iter.len() > 0 {
            let chunk: Vec<MediaFileEntry> = files_iter
                .by_ref()
                .take(METADATA_LOOKUP_CHUNK_SIZE)
                .collect();
            let has_more = files_iter.len() > 0;
            let lookup_op = move |conn: &mut Connection| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT f.id,r.sha256,r.stat_token,f.superseded,f.dev,f.ino,f.size_bytes
                         FROM media_files f LEFT JOIN media_file_revisions r ON r.media_file_id=f.id
                         WHERE f.path=?1",
                    )
                    .map_err(db_error)?;
                let mut chunk_batch = Vec::with_capacity(chunk.len());
                for file in chunk {
                    let previous = stmt
                        .query_row(params![file.path.to_string_lossy()], |row| {
                            let digest: Option<Vec<u8>> = row.get(1)?;
                            let token: Option<String> = row.get(2)?;
                            let same = row.get::<_, i64>(4)? == file.dev as i64
                                && row.get::<_, i64>(5)? == file.ino as i64
                                && row.get::<_, i64>(6)? == file.size_bytes as i64;
                            let skip = row.get::<_, i64>(3)? != 0 || (digest.is_none() && same);
                            Ok((
                                row.get::<_, String>(0)?,
                                skip,
                                digest
                                    .zip(token)
                                    .map(|(digest, token)| Revision { digest, token }),
                            ))
                        })
                        .optional()
                        .map_err(db_error)?;
                    // Scans cannot clear a hold or bless an unproven legacy
                    // mapping, so avoid a library-wide read on every scan.
                    if discovery && previous.as_ref().is_some_and(|(_, skip, _)| *skip) {
                        continue;
                    }
                    chunk_batch.push((file, previous));
                }
                Ok(chunk_batch)
            };
            let mut chunk_batch = if discovery {
                self.with_conn_background(lookup_op).await?
            } else {
                self.with_conn(lookup_op).await?
            };
            batch.append(&mut chunk_batch);
            if has_more {
                tokio::task::yield_now().await;
            }
        }
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let mut captured = Vec::with_capacity(batch.len());
        let mut input = batch.into_iter();
        while input.len() > 0 {
            let page: Vec<_> = input.by_ref().take(100).collect();
            // Explicit imports already hash every byte. Watch that read so an
            // immediate Play can reuse it once the matching mapping commits.
            // Passive discovery (including a matching stat token) never primes it.
            let recent = (!discovery).then(|| self.actor.recent_revisions.clone());
            let gate = self.byte_verify_admission_arc();
            if discovery {
                // Resolve unchanged stat-token rows in one fast non-hashing check
                // so a single byte_verify permit is never held across multi-file reads.
                let (mut resolved, pending) =
                    run_byte_verify_blocking(gate.clone(), false, move |cancelled| {
                        let mut slots: Vec<Option<Captured>> =
                            (0..page.len()).map(|_| None).collect();
                        let mut pending = Vec::new();
                        for (idx, (file, previous)) in page.into_iter().enumerate() {
                            if cancelled.load(Ordering::Acquire) {
                                break;
                            }
                            if let Some((_, _, Some(ref baseline))) = previous {
                                if let Ok(obs) = observe_fast_cancellable(
                                    &file,
                                    cancelled,
                                    Check::Inventory(baseline),
                                    None,
                                    false,
                                ) {
                                    let revision = match obs {
                                        Some(Observation::Present(rev, _)) => Some(rev),
                                        _ => None,
                                    };
                                    let (prev_id, base) = match previous {
                                        Some((id, _, base)) => (Some(id), base),
                                        None => (None, None),
                                    };
                                    slots[idx] = Some(Captured {
                                        file,
                                        previous: prev_id,
                                        baseline: base,
                                        revision,
                                    });
                                    continue;
                                }
                            }
                            pending.push((idx, file, previous));
                        }
                        (slots, pending)
                    })
                    .await?;
                for (idx, file, previous) in pending {
                    let item = run_byte_verify_blocking(gate.clone(), false, move |cancelled| {
                        let check = match &previous {
                            Some((_, _, Some(baseline))) => Check::Inventory(baseline),
                            _ => Check::Full,
                        };
                        let revision = match observe_cancellable(&file, cancelled, check, None) {
                            Some(Observation::Present(revision, _)) => Some(revision),
                            _ => None,
                        };
                        let (previous, baseline) = match previous {
                            Some((id, _, baseline)) => (Some(id), baseline),
                            None => (None, None),
                        };
                        Captured {
                            file,
                            previous,
                            baseline,
                            revision,
                        }
                    })
                    .await?;
                    resolved[idx] = Some(item);
                }
                for item in resolved.into_iter().flatten() {
                    captured.push(item);
                }
            } else {
                // Explicit registration reads every file; acquire one permit per file.
                for (file, previous) in page {
                    let recent = recent.clone();
                    let item = run_byte_verify_blocking(gate.clone(), false, move |cancelled| {
                        let revision = match observe_cancellable(
                            &file,
                            cancelled,
                            Check::Full,
                            recent.as_deref(),
                        ) {
                            Some(Observation::Present(revision, _)) => Some(revision),
                            _ => None,
                        };
                        let (previous, baseline) = match previous {
                            Some((id, _, baseline)) => (Some(id), baseline),
                            None => (None, None),
                        };
                        Captured {
                            file,
                            previous,
                            baseline,
                            revision,
                        }
                    })
                    .await?;
                    captured.push(item);
                }
            }
        }
        Ok(captured)
    }

    /// Re-establish a pre-0042 mapping only from an independently trusted
    /// full-file digest. Discovery and playback never establish this trust.
    pub async fn verify_legacy_media_file(&self, id: &str, trusted_sha256: &[u8]) -> Result<bool> {
        let Some(file) = self.get_media_file(id).await? else {
            return Ok(false);
        };
        let revision = self.capture_file_revision(&file).await?;
        if revision.digest != trusted_sha256 {
            return Ok(false);
        }
        self.with_conn(move |conn| {
            let tx = conn.unchecked_transaction().map_err(db_error)?;
            let current: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                 WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3 AND f.size_bytes=?4
                   AND f.dev=?5 AND f.ino=?6 AND f.superseded=0 AND NOT monarr_restricted_kind(c.kind)
                   AND NOT EXISTS (SELECT 1 FROM media_file_revisions WHERE media_file_id=f.id))",
                params![file.id,file.catalog_item_id,file.path.to_string_lossy(),
                        file.size_bytes as i64,file.dev as i64,file.ino as i64],
                |r| r.get(0),
            ).map_err(db_error)?;
            if !current {return Ok(false);}
            revision.record(&tx, &file.id)?;
            tx.execute("UPDATE media_file_details SET mediainfo_json=NULL,
                        mediainfo_probed_at=NULL, mediainfo_fingerprint=NULL WHERE media_file_id=?1",
                        params![file.id]).map_err(db_error)?;
            tx.commit().map_err(db_error)?;
            Ok(true)
        }).await
    }

    async fn prepare_verified_mediainfo(
        &self,
        id: &str,
        info: &monarr_core::MediaInfoSummary,
        fingerprint: &str,
    ) -> Result<VerifiedMediainfoWrite> {
        let file = self
            .verified_media_file(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound("media file".into()))?;
        let json = serde_json::to_string(info)
            .map_err(|e| MonarrError::Internal(format!("serialize mediainfo failed: {e}")))?;
        Ok(VerifiedMediainfoWrite {
            file,
            now: chrono::Utc::now().to_rfc3339(),
            json,
            fingerprint: fingerprint.to_string(),
        })
    }

    fn upsert_verified_mediainfo(conn: &Connection, write: &VerifiedMediainfoWrite) -> Result<()> {
        let changed = conn
            .execute(
                "INSERT INTO media_file_details
                   (media_file_id, node_ids_json, quality_json, custom_formats_json,
                    languages_json, updated_at, mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint)
                 SELECT ?1, '[]', '{}', '[]', '[]', ?2, ?3, ?2, ?4
                 FROM media_files f JOIN catalog_items c ON c.id = f.catalog_item_id
                 WHERE f.id = ?1 AND f.superseded = 0 AND NOT monarr_restricted_kind(c.kind)
                   AND f.path = ?5 AND f.catalog_item_id = ?6
                 ON CONFLICT(media_file_id) DO UPDATE SET
                    mediainfo_json = excluded.mediainfo_json,
                    mediainfo_probed_at = excluded.mediainfo_probed_at,
                    mediainfo_fingerprint = excluded.mediainfo_fingerprint,
                    updated_at = excluded.updated_at",
                params![
                    write.file.id,
                    write.now,
                    write.json,
                    write.fingerprint,
                    write.file.path.to_string_lossy(),
                    write.file.catalog_item_id
                ],
            )
            .map_err(db_error)?;
        if changed == 0 {
            return Err(MonarrError::NotFound("media file".into()));
        }
        Ok(())
    }

    /// All probe producers use the same active mapping and revision gate.
    pub async fn save_verified_mediainfo(
        &self,
        id: &str,
        info: &monarr_core::MediaInfoSummary,
        fingerprint: &str,
    ) -> Result<()> {
        let write = self
            .prepare_verified_mediainfo(id, info, fingerprint)
            .await?;
        self.with_conn(move |conn| Self::upsert_verified_mediainfo(conn, &write))
            .await
    }

    /// Fence probe persistence to an active, non-dry-run postprocess job lease.
    pub async fn save_verified_mediainfo_fenced(
        &self,
        id: &str,
        info: &monarr_core::MediaInfoSummary,
        fingerprint: &str,
        job_id: &str,
        lease_owner: &str,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> Result<()> {
        if job_id.trim().is_empty() || lease_owner.trim().is_empty() {
            return Err(MonarrError::Policy(
                "postprocess job lease identity required".into(),
            ));
        }
        if cancelled() {
            return Err(MonarrError::Policy("postprocess job lost its claim".into()));
        }
        let write = self
            .prepare_verified_mediainfo(id, info, fingerprint)
            .await?;
        if cancelled() {
            return Err(MonarrError::Policy("postprocess job lost its claim".into()));
        }
        let job_id = job_id.to_string();
        let lease_owner = lease_owner.to_string();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let current: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM postprocess_jobs
                     WHERE id=?1 AND status='running' AND lease_owner=?2 AND dry_run=0
                       AND julianday(lease_expires_at) > julianday('now'))",
                    params![job_id, lease_owner],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if !current || cancelled() {
                return Err(MonarrError::Policy("postprocess job lost its claim".into()));
            }
            Self::upsert_verified_mediainfo(&tx, &write)?;
            tx.commit().map_err(db_error)
        })
        .await
    }

    /// Serve the checked descriptor. An absent mount or pre-migration row
    /// without proof grants no access and leaves the mapping intact.
    pub async fn open_verified_media_file(
        &self,
        id: &str,
    ) -> Result<Option<(MediaFileEntry, File)>> {
        self.open_checked_media_file(id, PageMode::Open).await
    }

    /// Open a fresh descriptor for each playback request. Reuse a full SHA-256
    /// check only while the same local inode has been continuously watched.
    /// A missing, stale or invalidated watch requires another full read.
    pub async fn open_playback_media_file(
        &self,
        id: &str,
    ) -> Result<Option<(MediaFileEntry, File)>> {
        self.open_checked_media_file(id, PageMode::Playback).await
    }

    async fn open_checked_media_file(
        &self,
        id: &str,
        mode: PageMode,
    ) -> Result<Option<(MediaFileEntry, File)>> {
        let mut checked = self.check_media_page(vec![id.to_owned()], mode).await?;
        Ok(checked
            .pop()
            .and_then(|(file, _, handle)| handle.map(|h| (file, h))))
    }

    pub async fn verified_media_file(&self, id: &str) -> Result<Option<MediaFileEntry>> {
        Ok(self
            .verified_media_file_revision(id)
            .await?
            .map(|(file, _)| file))
    }

    /// Return the matching digest and owner from the same verification. Do not
    /// issue another independent read to recover the digest just checked.
    pub async fn verified_media_file_revision(
        &self,
        id: &str,
    ) -> Result<Option<(MediaFileEntry, Revision)>> {
        Ok(self
            .check_media_page(vec![id.to_owned()], PageMode::Single)
            .await?
            .pop()
            .map(|(file, revision, _)| (file, revision)))
    }

    pub async fn verified_media_files(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, MediaFileEntry>> {
        self.media_pages(ids, PageMode::Bulk).await
    }

    /// Identify a subtitle search target by its current owner and exact persisted
    /// stat token without hashing the video. The stored digest is a job identifier
    /// only. Verify the media bytes independently before installing a sidecar.
    pub async fn subtitle_search_candidate(
        &self,
        id: &str,
    ) -> Result<Option<(MediaFileEntry, String)>> {
        Ok(self
            .check_media_page(vec![id.to_owned()], PageMode::Badge)
            .await?
            .pop()
            .map(|(file, baseline, _)| (file, baseline.sha256())))
    }

    /// For passive listings and prefiltering only. This can reuse a persisted
    /// identity stamp after restart. Reverify before authorizing work or I/O.
    pub async fn indexed_media_files(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, MediaFileEntry>> {
        self.media_pages(ids, PageMode::Inventory).await
    }

    /// Display-only status for exact, active, accessible file revisions.
    /// Missing evidence, drift, restricted identities and unavailable files
    /// receive no badge. This never hashes, grants access or changes a hold.
    pub async fn monarr_verified_files(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, MediaFileEntry>> {
        let mut current = self.monarr_revision_badges(ids).await?;
        if ids.iter().any(|id| !current.contains_key(id)) {
            if let Some(archive) = audit::configured().await {
                audit::extend(self, ids, &mut current, archive).await?;
            }
        }
        Ok(current)
    }

    /// Exported labels require a native revision. Offline comparisons may
    /// decorate a row locally but must never initiate an external edit.
    pub async fn monarr_revision_badges(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, MediaFileEntry>> {
        self.media_pages(ids, PageMode::Badge).await
    }

    async fn media_pages(
        &self,
        ids: &[String],
        mode: PageMode,
    ) -> Result<HashMap<String, MediaFileEntry>> {
        let mut active = HashMap::with_capacity(ids.len());
        for page in ids.chunks(100) {
            for (file, _, _) in self.check_media_page(page.to_vec(), mode).await? {
                active.insert(file.id.clone(), file);
            }
        }
        Ok(active)
    }

    async fn check_media_page(
        &self,
        ids: Vec<String>,
        mode: PageMode,
    ) -> Result<Vec<(MediaFileEntry, Revision, Option<File>)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self
            .with_conn(move |conn| {
                let mut scope = None;
                let mut stmt = conn.prepare_cached(
                "SELECT f.id,f.catalog_item_id,f.path,f.size_bytes,f.dev,f.ino,f.quality_label,
                        f.score,f.source_info_hash,f.imported_at,r.sha256,r.stat_token
                 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                 JOIN media_file_revisions r ON r.media_file_id=f.id
                 WHERE f.id=?1 AND f.superseded=0 AND NOT monarr_restricted_kind(c.kind)",
            ).map_err(db_error)?;
                let mut rows = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some((raw, revision)) = stmt
                        .query_row(params![id], |r| {
                            let revision = Revision {
                                digest: r.get(10)?,
                                token: r.get(11)?,
                            };
                            Ok((map_raw_media_file(r)?, revision))
                        })
                        .optional()
                        .map_err(db_error)?
                    {
                        if scope.is_none() {
                            scope = Some(super::RestrictedInodeScope::load(conn)?);
                        }
                        if scope
                            .as_ref()
                            .is_some_and(|s| s.is_restricted(&raw.2, raw.4, raw.5))
                        {
                            continue;
                        }
                        rows.push((raw, revision));
                    }
                }
                Ok(rows)
            })
            .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let recent = self.actor.recent_revisions.clone();
        let keep_handle = matches!(mode, PageMode::Open | PageMode::Playback);
        let interactive = keep_handle || matches!(mode, PageMode::Single);
        let gate = if matches!(mode, PageMode::Badge) {
            badge_admission()
        } else {
            self.byte_verify_admission_arc()
        };
        let checked = if rows.len() <= 1 {
            run_byte_verify_blocking(gate, interactive, move |cancelled| {
                let mut checked = Vec::with_capacity(rows.len());
                for (raw, expected) in rows {
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    let file = build_media_file(raw);
                    let check = match mode {
                        PageMode::Open => Check::Full,
                        PageMode::Playback | PageMode::Single | PageMode::Bulk => {
                            Check::Verified(&expected)
                        }
                        PageMode::Inventory => Check::Inventory(&expected),
                        PageMode::Badge => Check::Badge(&expected),
                    };
                    let proof = match observe_cancellable(&file, cancelled, check, Some(&recent)) {
                        None => continue,
                        Some(Observation::Present(actual, handle))
                            if actual.digest == expected.digest =>
                        {
                            Some((actual, keep_handle.then_some(handle)))
                        }
                        Some(_) if matches!(mode, PageMode::Badge) => continue,
                        Some(_) => None,
                    };
                    checked.push((file, expected, proof));
                }
                checked
            })
            .await?
        } else {
            // Multi-file pages resolve metadata/Recent hits in a brief non-hashing
            // pass, then acquire an individual byte_verify permit per actual file read.
            type CheckedPageRow = (MediaFileEntry, Revision, Option<(Revision, Option<File>)>);
            let fast_recent = recent.clone();
            let (mut slots, pending) =
                run_byte_verify_blocking(gate.clone(), interactive, move |cancelled| {
                    let mut slots: Vec<Option<CheckedPageRow>> =
                        (0..rows.len()).map(|_| None).collect();
                    let mut pending = Vec::new();
                    for (idx, (raw, expected)) in rows.into_iter().enumerate() {
                        if cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        let file = build_media_file(raw);
                        let check = match mode {
                            PageMode::Open => Check::Full,
                            PageMode::Playback | PageMode::Single | PageMode::Bulk => {
                                Check::Verified(&expected)
                            }
                            PageMode::Inventory => Check::Inventory(&expected),
                            PageMode::Badge => Check::Badge(&expected),
                        };
                        match observe_fast_cancellable(
                            &file,
                            cancelled,
                            check,
                            Some(&fast_recent),
                            keep_handle,
                        ) {
                            Ok(None) => continue,
                            Ok(Some(Observation::Present(actual, handle)))
                                if actual.digest == expected.digest =>
                            {
                                slots[idx] = Some((
                                    file,
                                    expected,
                                    Some((actual, keep_handle.then_some(handle))),
                                ));
                            }
                            Ok(Some(_)) if matches!(mode, PageMode::Badge) => continue,
                            Ok(Some(_)) => {
                                slots[idx] = Some((file, expected, None));
                            }
                            Err(()) => {
                                pending.push((idx, file, expected));
                            }
                        }
                    }
                    (slots, pending)
                })
                .await?;
            for (idx, file, expected) in pending {
                let per_recent = recent.clone();
                let resolved =
                    run_byte_verify_blocking(gate.clone(), interactive, move |cancelled| {
                        let check = match mode {
                            PageMode::Open => Check::Full,
                            PageMode::Playback | PageMode::Single | PageMode::Bulk => {
                                Check::Verified(&expected)
                            }
                            PageMode::Inventory => Check::Inventory(&expected),
                            PageMode::Badge => Check::Badge(&expected),
                        };
                        match observe_cancellable(&file, cancelled, check, Some(&per_recent)) {
                            None => None,
                            Some(Observation::Present(actual, handle))
                                if actual.digest == expected.digest =>
                            {
                                Some((
                                    file,
                                    expected,
                                    Some((actual, keep_handle.then_some(handle))),
                                ))
                            }
                            Some(_) if matches!(mode, PageMode::Badge) => None,
                            Some(_) => Some((file, expected, None)),
                        }
                    })
                    .await?;
                slots[idx] = resolved;
            }
            slots.into_iter().flatten().collect()
        };
        if checked.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(move |conn| {
            // Re-check ownership and baseline after the off-actor file read.
            let tx = conn.unchecked_transaction().map_err(db_error)?;
            let scope = super::RestrictedInodeScope::load(&tx)?;
            let mut current = tx.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                 JOIN media_file_revisions r ON r.media_file_id=f.id
                 WHERE f.id=?1 AND f.catalog_item_id=?2 AND f.path=?3 AND f.size_bytes=?4
                   AND f.dev=?5 AND f.ino=?6 AND f.superseded=0 AND NOT monarr_restricted_kind(c.kind)
                   AND r.sha256=?7 AND r.stat_token=?8)",
            ).map_err(db_error)?;
            let mut valid = Vec::with_capacity(checked.len());
            for (file, expected, proof) in checked {
                if scope.is_restricted(
                    &file.path.to_string_lossy(),
                    file.dev as i64,
                    file.ino as i64,
                ) {
                    continue;
                }
                let still_current: bool = current.query_row(
                    params![file.id, file.catalog_item_id, file.path.to_string_lossy(),
                        file.size_bytes as i64, file.dev as i64, file.ino as i64, expected.digest, expected.token],
                    |r| r.get(0),
                ).map_err(db_error)?;
                if !still_current {
                    continue;
                }
                if matches!(mode, PageMode::Badge) {
                    if let Some((actual, handle)) = proof {
                        valid.push((file, actual, handle));
                    }
                } else if let Some((actual, handle)) = proof {
                    if actual.token != expected.token {
                        actual.record(&tx, &file.id)?;
                    }
                    valid.push((file, actual, handle));
                } else {
                    tx.execute(
                        "UPDATE media_files SET superseded=?2 WHERE id=?1",
                        params![file.id, IDENTITY_HOLD],
                    ).map_err(db_error)?;
                    Self::invalidate_changed_file(&tx, &file.id, &file.catalog_item_id).map_err(db_error)?;
                }
            }
            drop(current);
            tx.commit().map_err(db_error)?;
            Ok(valid)
        }).await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::catalog::Registration;
    use chrono::Utc;
    use monarr_core::{CatalogItem, MediaKind};
    use std::fs;

    fn static_admission_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[tokio::test]
    async fn incremental_inventory_reopens_without_reads_and_hashes_only_drift() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("catalog.db");
        let db = Database::open(&path)?;
        let now = Utc::now();
        let owner = CatalogItem {
            id: "scanned".into(),
            kind: MediaKind::Tv,
            title: "Scanned".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let mut files = Vec::new();
        for index in 0..101 {
            let name = dir.path().join(format!("{index}.mkv"));
            fs::write(&name, [42; 4096])?;
            test_hooks::measure(&name);
            files.push(MediaFileEntry::discovered(
                &owner.id,
                name.clone(),
                &fs::metadata(name)?,
            ));
        }
        let ids: Vec<_> = files.iter().map(|f| f.id.clone()).collect();
        db.register_discovered_media(&[owner], files.clone())
            .await?;
        for file in &files {
            assert_eq!(test_hooks::measure(&file.path), 4096);
        }
        drop(db);
        let db = Database::open(&path)?;
        db.register_discovered_media(&[], files.clone()).await?;
        assert_eq!(db.indexed_media_files(&ids).await?.len(), 101);
        let badges = db.monarr_verified_files(&ids).await?;
        assert_eq!(badges.len(), 101);
        let mut replaced = badges[&ids[0]].clone();
        assert!(replaced.is_monarr_verified(&badges));
        replaced.catalog_item_id = "other".into();
        assert!(!replaced.is_monarr_verified(&badges));
        for file in &files {
            assert_eq!(test_hooks::measure(&file.path), 0, "read unchanged file");
        }
        // A subtitle retry after restart can match its job without hashing the
        // video. Neither this lookup nor inventory can prime verified reads.
        let file = &files[100];
        let (candidate, stored_sha) = db.subtitle_search_candidate(&file.id).await?.unwrap();
        assert_eq!(candidate.catalog_item_id, file.catalog_item_id);
        assert_eq!(candidate.path, file.path);
        assert_eq!(test_hooks::measure(&file.path), 0);
        let (_, proof) = db.verified_media_file_revision(&file.id).await?.unwrap();
        assert_eq!(stored_sha, proof.sha256());
        assert_eq!(test_hooks::measure(&file.path), 4096);
        assert!(db.open_verified_media_file(&file.id).await?.is_some());
        assert_eq!(test_hooks::measure(&file.path), 4096);
        let mtime = fs::metadata(&file.path)?.modified()?;
        fs::write(&file.path, [43; 4096])?;
        fs::File::options()
            .write(true)
            .open(&file.path)?
            .set_modified(mtime)?;
        assert!(proof.check_current(file).is_err());
        assert!(db.subtitle_search_candidate(&file.id).await?.is_none());
        assert_eq!(db.monarr_verified_files(&ids).await?.len(), 100);
        assert_eq!(test_hooks::measure(&file.path), 0);
        assert!(!db.catalog_item_has_identity_hold("scanned").await?);
        db.register_discovered_media(&[], files.clone()).await?;
        assert_eq!(db.indexed_media_files(&ids).await?.len(), 100);
        assert_eq!(test_hooks::measure(&file.path), 4096);
        for other in &files[..100] {
            assert_eq!(test_hooks::measure(&other.path), 0);
        }
        assert!(db.catalog_item_has_identity_hold("scanned").await?);
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn concurrent_verification_shares_one_watched_read_and_invalidates_on_alias_write(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("one.mkv");
        let alias = dir.path().join("alias.mkv");
        fs::write(&path, [7; 32768])?;
        fs::hard_link(&path, &alias)?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "single".into(),
            kind: MediaKind::Movie,
            title: "Single".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let file = MediaFileEntry::discovered(&item.id, path.clone(), &fs::metadata(&path)?);
        db.register_discovered_media(&[item], vec![file.clone()])
            .await?;
        test_hooks::measure(&path);
        let mut pause = test_hooks::arm(path.clone());
        let start = || {
            let db = db.clone();
            let id = file.id.clone();
            tokio::spawn(async move { db.verified_media_file(&id).await })
        };
        let a = start();
        pause.entered.notified().await;
        let b = start();
        tokio::task::yield_now().await;
        pause.release();
        assert!(a.await.unwrap()?.is_some() && b.await.unwrap()?.is_some());
        assert_eq!(test_hooks::measure(&path), 32768);
        #[cfg(target_os = "linux")]
        {
            // inotify also sees a writable close with no timestamp change.
            let before = stamp(&fs::metadata(&alias)?);
            drop(fs::File::options().write(true).open(&alias)?);
            assert_eq!(before, stamp(&fs::metadata(&alias)?));
            assert!(db.verified_media_file(&file.id).await?.is_some());
            assert_eq!(test_hooks::measure(&path), 32768);
        }

        // Media info, encoder and HLS requests share the watched proof, but
        // each gets its own file position, including while another is reading.
        let (_, proof) = db.verified_media_file_revision(&file.id).await?.unwrap();
        let (_, mut first) = db.open_playback_media_file(&file.id).await?.unwrap();
        let mut buf = [0; 16];
        first.read_exact(&mut buf)?;
        assert_eq!(buf, [7; 16]);
        let (_, mut second) = db.open_playback_media_file(&file.id).await?.unwrap();
        assert_eq!(second.stream_position()?, 0);
        assert_eq!(first.stream_position()?, 16);
        assert_eq!(test_hooks::measure(&path), 0);

        // An explicit import also provides a watched full read. Playing it
        // immediately should not scan the entire file a second time.
        let fresh = dir.path().join("new.mkv");
        fs::write(&fresh, [3; 32768])?;
        let imported = MediaFileEntry::discovered(
            &file.catalog_item_id,
            fresh.clone(),
            &fs::metadata(&fresh)?,
        );
        test_hooks::measure(&fresh);
        let id = db.insert_media_file(&imported).await?;
        assert_eq!(test_hooks::measure(&fresh), 32768);
        assert!(db.open_playback_media_file(&id).await?.is_some());
        assert_eq!(test_hooks::measure(&fresh), 0);

        fs::write(alias, [8; 32768])?;
        // Query the old proof directly to ensure the watch fired even if
        // filesystem timestamp precision would also have caught the rewrite.
        assert!(!db.actor.recent_revisions.lookup(&proof));
        assert!(db.open_playback_media_file(&file.id).await?.is_none());
        assert_eq!(test_hooks::measure(&path), 32768);
        assert!(db.verified_media_file(&file.id).await?.is_none());
        assert!(db.catalog_item_has_identity_hold("single").await?);
        Ok(())
    }

    #[tokio::test]
    async fn delayed_discovery_cannot_hold_a_new_publication_or_recreate_a_renamed_path(
    ) -> Result<()> {
        let _static_lock = static_admission_test_lock().lock().await;
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "movie".into(),
            kind: MediaKind::Movie,
            title: "Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let path = dir.path().join("movie.mkv");
        let other = dir.path().join("new.mkv");
        fs::write(&path, b"original")?;
        let observed = || -> Result<MediaFileEntry> {
            Ok(MediaFileEntry::discovered(
                "movie",
                path.clone(),
                &fs::metadata(&path)?,
            ))
        };
        let first = observed()?;
        db.register_discovered_media(&[item], vec![first.clone()])
            .await?;
        // Pause a scan at the exact off-actor read / database write boundary.
        let paused = db.capture_revisions(vec![observed()?], true).await?;
        fs::write(&other, b"replaced")?;
        fs::rename(&other, &path)?;
        let changed = observed()?;
        let revision = Database::capture_media_revision(&changed).await?;
        let id = first.id.clone();
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            tx.execute(
                "UPDATE media_files SET ino=?1 WHERE id=?2",
                params![changed.ino as i64, id],
            )
            .map_err(db_error)?;
            tx.execute(
                "DELETE FROM media_file_revisions WHERE media_file_id=?1",
                params![id],
            )
            .map_err(db_error)?;
            revision.record(&tx, &id)?;
            tx.commit().map_err(db_error)
        })
        .await?;
        db.register_captured_media(&[], paused, Registration::Discovery)
            .await?;
        assert!(db.verified_media_file(&first.id).await?.is_some());

        let paused = db.capture_revisions(vec![observed()?], true).await?;
        fs::rename(&path, &other)?;
        assert_eq!(db.update_media_file_path(&first.id, &other).await?, 1);
        db.register_captured_media(&[], paused, Registration::Discovery)
            .await?;
        assert_eq!(db.list_media_files(None).await?.len(), 1);
        assert_eq!(
            db.verified_media_file(&first.id).await?.unwrap().path,
            other
        );
        assert!(!db.catalog_item_has_identity_hold("movie").await?);
        Ok(())
    }

    #[tokio::test]
    async fn check_media_page_hides_restricted_aliases_preserves_neighbors_and_recovers_without_holds(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();

        let make_movie = |id: &str, root: &std::path::Path| CatalogItem {
            id: id.into(),
            kind: MediaKind::Movie,
            title: id.into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };

        let vault_root = dir.path().join("vault");
        let vault_nested = vault_root.join("ordinary-sub");
        let neighbor_dash = dir.path().join("vault-2");
        let neighbor_under = dir.path().join("vault_extra");
        let ordinary_dir = dir.path().join("ordinary");
        let padded_dir = dir.path().join(" adult ");
        for d in [
            &vault_nested,
            &neighbor_dash,
            &neighbor_under,
            &ordinary_dir,
            &padded_dir,
        ] {
            fs::create_dir_all(d)?;
        }

        let inside_path = vault_nested.join("inside.mkv");
        let same_path = ordinary_dir.join("same-path.mkv");
        let restricted_inode_src = ordinary_dir.join("restricted-inode.mkv");
        let hardlink_alias_path = ordinary_dir.join("normal-hardlink.mkv");
        let padded_path = padded_dir.join("padded.mkv");
        let neighbor_dash_path = neighbor_dash.join("neighbor1.mkv");
        let neighbor_under_path = neighbor_under.join("neighbor2.mkv");

        for p in [
            &inside_path,
            &same_path,
            &restricted_inode_src,
            &padded_path,
            &neighbor_dash_path,
            &neighbor_under_path,
        ] {
            fs::write(p, b"inert-synthetic-bytes")?;
        }
        fs::hard_link(&restricted_inode_src, &hardlink_alias_path)?;

        let inside_file = MediaFileEntry::discovered(
            "movie-inside",
            inside_path.clone(),
            &fs::metadata(&inside_path)?,
        );
        let same_path_file =
            MediaFileEntry::discovered("movie-same", same_path.clone(), &fs::metadata(&same_path)?);
        let hardlink_file = MediaFileEntry::discovered(
            "movie-hardlink",
            hardlink_alias_path.clone(),
            &fs::metadata(&hardlink_alias_path)?,
        );
        let padded_file = MediaFileEntry::discovered(
            "movie-padded",
            padded_path.clone(),
            &fs::metadata(&padded_path)?,
        );
        let neighbor1_file = MediaFileEntry::discovered(
            "movie-neighbor-1",
            neighbor_dash_path.clone(),
            &fs::metadata(&neighbor_dash_path)?,
        );
        let neighbor2_file = MediaFileEntry::discovered(
            "movie-neighbor-2",
            neighbor_under_path.clone(),
            &fs::metadata(&neighbor_under_path)?,
        );

        db.register_discovered_media(
            &[
                make_movie("movie-inside", &vault_nested),
                make_movie("movie-same", &ordinary_dir),
                make_movie("movie-hardlink", &ordinary_dir),
                make_movie("movie-padded", &padded_dir),
                make_movie("movie-neighbor-1", &neighbor_dash),
                make_movie("movie-neighbor-2", &neighbor_under),
            ],
            vec![
                inside_file.clone(),
                same_path_file.clone(),
                hardlink_file.clone(),
                padded_file.clone(),
                neighbor1_file.clone(),
                neighbor2_file.clone(),
            ],
        )
        .await?;

        // Seed restricted root, exact root_path match, and nonzero (dev, ino) hardlink alias.
        let vault_root_s = vault_root.to_string_lossy().into_owned();
        let same_path_s = same_path.to_string_lossy().into_owned();
        let src_meta = fs::metadata(&restricted_inode_src)?;
        let (src_dev, src_ino) = {
            use std::os::unix::fs::MetadataExt;
            (src_meta.dev() as i64, src_meta.ino() as i64)
        };
        let src_path_s = restricted_inode_src.to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('res-vault', 'adult', 'res-vault', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![vault_root_s],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('res-same-root', 'xxx', 'res-same-root', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![same_path_s],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('res-files', 'xxx', 'res-files', '   ', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(db_error)?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, imported_at, superseded)
                 VALUES ('res-mf-ino', 'res-files', ?1, 21, ?2, ?3, '2026-01-01T00:00:00Z', 0)",
                params![src_path_s, src_dev, src_ino],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;

        // Direct open_verified_media_file hides all restricted aliases and preserves neighbors.
        assert!(db
            .open_verified_media_file(&inside_file.id)
            .await?
            .is_none());
        assert!(db
            .open_verified_media_file(&same_path_file.id)
            .await?
            .is_none());
        assert!(db
            .open_verified_media_file(&hardlink_file.id)
            .await?
            .is_none());
        assert!(db
            .open_verified_media_file(&padded_file.id)
            .await?
            .is_none());
        assert!(db
            .open_verified_media_file(&neighbor1_file.id)
            .await?
            .is_some());
        assert!(db
            .open_verified_media_file(&neighbor2_file.id)
            .await?
            .is_some());

        // Bulk verified_media_files hides all restricted aliases and preserves neighbors.
        let all_ids = vec![
            inside_file.id.clone(),
            same_path_file.id.clone(),
            hardlink_file.id.clone(),
            padded_file.id.clone(),
            neighbor1_file.id.clone(),
            neighbor2_file.id.clone(),
        ];
        let bulk = db.verified_media_files(&all_ids).await?;
        assert!(!bulk.contains_key(&inside_file.id));
        assert!(!bulk.contains_key(&same_path_file.id));
        assert!(!bulk.contains_key(&hardlink_file.id));
        assert!(!bulk.contains_key(&padded_file.id));
        assert!(bulk.contains_key(&neighbor1_file.id));
        assert!(bulk.contains_key(&neighbor2_file.id));

        // Fail-closed filtering must not place identity holds or mutate hidden records.
        assert!(!db.catalog_item_has_identity_hold("movie-inside").await?);
        assert!(!db.catalog_item_has_identity_hold("movie-same").await?);
        assert!(!db.catalog_item_has_identity_hold("movie-hardlink").await?);
        assert!(!db.catalog_item_has_identity_hold("movie-padded").await?);

        // Removing the restricted root scope restores ordinary availability.
        db.with_conn(|conn| {
            conn.execute("DELETE FROM catalog_items WHERE id = 'res-vault'", [])
                .map_err(db_error)?;
            Ok(())
        })
        .await?;
        assert!(db
            .open_verified_media_file(&inside_file.id)
            .await?
            .is_some());
        let bulk_after = db.verified_media_files(&all_ids).await?;
        assert!(bulk_after.contains_key(&inside_file.id));

        Ok(())
    }

    #[tokio::test]
    async fn check_media_page_rechecks_stale_grants_without_identity_hold() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();

        let item = CatalogItem {
            id: "movie-stale".into(),
            kind: MediaKind::Movie,
            title: "Stale Grant Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let path = dir.path().join("grant.mkv");
        fs::write(&path, b"inert-synthetic-bytes")?;
        let file = MediaFileEntry::discovered("movie-stale", path.clone(), &fs::metadata(&path)?);
        db.register_discovered_media(&[item], vec![file.clone()])
            .await?;

        // Initially granted in both direct and bulk lookups.
        assert!(db.open_verified_media_file(&file.id).await?.is_some());
        assert!(db
            .verified_media_files(std::slice::from_ref(&file.id))
            .await?
            .contains_key(&file.id));

        // Introduce restricted scope covering the directory, and also alter bytes on disk.
        let root_s = dir.path().to_string_lossy().into_owned();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('res-grant', 'adult', 'res-grant', ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                params![root_s],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        fs::write(&path, b"changed-while-hidden")?;

        // Stale grant must be denied without placing an identity hold.
        assert!(db.open_verified_media_file(&file.id).await?.is_none());
        assert!(db
            .verified_media_files(std::slice::from_ref(&file.id))
            .await?
            .is_empty());
        assert!(!db.catalog_item_has_identity_hold("movie-stale").await?);

        Ok(())
    }

    #[tokio::test]
    async fn same_nonzero_stamp_in_place_rewrite_fails_closed_and_persists_identity_hold_across_reopen(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("catalog.db");
        let db = Database::open(&db_path)?;
        let now = Utc::now();

        let item_tamper = CatalogItem {
            id: "movie-tamper".into(),
            kind: MediaKind::Movie,
            title: "Tampered Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let item_clean = CatalogItem {
            id: "movie-clean".into(),
            kind: MediaKind::Movie,
            title: "Clean Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };

        let tamper_path = dir.path().join("tamper.mkv");
        let clean_path = dir.path().join("clean.mkv");
        fs::write(&tamper_path, b"original-payload")?;
        fs::write(&clean_path, b"unchanged-bytes!")?;
        let tamper_file = MediaFileEntry::discovered(
            "movie-tamper",
            tamper_path.clone(),
            &fs::metadata(&tamper_path)?,
        );
        let clean_file = MediaFileEntry::discovered(
            "movie-clean",
            clean_path.clone(),
            &fs::metadata(&clean_path)?,
        );
        db.register_discovered_media(
            &[item_tamper, item_clean],
            vec![tamper_file.clone(), clean_file.clone()],
        )
        .await?;

        // Both files verify cleanly initially.
        assert!(db
            .open_verified_media_file(&tamper_file.id)
            .await?
            .is_some());
        assert!(db.open_verified_media_file(&clean_file.id).await?.is_some());

        // Rewrite tampered file in-place with the exact same byte length, then force DB stat_token
        // to match the current nonzero stamp so a metadata-stamp bypass would have skipped SHA-256.
        fs::write(&tamper_path, b"tampered-payload")?;
        let rewritten_meta = fs::metadata(&tamper_path)?;
        let rewritten_token = stamp(&rewritten_meta);
        assert_ne!(
            std::os::unix::fs::MetadataExt::ctime_nsec(&rewritten_meta),
            0,
            "expected sub-second ctime stamp on test filesystem"
        );
        let tamper_id = tamper_file.id.clone();
        let expected_token = rewritten_token.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE media_file_revisions SET stat_token = ?1 WHERE media_file_id = ?2",
                params![expected_token, tamper_id],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;

        // Verification must still hash bytes, reject the tampered file, place IDENTITY_HOLD,
        // and leave the untouched neighbor readable.
        assert!(db
            .open_verified_media_file(&tamper_file.id)
            .await?
            .is_none());
        assert!(db.verified_media_file(&tamper_file.id).await?.is_none());
        assert!(db
            .verified_media_files(&[tamper_file.id.clone(), clean_file.id.clone()])
            .await?
            .keys()
            .eq([clean_file.id.clone()].iter()));
        assert!(db.catalog_item_has_identity_hold("movie-tamper").await?);
        assert!(!db.catalog_item_has_identity_hold("movie-clean").await?);

        // IDENTITY_HOLD and denial must persist across Database::open reopen.
        drop(db);
        let reopened = Database::open(&db_path)?;
        assert!(reopened
            .open_verified_media_file(&tamper_file.id)
            .await?
            .is_none());
        assert!(reopened
            .verified_media_files(std::slice::from_ref(&tamper_file.id))
            .await?
            .is_empty());
        assert!(
            reopened
                .catalog_item_has_identity_hold("movie-tamper")
                .await?
        );
        assert!(reopened
            .open_verified_media_file(&clean_file.id)
            .await?
            .is_some());

        Ok(())
    }

    #[tokio::test]
    async fn saturated_byte_verification_admission_fails_closed_without_identity_hold() -> Result<()>
    {
        let _static_lock = static_admission_test_lock().lock().await;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        struct ToggleAdmission {
            reject: AtomicBool,
        }

        impl monarr_core::ByteVerificationAdmission for ToggleAdmission {
            fn acquire_byte_verify<'life0, 'async_trait>(
                &'life0 self,
                _interactive: bool,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<monarr_core::ByteVerifyPermit>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    if self.reject.load(Ordering::SeqCst) {
                        Err(MonarrError::RateLimited {
                            retry_after_ms: 100,
                        })
                    } else {
                        Ok(Box::new(()) as monarr_core::ByteVerifyPermit)
                    }
                })
            }
        }

        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "movie-sat".into(),
            kind: MediaKind::Movie,
            title: "Saturated Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let path = dir.path().join("saturated.mkv");
        fs::write(&path, b"saturated-movie-bytes")?;
        let file = MediaFileEntry::discovered("movie-sat", path.clone(), &fs::metadata(&path)?);
        db.register_discovered_media(&[item], vec![file.clone()])
            .await?;

        // 1. StandaloneByteVerifyGate saturation/timeout fails closed without corrupting DB rows.
        let bounded_gate = Arc::new(crate::actor::StandaloneByteVerifyGate::new(
            1,
            1,
            Duration::from_millis(40),
        ));
        db.set_byte_verification_admission(bounded_gate.clone());
        let held = monarr_core::ByteVerificationAdmission::acquire_byte_verify(
            bounded_gate.as_ref(),
            true,
        )
        .await?;
        // Even with every hashing permit held, the metadata-only page
        // can report the current badge without granting a verified open.
        let badges = db
            .monarr_verified_files(std::slice::from_ref(&file.id))
            .await?;
        assert!(file.is_monarr_verified(&badges));
        assert!(matches!(
            db.open_verified_media_file(&file.id).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.verified_media_file(&file.id).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.verified_media_files(std::slice::from_ref(&file.id))
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.capture_revisions(vec![file.clone()], false).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!db.catalog_item_has_identity_hold("movie-sat").await?);
        drop(held);

        // 2. Admission shedding (RateLimited) also fails closed without placing IDENTITY_HOLD,
        // and clears cleanly once capacity recovers.
        let toggle = Arc::new(ToggleAdmission {
            reject: AtomicBool::new(true),
        });
        db.set_byte_verification_admission(toggle.clone());
        assert!(matches!(
            db.open_verified_media_file(&file.id).await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert!(matches!(
            db.verified_media_files(std::slice::from_ref(&file.id))
                .await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert!(matches!(
            db.capture_revisions(vec![file.clone()], false).await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert!(!db.catalog_item_has_identity_hold("movie-sat").await?);

        toggle.reject.store(false, Ordering::SeqCst);
        assert!(db.open_verified_media_file(&file.id).await?.is_some());
        assert!(db
            .verified_media_files(std::slice::from_ref(&file.id))
            .await?
            .contains_key(&file.id));
        assert!(!db.catalog_item_has_identity_hold("movie-sat").await?);

        Ok(())
    }

    #[tokio::test]
    async fn cancelled_caller_keeps_byte_verify_permit_charged_until_blocking_worker_exits(
    ) -> Result<()> {
        let _static_lock = static_admission_test_lock().lock().await;
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let bounded_gate = Arc::new(crate::actor::StandaloneByteVerifyGate::new(
            1,
            0,
            Duration::from_millis(50),
        ));
        db.set_byte_verification_admission(bounded_gate);

        let now = Utc::now();
        let item = CatalogItem {
            id: "movie-cancel".into(),
            kind: MediaKind::Movie,
            title: "Cancellable Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let path = dir.path().join("stall.mkv");
        // Write > 1 MiB so cancellation occurs cleanly between read chunks.
        fs::write(&path, vec![b'x'; 1100 * 1024])?;
        let file = MediaFileEntry::discovered("movie-cancel", path.clone(), &fs::metadata(&path)?);
        db.register_discovered_media(&[item], vec![file.clone()])
            .await?;

        let mut barrier = test_hooks::arm(path);
        let entered = barrier.entered.notified();
        let caller = tokio::spawn({
            let db = db.clone();
            let id = file.id.clone();
            async move { db.open_verified_media_file(&id).await }
        });
        entered.await;

        // Abort the async caller so its future + CallerCancelOnDrop drop while the blocking
        // worker is still stalled inside observe_cancellable holding the sole permit.
        caller.abort();
        let join_err = caller.await.unwrap_err();
        assert!(join_err.is_cancelled());

        // Because _permit lives inside spawn_blocking, capacity stays charged until worker exit.
        assert!(matches!(
            db.open_verified_media_file(&file.id).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.capture_file_revision(&file).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            Database::capture_media_revision(&file).await,
            Err(MonarrError::Policy(_))
        ));

        // Release the stalled worker and wait for post-permit worker exit.
        let exited_notify = Arc::clone(&barrier.exited);
        let exited = exited_notify.notified();
        barrier.release();
        exited.await;
        assert!(barrier.observed_cancel.load(Ordering::SeqCst));

        // Once the worker exits and drops its permit, requests recover without IDENTITY_HOLD.
        assert!(db.open_verified_media_file(&file.id).await?.is_some());
        assert!(db.capture_file_revision(&file).await.is_ok());
        assert!(Database::capture_media_revision(&file).await.is_ok());
        assert!(!db.catalog_item_has_identity_hold("movie-cancel").await?);

        Ok(())
    }

    #[tokio::test]
    async fn runtime_capture_routes_through_active_admission_controller_and_recovers_standalone(
    ) -> Result<()> {
        let _static_lock = static_admission_test_lock().lock().await;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;

        struct CountingRuntimeGate {
            inner: crate::actor::StandaloneByteVerifyGate,
            calls: AtomicUsize,
            reject: AtomicBool,
        }

        impl monarr_core::ByteVerificationAdmission for CountingRuntimeGate {
            fn acquire_byte_verify<'life0, 'async_trait>(
                &'life0 self,
                interactive: bool,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<monarr_core::ByteVerifyPermit>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    if self.reject.load(Ordering::SeqCst) {
                        return Err(MonarrError::RateLimited {
                            retry_after_ms: 100,
                        });
                    }
                    monarr_core::ByteVerificationAdmission::acquire_byte_verify(
                        &self.inner,
                        interactive,
                    )
                    .await
                })
            }
        }

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("runtime.mkv");
        fs::write(&path, b"runtime-routed-bytes")?;
        let file = MediaFileEntry::discovered("movie-rt", path.clone(), &fs::metadata(&path)?);

        let runtime_gate = Arc::new(CountingRuntimeGate {
            inner: crate::actor::StandaloneByteVerifyGate::new(2, 4, Duration::from_secs(5)),
            calls: AtomicUsize::new(0),
            reject: AtomicBool::new(false),
        });
        let db = Database::open_in_memory()?;
        db.set_byte_verification_admission(runtime_gate.clone());

        let r1 = db.capture_file_revision(&file).await?;
        let r2 = Database::capture_media_revision(&file).await?;
        assert_eq!(r1.sha256(), r2.sha256());
        assert_eq!(runtime_gate.calls.load(Ordering::SeqCst), 2);

        runtime_gate.reject.store(true, Ordering::SeqCst);
        assert!(matches!(
            db.capture_file_revision(&file).await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert!(matches!(
            Database::capture_media_revision(&file).await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert_eq!(runtime_gate.calls.load(Ordering::SeqCst), 4);

        // Once the database and runtime admission controller drop, static capture falls back cleanly.
        drop(db);
        drop(runtime_gate);
        let fallback = Database::capture_media_revision(&file).await?;
        assert_eq!(fallback.sha256(), r1.sha256());

        Ok(())
    }

    #[tokio::test]
    async fn per_file_admission_and_live_verify_progress_report_and_clear_cleanly() -> Result<()> {
        let _static_lock = static_admission_test_lock().lock().await;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;

        struct CountingGate {
            inner: crate::actor::StandaloneByteVerifyGate,
            calls: AtomicUsize,
        }

        impl monarr_core::ByteVerificationAdmission for CountingGate {
            fn acquire_byte_verify<'life0, 'async_trait>(
                &'life0 self,
                interactive: bool,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<monarr_core::ByteVerifyPermit>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    monarr_core::ByteVerificationAdmission::acquire_byte_verify(
                        &self.inner,
                        interactive,
                    )
                    .await
                })
            }
        }

        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "batch-item".into(),
            kind: MediaKind::Movie,
            title: "Batch Movie".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let hash = "f".repeat(40);
        let mut entries = Vec::new();
        for idx in 0..3 {
            let p = dir.path().join(format!("ep{idx}.mkv"));
            fs::write(&p, vec![idx as u8 + 1; 65_536])?;
            let mut mf = MediaFileEntry::discovered(
                &item.id,
                p,
                &fs::metadata(dir.path().join(format!("ep{idx}.mkv")))?,
            );
            if idx == 0 {
                mf.source_info_hash = Some(hash.clone());
            }
            entries.push(mf);
        }
        let ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
        db.register_discovered_media(&[item], entries.clone())
            .await?;
        // Pre-warm Recent for ep1 and ep2, leaving ep0 unverified.
        assert!(db.verified_media_file(&entries[1].id).await?.is_some());
        assert!(db.verified_media_file(&entries[2].id).await?.is_some());
        test_hooks::measure(&entries[0].path);
        test_hooks::measure(&entries[1].path);
        test_hooks::measure(&entries[2].path);

        let gate = Arc::new(CountingGate {
            inner: crate::actor::StandaloneByteVerifyGate::new(2, 8, Duration::from_secs(5)),
            calls: AtomicUsize::new(0),
        });
        db.set_byte_verification_admission(gate.clone());

        let mut pause = test_hooks::arm(entries[0].path.clone());
        let db_bg = db.clone();
        let ids_bg = ids.clone();
        let task = tokio::spawn(async move { db_bg.verified_media_files(&ids_bg).await });
        pause.entered.notified().await;

        let live = monarr_core::lookup_byte_verify_for_transfer(
            &hash,
            &[(entries[0].dev, entries[0].ino)],
        )
        .expect("mid-read progress must be visible for active transfer");
        assert_eq!(live.phase, "reverify");
        assert_eq!(live.total_bytes, 65_536);
        assert!(monarr_core::active_byte_verify_readers_count() >= 1);

        pause.release();
        let verified = task.await.unwrap()?;
        assert_eq!(verified.len(), 3);
        assert!(
            monarr_core::lookup_byte_verify_for_transfer(
                &hash,
                &[(entries[0].dev, entries[0].ino)],
            )
            .is_none(),
            "completed reader must remove itself from active progress registry"
        );
        assert_eq!(test_hooks::measure(&entries[0].path), 65_536);
        assert_eq!(test_hooks::measure(&entries[1].path), 0);
        assert_eq!(test_hooks::measure(&entries[2].path), 0);
        // 1 brief fast-path permit + 1 per-file byte-read permit for ep0 = 2 permits (not 1 held across all 3, nor 3 full permits).
        assert_eq!(gate.calls.load(Ordering::SeqCst), 2);

        // Second sweep hits Recent for all 3 files: 0 byte reads and only 1 brief fast-path check.
        gate.calls.store(0, Ordering::SeqCst);
        assert_eq!(db.verified_media_files(&ids).await?.len(), 3);
        assert_eq!(test_hooks::measure(&entries[0].path), 0);
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);

        #[cfg(target_os = "linux")]
        {
            // Verify > 32 files (40 files) stay cached in single-FD multiplexed Recent,
            // and IN_Q_OVERFLOW purges all entries fail-closed.
            let mut many = Vec::new();
            let many_item = CatalogItem {
                id: "many-item".into(),
                kind: MediaKind::Movie,
                title: "Many".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().to_owned(),
                status: "available".into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            };
            for idx in 0..40 {
                let p = dir.path().join(format!("many_{idx}.mkv"));
                fs::write(&p, [idx as u8; 4096])?;
                many.push(MediaFileEntry::discovered(
                    &many_item.id,
                    p.clone(),
                    &fs::metadata(&p)?,
                ));
            }
            let many_ids: Vec<String> = many.iter().map(|e| e.id.clone()).collect();
            db.register_discovered_media(&[many_item], many.clone())
                .await?;
            assert_eq!(db.verified_media_files(&many_ids).await?.len(), 40);
            for f in &many {
                test_hooks::measure(&f.path);
            }
            assert_eq!(db.verified_media_files(&many_ids).await?.len(), 40);
            for f in &many {
                assert_eq!(test_hooks::measure(&f.path), 0);
            }
            db.actor.recent_revisions.simulate_overflow_for_test();
            assert!(db.verified_media_file(&many[0].id).await?.is_some());
            assert_eq!(test_hooks::measure(&many[0].path), 4096);
        }

        Ok(())
    }

    #[tokio::test]
    async fn fast_cleanup_revision_checks_reuse_recent_and_enforce_ctime_settle() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let item = CatalogItem {
            id: "rev-fast-item".into(),
            kind: MediaKind::Tv,
            title: "Fast Rev".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let kept_path = dir.path().join("kept.mkv");
        let orig_path = dir.path().join("orig.mkv");
        fs::write(&kept_path, b"kept-video-bytes")?;
        fs::write(&orig_path, b"orig-video-bytes")?;
        let kept =
            MediaFileEntry::discovered(&item.id, kept_path.clone(), &fs::metadata(&kept_path)?);
        let orig =
            MediaFileEntry::discovered(&item.id, orig_path.clone(), &fs::metadata(&orig_path)?);
        db.register_discovered_media(&[item], vec![kept.clone(), orig.clone()])
            .await?;
        let kept_sha = db.capture_file_revision(&kept).await?.sha256();
        let orig_base = db.capture_file_revision(&orig).await?;
        let orig_sha = orig_base.sha256();

        // Warm Recent for kept; verify_kept_file_revision reuses it with 0 byte reads.
        test_hooks::measure(&kept_path);
        let got_kept = db.verify_kept_file_revision(&kept, &kept_sha).await?;
        assert_eq!(got_kept.sha256(), kept_sha);
        assert_eq!(test_hooks::measure(&kept_path), 0);

        // Tampering bytes on kept while restoring mtime must still fail closed.
        let mtime = fs::metadata(&kept_path)?.modified()?;
        fs::write(&kept_path, b"Kept-video-bytes")?;
        fs::File::options()
            .write(true)
            .open(&kept_path)?
            .set_modified(mtime)?;
        assert!(db
            .verify_kept_file_revision(&kept, &kept_sha)
            .await
            .is_err());

        // On a freshly written file (ctime < 5s), ctime_is_settled refuses skip and
        // verify_original_for_deletion falls back to full hashing and catches tampering.
        #[cfg(unix)]
        {
            let orig_meta = fs::metadata(&orig_path)?;
            assert!(!ctime_is_settled(
                &orig_meta,
                chrono::Utc::now().timestamp(),
                ORIGINAL_CTIME_SETTLE_SECS
            ));
            assert!(ctime_is_settled(
                &orig_meta,
                chrono::Utc::now().timestamp() + ORIGINAL_CTIME_SETTLE_SECS + 1,
                ORIGINAL_CTIME_SETTLE_SECS
            ));
            // Verify zero-age baseline match succeeds with exact stat token match.
            assert!(original_stat_matches_baseline(&orig, &orig_base, 0));
        }

        // Clear Recent watch on orig by creating a fresh DB pointing to the same row,
        // tamper orig bytes with restored mtime, and verify full hash catches it.
        let db2 = Database::open_in_memory()?;
        let item2 = CatalogItem {
            id: "rev-fast-item".into(),
            kind: MediaKind::Tv,
            title: "Fast Rev".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db2.register_discovered_media(&[item2], vec![orig.clone()])
            .await?;
        let orig_mtime = fs::metadata(&orig_path)?.modified()?;
        fs::write(&orig_path, b"Orig-video-bytes")?;
        fs::File::options()
            .write(true)
            .open(&orig_path)?
            .set_modified(orig_mtime)?;
        test_hooks::measure(&orig_path);
        assert!(db2
            .verify_original_for_deletion(&orig, &orig_sha)
            .await
            .is_err());
        assert_eq!(test_hooks::measure(&orig_path), 16);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod claim_tests;
