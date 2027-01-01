//! Private per-installation metadata only. The broker owns all payload.
use crate::{
    pack,
    verified::{self, Job, Locations, Receipt},
    Result,
};
use monarr_storage::payload::Client;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::{Mutex, MutexGuard, OnceCell, RwLock, Semaphore};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const DB: &str = "registry_unavailable";

// Every saved name has one local boot check. Healthy startup runs the
// check even for jobs without a tracker grant. If storage is late, only
// previously authorized jobs can retry automatically on that boot.
#[derive(Default)]
struct Startup {
    checked: OnceCell<()>,
    ready: CancellationToken,
    late: Mutex<()>,
    withdrawn: CancellationToken,
}

const BOOT_CHECKS: usize = 2;

pub struct Registry {
    startup: BTreeMap<String, Startup>,
    checks: Semaphore,
    // Admission may hash a large pack. Keep SQLite available during that
    // work so an unrelated unseed can revoke restart permission promptly.
    topology: Mutex<()>,
    db: Mutex<Connection>,
    failed_waits: Mutex<BTreeSet<[u8; 32]>>,
    jobs: RwLock<BTreeMap<String, Option<Arc<Job>>>>,
    storage: Client,
    socket: PathBuf,
    pool: OnceLock<String>,
    pins: verified::Pins,
    // Snapshot of the first health probe. Later status calls cannot turn a
    // rejected pool or failed content check into a retryable absence.
    pub(super) boot_error: Option<&'static str>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Restart {
    pub job: String,
    pub registration: [u8; 32],
    pub origin: String,
    pub listen: String,
    pub fixture: bool,
}

struct Row {
    phase: String,
    nonce: String,
    count: usize,
    raw: Vec<u8>,
    paths: String,
    receipts: String,
}

fn row(db: &Connection, name: &str) -> Result<Option<Row>> {
    db.query_row(
        "SELECT phase, nonce, slots, metainfo, paths, receipts FROM jobs WHERE name=?1",
        [name],
        |r| {
            Ok(Row {
                phase: r.get(0)?,
                nonce: r.get(1)?,
                count: r.get(2)?,
                raw: r.get(3)?,
                paths: r.get(4)?,
                receipts: r.get(5)?,
            })
        },
    )
    .optional()
    .map_err(|_| DB)
}

fn probe_error(error: std::io::Error) -> &'static str {
    // The broker binds only after inventory. A missing path or stale socket
    // during that interval is different from a reply reporting a missing object.
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused if error.raw_os_error().is_some() => {
            "storage_unavailable"
        }
        ErrorKind::PermissionDenied => "wrong_storage_pool",
        _ => "storage_probe_failed",
    }
}

