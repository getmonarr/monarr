use super::{invalid, Envelope, Health, Object, Reply, Request, Writer, BLOCK, MAX_READ, PROTOCOL};
use rusqlite::{params, Connection, OptionalExtension};
use rustix::fs::{linkat, mkdirat, openat, AtFlags, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub(super) fn private_dir(path: &Path, user: u32) -> io::Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)?;
    let m = fs::symlink_metadata(path)?;
    if !m.is_dir() || m.uid() != user || m.mode() & 0o077 != 0 {
        return Err(invalid(
            "state and socket directories must be private (0700)",
        ));
    }
    Ok(())
}

/// Validate before creating directories. Otherwise a typo in --state or
/// --socket can write control files into an existing or future payload pool.
pub(super) fn outside_pool(path: &Path, root: &Path) -> io::Result<()> {
    let path = std::path::absolute(path)?;
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(invalid("unexpected parent traversal in control directory"));
    }
    super::guard_legacy_path(&path)?;
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(existing) if existing.starts_with(root.canonicalize()?) => {
                return Err(invalid("control directory must be outside pool"))
            }
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Err(invalid("control directory unavailable"))
}

pub(super) fn exclusive_file(path: &Path, user: u32) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.uid() != user || m.mode() & 0o077 != 0 {
        return Err(invalid("unsafe lock file"));
    }
    f.try_lock()?;
    Ok(f)
}

mod content;
mod digests;
mod journal;
#[cfg(test)]
mod measurement_tests;
mod namespace;
mod prefix;
mod protection;
mod writer;
use content::{Hash, Stamp, Tree};
use journal::db;
use namespace::Pool;
use protection::Protection;

#[derive(Clone, Copy)]
enum Verification {
    // Metadata and pinned read handles still need a live binding, a freshly
    // opened file, an exact Stamp and the original journal commitment.
    Digests,
    Tree,
}

pub(super) struct Store {
    conn: Connection,
    pool_id: String,
    pool: Pool,
    key: ring::hmac::Key,
    paths: HashMap<String, PathBuf>,
    cached: Option<Tree>,
    digests: digests::VerifiedDigests,
    #[cfg(test)]
    measurements: usize,
    roots: HashMap<String, Hash>,
    allow_writes: bool,
    generation: Option<String>,
    protection: Protection,
    recovery_hold: bool,
    _lock: File,
}

fn random_id() -> String {
    Uuid::new_v4().simple().to_string()
}
fn missing() -> io::Error {
    io::Error::new(ErrorKind::NotFound, "owner binding not found")
}
fn conflict() -> io::Error {
    io::Error::new(ErrorKind::AlreadyExists, "object or owner conflict")
}
fn hold() -> io::Error {
    io::Error::new(ErrorKind::WouldBlock, "storage reconciliation required")
}

impl Store {
    pub fn open(state: &Path, root: &Path, allow_writes: bool, user: u32) -> io::Result<Self> {
        outside_pool(state, root)?;
        private_dir(state, user)?;
        let state = state.canonicalize()?;
        let pool = Pool::acquire(root, &state, user)?;
        let lock = exclusive_file(&state.join("owner.lock"), user)?;
        let inventory = pool.inventory()?;
        let journal::Journal {
            conn,
            pool_id,
            key,
            generation,
            protection,
            fresh,
        } = journal::open(&state, &pool, user)?;
        let mut s = Self {
            conn,
            pool_id,
            pool,
            key,
            paths: HashMap::new(),
            cached: None,
            digests: digests::VerifiedDigests::default(),
            #[cfg(test)]
            measurements: 0,
            roots: HashMap::new(),
            allow_writes: allow_writes && generation.is_some(),
            generation,
            protection,
            recovery_hold: false,
            _lock: lock,
        };
        for path in inventory {
            s.remember(&path);
        }
        s.recovery_hold = !s
            .pool
            .check_enrollment(&s.pool_id, s.generation.as_deref(), fresh)?;
        Ok(s)
    }

