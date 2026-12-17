//! Manual Sonarr and Radarr commands create private Monarr database snapshots.
//! A command key may ask for metadata, never the database bytes or a restore.
//! Keep receipts next to the snapshots so command history pruning cannot erase
//! their identities. An incomplete pair is never advertised for recovery.
use crate::Database;
use monarr_core::{MonarrError, Result};
use serde_json::Value;

fn unsupported() -> MonarrError {
    MonarrError::Parse("unsupported backup without a private file-backed database".into())
}

impl Database {
    pub async fn list_arr_backups(&self, domain: &str) -> Result<Value> {
        #[cfg(unix)]
        {
            let root = local::Root::resolve(self, domain).await?;
            tokio::task::spawn_blocking(move || root.list())
                .await
                .map_err(|_| local::unavailable())?
                .map_err(|_| local::unavailable())
        }
        #[cfg(not(unix))]
        {
            let _ = domain;
            Err(unsupported())
        }
    }

    pub async fn create_arr_backup(&self, domain: &str, id: u64) -> Result<Value> {
        #[cfg(unix)]
        {
            let root = local::Root::resolve(self, domain).await?;
            // No filenames or sqlite diagnostics in externally readable command history.
            root.create(self, id)
                .await
                .map_err(|_| local::unavailable())
        }
        #[cfg(not(unix))]
        {
            let _ = (domain, id);
            Err(unsupported())
        }
    }

    pub async fn is_arr_backup_read_only(&self, domain: &str) -> Result<bool> {
        #[cfg(unix)]
        {
            let root = local::Root::resolve(self, domain).await?;
            tokio::task::spawn_blocking(move || root.is_read_only_dir())
                .await
                .map_err(|_| local::unavailable())?
                .map_err(|_| local::unavailable())
        }
        #[cfg(not(unix))]
        {
            let _ = domain;
            Err(unsupported())
        }
    }
}

#[cfg(unix)]
mod local {
    use super::*;
    use chrono::{DateTime, Utc};
    use ring::digest::{Context, SHA256};
    use rusqlite::{Connection, OpenFlags};
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::fs::{self, File, Metadata, OpenOptions};
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    // Never evict an existing recovery point. A full set needs offline archival.
    const MAX_SNAPSHOTS: usize = 32;
    static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    // Only unlink the private UUID path created by this call. Orphans from
    // abrupt termination or a changed directory require offline inspection.
    struct Pending(PathBuf);

    impl Drop for Pending {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    // Roll back our unpublished snapshot only if it still points to the
    // exact device and inode we linked, never an untrusted replacement.
    struct UnpublishedFile {
        path: PathBuf,
        dev: u64,
        ino: u64,
        armed: bool,
    }

    impl UnpublishedFile {
        fn new(path: PathBuf, meta: &Metadata) -> Self {
            Self {
                path,
                dev: meta.dev(),
                ino: meta.ino(),
                armed: true,
            }
        }

        fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for UnpublishedFile {
        fn drop(&mut self) {
            if !self.armed {
                return;
            }
            if let Ok(m) = fs::symlink_metadata(&self.path) {
                if m.is_file() && m.dev() == self.dev && m.ino() == self.ino {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
    }

    pub(super) fn unavailable() -> MonarrError {
        MonarrError::Database("private backup unavailable or changed".into())
    }

    #[derive(Clone)]
    pub(super) struct Root {
        dir: PathBuf,
        db: PathBuf,
        domain: &'static str,
        bytes: u64,
    }

    #[derive(Serialize, Deserialize)]
    struct Receipt {
        id: u64,
        domain: String,
        time: DateTime<Utc>,
        sha256: String,
        size: u64,
        dev: u64,
        ino: u64,
        change: (i64, i64),
    }

    impl Receipt {
        fn entry(&self) -> Value {
            json!({
                "id": self.id, "name": format!("{}-{}.sqlite3",self.domain,self.id),
                "type": "manual", "size": self.size, "time": self.time,
                "monarrScope": "database"
            })
        }
    }

    fn private_file(path: &Path, uid: u32) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(path)?;
        let m = file.metadata()?;
        if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o777 != 0o600 {
            return Err(unavailable());
        }
        Ok(file)
    }

    #[derive(Clone, Copy)]
    enum DirAccess {
        ReadOnlyOrWritable,
        WritableExisting,
        WritableOrCreate,
    }

    impl Root {
        pub(super) async fn resolve(db: &Database, domain: &str) -> Result<Self> {
            let domain = match domain {
                "sonarr" => "sonarr",
                "radarr" => "radarr",
                _ => return Err(unsupported()),
            };
            db.with_conn(move |conn| {
                let db = conn
                    .path()
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .ok_or_else(unsupported)?;
                if !db.is_absolute() {
                    return Err(unsupported());
                }
                let mut name = db.file_name().ok_or_else(unsupported)?.to_owned();
                name.push(".arr-backups");
                let bytes = conn
                    .query_row(
                        "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
                        [],
                        |r| r.get::<_, u64>(0),
                    )
                    .map_err(|_| unavailable())?;
                Ok(Self {
                    dir: db.with_file_name(name),
                    db,
                    domain,
                    bytes,
                })
            })
            .await
        }

        fn directory(&self, access: DirAccess) -> Result<Option<Metadata>> {
            let db = fs::symlink_metadata(&self.db)?;
            let parent = self.db.parent().ok_or_else(unavailable)?;
            let pm = fs::symlink_metadata(parent)?;
            if !db.is_file()
                || !pm.is_dir()
                || pm.mode() & 0o022 != 0
                || (pm.uid() != db.uid() && pm.uid() != 0)
                || fs::canonicalize(parent)? != parent
            {
                return Err(unavailable());
            }
            let create = matches!(access, DirAccess::WritableOrCreate);
            if create {
                match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
                    Ok(()) => File::open(parent)?.sync_all()?,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(e) => return Err(e.into()),
                }
            }
            let m = match fs::symlink_metadata(&self.dir) {
                Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                result => result?,
            };
            let mode = m.mode() & 0o777;
            let allowed_mode = match access {
                DirAccess::ReadOnlyOrWritable => mode == 0o500 || mode == 0o700,
                DirAccess::WritableExisting | DirAccess::WritableOrCreate => mode == 0o700,
            };
            if !m.is_dir() || !allowed_mode || m.uid() != db.uid() || m.dev() != db.dev() {
                return Err(unavailable());
            }
            Ok(Some(m))
        }

        pub(super) fn is_read_only_dir(&self) -> Result<bool> {
            Ok(self
                .directory(DirAccess::ReadOnlyOrWritable)?
                .is_some_and(|m| m.mode() & 0o777 == 0o500))
        }

        fn paths(&self, id: u64) -> (PathBuf, PathBuf) {
            let base = self.dir.join(format!("{}-{id}", self.domain));
            (base.with_extension("sqlite3"), base.with_extension("json"))
        }

        pub(super) fn list(&self) -> Result<Value> {
            let Some(root) = self.directory(DirAccess::ReadOnlyOrWritable)? else {
                return Ok(json!([]));
            };
            let mut rows = Vec::new();
            let prefix = format!("{}-", self.domain);
            for entry in fs::read_dir(&self.dir)? {
                let path = entry?.path();
                let Some(id) = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.strip_prefix(&prefix))
                    .and_then(|s| s.strip_suffix(".json"))
                    .and_then(|s| s.parse::<u64>().ok())
                else {
                    continue;
                };
                let (data, manifest) = self.paths(id);
                if path != manifest || rows.len() >= MAX_SNAPSHOTS {
                    return Err(unavailable());
                }
                let f = private_file(&manifest, root.uid())?;
                if f.metadata()?.len() > 2048 {
                    return Err(unavailable());
                }
                let r: Receipt =
                    serde_json::from_reader(f.take(2048)).map_err(|_| unavailable())?;
                let m = private_file(&data, root.uid())?.metadata()?;
                if r.id != id
                    || r.domain != self.domain
                    || r.size != m.len()
                    || r.dev != m.dev()
                    || r.ino != m.ino()
                    || r.change != (m.ctime(), m.ctime_nsec())
                {
                    return Err(unavailable());
                }
                rows.push(r);
            }
            rows.sort_by_key(|r| std::cmp::Reverse(r.id));
            Ok(Value::Array(rows.iter().map(Receipt::entry).collect()))
        }

        pub(super) async fn create(self, db: &Database, id: u64) -> Result<Value> {
            let _writer = WRITER.lock().await;
            let root = self.clone();
            let (uid, identity) = tokio::task::spawn_blocking(move || {
                let meta = root
                    .directory(DirAccess::WritableOrCreate)?
                    .ok_or_else(unavailable)?;
                // Count interrupted files too. A series of failed verifications
                // must not consume unbounded space.
                if fs::read_dir(&root.dir)?.take(2 * MAX_SNAPSHOTS).count() >= 2 * MAX_SNAPSHOTS {
                    return Err(unavailable());
                }
                let stats = rustix::fs::statvfs(&root.dir).map_err(|_| unavailable())?;
                let available = (stats.f_bavail as u128) * (stats.f_frsize as u128);
                if available < (root.bytes as u128) * 2 + 64 * 1024 * 1024 {
                    return Err(unavailable());
                }
                let (data, manifest) = root.paths(id);
                for name in [data, manifest] {
                    if !matches!(fs::symlink_metadata(name), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                        return Err(unavailable());
                    }
                }
                Ok((meta.uid(), (meta.dev(), meta.ino())))
            })
            .await
            .map_err(|_| unavailable())??;

            let staging = Pending(self.dir.join(format!(".pending-{}", uuid::Uuid::new_v4())));
            db.backup_into(&staging.0).await?;
            tokio::task::spawn_blocking(move || {
                let temp = &staging.0;
                let m = self
                    .directory(DirAccess::WritableExisting)?
                    .ok_or_else(unavailable)?;
                if (m.dev(), m.ino()) != identity {
                    return Err(unavailable());
                }
                let mut file = private_file(temp, uid)?;
                let before = file.metadata()?;
                let conn = Connection::open_with_flags(
                    temp,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
                )
                .map_err(|_| unavailable())?;
                let ok: String = conn
                    .query_row("PRAGMA quick_check", [], |r| r.get(0))
                    .map_err(|_| unavailable())?;
                if ok != "ok" {
                    return Err(unavailable());
                }
                drop(conn);
                let mut hash = Context::new(&SHA256);
                let mut buf = vec![0u8; 128 * 1024];
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hash.update(&buf[..n]);
                }
                let after = file.metadata()?;
                if before.len() != after.len()
                    || before.ctime() != after.ctime()
                    || before.ctime_nsec() != after.ctime_nsec()
                {
                    return Err(unavailable());
                }
                // link(2) cannot overwrite an older recovery point if command
                // IDs are reused after a database rollback.
                let (data, manifest) = self.paths(id);
                fs::hard_link(temp, &data)?;
                let mut snapshot = UnpublishedFile::new(data.clone(), &before);
                fs::remove_file(temp)?;
                let m = private_file(&data, uid)?.metadata()?;
                if m.dev() != before.dev() || m.ino() != before.ino() || m.len() != before.len() {
                    return Err(unavailable());
                }
                let receipt = Receipt {
                    id,
                    domain: self.domain.to_owned(),
                    time: Utc::now(),
                    sha256: hash
                        .finish()
                        .as_ref()
                        .iter()
                        .map(|v| format!("{v:02x}"))
                        .collect(),
                    size: m.len(),
                    dev: m.dev(),
                    ino: m.ino(),
                    change: (m.ctime(), m.ctime_nsec()),
                };
                let mut out = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(temp)?;
                out.write_all(&serde_json::to_vec(&receipt).map_err(|_| unavailable())?)?;
                out.sync_all()?;
                // Publish the receipt last without replacing an existing file.
                // A concurrent listing will never read a half-written JSON record.
                fs::hard_link(temp, &manifest)?;
                snapshot.disarm();
                let _ = fs::remove_file(temp);
                File::open(&self.dir)?.sync_all()?;
                Ok(receipt.entry())
            })
            .await
            .map_err(|_| unavailable())?
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn rollback_unlinks_matching_inode_and_keeps_differing_inode() {
            let dir = tempfile::tempdir().expect("tempdir");

            // Successful rollback of our own unpublished snapshot.
            let own = dir.path().join("sonarr-1.sqlite3");
            fs::write(&own, b"own").expect("write own");
            let own_meta = fs::symlink_metadata(&own).expect("own metadata");
            {
                let _guard = UnpublishedFile::new(own.clone(), &own_meta);
            }
            assert!(!own.exists(), "matching device+inode must be rolled back");

            // Differing inode at the same path must be preserved.
            let foreign = dir.path().join("sonarr-2.sqlite3");
            fs::write(&foreign, b"original").expect("write original");
            let orig_meta = fs::symlink_metadata(&foreign).expect("orig metadata");
            let guard = UnpublishedFile::new(foreign.clone(), &orig_meta);
            let replacement = dir.path().join("replacement");
            fs::write(&replacement, b"differing").expect("write replacement");
            fs::rename(&replacement, &foreign).expect("replace path");
            let new_meta = fs::symlink_metadata(&foreign).expect("new metadata");
            assert_ne!(
                (orig_meta.dev(), orig_meta.ino()),
                (new_meta.dev(), new_meta.ino())
            );
            drop(guard);
            assert_eq!(
                fs::read(&foreign).expect("read foreign"),
                b"differing",
                "differing inode must not be unlinked"
            );

            // Disarming after receipt publication keeps the snapshot.
            let published = dir.path().join("sonarr-3.sqlite3");
            fs::write(&published, b"published").expect("write published");
            let pub_meta = fs::symlink_metadata(&published).expect("pub metadata");
            let mut pub_guard = UnpublishedFile::new(published.clone(), &pub_meta);
            pub_guard.disarm();
            drop(pub_guard);
            assert!(published.exists(), "disarmed guard must keep snapshot");
        }

        #[tokio::test]
        async fn listing_allows_0500_while_creation_and_validation_require_0700() {
            let dir = tempfile::tempdir().expect("tempdir");
            let parent = fs::canonicalize(dir.path()).expect("canonicalize tempdir");
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))
                .expect("set parent 0700");

