use crate::{collect_rows, Database, ProtectedInodeRaw};
use monarr_core::{ByteVerificationAdmission, ByteVerifyPermit, InodeStats, MonarrError, Result};
use rusqlite::Connection;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;
use uuid::Uuid;

const DEFAULT_BYTE_VERIFY_CONCURRENCY: usize = 2;
const DEFAULT_BYTE_VERIFY_MAX_WAITERS: usize = 32;
const DEFAULT_BYTE_VERIFY_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct StandaloneByteVerifyGate {
    permits: Arc<tokio::sync::Semaphore>,
    waiting: Arc<AtomicUsize>,
    max_waiters: usize,
    wait_timeout: Duration,
}

impl StandaloneByteVerifyGate {
    pub(crate) fn new(concurrency: usize, max_waiters: usize, wait_timeout: Duration) -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(concurrency.max(1))),
            waiting: Arc::new(AtomicUsize::new(0)),
            max_waiters,
            wait_timeout,
        }
    }
}

impl Default for StandaloneByteVerifyGate {
    fn default() -> Self {
        Self::new(
            DEFAULT_BYTE_VERIFY_CONCURRENCY,
            DEFAULT_BYTE_VERIFY_MAX_WAITERS,
            DEFAULT_BYTE_VERIFY_WAIT_TIMEOUT,
        )
    }
}

struct WaiterDropGuard<'a>(&'a AtomicUsize);

impl Drop for WaiterDropGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ByteVerificationAdmission for StandaloneByteVerifyGate {
    fn acquire_byte_verify<'life0, 'async_trait>(
        &'life0 self,
        _interactive: bool,
    ) -> Pin<Box<dyn Future<Output = Result<ByteVerifyPermit>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() {
                return Ok(Box::new(permit) as ByteVerifyPermit);
            }
            loop {
                let current = self.waiting.load(Ordering::Acquire);
                if current >= self.max_waiters {
                    return Err(MonarrError::Policy(
                        "byte verification capacity exhausted".into(),
                    ));
                }
                if self
                    .waiting
                    .compare_exchange_weak(
                        current,
                        current + 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    break;
                }
            }
            let _waiter_guard = WaiterDropGuard(&self.waiting);
            let permit =
                tokio::time::timeout(self.wait_timeout, Arc::clone(&self.permits).acquire_owned())
                    .await
                    .map_err(|_| {
                        MonarrError::Policy("byte verification capacity exhausted".into())
                    })?
                    .map_err(|_| {
                        MonarrError::Policy("byte verification capacity exhausted".into())
                    })?;
            Ok(Box::new(permit) as ByteVerifyPermit)
        })
    }
}

static STANDALONE_CAPTURE_BYTE_VERIFY_GATE: OnceLock<Arc<dyn ByteVerificationAdmission>> =
    OnceLock::new();
static RUNTIME_BYTE_VERIFY_ADMISSIONS: OnceLock<RwLock<Vec<Weak<dyn ByteVerificationAdmission>>>> =
    OnceLock::new();

pub(crate) fn standalone_capture_byte_verify_gate() -> &'static Arc<dyn ByteVerificationAdmission> {
    STANDALONE_CAPTURE_BYTE_VERIFY_GATE
        .get_or_init(|| Arc::new(StandaloneByteVerifyGate::default()))
}

fn runtime_byte_verify_registry() -> &'static RwLock<Vec<Weak<dyn ByteVerificationAdmission>>> {
    RUNTIME_BYTE_VERIFY_ADMISSIONS.get_or_init(|| RwLock::new(Vec::new()))
}

pub(crate) fn resolve_capture_byte_verify_gate() -> Arc<dyn ByteVerificationAdmission> {
    {
        let guard = runtime_byte_verify_registry()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(active) = guard.iter().rev().find_map(Weak::upgrade) {
            return active;
        }
    }
    let mut guard = runtime_byte_verify_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    guard.retain(|weak| weak.strong_count() > 0);
    if let Some(active) = guard.iter().rev().find_map(Weak::upgrade) {
        return active;
    }
    Arc::clone(standalone_capture_byte_verify_gate())
}

pub(crate) const DB_ACTOR_HIGH_CAPACITY: usize = 128;
pub(crate) const DB_ACTOR_NORMAL_CAPACITY: usize = 256;
const DB_ACTOR_STACK_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct CachedInodeStats {
    pub(crate) gen: i64,
    pub(crate) data_version: i64,
    pub(crate) stats: InodeStats,
}

pub(crate) struct ManagedConn {
    pub(crate) conn: Connection,
    pub(crate) is_file_backed: bool,
    pub(crate) read_only: bool,
    pub(crate) skip_drop_optimize: bool,
    pub(crate) last_hold_ms: u128,
    pub(crate) last_caller: Option<&'static std::panic::Location<'static>>,
    pub(crate) cached_inode_stats: Option<CachedInodeStats>,
}

type Checkpoint = (i64, i64, i64);

pub(super) fn truncate_wal(conn: &Connection) -> Result<Checkpoint> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .map_err(|e| MonarrError::Database(e.to_string()))
}