    fn tag(&self, domain: u8, bytes: &[u8]) -> String {
        let mut h = ring::hmac::Context::with_key(&self.key);
        h.update(&[domain]);
        h.update(bytes);
        hex::encode(h.sign().as_ref())
    }
    fn content_key(&self, size: u64, root: &Hash) -> String {
        self.tag(1, &[&size.to_be_bytes()[..], root].concat())
    }
    fn remember(&mut self, path: &Path) -> String {
        let key = self.tag(2, path.as_os_str().as_bytes());
        self.paths.insert(key.clone(), path.to_owned());
        key
    }
    fn path(&self, tag: &str) -> io::Result<&Path> {
        self.paths.get(tag).map(PathBuf::as_path).ok_or_else(hold)
    }
    fn stored_locator(&mut self, path: &Path, opened: &File) -> io::Result<String> {
        let exact = self.pool.stored_path(path, opened)?;
        Ok(self.remember(&exact))
    }
    fn health(&self) -> io::Result<Health> {
        let reason = if self.recovery_hold {
            Some("journal_marker_mismatch")
        } else if self.generation.is_none() {
            Some("legacy_journal")
        } else {
            self.protection.write_hold()
        };
        self.conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM objects),
                    (SELECT COUNT(*) FROM bindings WHERE pending=0),
                    (SELECT COUNT(*) FROM claims WHERE epoch IS NOT NULL)",
                [],
                |r| {
                    Ok(Health {
                        protocol: PROTOCOL,
                        pool_id: self.pool_id.clone(),
                        objects: r.get(0)?,
                        bindings: r.get(1)?,
                        writers: r.get(2)?,
                        allow_writes: self.allow_writes && reason.is_none(),
                        write_hold: reason.map(str::to_owned),
                    })
                },
            )
            .map_err(db)
    }
    fn load(&mut self, file: &File) -> io::Result<&mut Tree> {
        if self.cached.as_ref().map(|t| t.stamp) != Some(Stamp::from(file)?) {
            self.cached = None;
            #[cfg(test)]
            {
                self.measurements += 1;
            }
            self.cached = Some(Tree::measure(file)?);
        }
        Ok(self.cached.as_mut().unwrap())
    }

    fn binding(&self, owner: &str) -> io::Result<(String, String)> {
        let (id, loc, pending): (String, String, bool) = self
            .conn
            .query_row(
                "SELECT id,locator,pending FROM bindings WHERE owner=?1",
                [owner],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db)?
            .ok_or_else(missing)?;
        if pending {
            return Err(hold());
        }
        Ok((id, loc))
    }

    fn resolve(&mut self, id: &str, tag: Option<&str>) -> io::Result<(Object, File, PathBuf)> {
        self.resolve_live(id, tag, Verification::Tree)
    }

    fn resolve_live(
        &mut self,
        id: &str,
        tag: Option<&str>,
        mode: Verification,
    ) -> io::Result<(Object, File, PathBuf)> {
        let (dev, ino, size, expected, loc, count): (String, String, u64, String, String, u64) =
            self.conn
                .query_row(
                    "SELECT dev,ino,size,tag,locator,
                    (SELECT COUNT(*) FROM bindings WHERE id=?1 AND pending=0)
             FROM objects WHERE id=?1",
                    [id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(db)?
                .ok_or_else(missing)?;
        let path = self.path(tag.unwrap_or(&loc))?.to_owned();
        let file = self
            .pool
            .locate(&path)
            .and_then(|l| l.reader())
            .map_err(|_| invalid("bound object unavailable"))?;
        let stamp = Stamp::from(&file)?;
        if stamp.dev.to_string() != dev || stamp.ino.to_string() != ino || stamp.size != size {
            return Err(invalid(super::IDENTITY_MISMATCH));
        }
        let cached = match mode {
            Verification::Digests => self.digests.get(stamp),
            Verification::Tree => None,
        };
        let (root, sha) = match cached {
            Some(pair) => pair,
            None => {
                let tree = self.load(&file)?;
                if tree.stamp != stamp {
                    return Err(invalid("file changed while verifying"));
                }
                (tree.root, tree.sha)
            }
        };
        if self.content_key(size, &root) != expected || Stamp::from(&file)? != stamp {
            return Err(invalid(super::IDENTITY_MISMATCH));
        }
        if cached.is_none() {
            self.digests.remember(stamp, root, sha);
        }
        Ok((
            Object {
                object_id: id.to_owned(),
                size,
                sha256: hex::encode(sha),
                pieces_root: hex::encode(root),
                bindings: count,
                device: stamp.dev,
                inode: stamp.ino,
            },
            file,
            path,
        ))
    }

    fn inspect(&mut self, owner: &str) -> io::Result<(Object, File)> {
        let (id, loc) = self.binding(owner)?;
        self.resolve(&id, Some(&loc))
            .map(|(object, file, _)| (object, file))
    }

    fn inspect_metadata(&mut self, owner: &str) -> io::Result<(Object, File)> {
        let (id, loc) = self.binding(owner)?;
        self.resolve_live(&id, Some(&loc), Verification::Digests)
            .map(|(object, file, _)| (object, file))
    }

    fn verified_reader(&mut self, owner: &str) -> io::Result<(&mut Tree, File)> {
        let (_, file) = self.inspect(owner)?;
        // inspect checked this very tree against the journal. Never reload
        // a different one between authorization and serving bytes or proofs.
        let tree = self.cached.as_mut().ok_or_else(hold)?;
        if tree.stamp != Stamp::from(&file)? {
            return Err(hold());
        }
        Ok((tree, file))
    }

    // A committed name is reserved even if a crash interrupted linkat or
    // creation. Multiple consumers can still share the same object there.
    fn guard_destination(conn: &Connection, locator: &str, object: Option<&str>) -> io::Result<()> {
        let taken = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM bindings WHERE locator=?1 AND id IS NOT ?2)
                 OR EXISTS(SELECT 1 FROM objects WHERE locator=?1 AND id IS NOT ?2)
                 OR EXISTS(SELECT 1 FROM claims WHERE locator=?1)",
            )
            .map_err(db)?
            .query_row(params![locator, object], |row| row.get::<_, bool>(0))
            .map_err(db)?;
        if taken {
            return Err(hold());
        }
        Ok(())
    }

    fn guard_parent_names(&self, target: &Path) -> io::Result<()> {
        // Both acquisition and linking can implicitly create directories.
        // Never turn a missing file reserved by another job into a directory.
        for parent in target
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
        {
            let locator = self.tag(2, parent.as_os_str().as_bytes());
            Self::guard_destination(&self.conn, &locator, None)?;
        }
        Ok(())
    }

    // A missing leaf has no on-disk spelling yet. Two different path tags can
    // name it on case- or normalization-insensitive filesystems. Only the
    // original slot may create it while the intent is outstanding. Scope this
    // exclusion to its parent directory, which is already on the pool device.
    fn guard_creation(&self, parent: u64, replay: Option<(&str, &str)>) -> io::Result<()> {
        if self.generation.is_none() {
            return Err(hold());
        }
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT intent.owner, intent.locator, p.parent FROM (
                SELECT owner,locator FROM bindings WHERE pending=1
                UNION ALL SELECT owner,locator FROM claims WHERE dev IS NULL
             ) intent LEFT JOIN pending_parents p
               ON p.owner=intent.owner AND p.locator=intent.locator",
            )
            .map_err(db)?;
        let mut rows = statement.query([]).map_err(db)?;
        let mut reserved = false;
        let mut original_slot = false;
        while let Some(row) = rows.next().map_err(db)? {
            let owner: String = row.get(0).map_err(db)?;
            let loc: String = row.get(1).map_err(db)?;
            let recorded: Option<String> = row.get(2).map_err(db)?;
            let recorded = recorded
                .map(|s| {
                    s.parse::<u64>()
                        .ok()
                        .filter(|n| *n != 0 && n.to_string() == s)
                        .ok_or_else(hold)
                })
                .transpose()?;
            if replay == Some((&owner, &loc)) {
                if recorded.is_some_and(|dir| dir != parent) {
                    return Err(hold());
                }
                original_slot = true;
            }
            reserved |= recorded.is_none_or(|dir| dir == parent);
        }
        // Multiple legacy intents can predate the directory index. Let
        // their exact owners finish, still using no-replace creation.
        if reserved && !original_slot {
            return Err(hold());
        }
        Ok(())
    }

    fn remember_parent(conn: &Connection, owner: &str, loc: &str, parent: u64) -> io::Result<()> {
        conn.execute(
            "INSERT OR REPLACE INTO pending_parents(owner,locator,parent) VALUES(?1,?2,?3)",
            params![owner, loc, parent.to_string()],
        )
        .map_err(db)?;
        Ok(())
    }

    fn prepare_destination(&self, path: &Path) -> io::Result<namespace::Location> {
        self.guard_parent_names(path)?;
        self.pool
            .locate_guarded(path, |parent| self.guard_creation(parent, None))
    }

    fn begin_link(&mut self, owner: &str, id: &str, loc: &str, parent: u64) -> io::Result<()> {
        self.guard_creation(parent, Some((owner, loc)))?;
        let tx = self.conn.transaction().map_err(db)?;
        Self::put_binding(&tx, owner, id, loc, true)?;
        Self::remember_parent(&tx, owner, loc, parent)?;
        tx.commit().map_err(db)
    }

    // At most one immutable binding per owner slot. Repeated commands must
    // target the very same object and locator, including after a lost reply.
    fn put_binding(
        conn: &Connection,
        owner: &str,
        id: &str,
        loc: &str,
        pending: bool,
    ) -> io::Result<()> {
        Self::guard_destination(conn, loc, Some(id))?;
        if conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM claims WHERE owner=?1)",
                [owner],
                |r| r.get::<_, bool>(0),
            )
            .map_err(db)?
        {
            return Err(conflict());
        }
        let changed = conn
            .execute(
                "INSERT INTO bindings VALUES(?1,?2,?3,?4)
            ON CONFLICT(owner) DO UPDATE SET pending=excluded.pending
            WHERE bindings.id=excluded.id AND bindings.locator=excluded.locator",
                params![owner, id, loc, pending],
            )
            .map_err(db)?;
        if changed != 1 {
            return Err(conflict());
        }
        Ok(())
    }

    // Older bindings and an interrupted link intent may use the caller's
    // spelling. Only an explicit replay proving that exact spelling and
    // object can repair them. Never search for an arbitrary surviving link.
    fn reconcile_spelling(
        conn: &Connection,
        id: &str,
        supplied: &str,
        stored: &str,
    ) -> io::Result<()> {
        if supplied != stored {
            Self::guard_destination(conn, stored, Some(id))?;
            conn.execute(
                "UPDATE bindings SET locator=?1 WHERE id=?2 AND locator=?3",
                params![stored, id, supplied],
            )
            .map_err(db)?;
        }
        Ok(())
    }

    fn adopt(&mut self, owner: &str, path: &Path) -> io::Result<Object> {
        let path = self.pool.relative(path)?;
        let file = self.pool.locate(&path)?.reader()?;
        let loc = self.stored_locator(&path, &file)?;
        let supplied = self.tag(2, path.as_os_str().as_bytes());
        let tree = self.load(&file)?;
        let (stamp, root) = (tree.stamp, tree.root);
        if stamp.dev != self.pool.dev {
            return Err(hold());
        }
        let (dev, ino) = (stamp.dev.to_string(), stamp.ino.to_string());
        let tag = self.content_key(stamp.size, &root);
        // Existing files must be admissible one by one while the remaining
        // inventory is reconciled. Only acquisitions need the complete ledger.
        self.unique_inventory(stamp.size, &root, Some(stamp))?;
        if Stamp::from(&file)? != stamp {
            return Err(hold());
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db)?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM claims WHERE tag=?1 OR (dev=?2 AND ino=?3) OR locator IN (?4,?5))",
            params![tag,dev,ino,loc,supplied],
            |r|r.get::<_,bool>(0)
        ).map_err(db)? {
            return Err(hold());
        }
        let id = tx
            .query_row(
                "SELECT id FROM objects WHERE tag=?1 AND dev=?2 AND ino=?3",
                params![tag, dev, ino],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(db)?
            .unwrap_or_else(random_id);
        tx.execute(
            "INSERT INTO objects VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(id) DO NOTHING",
            params![id, dev, ino, stamp.size, tag, loc],
        )
        .map_err(db)?;
        if supplied != loc {
            tx.execute(
                "UPDATE objects SET locator=?1 WHERE id=?2 AND locator=?3",
                params![loc, id, supplied],
            )
            .map_err(db)?;
            Self::reconcile_spelling(&tx, &id, &supplied, &loc)?;
        }
        Self::put_binding(&tx, owner, &id, &loc, false)?;
        tx.commit().map_err(db)?;
        self.inspect(owner).map(|p| p.0)
    }

    fn unique_inventory(
        &self,
        size: u64,
        root: &Hash,
        exception: Option<Stamp>,
    ) -> io::Result<HashMap<u64, u64>> {
        let mut files = HashMap::new();
        for path in self.pool.inventory()? {
            let f = self
                .pool
                .locate(&path)
                .and_then(|loc| loc.reader())
                .map_err(|_| hold())?;
            let meta = f.metadata()?;
            if meta.dev() != self.pool.dev {
                return Err(hold());
            }
            if let Some(len) = files.insert(meta.ino(), meta.len()) {
                if len != meta.len() {
                    return Err(hold());
                }
                continue;
            }
            if meta.len() != size
                || exception.is_some_and(|s| s.ino == meta.ino() && s.dev == meta.dev())
            {
                continue;
            }
            if Tree::measure(&f)?.root == *root {
                return Err(conflict());
            }
        }
        Ok(files)
    }

    // Length alone cannot rule out a lost partial acquisition. Reconcile
    // distinct physical files, not paths, with the original journal. The
    // pool marker is excluded by Pool::inventory. A crash can leave at most
    // one uncommitted block on a claimed inode.
    fn ensure_acquisition(
        &self,
        size: u64,
        root: &Hash,
        exception: Option<Stamp>,
    ) -> io::Result<()> {
        let mut files = self.unique_inventory(size, root, exception)?;
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT dev,ino,size,size FROM objects
             UNION ALL
             SELECT dev,ino,progress,MIN(size,progress+?1) FROM claims
             WHERE dev IS NOT NULL OR ino IS NOT NULL",
            )
            .map_err(db)?;
        let mut rows = stmt.query([BLOCK as u64]).map_err(db)?;
        while let Some(row) = rows.next().map_err(db)? {
            let dev: String = row.get(0).map_err(db)?;
            let ino: String = row.get(1).map_err(db)?;
            let low: u64 = row.get(2).map_err(db)?;
            let high: u64 = row.get(3).map_err(db)?;
            let inode = ino.parse::<u64>().map_err(|_| hold())?;
            let actual = files.remove(&inode).ok_or_else(hold)?;
            if dev.parse::<u64>().ok() != Some(self.pool.dev) || !(low..=high).contains(&actual) {
                return Err(hold());
            }
        }
        if !files.is_empty() {
            return Err(hold());
        }
        Ok(())
    }

    fn bind(
        &mut self,
        owner: &str,
        id: &str,
        expected: Option<&str>,
        link: Option<&Path>,
    ) -> io::Result<Object> {
        let (object, source, origin) = self.resolve(id, None)?;
        if expected.is_some_and(|sha| sha != object.sha256) {
            return Err(invalid("object digest mismatch"));
        }
        let target = match link {
            Some(p) => self.pool.relative(p)?,
            None => origin.clone(),
        };
        let mut loc = self.remember(&target);
        if link.is_some() {
            // Journal before linkat. A restart can finish the same intent by
            // rechecking the no-replace destination. Never remove incumbents.
            Self::guard_destination(&self.conn, &loc, Some(id))?;
            let dest = self.prepare_destination(&target)?;
            let supplied = loc.clone();
            match dest.reader() {
                Ok(f) if Stamp::from(&f)? == Stamp::from(&source)? => {
                    // A replay can arrive after linkat but before the parent
                    // directory was flushed. Finish that step before commit.
                    dest.sync_parent()?;
                    loc = self.stored_locator(&target, &f)?;
                }
                Ok(_) => return Err(conflict()),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.begin_link(owner, id, &loc, dest.parent_inode()?)?;
                    let linked = dest.link_from(&self.pool.locate(&origin)?)?;
                    if Stamp::from(&linked)? != Stamp::from(&source)? {
                        return Err(hold());
                    }
                    loc = self.stored_locator(&target, &linked)?;
                }
                Err(e) => return Err(e),
            }
            Self::reconcile_spelling(&self.conn, id, &supplied, &loc)?;
            self.resolve(id, Some(&loc))?;
        }
        Self::put_binding(&self.conn, owner, id, &loc, false)?;
        self.inspect(owner).map(|p| p.0)
    }

    fn content_match(
        &self,
        size: u64,
        pieces_root: &str,
        preview: Option<&[(u64, String)]>,
    ) -> io::Result<String> {
        if size > content::MAX_FILE {
            return Err(invalid("unsupported size"));
        }
        let mut root = [0u8; 32];
        hex::decode_to_slice(pieces_root, &mut root).map_err(|_| invalid("expected file root"))?;
        let tag = self.content_key(size, &root);
        let id = self
            .conn
            .query_row(
                "SELECT id FROM objects WHERE tag=?1 AND size=?2",
                params![tag, size],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(db)?;
        if let Some(id) = id {
            return Ok(id);
        }
        if let Some(after) = preview {
            if self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM claims WHERE tag=?1)",
                    [&tag],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db)?
            {
                return Err(hold());
            }
            match self.ensure_acquisition(size, &root, None) {
                Err(e) if e.kind() == ErrorKind::AlreadyExists && !after.is_empty() => {
                    self.preview_after_partial(size, &root, after)?;
                }
                result => result?,
            }
        }
        Err(missing())
    }

    pub fn dispatch(&mut self, envelope: Envelope, data: &[u8]) -> io::Result<(Reply, Vec<u8>)> {
        // Check the actual owner handling this command. A prior discovery
        // connection may have reached a different broker on the same socket.
        // A mismatch must never look like an absent binding or empty pool.
        let request = envelope.request;
        let authorized = match envelope.expected_pool {
            Some(id) => id == self.pool_id,
            None => matches!(&request, Request::Health),
        };
        if !authorized {
            return Err(io::Error::from(ErrorKind::PermissionDenied));
        }
        self.recovery_hold |= !self
            .pool
            .check_enrollment(&self.pool_id, self.generation.as_deref(), false)
            .map_err(|_| hold())?;
        if (self.recovery_hold || self.protection.write_hold().is_some())
            && !matches!(
                &request,
                Request::Health
                    | Request::SealV3
                    | Request::Inspect { .. }
                    | Request::Read { .. }
                    | Request::Proof { .. }
                    | Request::Pin { .. }
            )
        {
            return Err(hold());
        }
        let raw = match &request {
            Request::Health => return Ok((Reply::Health(self.health()?), vec![])),
            Request::SealV3 => {
                self.seal_v3()?;
                return Ok((Reply::Health(self.health()?), vec![]));
            }
            Request::ProtectFiles { files } => {
                self.protect_files(files)?;
                return Ok((Reply::Protected, vec![]));
            }
            Request::LookupContent {
                size,
                pieces_root,
                sha256,
                after,
            } => {
                if after.len() > 100 {
                    return Err(invalid("invalid preview set size"));
                }
                if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid("invalid content digest"));
                }
                let id = self.content_match(*size, pieces_root, Some(after))?;
                let (obj, _, _) = self.resolve(&id, None)?;
                if obj.sha256 != *sha256 {
                    return Err(invalid("object digest mismatch"));
                }
                return Ok((Reply::Object(obj), vec![]));
            }
            Request::Adopt { owner, .. }
            | Request::Bind { owner, .. }
            | Request::BindContent { owner, .. }
            | Request::Inspect { owner }
            | Request::Pin { owner }
            | Request::Detach { owner }
            | Request::Read { owner, .. }
            | Request::Proof { owner, .. }
            | Request::Reserve { owner, .. }
            | Request::Write { owner, .. }
            | Request::Pause { owner, .. }
            | Request::Finish { owner, .. } => owner,
        };
        if raw.is_empty()
            || raw.len() > 128
            || !raw
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
        {
            return Err(invalid("invalid owner slot"));
        }
        let owner = self.tag(3, raw.as_bytes());
        let reply = match request {
            Request::Health
            | Request::SealV3
            | Request::ProtectFiles { .. }
            | Request::LookupContent { .. } => {
                unreachable!()
            }
            Request::Adopt { path, .. } => Reply::Object(self.adopt(&owner, &path)?),
            Request::Bind {
                object_id,
                expected_sha256,
                link,
                ..
            } => Reply::Object(self.bind(
                &owner,
                &object_id,
                expected_sha256.as_deref(),
                link.as_deref(),
            )?),
            Request::BindContent {
                size,
                pieces_root,
                sha256,
                ..
            } => {
                let id = self.content_match(size, &pieces_root, None)?;
                Reply::Object(self.bind(&owner, &id, Some(&sha256), None)?)
            }
            Request::Inspect { .. } => Reply::Object(self.inspect_metadata(&owner)?.0),
            Request::Pin { .. } => {
                let (object, file) = self.inspect_metadata(&owner)?;
                Reply::Pinned {
                    object,
                    file: Some(file),
                }
            }
            Request::Detach { .. } => {
                let mut obj = self.inspect(&owner)?.0;
                self.conn
                    .execute("DELETE FROM bindings WHERE owner=?1", [&owner])
                    .map_err(db)?;
                obj.bindings -= 1;
                Reply::Object(obj)
            }
            Request::Read { offset, length, .. } => {
                if length > MAX_READ {
                    return Err(invalid("oversized read"));
                }
                let (tree, file) = self.verified_reader(&owner)?;
                let bytes = tree.read(&file, offset, length)?;
                return Ok((Reply::Data, bytes));
            }
            Request::Proof { offset, .. } => {
                let (tree, file) = self.verified_reader(&owner)?;
                Reply::Proof {
                    hashes: tree.proof(&file, offset)?,
                }
            }
            Request::Reserve {
                path,
                size,
                pieces_root,
                ..
            } => Reply::Writer(self.reserve(&owner, &path, size, &pieces_root)?),
            Request::Write {
                epoch,
                offset,
                proof,
                ..
            } => Reply::Writer(self.write(&owner, &epoch, offset, data, &proof)?),
            Request::Pause { epoch, .. } => {
                self.pause(&owner, &epoch)?;
                Reply::Paused
            }
            Request::Finish { epoch, .. } => Reply::Object(self.finish(&owner, &epoch)?),
        };
        Ok((reply, vec![]))
    }
}