            let db_path = parent.join("monarr.db");
            let db = Database::open(&db_path).expect("open db");
            let backup_dir = parent.join("monarr.db.arr-backups");

            let root = Root::resolve(&db, "sonarr").await.expect("resolve root");
            assert!(
                root.directory(DirAccess::ReadOnlyOrWritable)
                    .expect("list check on missing dir")
                    .is_none(),
                "missing dir should return None without creating"
            );
            assert!(
                root.directory(DirAccess::WritableExisting)
                    .expect("final validation check on missing dir")
                    .is_none(),
                "final validation must not create missing dir"
            );
            assert!(
                !backup_dir.exists(),
                "validation checks must not create backup directory"
            );
            assert!(
                !db.is_arr_backup_read_only("sonarr")
                    .await
                    .expect("read-only check on missing dir"),
                "missing dir must not report read-only"
            );

            db.create_arr_backup("sonarr", 1)
                .await
                .expect("create first backup");
            db.create_arr_backup("sonarr", 2)
                .await
                .expect("create second backup");
            assert!(
                !db.is_arr_backup_read_only("sonarr")
                    .await
                    .expect("read-only check at 0700"),
                "0700 dir must not report read-only"
            );
            let before = db
                .list_arr_backups("sonarr")
                .await
                .expect("list backups at 0700");
            assert_eq!(before.as_array().map(Vec::len), Some(2));