/// Only after all accepted jobs in both queues have run. Optimization can
/// itself write pages, so it must run before the last checkpoint.
pub(super) fn close_writer(conn: Connection, file_backed: bool) -> Result<Checkpoint> {
    let checkpoint = if !conn.is_autocommit() {
        // Closing would roll this transaction back. Never claim it was saved.
        Err(MonarrError::Database("open transaction at shutdown".into()))
    } else {
        if file_backed {
            let _ = conn.execute_batch("PRAGMA optimize;");
        }
        truncate_wal(&conn)
    };
    conn.close().map_err(|(_, e)| {
        MonarrError::Database(format!("closing SQLite connection failed: {e}"))
    })?;
    let result = checkpoint?;
    if result != (0, 0, 0) && (file_backed || result != (0, -1, -1)) {
        return Err(MonarrError::Database(format!(
            "shutdown WAL checkpoint incomplete (busy, log, checkpointed): {result:?}"
        )));
    }
    Ok(result)
}

pub(crate) struct DbJob {
    caller: &'static std::panic::Location<'static>,
    queued_at: std::time::Instant,
    op: Box<dyn FnOnce(&mut ManagedConn) + Send>,
}

/// Shared by the primary and telemetry writers. A separate wake cannot be
/// blocked by a full queue or outstanding reservations. Only the first caller
/// can request closure, and dropping that future cannot reopen either queue.
pub(super) struct ActorShutdown {
    requested: AtomicBool,
    pub(super) wake: tokio::sync::Notify,
    closed: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Result<Checkpoint>>>>,
}

impl ActorShutdown {
    pub(super) fn new() -> (Arc<Self>, tokio::sync::oneshot::Sender<Result<Checkpoint>>) {
        let (done, closed) = tokio::sync::oneshot::channel();
        let shutdown = Arc::new(Self {
            requested: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
            closed: std::sync::Mutex::new(Some(closed)),
        });
        (shutdown, done)
    }

    pub(super) fn requested(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }

    pub(super) async fn close(&self) -> Result<Checkpoint> {
        let closed = self
            .closed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| MonarrError::Database("db actor already closing".into()))?;
        self.requested.store(true, Ordering::Release);
        self.wake.notify_one();
        closed.await.map_err(|_| {
            MonarrError::Database("db actor exited before confirming shutdown".into())
        })?
    }
}

pub(crate) struct DbActor {
    pub(crate) high_tx: Option<tokio::sync::mpsc::Sender<DbJob>>,
    pub(crate) normal_tx: Option<tokio::sync::mpsc::Sender<DbJob>>,
    join: Option<std::thread::JoinHandle<()>>,
    shutdown: Arc<ActorShutdown>,
    pub(crate) recent_revisions: Arc<crate::catalog::Recent>,
    pub(crate) byte_verify_admission: RwLock<Arc<dyn ByteVerificationAdmission>>,
}

impl Drop for DbActor {
    fn drop(&mut self) {
        self.high_tx.take();
        self.normal_tx.take();
        if let Some(handle) = self.join.take() {
            // The terminal caller may have timed out waiting for a stalled writer.
            // Never turn that bounded wait into a second, blocking join.
            if !self.shutdown.requested() && std::thread::current().id() != handle.thread().id() {
                let _ = handle.join();
            }
        }
    }
}