impl Registry {
    pub async fn open(state: &Path, socket: PathBuf) -> Result<Self> {
        let storage = Client::new(&socket);
        let file = state.join("jobs.sqlite3");
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&file)
        {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(DB),
        }
        let uid = super::service::uid()?;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            match fs::symlink_metadata(state.join(format!("jobs.sqlite3{suffix}"))) {
                Ok(m)
                    if m.is_file() && m.uid() == uid && m.nlink() == 1 && m.mode() & 0o077 == 0 => {
                }
                Err(e) if e.kind() == ErrorKind::NotFound && !suffix.is_empty() => {}
                _ => return Err("unsafe_registry"),
            }
        }
        let db = Connection::open_with_flags(
            file,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| DB)?;
        let version: i64 = db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|_| DB)?;
        if version > 3 {
            return Err("unsupported_registry");
        }
        db.execute_batch(
            "PRAGMA synchronous=FULL;
            PRAGMA locking_mode=EXCLUSIVE;
            PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS pool (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1), id TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS jobs (
                name TEXT PRIMARY KEY, nonce TEXT NOT NULL UNIQUE,
                slots INTEGER NOT NULL CHECK(slots BETWEEN 1 AND 512),
                phase TEXT NOT NULL CHECK(phase IN ('opening','active','closing')),
                metainfo BLOB NOT NULL DEFAULT X'',paths TEXT NOT NULL DEFAULT '[]',
                receipts TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS seed_restart (
                job TEXT PRIMARY KEY REFERENCES jobs(name) ON DELETE CASCADE,
                registration BLOB NOT NULL CHECK(length(registration)=32),
                origin TEXT NOT NULL, listen TEXT NOT NULL,
                fixture INTEGER NOT NULL CHECK(fixture IN (0,1))
            );
            CREATE TABLE IF NOT EXISTS tracker_wait (
                route BLOB PRIMARY KEY CHECK(length(route)=32),
                job TEXT REFERENCES jobs(name) ON DELETE SET NULL,
                retry_at INTEGER NOT NULL
            );
            PRAGMA user_version=3;",
        )
        .map_err(|_| DB)?;
        let names = {
            let mut query = db.prepare("SELECT name FROM jobs").map_err(|_| DB)?;
            let entries = query
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|_| DB)?;
            entries
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| DB)?
        };
        let pool = OnceLock::new();
        if let Some(id) = db
            .query_row("SELECT id FROM pool WHERE singleton=1", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .map_err(|_| DB)?
        {
            // Restore the durable identity before probing the socket. A
            // different broker may be occupying it during a restart.
            storage.pin_pool(&id).map_err(|_| DB)?;
            pool.set(id).map_err(|_| DB)?;
        }
        let mut registry = Self {
            startup: BTreeMap::new(),
            checks: Semaphore::new(BOOT_CHECKS),
            topology: Mutex::new(()),
            db: Mutex::new(db),
            failed_waits: Mutex::default(),
            jobs: RwLock::new(BTreeMap::new()),
            storage,
            socket,
            pool,
            pins: verified::Pins::default(),
            boot_error: None,
        };
        if !names.is_empty() {
            registry.boot_error = if registry.pool.get().is_none() {
                // Existing jobs are never authority to adopt a replacement pool.
                Some("missing_storage_pool")
            } else {
                registry.probe_pool().await.err()
            };
        }
        if names.len() > 1024 {
            return Err("job_capacity");
        }
        for name in names {
            registry.jobs.get_mut().insert(name.clone(), None);
            registry.startup.insert(name, Startup::default());
        }
        Ok(registry)
    }

    fn checking(&self, name: &str) -> Option<&Startup> {
        self.startup
            .get(name)
            .filter(|s| self.boot_error.is_none() && !s.checked.initialized())
    }

    // Snapshot the initial check *before* waiting for local pins. A stop
    // while a manual or automatic seed waits must win, even if the caller
    // asked to create a fresh restart grant. Local reads are independent.
    pub(super) async fn wait_for_initial_check(
        &self,
        name: &str,
    ) -> Result<Option<CancellationToken>> {
        let Some(initial) = self.checking(name) else {
            return Ok(None);
        };
        // The background worker owns verification. Waiting here lets a
        // stop release every queued seed request immediately without
        // cancelling an in-flight local pin or an interrupted cleanup.
        tokio::select! {
            biased;
            _ = initial.withdrawn.cancelled() => Err("activation_cancelled"),
            _ = initial.ready.cancelled() => Ok(Some(initial.withdrawn.clone())),
        }
    }

    pub(super) fn withdraw_initial(&self, name: &str) {
        if let Some(s) = self.startup.get(name) {
            s.withdrawn.cancel();
        }
    }

    async fn warm(&self, name: &str) {
        let Some(startup) = self.checking(name) else {
            return;
        };
        startup
            .checked
            .get_or_init(|| async {
                // No registry-wide lock or SQLite guard crosses a storage
                // operation. A failed check stays held until explicit recheck.
                let Ok(_slot) = self.checks.acquire().await else {
                    return;
                };
                let saved = row(&*self.db.lock().await, name);
                if let Ok(Some(r)) = saved {
                    if r.phase == "active" {
                        let _ = self.verify_existing(name, r).await;
                    } else {
                        let _ = self.cleanup(name, &r.nonce, r.count).await;
                    }
                }
            })
            .await;
        startup.ready.cancel();
    }

    pub(super) async fn restore_local(self: Arc<Self>, preferred: BTreeSet<String>) {
        if self.boot_error.is_some() {
            return;
        }
        let mut names = self.startup.keys().collect::<Vec<_>>();
        names.sort_by_key(|name| !preferred.contains(*name));
        let mut workers = JoinSet::new();
        for name in names {
            if workers.len() >= BOOT_CHECKS {
                workers.join_next().await;
            }
            let registry = self.clone();
            let name = name.clone();
            workers.spawn(async move { registry.warm(&name).await });
        }
        while workers.join_next().await.is_some() {}
    }

    // Never let an old boot verify or publish over a detach, a manual
    // recheck, or a new admission using the same name.
    async fn before_change(&self, name: &str) -> Option<MutexGuard<'_, ()>> {
        self.warm(name).await;
        if self.boot_error.is_some() {
            if let Some(s) = self.startup.get(name) {
                return Some(s.late.lock().await);
            }
        }
        None
    }

    pub async fn pool_id(&self) -> Result<String> {
        self.probe_pool().await.map_err(|code| match code {
            "storage_probe_failed" => "storage_unavailable",
            other => other,
        })
    }

    pub(super) async fn probe_pool(&self) -> Result<String> {
        if self.boot_error == Some("missing_storage_pool") {
            return Err("missing_storage_pool");
        }
        // A regular file can yield ECONNREFUSED and a dangling symlink can
        // yield ENOENT. Neither is a storage socket that may be retried.
        let parent = self.socket.parent().ok_or("storage_probe_failed")?;
        let uid = super::service::uid()?;
        let dir = fs::symlink_metadata(parent).map_err(probe_error)?;
        if !dir.is_dir() || dir.uid() != uid || dir.mode() & 0o077 != 0 {
            return Err("storage_probe_failed");
        }
        let endpoint = fs::symlink_metadata(&self.socket).map_err(probe_error)?;
        if !endpoint.file_type().is_socket() || endpoint.uid() != uid {
            return Err("storage_probe_failed");
        }
        let health = tokio::time::timeout(Duration::from_secs(5), self.storage.health())
            .await
            .map_err(|_| "storage_probe_failed")?
            .map_err(probe_error)?;
        if self.pool.get().is_some_and(|id| id != &health.pool_id) {
            return Err("wrong_storage_pool");
        }
        Ok(health.pool_id)
    }

    // A socket name can be reused. A missing owner on a different broker is
    // never evidence that a persistent reference has been released.
    async fn check_pool(&self) -> Result<()> {
        let id = self.pool_id().await?;
        if self.pool.get().is_none() {
            self.db
                .lock()
                .await
                .execute("INSERT INTO pool(singleton,id) VALUES(1,?1)", [&id])
                .map_err(|_| DB)?;
            self.pool.set(id).map_err(|_| DB)?;
        }
        Ok(())
    }

    pub async fn restarts(&self) -> Result<Vec<Restart>> {
        let db = self.db.lock().await;
        let mut query = db
            .prepare("SELECT job,registration,origin,listen,fixture FROM seed_restart ORDER BY job")
            .map_err(|_| DB)?;
        let rows = query
            .query_map([], |r| {
                Ok(Restart {
                    job: r.get(0)?,
                    registration: r.get(1)?,
                    origin: r.get(2)?,
                    listen: r.get(3)?,
                    fixture: r.get(4)?,
                })
            })
            .map_err(|_| DB)?;
        rows.collect::<rusqlite::Result<_>>().map_err(|_| DB)
    }

    pub async fn remember(&self, grant: &Restart, job: &Job) -> Result<()> {
        let db = self.db.lock().await;
        // A local integrity check can retire the job while the tracker
        // owner waits for SQLite. Never re-create a grant after withdrawal.
        if job.corrupt() || job.registration != grant.registration {
            return Err("job_held");
        }
        db.execute(
            "INSERT INTO seed_restart(job,registration,origin,listen,fixture) VALUES (?1,?2,?3,?4,?5)",
            params![grant.job, grant.registration, grant.origin, grant.listen, grant.fixture],
        ).map_err(|_| DB)?;
        Ok(())
    }

    pub async fn forget(&self, name: &str) -> Result<bool> {
        self.db
            .lock()
            .await
            .execute("DELETE FROM seed_restart WHERE job=?1", [name])
            .map(|n| n != 0)
            .map_err(|_| "restart_revocation_failed")
    }

    // Local readers run even on a boot with no tracker workers. Withdraw
    // consent before returning a confirmed integrity error. Check the live
    // instance as a repaired job can reuse both the name and registration.
    pub(super) async fn withdraw_if_damaged(&self, name: &str, job: &Arc<Job>) -> Result<()> {
        if job.corrupt() {
            let jobs = self.jobs.read().await;
            if matches!(jobs.get(name), Some(Some(current)) if Arc::ptr_eq(current, job)) {
                self.forget(name).await?;
            }
        }
        Ok(())
    }

    // A tracker-requested wait survives both a process restart and unseed.
    // This row never authorizes a session on its own.
    pub async fn defer_tracker(&self, name: &str, route: &[u8; 32], seconds: u64) -> Result<()> {
        let mut failed = self.failed_waits.lock().await;
        let db = self.db.lock().await;
        if db.execute(
            "INSERT INTO tracker_wait(job,route,retry_at) VALUES(?1,?2,unixepoch()+?3+1)
             ON CONFLICT(route) DO UPDATE SET job=excluded.job,retry_at=MAX(retry_at,excluded.retry_at)",
            params![name,route,seconds],
        ).is_err() {
            // A missing deadline must never look like an expired deadline.
            // Keep the entire route closed in memory, even through a rename.
            // Withdraw boot consent if the registry can still accept writes.
            failed.insert(*route);
            if db.execute("DELETE FROM seed_restart WHERE job=?1", [name]).is_err() {
                eprintln!("monarrbt: restart_revocation_failed");
            }
            return Err("tracker_wait_unavailable");
        }
        db.execute("DELETE FROM tracker_wait WHERE retry_at<=unixepoch()", [])
            .map_err(|_| DB)?;
        Ok(())
    }

    pub async fn tracker_delay(&self, route: &[u8; 32]) -> Result<u64> {
        if self.failed_waits.lock().await.contains(route) {
            return Err("tracker_wait_unavailable");
        }
        self.db
            .lock()
            .await
            .query_row(
                "SELECT COALESCE(MAX(retry_at - unixepoch()),0) FROM tracker_wait
                 WHERE route=?1 AND retry_at>unixepoch()",
                [route],
                |r| r.get(0),
            )
            .map_err(|_| DB)
    }

    // Both periodic refresh and restart must respect the same durable
    // deadline. The journal rounds up to a whole Unix second. Also keep
    // the monotonic minimum if the system clock jumps forward mid-wait.
    pub async fn wait_for_tracker(&self, route: &[u8; 32], mut remaining: u64) -> Result<()> {
        while remaining != 0 {
            let chunk = remaining.min(7 * 86400);
            tokio::time::sleep(Duration::from_secs(chunk)).await;
            remaining = (remaining - chunk).max(self.tracker_delay(route).await?);
        }
        Ok(())
    }

    pub async fn tracker_waits(&self) -> Result<BTreeMap<String, i64>> {
        let db = self.db.lock().await;
        let mut query = db
            .prepare("SELECT job,retry_at FROM tracker_wait WHERE job IS NOT NULL AND retry_at > unixepoch()")
            .map_err(|_| DB)?;
        let rows = query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|_| DB)?;
        rows.collect::<rusqlite::Result<_>>().map_err(|_| DB)
    }

    pub async fn status(&self) -> Value {
        let online = self.pool_id().await.ok();
        let jobs = self
            .jobs
            .read()
            .await
            .iter()
            .map(|(name, entry)| match entry {
                Some(j) => {
                    json!({"job":name,"pieces":j.meta.total_piece_count(),"files":j.receipts.len(),
                "state":if j.corrupt(){"held"}else{"verified"},"pinned":true})
                }
                None if self.checking(name).is_some() => json!({"job":name,"state":"checking"}),
                None => json!({"job":name,"state":"held"}),
            })
            .collect::<Vec<_>>();
        json!({"ok":true,"service":"monarrbt","version":1,"storage_ready":online.is_some(),
            "storage_pool_id":online.as_ref().or_else(|| self.pool.get()),
            "network_announces":false,"jobs":jobs})
    }

    pub async fn get(&self, name: &str) -> Result<Arc<Job>> {
        self.warm(name).await;
        self.jobs
            .read()
            .await
            .get(name)
            .ok_or("unknown_job")?
            .clone()
            .filter(|job| !job.corrupt())
            .ok_or("job_held")
    }

    fn validate_name(name: &str) -> Result<()> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            return Err("invalid_job");
        }
        Ok(())
    }

    async fn read_torrent(name: &str, metainfo: &Path) -> Result<Vec<u8>> {
        Self::validate_name(name)?;
        let path = metainfo.to_owned();
        tokio::task::spawn_blocking(move || verified::metainfo(&path))
            .await
            .map_err(|_| "torrent_unavailable")?
    }

    async fn pack_input(
        &self,
        name: &str,
        path: &Path,
        pool: &str,
        expected: Option<&str>,
    ) -> Result<(Vec<u8>, String)> {
        if !path.is_absolute() {
            return Err("invalid_path");
        }
        let raw = Self::read_torrent(name, path).await?;
        let hash = pack::torrent_digest(&raw, expected)?;
        if self.pool_id().await? != pool {
            return Err("wrong_storage_pool");
        }
        Ok((raw, hash))
    }

    pub async fn check_pack(&self, check: pack::Check) -> Result<Value> {
        let (raw, hash) = self
            .pack_input(
                &check.job,
                &check.metainfo,
                &check.expected_pool,
                check.torrent_sha256.as_deref(),
            )
            .await?;
        let meta = verified::parse_layout(&raw)?;
        let reply = check.preview(&meta, &hash)?;
        // A preview never warms a held job, writes a pool pin or reserves a
        // name. The final add repeats the conflict check under the write gate.
        let existing = row(&*self.db.lock().await, &check.job)?;
        if let Some(old) = existing {
            if old.phase != "active" || old.raw != raw {
                return Err("job_conflict");
            }
            let jobs = self.jobs.read().await;
            let current = jobs
                .get(&check.job)
                .and_then(Option::as_ref)
                .filter(|j| {
                    !j.corrupt() && j.registration == verified::registration(&old.nonce, &raw)
                })
                .ok_or("job_held")?;
            if current
                .receipts
                .iter()
                .map(|r| &r.sha256)
                .ne(&check.sha256s)
            {
                return Err("job_conflict");
            }
        }
        Ok(reply)
    }

    pub async fn add_pack(
        &self,
        name: &str,
        path: &Path,
        pool: &str,
        expected: &str,
        objects: Vec<String>,
    ) -> Result<Value> {
        if objects.len() > pack::MAX_FILES {
            return Err("pack_file_limit");
        }
        let (raw, _) = self.pack_input(name, path, pool, Some(expected)).await?;
        // Never reopen the path between the digest check and admission.
        self.admit(name, raw, Locations::Objects { objects }, true)
            .await
    }

    pub async fn pack_proof(&self, name: &str) -> Result<Value> {
        Self::validate_name(name)?;
        let _boot = self.before_change(name).await;
        let _change = self.topology.lock().await;
        let r = row(&*self.db.lock().await, name)?.ok_or("unknown_job")?;
        if r.phase != "active" {
            return Err("job_held");
        }
        let current = self.get(name).await?;
        if current.receipts.len() > pack::MAX_FILES {
            return Err("pack_file_limit");
        }
        if current.meta.pieces_v1.is_empty() {
            return Err("v1_pieces_required");
        }
        self.reverify(name, &current, &r).await?;
        pack::proof(&current)
    }

    pub async fn add(&self, name: &str, metainfo: &Path, files: Locations) -> Result<Value> {
        let raw = Self::read_torrent(name, metainfo).await?;
        self.admit(name, raw, files, false).await
    }

    async fn admit(
        &self,
        name: &str,
        raw: Vec<u8>,
        files: Locations,
        reverify: bool,
    ) -> Result<Value> {
        let meta = verified::parse(&raw, &files)?;
        let paths = serde_json::to_string(&files).map_err(|_| "invalid_paths")?;
        let _boot = self.before_change(name).await;
        let _change = self.topology.lock().await;
        let existing = row(&*self.db.lock().await, name)?;
        if let Some(old) = existing {
            if old.phase != "active" || old.raw != raw {
                return Err("job_conflict");
            }
            // Only pinned pack admission can replay a path-based seed by
            // object ID. Keep its path map, bindings and live tracker grant.
            if old.paths != paths
                && !(reverify
                    && matches!(
                        serde_json::from_str::<Locations>(&old.paths),
                        Ok(Locations::Paths(_))
                    ))
            {
                return Err("job_conflict");
            }
            let j = self.get(name).await?;
            if reverify {
                let Locations::Objects { objects } = &files else {
                    return Err("job_conflict");
                };
                if j.receipts.iter().map(|r| &r.object_id).ne(objects) {
                    return Err("job_conflict");
                }
                self.reverify(name, &j, &old).await?;
            }
            return Ok(added(name, &j, true));
        }
        if self.jobs.read().await.len() >= 1024 {
            return Err("job_capacity");
        }
        self.check_pool().await?;
        let nonce = Uuid::new_v4().simple().to_string();
        // Intent precedes the first external effect. Unknown acknowledgments
        // are recoverable from the deterministic per-file owner keys.
        self.db
            .lock()
            .await
            .execute(
                "INSERT INTO jobs(name,nonce,slots,phase) VALUES (?1,?2,?3,'opening')",
                params![name, nonce, files.len()],
            )
            .map_err(|_| DB)?;
        self.jobs.write().await.insert(name.to_owned(), None);
        let job =
            match Job::verify(&self.storage, &self.pins, meta, &files, &nonce, &raw, None).await {
                Ok(j) => Arc::new(j),
                Err(error) => {
                    self.cleanup(name, &nonce, files.len()).await?;
                    return Err(error);
                }
            };
        let receipts = serde_json::to_string(&job.receipts).map_err(|_| DB)?;
        self.db
            .lock()
            .await
            .execute(
                "UPDATE jobs SET phase='active',metainfo=?1,paths=?2,receipts=?3 WHERE name=?4",
                params![raw, paths, receipts, name],
            )
            .map_err(|_| DB)?;
        let result = added(name, &job, false);
        self.jobs.write().await.insert(name.to_owned(), Some(job));
        Ok(result)
    }

    async fn saved_row(&self, grant: &Restart) -> Result<Row> {
        if !self.restarts().await?.contains(grant) {
            return Err("activation_cancelled");
        }
        let r = row(&*self.db.lock().await, &grant.job)?.ok_or("unknown_job")?;
        if r.phase != "active" {
            return Err("job_held");
        }
        if verified::registration(&r.nonce, &r.raw) != grant.registration {
            return Err("unseed_required");
        }
        Ok(r)
    }

    pub(super) async fn check_saved(&self, grant: &Restart) -> Result<()> {
        self.saved_row(grant).await.map(drop)
    }

    // Cold-start recovery may only read existing active bindings. Never
    // enter rollback/cleanup, adopt paths or replace an observed corrupt job.
    pub(super) async fn restore_saved(&self, grant: &Restart) -> Result<()> {
        let startup = self.startup.get(&grant.job).ok_or("activation_cancelled")?;
        let _change = startup.late.lock().await;
        let _slot = self.checks.acquire().await.map_err(|_| DB)?;
        let r = self.saved_row(grant).await?;
        if let Some(Some(job)) = self.jobs.read().await.get(&grant.job) {
            return if !job.corrupt() && job.registration == grant.registration {
                Ok(()) // an explicit recheck already verified this exact registration
            } else {
                Err("job_held")
            };
        }
        self.verify_existing(&grant.job, r).await.map(drop)
    }

    pub async fn recheck(&self, name: &str) -> Result<Value> {
        let _boot = self.before_change(name).await;
        let _change = self.topology.lock().await;
        let r = row(&*self.db.lock().await, name)?.ok_or("unknown_job")?;
        if r.phase != "active" {
            return self.cleanup(name, &r.nonce, r.count).await;
        }
        if let Some(Some(current)) = self.jobs.read().await.get(name) {
            if !current.corrupt() {
                return Err("already_active");
            }
            // A concurrent reader may have marked damage but not yet
            // finished saving the revocation. Repair cannot bypass it.
            self.forget(name).await?;
        }
        self.verify_existing(name, r).await
    }

    // Reopen the broker's current bindings and verify every piece and file
    // without replacing the Arc used by an existing tracker session.
    async fn reverify(&self, name: &str, current: &Arc<Job>, r: &Row) -> Result<()> {
        let result = self.load_existing(r, Some(current)).await;
        self.withdraw_if_damaged(name, current).await?;
        result?;
        if current.corrupt() {
            return Err("job_held");
        }
        Ok(())
    }

    async fn load_existing(&self, r: &Row, current: Option<&Job>) -> Result<Job> {
        self.check_pool().await?;
        let paths: Locations = serde_json::from_str(&r.paths).map_err(|_| DB)?;
        let receipts: Vec<Receipt> = serde_json::from_str(&r.receipts).map_err(|_| DB)?;
        if r.count != paths.len() || r.count != receipts.len() {
            return Err(DB);
        }
        if current.is_some_and(|job| {
            job.corrupt()
                || job.registration != verified::registration(&r.nonce, &r.raw)
                || job.receipts != receipts
        }) {
            return Err("job_held");
        }
        let meta = verified::parse(&r.raw, &paths)?;
        let checked = Job::verify(
            &self.storage,
            &self.pins,
            meta,
            &paths,
            &r.nonce,
            &r.raw,
            Some(&receipts),
        )
        .await;
        if let (Some(job), Err(&error)) = (current, checked.as_ref()) {
            job.check_failure(error).await?;
        }
        checked
    }

    async fn verify_existing(&self, name: &str, r: Row) -> Result<Value> {
        let job = match self.load_existing(&r, None).await {
            Ok(job) => job,
            Err(code) => {
                // A cold boot can discover a changed file before activation.
                // Repair must never revive old consent on the next reboot.
                if verified::content_failure(code) {
                    self.forget(name).await?;
                }
                return Err(code);
            }
        };
        let reply = added(name, &job, true);
        self.jobs
            .write()
            .await
            .insert(name.to_owned(), Some(Arc::new(job)));
        Ok(reply)
    }

    pub async fn detach(&self, name: &str) -> Result<Value> {
        let _boot = self.before_change(name).await;
        let _change = self.topology.lock().await;
        let Some(r) = row(&*self.db.lock().await, name)? else {
            return Ok(json!({"ok":true,"detached":true,"replayed":true}));
        };
        self.check_pool().await?;
        self.db
            .lock()
            .await
            .execute("UPDATE jobs SET phase='closing' WHERE name=?1", [name])
            .map_err(|_| DB)?;
        let old = self.jobs.write().await.insert(name.to_owned(), None);
        if let Some(Some(job)) = old {
            *job.active.write().await = false;
            job.retired.cancel();
        }
        self.cleanup(name, &r.nonce, r.count).await
    }

    async fn cleanup(&self, name: &str, nonce: &str, count: usize) -> Result<Value> {
        self.check_pool().await?;
        for i in 0..count {
            match self.storage.detach(&verified::owner(nonce, i)).await {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.check_pool().await?;
                }
                Err(_) => return Err("release_pending"),
            }
        }
        self.db
            .lock()
            .await
            .execute("DELETE FROM jobs WHERE name=?1 AND phase!='active'", [name])
            .map_err(|_| DB)?;
        self.jobs.write().await.remove(name);
        Ok(json!({"ok":true,"job":name,"detached":true}))
    }
}