            fs::set_permissions(&backup_dir, fs::Permissions::from_mode(0o500))
                .expect("chmod 0500");

            let at_0500 = db
                .list_arr_backups("sonarr")
                .await
                .expect("list backups at 0500");
            assert_eq!(at_0500, before, "0500 listing must preserve both entries");

            assert!(
                db.create_arr_backup("sonarr", 3).await.is_err(),
                "creation must refuse 0500 directory"
            );
            assert!(
                root.directory(DirAccess::WritableOrCreate).is_err(),
                "preflight must refuse 0500 directory"
            );
            assert!(
                root.directory(DirAccess::WritableExisting).is_err(),
                "final publication check must refuse 0500 directory"
            );
            assert!(
                db.is_arr_backup_read_only("sonarr")
                    .await
                    .expect("read-only check at 0500"),
                "0500 dir must report read-only"
            );

            for unsafe_mode in [0o755, 0o750, 0o550, 0o555, 0o777, 0o711] {
                fs::set_permissions(&backup_dir, fs::Permissions::from_mode(unsafe_mode))
                    .expect("chmod unsafe mode");
                assert!(
                    db.list_arr_backups("sonarr").await.is_err(),
                    "listing must reject unsafe mode {unsafe_mode:o}"
                );
                assert!(
                    db.create_arr_backup("sonarr", 4).await.is_err(),
                    "creation must reject unsafe mode {unsafe_mode:o}"
                );
                assert!(
                    root.directory(DirAccess::WritableExisting).is_err(),
                    "final validation must reject unsafe mode {unsafe_mode:o}"
                );
                assert!(
                    db.is_arr_backup_read_only("sonarr").await.is_err(),
                    "read-only check must reject unsafe mode {unsafe_mode:o}"
                );
            }

            fs::set_permissions(&backup_dir, fs::Permissions::from_mode(0o700))
                .expect("restore 0700 for cleanup");
        }
    }
}