impl DbActor {
    pub(crate) fn spawn(mut managed: ManagedConn) -> Result<Self> {
        use tokio::sync::mpsc::{self, error::TryRecvError};

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(|e| MonarrError::Database(format!("db actor runtime init failed: {e}")))?;
        let (high_tx, mut high_rx) = mpsc::channel::<DbJob>(DB_ACTOR_HIGH_CAPACITY);
        let (normal_tx, mut normal_rx) = mpsc::channel::<DbJob>(DB_ACTOR_NORMAL_CAPACITY);

        let (shutdown, done) = ActorShutdown::new();
        let stop = Arc::clone(&shutdown);
        const MAX_CONSECUTIVE_HIGH_JOBS: u32 = 8;

        let join = std::thread::Builder::new()
            .name("monarr-db-actor".to_string())
            .stack_size(DB_ACTOR_STACK_BYTES)
            .spawn(move || {
                let mut high_open = true;
                let mut normal_open = true;
                let mut high_streak: u32 = 0;
                let mut draining = false;

                loop {
                    if !draining && stop.requested() {
                        // Closing a receiver still permits reads of buffered jobs.
                        // Drain both lanes even if a job's waiter was cancelled.
                        high_rx.close();
                        normal_rx.close();
                        draining = true;
                    }
                    let prefer_normal = high_streak >= MAX_CONSECUTIVE_HIGH_JOBS && normal_open;
                    let mut from_high = false;

                    let next = if prefer_normal {
                        match normal_rx.try_recv() {
                            Ok(job) => Some(job),
                            Err(TryRecvError::Empty) => None,
                            Err(TryRecvError::Disconnected) => {
                                normal_open = false;
                                None
                            }
                        }
                    } else {
                        None
                    };

                    let next = match next {
                        Some(job) => Some(job),
                        None if high_open => match high_rx.try_recv() {
                            Ok(job) => {
                                from_high = true;
                                Some(job)
                            }
                            Err(TryRecvError::Empty) => None,
                            Err(TryRecvError::Disconnected) => {
                                high_open = false;
                                None
                            }
                        },
                        None => None,
                    };

                    let next = match next {
                        Some(job) => Some(job),
                        None if normal_open && !prefer_normal => match normal_rx.try_recv() {
                            Ok(job) => Some(job),
                            Err(TryRecvError::Empty) => None,
                            Err(TryRecvError::Disconnected) => {
                                normal_open = false;
                                None
                            }
                        },
                        None => None,
                    };

                    let job = match next {
                        Some(job) => {
                            if from_high {
                                high_streak = high_streak.saturating_add(1);
                            } else {
                                high_streak = 0;
                            }
                            job
                        }
                        None => match (high_open, normal_open) {
                            (false, false) => break,
                            (true, false) => match rt.block_on(high_rx.recv()) {
                                Some(job) => {
                                    high_streak = high_streak.saturating_add(1);
                                    job
                                }
                                None => {
                                    high_open = false;
                                    continue;
                                }
                            },
                            (false, true) => match rt.block_on(normal_rx.recv()) {
                                Some(job) => {
                                    high_streak = 0;
                                    job
                                }
                                None => {
                                    normal_open = false;
                                    continue;
                                }
                            },
                            (true, true) => {
                                enum Wake {
                                    Shutdown,
                                    High(Option<DbJob>),
                                    Normal(Option<DbJob>),
                                }
                                let wake = if prefer_normal {
                                    rt.block_on(async {
                                        tokio::select! {
                                            biased;
                                            _ = stop.wake.notified() => Wake::Shutdown,
                                            msg = normal_rx.recv() => Wake::Normal(msg),
                                            msg = high_rx.recv() => Wake::High(msg),
                                        }
                                    })
                                } else {
                                    rt.block_on(async {
                                        tokio::select! {
                                            biased;
                                            _ = stop.wake.notified() => Wake::Shutdown,
                                            msg = high_rx.recv() => Wake::High(msg),
                                            msg = normal_rx.recv() => Wake::Normal(msg),
                                        }
                                    })
                                };
                                match wake {
                                    Wake::Shutdown => continue,
                                    Wake::High(Some(job)) => {
                                        high_streak = high_streak.saturating_add(1);
                                        job
                                    }
                                    Wake::High(None) => {
                                        high_open = false;
                                        continue;
                                    }
                                    Wake::Normal(Some(job)) => {
                                        high_streak = 0;
                                        job
                                    }
                                    Wake::Normal(None) => {
                                        normal_open = false;
                                        continue;
                                    }
                                }
                            }
                        },
                    };

                    let wait_ms = job.queued_at.elapsed().as_millis();
                    if wait_ms >= 25 {
                        let fmt_loc = |loc: &std::panic::Location<'_>| {
                            format!("{}:{}:{}", loc.file(), loc.line(), loc.column())
                        };
                        let prev_caller = managed
                            .last_caller
                            .map_or_else(|| "none".to_string(), fmt_loc);
                        let waiter_caller = fmt_loc(job.caller);
                        tracing::warn!(
                            wait_ms,
                            prev_hold_ms = managed.last_hold_ms,
                            prev_caller = %prev_caller,
                            waiter_caller = %waiter_caller,
                            "monarr-db actor queue contention detected"
                        );
                    }
                    let hold_started = std::time::Instant::now();
                    (job.op)(&mut managed);
                    let hold_ms = hold_started.elapsed().as_millis();
                    if hold_ms >= 25 {
                        tracing::warn!(
                            hold_ms,
                            caller = %format!("{}:{}:{}", job.caller.file(), job.caller.line(), job.caller.column()),
                            "monarr-db slow query hold detected"
                        );
                    }
                    managed.last_hold_ms = hold_ms;
                    managed.last_caller = Some(job.caller);
                }
                if draining {
                    if managed.read_only || managed.skip_drop_optimize {
                        let _ = done.send(Err(MonarrError::Database("not a service writer".into())));
                    } else {
                        let _ = done.send(close_writer(managed.conn, managed.is_file_backed));
                    }
                } else if managed.is_file_backed && !managed.read_only && !managed.skip_drop_optimize {
                    // Ordinary last-handle drop remains best-effort.
                    let _ = managed.conn.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
                }
            })
            .map_err(|e| MonarrError::Database(format!("failed spawning monarr-db-actor: {e}")))?;

        Ok(Self {
            high_tx: Some(high_tx),
            normal_tx: Some(normal_tx),
            join: Some(join),
            shutdown,
            recent_revisions: Arc::default(),
            byte_verify_admission: RwLock::new(Arc::new(StandaloneByteVerifyGate::default())),
        })
    }
}

pub(crate) fn setup_inode_stats_cache_triggers(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS _monarr_inode_stats_state (
             gen INTEGER NOT NULL,
             dirty INTEGER NOT NULL
         );
         DELETE FROM _monarr_inode_stats_state;
         INSERT INTO _monarr_inode_stats_state (gen, dirty) VALUES (1, 1);
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_inode_ins
         AFTER INSERT ON inode_index
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_inode_upd
         AFTER UPDATE ON inode_index
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_inode_del
         AFTER DELETE ON inode_index
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_catalog_items_ins
         AFTER INSERT ON catalog_items
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_catalog_items_upd
         AFTER UPDATE OF kind, root_path, id ON catalog_items
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_catalog_items_del
         AFTER DELETE ON catalog_items
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_media_files_ins
         AFTER INSERT ON media_files
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_media_files_upd
         AFTER UPDATE OF path, catalog_item_id, dev, ino ON media_files
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS _monarr_trg_media_files_del
         AFTER DELETE ON media_files
         WHEN (SELECT dirty FROM _monarr_inode_stats_state LIMIT 1) = 0
         BEGIN
             UPDATE _monarr_inode_stats_state SET gen = gen + 1, dirty = 1;
         END;",
    )
    .map_err(|e| MonarrError::Database(format!("inode_stats temp trigger setup failed: {e}")))
}