fn added(name: &str, j: &Job, replayed: bool) -> Value {
    let receipts = j
        .receipts
        .iter()
        .map(|r| json!({"object_id":r.object_id,"sha256":r.sha256,"size":r.size}))
        .collect::<Vec<_>>();
    json!({"ok":true,"job":name,"verified":true,"replayed":replayed,
        "objects":j.receipts.iter().map(|r|&r.object_id).collect::<Vec<_>>(),"receipts":receipts})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_absent_storage_socket_errors_are_retryable() {
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::ConnectionRefused,
            ErrorKind::TimedOut,
            ErrorKind::UnexpectedEof,
            ErrorKind::InvalidData,
            ErrorKind::WouldBlock,
        ] {
            assert_eq!(
                probe_error(std::io::Error::new(kind, "broker reply")),
                "storage_probe_failed"
            );
        }
        assert_eq!(
            probe_error(std::io::Error::from(ErrorKind::PermissionDenied)),
            "wrong_storage_pool"
        );
    }

    #[tokio::test]
    async fn failed_wait_journal_holds_only_this_route_and_withdraws_boot_consent() {
        let state = tempfile::tempdir().unwrap();
        // Keep SQLite NOFOLLOW enabled even where the system temp root
        // itself is an alias (e.g. /var on macOS).
        let root = state.path().canonicalize().unwrap();
        let storage = root.join("unused.sock");
        let registry = Registry::open(&root, storage).await.unwrap();
        registry.db.lock().await.execute_batch(
            "INSERT INTO jobs(name,nonce,slots,phase) VALUES ('a','first',1,'active'),('b','second',1,'active');
             INSERT INTO seed_restart SELECT name,zeroblob(32),name,'127.0.0.1:0',1 FROM jobs;
             CREATE TRIGGER fail_wait BEFORE INSERT ON tracker_wait WHEN NEW.job='a'
             BEGIN SELECT RAISE(FAIL,'journal fault'); END;"
        ).unwrap();
        let a = [1; 32];
        let b = [2; 32];
        assert_eq!(
            registry.defer_tracker("a", &a, 60).await,
            Err("tracker_wait_unavailable")
        );
        assert_eq!(
            registry.tracker_delay(&a).await,
            Err("tracker_wait_unavailable")
        );
        let grants = registry.restarts().await.unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].job, "b");
        assert_eq!(registry.tracker_delay(&b).await, Ok(0));
        registry.defer_tracker("b", &b, 120).await.unwrap();
        assert!(registry.tracker_delay(&b).await.unwrap() > 0);
    }
}
