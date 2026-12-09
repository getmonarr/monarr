use crate::{collect_rows, Database, ProtectedInodeRaw};
use monarr_core::{InodeStats, MonarrError, Result};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) const DB_ACTOR_HIGH_CAPACITY: usize = 128;
pub(crate) const DB_ACTOR_NORMAL_CAPACITY: usize = 256;
const DB_ACTOR_STACK_BYTES: usize = 1024 * 1024;

pub(crate) struct ManagedConn {
    pub(crate) conn: Connection,
    pub(crate) is_file_backed: bool,
    pub(crate) read_only: bool,
    pub(crate) last_hold_ms: u128,
    pub(crate) last_caller: Option<&'static std::panic::Location<'static>>,
    pub(crate) cached_inode_stats: Option<InodeStats>,
}

impl Drop for ManagedConn {
    fn drop(&mut self) {
        if self.is_file_backed && !self.read_only {
            let _ = self
                .conn
                .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

pub(crate) struct DbJob {
    caller: &'static std::panic::Location<'static>,
    queued_at: std::time::Instant,
    op: Box<dyn FnOnce(&mut ManagedConn) + Send>,
}

pub(crate) struct DbActor {
    pub(crate) high_tx: Option<tokio::sync::mpsc::Sender<DbJob>>,
    pub(crate) normal_tx: Option<tokio::sync::mpsc::Sender<DbJob>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DbActor {
    fn drop(&mut self) {
        self.high_tx.take();
        self.normal_tx.take();
        if let Some(handle) = self.join.take() {
            if std::thread::current().id() != handle.thread().id() {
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

        let join = std::thread::Builder::new()
            .name("monarr-db-actor".to_string())
            .stack_size(DB_ACTOR_STACK_BYTES)
            .spawn(move || {
                let mut high_open = true;
                let mut normal_open = true;

                loop {
                    let next = if high_open {
                        match high_rx.try_recv() {
                            Ok(job) => Some(job),
                            Err(TryRecvError::Empty) => None,
                            Err(TryRecvError::Disconnected) => {
                                high_open = false;
                                None
                            }
                        }
                    } else {
                        None
                    };

                    let next = match next {
                        Some(job) => Some(job),
                        None if normal_open => match normal_rx.try_recv() {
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
                        Some(job) => job,
                        None => match (high_open, normal_open) {
                            (false, false) => break,
                            (true, false) => match rt.block_on(high_rx.recv()) {
                                Some(job) => job,
                                None => {
                                    high_open = false;
                                    continue;
                                }
                            },
                            (false, true) => match rt.block_on(normal_rx.recv()) {
                                Some(job) => job,
                                None => {
                                    normal_open = false;
                                    continue;
                                }
                            },
                            (true, true) => {
                                enum Wake {
                                    High(Option<DbJob>),
                                    Normal(Option<DbJob>),
                                }
                                match rt.block_on(async {
                                    tokio::select! {
                                        biased;
                                        msg = high_rx.recv() => Wake::High(msg),
                                        msg = normal_rx.recv() => Wake::Normal(msg),
                                    }
                                }) {
                                    Wake::High(Some(job)) => job,
                                    Wake::High(None) => {
                                        high_open = false;
                                        continue;
                                    }
                                    Wake::Normal(Some(job)) => job,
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
                drop(managed);
            })
            .map_err(|e| MonarrError::Database(format!("failed spawning monarr-db-actor: {e}")))?;

        Ok(Self {
            high_tx: Some(high_tx),
            normal_tx: Some(normal_tx),
            join: Some(join),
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
         END;",
    )
    .map_err(|e| MonarrError::Database(format!("inode_stats temp trigger setup failed: {e}")))
}

impl Database {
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
        async move {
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
                    let res = f(managed);
                    let _ = reply_tx.send(res);
                }),
            };
            tx.send(job)
                .await
                .map_err(|_| MonarrError::Database("db actor channel closed".into()))?;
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

    /// Fetch raw protected-inode tuples in bounded keyset chunks using covering indexes so each
    /// mutex hold stays brief and `HashSet`s are built after releasing the database lock.
    pub async fn load_protected_inode_raw(&self) -> Result<ProtectedInodeRaw> {
        const CROSSSEED_CHUNK: i64 = 500;
        const MEDIA_FILE_CHUNK: i64 = 1_000;
        const INODE_GROUP_CHUNK: i64 = 1_000;

        let mut raw = ProtectedInodeRaw::default();
        let mut cs_cursor: i64 = 0;
        loop {
            let cur = cs_cursor;
            let (batch, last_rowid) = self
                .with_conn(move |conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT rowid, source_info_hash, candidate_info_hash, link_path, source_path
                             FROM crossseed_records
                             WHERE rowid > ?1
                             ORDER BY rowid ASC
                             LIMIT ?2",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = collect_rows(&mut stmt, params![cur, CROSSSEED_CHUNK], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            (
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                            ),
                        ))
                    })?;
                    let last = rows.last().map(|(rid, _)| *rid);
                    let items: Vec<_> = rows.into_iter().map(|(_, item)| item).collect();
                    Ok((items, last))
                })
                .await?;
            let batch_len = batch.len();
            raw.crossseed_rows.extend(batch);
            if let Some(last) = last_rowid {
                cs_cursor = last;
            }
            if batch_len < CROSSSEED_CHUNK as usize {
                break;
            }
        }

        let mut mf_cursor: Option<String> = None;
        loop {
            let cursor = mf_cursor.clone();
            let batch = self
                .with_conn(move |conn| {
                    let mut stmt = if cursor.is_some() {
                        conn.prepare_cached(
                            "SELECT path, dev, ino FROM media_files
                             WHERE superseded = 0 AND path > ?1
                             ORDER BY path ASC LIMIT ?2",
                        )
                    } else {
                        conn.prepare_cached(
                            "SELECT path, dev, ino FROM media_files
                             WHERE superseded = 0
                             ORDER BY path ASC LIMIT ?1",
                        )
                    }
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(last_path) = cursor {
                        collect_rows(&mut stmt, params![last_path, MEDIA_FILE_CHUNK], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        })
                    } else {
                        collect_rows(&mut stmt, params![MEDIA_FILE_CHUNK], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                            ))
                        })
                    }
                })
                .await?;
            let batch_len = batch.len();
            if let Some(last) = batch.last() {
                mf_cursor = Some(last.0.clone());
            }
            raw.media_files.extend(batch);
            if batch_len < MEDIA_FILE_CHUNK as usize {
                break;
            }
        }

        let mut inode_cursor: Option<(i64, i64)> = None;
        loop {
            let cursor = inode_cursor;
            let (batch_len, last_key, chunk_count, chunk_shared) = self
                .with_conn_map(
                    move |conn| {
                        let mut stmt = if cursor.is_some() {
                            conn.prepare_cached(
                                "SELECT dev, ino, COUNT(*), MAX(nlink)
                                 FROM inode_index
                                 WHERE (dev, ino) > (?1, ?2)
                                 GROUP BY dev, ino
                                 ORDER BY dev ASC, ino ASC
                                 LIMIT ?3",
                            )
                        } else {
                            conn.prepare_cached(
                                "SELECT dev, ino, COUNT(*), MAX(nlink)
                                 FROM inode_index
                                 GROUP BY dev, ino
                                 ORDER BY dev ASC, ino ASC
                                 LIMIT ?1",
                            )
                        }
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        if let Some((dev, ino)) = cursor {
                            collect_rows(&mut stmt, params![dev, ino, INODE_GROUP_CHUNK], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, i64>(3)?,
                                ))
                            })
                        } else {
                            collect_rows(&mut stmt, params![INODE_GROUP_CHUNK], |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                    r.get::<_, i64>(2)?,
                                    r.get::<_, i64>(3)?,
                                ))
                            })
                        }
                    },
                    |rows| {
                        let batch_len = rows.len();
                        let last_key = rows.last().map(|(dev, ino, _, _)| (*dev, *ino));
                        let mut chunk_count = 0u64;
                        let mut shared = Vec::new();
                        for (dev, ino, cnt, max_nlink) in rows {
                            chunk_count += cnt.max(0) as u64;
                            if max_nlink > 1 || cnt > 1 {
                                shared.push((dev, ino));
                            }
                        }
                        Ok((batch_len, last_key, chunk_count, shared))
                    },
                )
                .await?;
            raw.inode_count += chunk_count;
            raw.shared_inodes.extend(chunk_shared);
            inode_cursor = last_key;
            if batch_len < INODE_GROUP_CHUNK as usize {
                break;
            }
        }

        Ok(raw)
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
        self.with_conn(|conn| {
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    pub async fn backup_into(&self, dest: &Path) -> Result<()> {
        self.backup_into_with(dest, |conn, tmp_str| {
            conn.execute("VACUUM INTO ?1", params![tmp_str])
                .map(|_| ())
                .map_err(|e| MonarrError::Database(format!("VACUUM INTO failed: {e}")))
        })
        .await
    }

    pub(crate) async fn backup_into_with<F>(&self, dest: &Path, vacuum_fn: F) -> Result<()>
    where
        F: FnOnce(&mut Connection, String) -> Result<()> + Send + 'static,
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

        struct StagingDirGuard {
            path: Option<PathBuf>,
        }
        impl Drop for StagingDirGuard {
            fn drop(&mut self) {
                if let Some(p) = self.path.take() {
                    let _ = std::fs::remove_dir_all(p);
                }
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
        let mut guard = StagingDirGuard {
            path: Some(staging_dir.clone()),
        };

        let tmp_path = staging_dir.join("snapshot.db");
        let tmp_str = tmp_path.to_string_lossy().into_owned();
        self.with_conn(move |conn| vacuum_fn(conn, tmp_str)).await?;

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

        if let Some(p) = guard.path.take() {
            let _ = tokio::fs::remove_dir_all(p).await;
        }
        Ok(())
    }
}