impl Database {
    /// Wire a bounded runtime admission gate (e.g. `SharedAdmissionController`) for
    /// descriptor byte-verification I/O on this database and all existing/future clones,
    /// and register a weak reference so static `capture_media_revision` resolves active
    /// runtime controllers while falling back cleanly once released.
    pub fn set_byte_verification_admission(&self, gate: Arc<dyn ByteVerificationAdmission>) {
        {
            let mut runtime_guard = runtime_byte_verify_registry()
                .write()
                .unwrap_or_else(|e| e.into_inner());
            runtime_guard.retain(|weak| {
                weak.strong_count() > 0
                    && !weak
                        .upgrade()
                        .is_some_and(|existing| Arc::ptr_eq(&existing, &gate))
            });
            runtime_guard.push(Arc::downgrade(&gate));
        }
        let mut guard = self
            .actor
            .byte_verify_admission
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = gate;
    }

    pub(crate) fn byte_verify_admission_arc(&self) -> Arc<dyn ByteVerificationAdmission> {
        let guard = self
            .actor
            .byte_verify_admission
            .read()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(&*guard)
    }

    pub async fn acquire_byte_verify_permit(&self, interactive: bool) -> Result<ByteVerifyPermit> {
        self.byte_verify_admission_arc()
            .acquire_byte_verify(interactive)
            .await
    }

    /// Limit a recovery worker and any clones it makes to one live claim.
    /// The owner still renews and releases it through the original handle.
    pub fn for_recovery(&self, work: &crate::RecoveryWork) -> Self {
        Self {
            actor: self.actor.clone(),
            recovery_claim: Some(Arc::new(work.clone())),
            request_scope: None,
            provision_session: self.provision_session,
        }
    }

    /// The exact claim this handle carries into its own transactions.
    pub fn scoped_claim(&self) -> Option<crate::RecoveryWork> {
        self.recovery_claim.as_deref().cloned()
    }

    /// Recheck before entering a non-database operation such as file installation.
    pub async fn check_recovery_claim(&self) -> Result<()> {
        if self.recovery_claim.is_some() {
            self.with_conn(|_| Ok(())).await?;
        }
        Ok(())
    }

    /// Recheck before installing a file for `binding_id`. Another worker's
    /// live claim stops an ordinary handle as well as a sibling's claim.
    pub async fn check_publication_claim(&self, binding_id: Option<&str>) -> Result<()> {
        let Some(id) = binding_id else {
            return self.check_recovery_claim().await;
        };
        if self.binding_claimed_elsewhere(id).await? {
            return Err(MonarrError::Policy(
                "transfer binding is claimed by another worker".into(),
            ));
        }
        Ok(())
    }

