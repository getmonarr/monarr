use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::io::{Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};

#[cfg(unix)]
const MAX_SNAPSHOT_DB_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(unix)]
const MAX_SNAPSHOT_WAL_BYTES: u64 = 128 * 1024 * 1024;

/// RAII-managed private offline snapshot of the vault SQLite database and any
/// companion `-wal` file (excluding `-shm`).
pub(crate) struct VaultSnapshot {
    #[cfg(unix)]
    _temp_dir: tempfile::TempDir,
    db_path: PathBuf,
}

impl VaultSnapshot {
    pub(crate) fn db_path(&self) -> &Path {
        &self.db_path
    }

    #[cfg(all(test, unix))]
    pub(crate) fn temp_dir_path(&self) -> &Path {
        self._temp_dir.path()
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileFingerprint {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
impl FileFingerprint {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

#[cfg(unix)]
fn append_sqlite_suffix(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(unix)]
fn ensure_no_unsafe_journal(journal_path: &Path) -> Result<()> {
    match fs::symlink_metadata(journal_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!("vault database has an active or unsafe rollback journal"),
        Err(_) => bail!("failed inspecting vault database journal state"),
    }
}

#[cfg(unix)]
fn open_regular_file_nofollow(
    path: &Path,
    label: &str,
    max_bytes: u64,
) -> Result<(fs::File, FileFingerprint)> {
    let link_meta =
        fs::symlink_metadata(path).map_err(|_| anyhow!("{label} is missing or inaccessible"))?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        bail!("{label} path must be a regular non-symlink file");
    }

    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|_| anyhow!("failed opening {label}"))?;
    let meta = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting {label}"))?;
    if !meta.is_file() {
        bail!("{label} path is not a regular file");
    }
    if meta.len() > max_bytes {
        bail!("{label} exceeds maximum allowed snapshot size");
    }
    Ok((file, FileFingerprint::from_metadata(&meta)))
}

#[cfg(unix)]
fn open_optional_wal_nofollow(wal_path: &Path) -> Result<Option<(fs::File, FileFingerprint)>> {
    match fs::symlink_metadata(wal_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => bail!("vault database WAL is inaccessible"),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                bail!("vault database WAL path must be a regular non-symlink file");
            }
            let (file, fp) =
                open_regular_file_nofollow(wal_path, "vault database WAL", MAX_SNAPSHOT_WAL_BYTES)?;
            Ok(Some((file, fp)))
        }
    }
}

#[cfg(unix)]
fn create_private_dest_file(path: &Path, label: &str) -> Result<fs::File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| anyhow!("failed creating {label} snapshot file"))
}

#[cfg(unix)]
fn copy_bounded(
    src: &mut fs::File,
    dest: &mut fs::File,
    max_bytes: u64,
    label: &str,
) -> Result<()> {
    let mut buf = [0u8; 16 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|_| anyhow!("failed reading {label} for snapshot"))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| anyhow!("{label} exceeds maximum allowed snapshot size"))?;
        if total > max_bytes {
            bail!("{label} exceeds maximum allowed snapshot size");
        }
        dest.write_all(&buf[..n])
            .map_err(|_| anyhow!("failed writing {label} snapshot"))?;
    }
    dest.flush()
        .map_err(|_| anyhow!("failed flushing {label} snapshot"))?;
    Ok(())
}

#[cfg(unix)]
fn verify_stable_file(
    path: &Path,
    file: &fs::File,
    expected: FileFingerprint,
    label: &str,
) -> Result<()> {
    let path_meta = fs::symlink_metadata(path)
        .map_err(|_| anyhow!("{label} changed or became inaccessible during snapshot"))?;
    if path_meta.file_type().is_symlink() || !path_meta.is_file() {
        bail!("{label} path changed to non-regular file during snapshot");
    }
    if FileFingerprint::from_metadata(&path_meta) != expected {
        bail!("{label} changed during snapshot");
    }
    let fd_meta = file
        .metadata()
        .map_err(|_| anyhow!("{label} handle inspection failed after snapshot"))?;
    if FileFingerprint::from_metadata(&fd_meta) != expected {
        bail!("{label} modified during snapshot");
    }
    Ok(())
}

#[cfg(unix)]
fn verify_stable_wal(wal_path: &Path, pre_wal: Option<&(fs::File, FileFingerprint)>) -> Result<()> {
    match pre_wal {
        None => match fs::symlink_metadata(wal_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(_) => bail!("vault database WAL appeared during snapshot"),
            Err(_) => bail!("failed re-checking vault database WAL after snapshot"),
        },
        Some((wal_file, expected)) => {
            verify_stable_file(wal_path, wal_file, *expected, "vault database WAL")
        }
    }
}

/// Create a private, bounded, non-mutating snapshot of `db_path` and any
/// companion `-wal` file (never `-shm`), failing closed on symlinks, unsafe
/// rollback journals, or source metadata changes during the copy window.
pub(crate) fn create_private_snapshot(db_path: &Path) -> Result<VaultSnapshot> {
    #[cfg(not(unix))]
    {
        let _ = db_path;
        bail!("private offline vault snapshot is unsupported on non-Unix platforms");
    }

    #[cfg(unix)]
    {
        let wal_path = append_sqlite_suffix(db_path, "-wal");
        let journal_path = append_sqlite_suffix(db_path, "-journal");
        ensure_no_unsafe_journal(&journal_path)?;

        let (mut db_file, pre_db_fp) =
            open_regular_file_nofollow(db_path, "vault database", MAX_SNAPSHOT_DB_BYTES)?;
        let mut pre_wal = open_optional_wal_nofollow(&wal_path)?;

        let temp_dir = tempfile::Builder::new()
            .prefix("monarr-vault-snap-")
            .tempdir()
            .map_err(|_| anyhow!("failed creating private vault snapshot directory"))?;
        let dir_meta = fs::symlink_metadata(temp_dir.path())
            .map_err(|_| anyhow!("failed inspecting private vault snapshot directory"))?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            bail!("private vault snapshot directory is invalid");
        }
        if (dir_meta.permissions().mode() & 0o777) & 0o077 != 0 {
            fs::set_permissions(temp_dir.path(), fs::Permissions::from_mode(0o700))
                .map_err(|_| anyhow!("failed securing private vault snapshot directory"))?;
        }

        let snap_db_path = temp_dir.path().join("vault.db");
        let mut dest_db = create_private_dest_file(&snap_db_path, "vault database")?;
        copy_bounded(
            &mut db_file,
            &mut dest_db,
            MAX_SNAPSHOT_DB_BYTES,
            "vault database",
        )?;

        if let Some((ref mut wal_file, _)) = pre_wal {
            let snap_wal_path = temp_dir.path().join("vault.db-wal");
            let mut dest_wal = create_private_dest_file(&snap_wal_path, "vault database WAL")?;
            copy_bounded(
                wal_file,
                &mut dest_wal,
                MAX_SNAPSHOT_WAL_BYTES,
                "vault database WAL",
            )?;
        }

        verify_stable_file(db_path, &db_file, pre_db_fp, "vault database")?;
        verify_stable_wal(&wal_path, pre_wal.as_ref())?;
        ensure_no_unsafe_journal(&journal_path)?;

        Ok(VaultSnapshot {
            _temp_dir: temp_dir,
            db_path: snap_db_path,
        })
    }
}