    #[track_caller]
    fn dispatch_lane<F, T>(
        &self,
        high_priority: bool,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut ManagedConn) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let caller = std::panic::Location::caller();
        let actor = Arc::clone(&self.actor);
        let claim = self.recovery_claim.clone();
        async move {
            if actor.shutdown.requested() {
                return Err(MonarrError::Database("db actor closed".into()));
            }
            let tx = if high_priority {
                actor.high_tx.as_ref().cloned()
            } else {
                actor.normal_tx.as_ref().cloned()
            }
            .ok_or_else(|| MonarrError::Database("db actor closed".into()))?;
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let job = DbJob {
                caller,
                queued_at: std::time::Instant::now(),
                op: Box::new(move |managed: &mut ManagedConn| {
                    // Check when the single writer takes the job. A queued
                    // operation can outlive its worker or the binding's hold.
                    let res = match claim {
                        Some(work) => work.verify_claim(&managed.conn).and_then(|_| f(managed)),
                        None => f(managed),
                    };
                    let _ = reply_tx.send(res);
                }),
            };
            let permit = tx
                .reserve()
                .await
                .map_err(|_| MonarrError::Database("db actor channel closed".into()))?;
            if actor.shutdown.requested() {
                return Err(MonarrError::Database("db actor closed".into()));
            }
            permit.send(job);
            reply_rx
                .await
                .map_err(|_| MonarrError::Database("db actor dropped reply".into()))?
        }
    }

    #[track_caller]
    pub(crate) fn with_managed_conn<F, T>(
        &self,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut ManagedConn) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch_lane(true, f)
    }

    #[track_caller]
    pub fn with_conn<F, T>(
        &self,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch_lane(true, move |managed| f(&mut managed.conn))
    }

    /// Dispatch a bulk background SQLite closure (e.g. `scan_roots` / EPG ingest) onto the
    /// normal-priority actor lane so interactive API/auth reads and writes take precedence.
    #[track_caller]
    pub fn with_conn_background<F, T>(
        &self,
        f: F,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.dispatch_lane(false, move |managed| f(&mut managed.conn))
    }

    /// Run a SQLite read/extract closure on the dedicated DB actor, release the actor
    /// immediately, and then perform CPU-heavy decoding/mapping (`post_op`) off-actor.
    #[track_caller]
    pub fn with_conn_map<F, R, G, T>(
        &self,
        db_op: F,
        post_op: G,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
        R: Send + 'static,
        G: FnOnce(R) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let fut = self.dispatch_lane(true, move |managed| db_op(&mut managed.conn));
        async move {
            let raw = fut.await?;
            post_op(raw)
        }
    }

    /// Background-priority variant of [`Self::with_conn_map`] for bulk read/scan helpers.
    #[track_caller]
    pub(crate) fn with_conn_background_map<F, R, G, T>(
        &self,
        db_op: F,
        post_op: G,
    ) -> impl std::future::Future<Output = Result<T>> + Send + 'static
    where
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
        R: Send + 'static,
        G: FnOnce(R) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let fut = self.dispatch_lane(false, move |managed| db_op(&mut managed.conn));
        async move {
            let raw = fut.await?;
            post_op(raw)
        }
    }

    // A receipt can reserve a whole tree before a crossseed_records row exists.
    // Apply the same exclusion to orphan discovery and Guardian's single snapshot.
    fn append_crossseed_receipts(conn: &Connection, raw: &mut ProtectedInodeRaw) -> Result<()> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT json_extract(value_json, '$.hash'), json_extract(value_json, '$.root')
                 FROM kv_settings
                 WHERE key LIKE 'bt.crossseed.v1.%'
                   AND json_extract(value_json, '$.stage') IS NOT 'rejected' COLLATE NOCASE",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let receipts = collect_rows(&mut stmt, [], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
            ))
        })?;
        for (hash, root) in receipts {
            let Some(hash) = hash.filter(|h| !h.trim().is_empty()) else {
                continue;
            };
            let Some(root) = root.filter(|p| !p.trim().is_empty()) else {
                return Err(MonarrError::Database(
                    "invalid cross-seed protection receipt".into(),
                ));
            };
            raw.crossseed_rows.push((String::new(), hash, root, None));
        }
        Ok(())
    }

    /// Guardian needs one consistent view of all protection sources. Read
    /// tuples under a single actor turn, leaving path hashing to the caller.
    pub async fn load_protected_inode_snapshot(&self) -> Result<ProtectedInodeRaw> {
        self.with_conn(|conn| {
            let db_err = |e: rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn.unchecked_transaction().map_err(db_err)?;
            let mut raw = ProtectedInodeRaw {
                media_files: collect_rows(
                    &mut tx
                        .prepare_cached(
                            "SELECT path, dev, ino FROM media_files WHERE superseded = 0",
                        )
                        .map_err(db_err)?,
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?,
                crossseed_rows: collect_rows(
                    &mut tx
                        .prepare_cached(
                            "SELECT source_info_hash, candidate_info_hash, link_path, source_path
                         FROM crossseed_records",
                        )
                        .map_err(db_err)?,
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?,
                inode_count: tx
                    .query_row("SELECT count(*) FROM inode_index", [], |r| r.get(0))
                    .map_err(db_err)?,
                shared_inodes: collect_rows(
                    &mut tx
                        .prepare_cached(
                            "SELECT dev, ino FROM inode_index
                         GROUP BY dev, ino HAVING count(*) > 1 OR max(nlink) > 1",
                        )
                        .map_err(db_err)?,
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?,
            };
            Self::append_crossseed_receipts(&tx, &mut raw)?;
            tx.commit().map_err(db_err)?;
            Ok(raw)
        })
        .await
    }

    /// Snapshot-consistent fetch of raw protected-inode tuples.
    /// Delegates to `load_protected_inode_snapshot` so callers such as Guardian
    /// orphan staging never observe a torn multi-chunk view across concurrent imports.
    pub async fn load_protected_inode_raw(&self) -> Result<ProtectedInodeRaw> {
        self.load_protected_inode_snapshot().await
    }

    pub async fn journal_mode(&self) -> Result<String> {
        self.with_conn(|conn| {
            conn.query_row("PRAGMA journal_mode;", [], |row| row.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn quick_check(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("PRAGMA quick_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn integrity_check(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("PRAGMA integrity_check;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn checkpoint_truncate(&self) -> Result<(i64, i64, i64)> {
        self.with_conn(|conn| truncate_wal(conn)).await
    }

    /// Terminal service shutdown only. Stop intake on every clone, finish both
    /// queues, then checkpoint and close SQLite before acknowledging success.
    /// Call once under the service deadline. Cancelling the wait does not reopen
    /// admissions. A memory database without a WAL can report (0, -1, -1).
    pub async fn close_for_shutdown(&self) -> Result<(i64, i64, i64)> {
        self.actor.shutdown.close().await
    }

    pub async fn backup_into(&self, dest: &Path) -> Result<()> {
        const BACKUP_PAGES_PER_STEP: std::os::raw::c_int = 128;

        self.stage_backup_into(dest, |db, tmp_path, actor_guard| async move {
            let open_path = tmp_path.clone();
            let dst_conn = tokio::task::spawn_blocking(move || -> Result<Connection> {
                {
                    let mut opts = std::fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    opts.open(&open_path)?;
                }
                let dst = Connection::open(&open_path).map_err(|e| {
                    MonarrError::Database(format!("open staged backup failed: {e}"))
                })?;
                dst.execute_batch(
                    "PRAGMA locking_mode = EXCLUSIVE;
                     PRAGMA journal_mode = OFF;
                     PRAGMA synchronous = OFF;",
                )
                .map_err(|e| {
                    MonarrError::Database(format!("configure staged backup failed: {e}"))
                })?;
                Ok(dst)
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("backup open join failed: {e}")))??;

            let shutdown = Arc::clone(&db.actor.shutdown);
            let dst_conn = db
                .with_conn_background(move |src_conn| {
                    let _keep_stage_alive = actor_guard;
                    let mut dst_conn = dst_conn;
                    {
                        let backup = rusqlite::backup::Backup::new(src_conn, &mut dst_conn)
                            .map_err(|e| {
                                MonarrError::Database(format!("online backup init failed: {e}"))
                            })?;
                        let mut busy_retries = 0u32;
                        loop {
                            if shutdown.requested() {
                                return Err(MonarrError::Database(
                                    "online backup aborted during shutdown".into(),
                                ));
                            }
                            match backup.step(BACKUP_PAGES_PER_STEP).map_err(|e| {
                                MonarrError::Database(format!("online backup step failed: {e}"))
                            })? {
                                rusqlite::backup::StepResult::Done => break,
                                rusqlite::backup::StepResult::More => {
                                    busy_retries = 0;
                                    std::thread::yield_now();
                                }
                                rusqlite::backup::StepResult::Busy
                                | rusqlite::backup::StepResult::Locked => {
                                    busy_retries = busy_retries.saturating_add(1);
                                    if busy_retries > 250 {
                                        return Err(MonarrError::Database(
                                            "online backup contended beyond retry budget".into(),
                                        ));
                                    }
                                    std::thread::sleep(Duration::from_millis(2));
                                }
                                _ => {
                                    std::thread::yield_now();
                                }
                            }
                        }
                    }
                    Ok(dst_conn)
                })
                .await?;

            let verify_path = tmp_path;
            tokio::task::spawn_blocking(move || -> Result<()> {
                dst_conn.close().map_err(|(_, e)| {
                    MonarrError::Database(format!("closing staged backup failed: {e}"))
                })?;
                let meta = std::fs::symlink_metadata(&verify_path)?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(MonarrError::Database(format!(
                        "refusing non-regular staged backup '{}'",
                        verify_path.display()
                    )));
                }
                let ro_flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let verify = Connection::open_with_flags(&verify_path, ro_flags).map_err(|e| {
                    MonarrError::Database(format!("verify staged backup open failed: {e}"))
                })?;
                Self::register_sqlite_functions(&verify)?;
                let check: String = verify
                    .query_row("PRAGMA quick_check(1);", [], |r| r.get(0))
                    .map_err(|e| {
                        MonarrError::Database(format!("verify staged backup quick_check: {e}"))
                    })?;
                if !check.eq_ignore_ascii_case("ok") {
                    return Err(MonarrError::Database(format!(
                        "staged backup failed quick_check: {check}"
                    )));
                }
                let _schema_rows: i64 = verify
                    .query_row("SELECT count(*) FROM sqlite_schema;", [], |r| r.get(0))
                    .map_err(|e| {
                        MonarrError::Database(format!("verify staged backup schema: {e}"))
                    })?;
                verify.close().map_err(|(_, e)| {
                    MonarrError::Database(format!("closing verified backup failed: {e}"))
                })?;
                Ok(())
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("backup verify join failed: {e}")))?
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn backup_into_with<F>(&self, dest: &Path, backup_fn: F) -> Result<()>
    where
        F: FnOnce(&mut Connection, String) -> Result<()> + Send + 'static,
    {
        self.stage_backup_into(dest, |db, tmp_path, actor_guard| async move {
            let tmp_str = tmp_path
                .to_str()
                .ok_or_else(|| {
                    MonarrError::Database(format!(
                        "backup staging path '{}' is not valid UTF-8",
                        tmp_path.display()
                    ))
                })?
                .to_owned();
            db.with_conn_background(move |conn| {
                let _keep_stage_alive = actor_guard;
                backup_fn(conn, tmp_str)
            })
            .await
        })
        .await
    }

    async fn stage_backup_into<F, Fut>(&self, dest: &Path, run_stage: F) -> Result<()>
    where
        F: FnOnce(Self, PathBuf, Arc<StagingDirGuard>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        match tokio::fs::symlink_metadata(dest).await {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Database(format!(
                        "refusing symlink backup destination '{}'",
                        dest.display()
                    )));
                }
                if meta.is_dir() {
                    return Err(MonarrError::Database(format!(
                        "backup destination '{}' is a directory",
                        dest.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        if dest.file_name().is_none() {
            return Err(MonarrError::Database(format!(
                "backup destination '{}' must include a file name",
                dest.display()
            )));
        }

        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        if parent.to_str().is_none() {
            return Err(MonarrError::Database(format!(
                "backup destination parent '{}' is not valid UTF-8",
                parent.display()
            )));
        }

        if !tokio::fs::try_exists(parent).await.unwrap_or(false) {
            let mut builder = tokio::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                builder.mode(0o700);
            }
            builder.create(parent).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .await;
            }
        }

        let staging_dir = parent.join(format!(".monarr-bak-stage-{}", Uuid::new_v4().simple()));
        {
            let mut builder = tokio::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                builder.mode(0o700);
            }
            builder.create(&staging_dir).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tokio::fs::set_permissions(&staging_dir, std::fs::Permissions::from_mode(0o700))
                    .await?;
            }
        }
        let guard = Arc::new(StagingDirGuard {
            path: std::sync::Mutex::new(Some(staging_dir.clone())),
        });

        let tmp_path = staging_dir.join("snapshot.db");
        let _ = tmp_path.to_str().ok_or_else(|| {
            MonarrError::Database(format!(
                "backup staging path '{}' is not valid UTF-8",
                tmp_path.display()
            ))
        })?;
        // Hold a clone inside the actor closure so cancelling the awaiting future
        // cannot delete staging_dir while SQLite is still writing the staged snapshot.
        let actor_guard = Arc::clone(&guard);
        run_stage(self.clone(), tmp_path.clone(), actor_guard).await?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut opts = tokio::fs::OpenOptions::new();
            opts.read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
            let file = opts.open(&tmp_path).await?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .await?;
            file.sync_all().await?;
        }
        #[cfg(not(unix))]
        {
            let file = tokio::fs::OpenOptions::new()
                .read(true)
                .open(&tmp_path)
                .await?;
            file.sync_all().await?;
        }

        tokio::fs::rename(&tmp_path, dest).await?;

        #[cfg(unix)]
        {
            let parent_owned = parent.to_path_buf();
            if let Ok(dir) = tokio::fs::File::open(&parent_owned).await {
                if let Err(err) = dir.sync_all().await {
                    if err.kind() != std::io::ErrorKind::InvalidInput {
                        return Err(err.into());
                    }
                }
            }
        }

        if let Some(p) = guard.disarm() {
            let _ = tokio::fs::remove_dir_all(p).await;
        }
        Ok(())
    }
}

struct StagingDirGuard {
    path: std::sync::Mutex<Option<PathBuf>>,
}

impl StagingDirGuard {
    fn disarm(&self) -> Option<PathBuf> {
        self.path.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.disarm() {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn db_err(err: rusqlite::Error) -> MonarrError {
        MonarrError::Database(err.to_string())
    }

    #[tokio::test]
    async fn terminal_close_rejects_an_uncommitted_transaction() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("monarr.db");
        let db = Database::open(&path)?;
        db.with_conn(|conn| {
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE unfinished(n INTEGER);")
                .map_err(db_err)
        })
        .await?;
        let err = db.close_for_shutdown().await.unwrap_err();
        assert!(err.to_string().contains("open transaction"), "{err}");
        let reopened =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(db_err)?;
        let tables: i64 = reopened
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='unfinished'",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        assert_eq!(tables, 0);
        Ok(())
    }

    #[tokio::test]
    async fn terminal_close_drains_queued_background_writes_with_a_retained_clone() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("monarr.db");
        let db = Database::open(&path)?;
        let retained = db.clone();
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (release, barrier) = std::sync::mpsc::channel();
        let blocker = tokio::spawn(db.with_conn(move |_| {
            let _ = started.send(());
            barrier.recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(())
        }));
        waiting.await.unwrap();

        // Poll once with the actor blocked. The high-priority checkpoint will
        // run before the background write, even though the write arrived first.
        let mut write = Box::pin(db.with_conn_background(|conn| {
            conn.execute_batch(
                "CREATE TABLE shutdown_probe(n INTEGER);
                 INSERT INTO shutdown_probe VALUES(42);",
            )
            .map_err(db_err)
        }));
        let mut checkpoint = Box::pin(db.checkpoint_truncate());
        let mut close = Box::pin(db.close_for_shutdown());
        tokio::select! {
            biased;
            _ = &mut write => panic!("write ran before release"),
            _ = &mut checkpoint => panic!("checkpoint ran before release"),
            _ = &mut close => panic!("closed before release"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(
            db.actor.normal_tx.as_ref().unwrap().capacity(),
            DB_ACTOR_NORMAL_CAPACITY - 1
        );
        drop(write); // The accepted write survives cancellation of its waiter.
        assert!(retained.with_conn(|_| Ok(())).await.is_err());
        assert!(retained.with_conn_background(|_| Ok(())).await.is_err());
        release.send(()).unwrap();
        blocker.await.unwrap()?;
        assert_eq!(checkpoint.await?, (0, 0, 0));
        assert_eq!(close.await?, (0, 0, 0));
        assert!(retained.with_conn(|_| Ok(())).await.is_err());
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!tmp.path().join(format!("monarr.db{suffix}")).try_exists()?);
        }
        let reopened =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(db_err)?;
        let value: i64 = reopened
            .query_row("SELECT n FROM shutdown_probe", [], |r| r.get(0))
            .map_err(db_err)?;
        assert_eq!(value, 42);
        Ok(())
    }

    fn cache_state(conn: &Connection) -> Result<(i64, i64)> {
        conn.query_row(
            "SELECT gen, dirty FROM _monarr_inode_stats_state LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(db_err)
    }

    fn clear_dirty(conn: &Connection) -> Result<i64> {
        conn.execute("UPDATE _monarr_inode_stats_state SET dirty = 0", [])
            .map_err(db_err)?;
        let (gen, dirty) = cache_state(conn)?;
        assert_eq!(dirty, 0);
        Ok(gen)
    }

    #[tokio::test]
    async fn inode_stats_cache_triggers_invalidate_on_catalog_items_and_media_files_mutations() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            let g0 = clear_dirty(conn)?;
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('ci-1', 'movie', 'Movie A', '/media/movies/a', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g0 + 1, 1));

            let g1 = clear_dirty(conn)?;
            conn.execute("UPDATE catalog_items SET title = 'Movie A2' WHERE id = 'ci-1'", [])
                .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g1, 0));

            conn.execute("UPDATE catalog_items SET kind = 'tv' WHERE id = 'ci-1'", [])
                .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g1 + 1, 1));

            let g2 = clear_dirty(conn)?;
            conn.execute(
                "UPDATE catalog_items SET root_path = '/media/tv/a' WHERE id = 'ci-1'",
                [],
            )
            .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g2 + 1, 1));

            let g3 = clear_dirty(conn)?;
            conn.execute(
                "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                 VALUES ('ci-2', 'movie', 'Movie B', '/media/movies/b', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g3 + 1, 1));

            let g4 = clear_dirty(conn)?;
            conn.execute("UPDATE catalog_items SET id = 'ci-2b' WHERE id = 'ci-2'", [])
                .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g4 + 1, 1));

            let g5 = clear_dirty(conn)?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, imported_at)
                 VALUES ('mf-1', 'ci-1', '/media/tv/a/ep1.mkv', 100, 1, 10, '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g5 + 1, 1));

            let g6 = clear_dirty(conn)?;
            conn.execute(
                "UPDATE media_files SET quality_label = '1080p' WHERE id = 'mf-1'",
                [],
            )
            .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g6, 0));

            conn.execute(
                "UPDATE media_files SET path = '/media/tv/a/ep1-v2.mkv' WHERE id = 'mf-1'",
                [],
            )
            .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g6 + 1, 1));

            let g7 = clear_dirty(conn)?;
            conn.execute(
                "UPDATE media_files SET catalog_item_id = 'ci-2b' WHERE id = 'mf-1'",
                [],
            )
            .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g7 + 1, 1));

            let g8 = clear_dirty(conn)?;
            conn.execute("UPDATE media_files SET dev = 2 WHERE id = 'mf-1'", [])
                .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g8 + 1, 1));

            let g9 = clear_dirty(conn)?;
            conn.execute("UPDATE media_files SET ino = 20 WHERE id = 'mf-1'", [])
                .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g9 + 1, 1));

            let g10 = clear_dirty(conn)?;
            conn.execute("DELETE FROM media_files WHERE id = 'mf-1'", [])
                .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g10 + 1, 1));

            let g11 = clear_dirty(conn)?;
            conn.execute("DELETE FROM catalog_items WHERE id = 'ci-2b'", [])
                .map_err(db_err)?;
            assert_eq!(cache_state(conn)?, (g11 + 1, 1));

            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stepped_backup_into_preserves_exclusive_locking_zero_shm_and_opens_cleanly(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("monarr.db");
        let shm_path = tmp.path().join("monarr.db-shm");
        let backup_dir = tmp.path().join("backups");
        let backup_path = backup_dir.join("online-snapshot.db");

        let db = Database::open(&db_path)?;

        // Seed >256 pages (>1 MiB) of uncheckpointed WAL rows so Backup::step(128)
        // exercises multiple stepped batches while WAL frames remain uncheckpointed.
        db.with_conn(|conn| {
            let mode: String = conn
                .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                .map_err(db_err)?;
            assert_eq!(mode.to_ascii_lowercase(), "exclusive");

            let tx = conn.unchecked_transaction().map_err(db_err)?;
            let blob = "x".repeat(4096);
            for i in 0..320 {
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at)
                     VALUES (?1, ?2, '2027-01-01T00:00:00Z')",
                    params![
                        format!("stepped.backup.row.{i:04}"),
                        serde_json::to_string(&blob).unwrap()
                    ],
                )
                .map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
            Ok(())
        })
        .await?;
        assert!(!shm_path.exists(), "source DB must never materialize -shm");

        db.backup_into(&backup_path).await?;

        // Source DB MUST remain in PRAGMA locking_mode = EXCLUSIVE with zero -shm file.
        let post_mode: String = db
            .with_conn(|conn| {
                conn.query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                    .map_err(db_err)
            })
            .await?;
        assert_eq!(post_mode.to_ascii_lowercase(), "exclusive");
        assert!(
            !shm_path.exists(),
            "online stepped backup must leave zero -shm files on live DB"
        );
        for suffix in ["-shm", "-wal", "-journal"] {
            assert!(
                !backup_dir
                    .join(format!("online-snapshot.db{suffix}"))
                    .exists(),
                "backup destination must not leave {suffix} sidecar"
            );
        }

        // Verify the backup opens cleanly read-only, passes integrity_check, and has all 320 rows.
        let reopened =
            Connection::open_with_flags(&backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(db_err)?;
        Database::register_sqlite_functions(&reopened)?;
        let integrity: String = reopened
            .query_row("PRAGMA integrity_check;", [], |r| r.get(0))
            .map_err(db_err)?;
        assert_eq!(integrity.to_ascii_lowercase(), "ok");
        let count: i64 = reopened
            .query_row(
                "SELECT count(*) FROM kv_settings WHERE key LIKE 'stepped.backup.row.%'",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        assert_eq!(count, 320);

        db.close_for_shutdown().await?;
        assert!(!shm_path.exists());
        Ok(())
    }
}
