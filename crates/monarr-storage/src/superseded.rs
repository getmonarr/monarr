//! Recovery for a proven obsolete library / download hardlink pair only.
//! The ordinary single-file recycle path deliberately continues to require nlink == 1.

use super::{FileIdentity, RecycleLocation, StorageEngine};
use monarr_core::{MonarrError, Result};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

const BIN: &str = ".monarr-recycle";

fn hold(reason: &str) -> MonarrError {
    MonarrError::Storage(format!("superseded pair on hold: {reason}"))
}

fn parent(path: &Path) -> Result<&Path> {
    if !path.is_absolute()
        || path.file_name().is_none()
        || path.as_os_str().as_encoded_bytes().contains(&0)
        || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
        || monarr_core::types::is_restricted_catalog_path(path)
        || path.components().any(|c| match c {
            Component::RootDir => false,
            Component::Normal(name) => name.as_encoded_bytes().eq_ignore_ascii_case(BIN.as_bytes()),
            _ => true,
        })
    {
        return Err(hold("unsafe original path"));
    }
    path.parent().ok_or_else(|| hold("missing parent"))
}

impl StorageEngine {
    /// Identify a directory by device and inode without following any symlinks.
    /// A reviewed unlink records both its root and the direct parent of each name.
    pub fn reviewed_directory(path: &Path) -> Result<(u64, u64)> {
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            parent(path)?;
            exclusive::directory_identity(path)
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
        {
            let _ = path;
            Err(hold("descriptor-based recovery unsupported"))
        }
    }

    /// Only a missing leaf in this exact, still-mounted directory means absence.
    /// A missing ancestor, another mount, a link or an I/O error means unknown.
    /// This helper cannot unlink or create anything.
    pub fn reviewed_name(path: &Path, expected_parent: (u64, u64)) -> Result<Option<FileIdentity>> {
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            exclusive::inspect_name(path, expected_parent)
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
        {
            let _ = (path, expected_parent);
            Err(hold("descriptor-based recovery unsupported"))
        }
    }

    /// Commit a permanent archive retirement while the already reviewed inode
    /// is pinned. No rename, staging emulation, transfer mutation or path-only
    /// fallback. Ordinary recycling still requires exclusive rename support.
    pub fn purge_archived_original(
        original: &Path,
        recovery: &Path,
        expected: &FileIdentity,
        lock: &std::fs::File,
        final_check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        super::payload::guard_legacy_path(original)?;
        super::payload::guard_legacy_path(recovery)?;
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            let leaf = recovery
                .file_name()
                .ok_or_else(|| hold("missing recovery name"))?;
            if expected.nlink != 1
                || expected.dev == 0
                || expected.ino == 0
                || expected.size_bytes == 0
                || leaf.as_encoded_bytes().len() != 64
                || !leaf.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
                || parent(original)?.join(BIN).join(leaf).as_os_str() != recovery.as_os_str()
            {
                return Err(hold("invalid archive retirement"));
            }
            exclusive::purge_archived(original, recovery, expected, lock, final_check)
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
        {
            let _ = (original, recovery, expected, lock, final_check);
            Err(hold("descriptor-based purge unsupported"))
        }
    }

    /// Compute both journal destinations without accessing or creating anything.
    /// A change of role, path or file revision changes both opaque names.
    pub fn superseded_destinations(
        library: &Path,
        download: &Path,
        expected: &FileIdentity,
    ) -> Result<(PathBuf, PathBuf)> {
        let lib = parent(library)?;
        let dl = parent(download)?;
        if lib == dl
            || expected.nlink != 2
            || expected.dev == 0
            || expected.ino == 0
            || expected.size_bytes == 0
        {
            return Err(hold(
                "expected two distinct parents and a two-link media file",
            ));
        }
        let mut digest = Sha256::new();
        digest.update(b"monarr.superseded.v1\0");
        for path in [library, download] {
            let bytes = path.as_os_str().as_encoded_bytes();
            digest.update((bytes.len() as u64).to_be_bytes());
            digest.update(bytes);
        }
        digest.update(expected.dev.to_be_bytes());
        digest.update(expected.ino.to_be_bytes());
        digest.update(expected.size_bytes.to_be_bytes());
        digest.update(expected.modified_at.timestamp().to_be_bytes());
        digest.update(expected.modified_at.timestamp_subsec_nanos().to_be_bytes());
        let token = hex::encode(digest.finalize());
        Ok((
            lib.join(BIN).join(format!("superseded-{token}-library")),
            dl.join(BIN).join(format!("superseded-{token}-download")),
        ))
    }

    /// The caller must validate roots and ownership, confirm detachment and
    /// persist the approved intent before staging or resuming a partial move.
    /// Inspection never creates directories. A partial pair has no single
    /// location and is an error on inspection. Only a journaled retry with
    /// `stage = true` may finish it, using exactly the original identity.
    pub fn recycle_superseded_pair(
        library: &Path,
        download: &Path,
        expected: &FileIdentity,
        stage: bool,
    ) -> Result<RecycleLocation> {
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            let (lib, dl) = Self::superseded_destinations(library, download, expected)?;
            exclusive::run([(library, &lib), (download, &dl)], expected, stage)
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
        {
            let _ = (library, download, expected, stage);
            Err(hold("exclusive rename unsupported"))
        }
    }

    /// Pin the one file behind a library name and its download name. Hold this
    /// from before verification until the purge below has finished.
    pub fn lock_released_pair(
        library: &Path,
        download: &Path,
        expected: &FileIdentity,
    ) -> Result<std::fs::File> {
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            let (lib, dl) = Self::superseded_destinations(library, download, expected)?;
            exclusive::lock_released([(library, &lib), (download, &dl)], expected)
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
        {
            let _ = (library, download, expected);
            Err(hold("descriptor-based purge unsupported"))
        }
    }

    /// Permanently remove both names of a file whose torrent has left every
    /// client. Works in place, for filesystems without exclusive rename. The
    /// download name goes first, so an interruption leaves an ordinary,
    /// single-link library file that a new review can pick up.
    pub fn purge_released_pair(
        library: &Path,
        download: &Path,
        expected: &FileIdentity,
        lock: &std::fs::File,
        final_check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            let (lib, dl) = Self::superseded_destinations(library, download, expected)?;
            exclusive::purge_released(
                [(library, &lib), (download, &dl)],
                expected,
                lock,
                final_check,
            )
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
        {
            let _ = (library, download, expected, lock, final_check);
            Err(hold("descriptor-based purge unsupported"))
        }
    }

    /// Permanently remove a previously staged original. The caller must
    /// authorize and journal this separately from staging. A pair is ordered
    /// library, download. An error can mean a partial purge, never retry it.
    pub fn purge_staged_original(
        original: &Path,
        staged: &Path,
        second: Option<(&Path, &Path)>,
        expected: &FileIdentity,
    ) -> Result<()> {
        #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
        {
            if let Some((download, download_bin)) = second {
                let (lib, dl) = Self::superseded_destinations(original, download, expected)?;
                if lib.as_os_str() != staged.as_os_str()
                    || dl.as_os_str() != download_bin.as_os_str()
                {
                    return Err(hold("purge destinations do not match the staged pair"));
                }
            } else {
                let leaf = staged
                    .file_name()
                    .ok_or_else(|| hold("missing staged name"))?;
                if expected.nlink != 1
                    || expected.dev == 0
                    || expected.ino == 0
                    || expected.size_bytes == 0
                    || leaf.as_encoded_bytes().starts_with(b"superseded-")
                    || parent(original)?.join(BIN).join(leaf).as_os_str() != staged.as_os_str()
                    || monarr_core::is_restricted_catalog_path(staged)
                {
                    return Err(hold("invalid single-file purge destination or identity"));
                }
            }
            exclusive::purge((original, staged), second, expected)
        }
        #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
        {
            let _ = (original, staged, second, expected);
            Err(hold("descriptor-based purge unsupported"))
        }
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
mod exclusive {
    use super::*;
    use rustix::fs::{
        flock, fstat, fsync, mkdirat, openat, renameat_with, statat, unlinkat, AtFlags, FileType,
        FlockOperation, Mode, OFlags, RawMode, RenameFlags, CWD,
    };
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::io::Error as IoError;
    use std::os::fd::OwnedFd;
    use RecycleLocation::{Original, Staged};

    fn dir_flags() -> OFlags {
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
    }

    // Walk from / each time so a pinned but renamed parent cannot silently
    // turn a successful move into a journal entry for a different directory.
    fn open_parent(path: &Path) -> Result<OwnedFd> {
        let mut fd = openat(CWD, "/", dir_flags(), Mode::empty()).map_err(IoError::from)?;
        for component in path.components() {
            match component {
                Component::RootDir => continue,
                Component::Normal(name) => {
                    fd = openat(&fd, name, dir_flags(), Mode::empty()).map_err(IoError::from)?;
                }
                _ => return Err(hold("unsafe directory component")),
            }
        }
        Ok(fd)
    }

    #[allow(clippy::unnecessary_cast)]
    fn directory(fd: &OwnedFd, device: u64, private: bool) -> Result<u64> {
        let st = fstat(fd).map_err(IoError::from)?;
        if st.st_dev as u64 != device || st.st_ino == 0 || (private && st.st_mode & 0o777 != 0o700)
        {
            return Err(hold(
                "directory is on another device or recycle directory is not private",
            ));
        }
        Ok(st.st_ino as u64)
    }

    #[allow(clippy::unnecessary_cast)]
    pub(super) fn directory_identity(path: &Path) -> Result<(u64, u64)> {
        let fd = open_parent(path)?;
        let dev = fstat(&fd).map_err(IoError::from)?.st_dev as u64;
        if dev == 0 {
            return Err(hold("directory device unavailable"));
        }
        Ok((dev, directory(&fd, dev, false)?))
    }

    pub(super) fn inspect_name(
        path: &Path,
        expected_parent: (u64, u64),
    ) -> Result<Option<FileIdentity>> {
        let dir = parent(path)?;
        let fd = open_parent(dir)?;
        if directory(&fd, expected_parent.0, false)? != expected_parent.1 {
            return Err(hold("reviewed parent changed"));
        }
        let name = path.file_name().ok_or_else(|| hold("missing name"))?;
        let identity = match statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if FileType::from_raw_mode(st.st_mode as RawMode) == FileType::RegularFile => {
                Some(StorageEngine::identity_from_stat(&st))
            }
            Ok(_) => return Err(hold("unexpected entry at reviewed name")),
            Err(Errno::NOENT) => {
                // A previous unlink may have failed its parent sync.
                fsync(&fd).map_err(IoError::from)?;
                None
            }
            Err(e) => return Err(IoError::from(e).into()),
        };
        if directory_identity(dir)? != expected_parent {
            return Err(hold("reviewed parent moved during inspection"));
        }
        Ok(identity)
    }

    fn bin(fd: &OwnedFd) -> Result<Option<OwnedFd>> {
        match openat(fd, BIN, dir_flags(), Mode::empty()) {
            Ok(dir) => Ok(Some(dir)),
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(IoError::from(e).into()),
        }
    }

    fn present(fd: &OwnedFd, name: &OsStr, expected: &FileIdentity) -> Result<bool> {
        let st = match statat(fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => return Ok(false),
            Err(e) => return Err(IoError::from(e).into()),
        };
        #[allow(clippy::unnecessary_cast)]
        if FileType::from_raw_mode(st.st_mode as RawMode) != FileType::RegularFile
            || StorageEngine::identity_from_stat(&st) != *expected
        {
            return Err(hold("wrong file, revision or link count"));
        }
        Ok(true)
    }

    struct Side<'a> {
        path: &'a Path,
        source: &'a OsStr,
        target: &'a OsStr,
        from: OwnedFd,
        to: Option<OwnedFd>,
    }

    impl<'a> Side<'a> {
        fn open((original, staged): (&'a Path, &'a Path)) -> Result<Self> {
            crate::payload::guard_legacy_path(original)?;
            crate::payload::guard_legacy_path(staged)?;
            let path = parent(original)?;
            let from = open_parent(path)?;
            Ok(Self {
                path,
                source: original.file_name().ok_or_else(|| hold("missing source"))?,
                target: staged
                    .file_name()
                    .ok_or_else(|| hold("missing destination"))?,
                to: bin(&from)?,
                from,
            })
        }

        fn prepare(&mut self) -> Result<()> {
            if self.to.is_none() {
                mkdirat(&self.from, BIN, Mode::RWXU).map_err(IoError::from)?;
                fsync(&self.from).map_err(IoError::from)?;
                self.to = bin(&self.from)?;
            }
            self.destination().map(|_| ())
        }

        fn destination(&self) -> Result<&OwnedFd> {
            self.to
                .as_ref()
                .ok_or_else(|| hold("missing recycle directory"))
        }

        fn names(&self, expected: &FileIdentity, dirs: &mut Vec<u64>) -> Result<(bool, bool)> {
            let current = open_parent(self.path)?;
            let id = directory(&self.from, expected.dev, false)?;
            if directory(&current, expected.dev, false)? != id || dirs.contains(&id) {
                return Err(hold("aliased or replaced parent"));
            }
            dirs.push(id);
            let staged = match (&self.to, bin(&current)?) {
                (None, None) => false,
                (Some(to), Some(now)) => {
                    let id = directory(to, expected.dev, true)?;
                    if directory(&now, expected.dev, true)? != id || dirs.contains(&id) {
                        return Err(hold("aliased or replaced recycle directory"));
                    }
                    dirs.push(id);
                    present(to, self.target, expected)?
                }
                _ => return Err(hold("recycle directory changed")),
            };
            Ok((present(&self.from, self.source, expected)?, staged))
        }

        fn location(
            &self,
            expected: &FileIdentity,
            dirs: &mut Vec<u64>,
        ) -> Result<RecycleLocation> {
            match self.names(expected, dirs)? {
                (true, false) => Ok(Original),
                (false, true) => Ok(Staged),
                _ => Err(hold("missing or ambiguous link")),
            }
        }

        fn lock(&self, at: RecycleLocation, expected: &FileIdentity) -> Result<OwnedFd> {
            let (fd, name) = match at {
                Original => (&self.from, self.source),
                Staged => (self.destination()?, self.target),
            };
            let lock = openat(
                fd,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(IoError::from)?;
            flock(&lock, FlockOperation::NonBlockingLockExclusive)
                .map_err(|_| hold("staging busy or locking unavailable"))?;
            if StorageEngine::identity_from_stat(&fstat(&lock).map_err(IoError::from)?) != *expected
            {
                return Err(hold("file changed before lock"));
            }
            Ok(lock)
        }
    }

    fn inspect(pair: &[Side<'_>; 2], expected: &FileIdentity) -> Result<[RecycleLocation; 2]> {
        let mut dirs = Vec::with_capacity(4);
        Ok([
            pair[0].location(expected, &mut dirs)?,
            pair[1].location(expected, &mut dirs)?,
        ])
    }

    pub(super) fn purge_archived(
        original: &Path,
        recovery: &Path,
        expected: &FileIdentity,
        lock: &std::fs::File,
        final_check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let side = Side::open((original, recovery))?;
        let check = || -> Result<()> {
            let st = fstat(lock).map_err(IoError::from)?;
            if StorageEngine::identity_from_stat(&st) != *expected
                || side.location(expected, &mut Vec::new())? != Original
            {
                return Err(hold("archive identity or recovery state changed"));
            }
            Ok(())
        };
        // The same open file description has been locked since before
        // verification. Keep it open across unlink to prove the last link fell.
        flock(lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| hold("archive file busy"))?;
        check()?;
        final_check()?;
        check()?;
        unlinkat(&side.from, side.source, AtFlags::empty()).map_err(IoError::from)?;
        fsync(&side.from).map_err(IoError::from)?;
        let mut removed = expected.clone();
        removed.nlink = 0;
        if StorageEngine::identity_from_stat(&fstat(lock).map_err(IoError::from)?) != removed
            || side.names(&removed, &mut Vec::new())? != (false, false)
        {
            return Err(hold("archive file still linked or name reused"));
        }
        Ok(())
    }

    pub(super) fn lock_released(
        paths: [(&Path, &Path); 2],
        expected: &FileIdentity,
    ) -> Result<std::fs::File> {
        let pair = [Side::open(paths[0])?, Side::open(paths[1])?];
        if inspect(&pair, expected)? != [Original, Original] {
            return Err(hold("released file already moved"));
        }
        Ok(pair[0].lock(Original, expected)?.into())
    }

    pub(super) fn purge_released(
        paths: [(&Path, &Path); 2],
        expected: &FileIdentity,
        lock: &std::fs::File,
        final_check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let pair = [Side::open(paths[0])?, Side::open(paths[1])?];
        let pinned = |now: &FileIdentity| -> Result<()> {
            if StorageEngine::identity_from_stat(&fstat(lock).map_err(IoError::from)?) != *now {
                return Err(hold("released file changed or gained another link"));
            }
            Ok(())
        };
        let check = || -> Result<()> {
            pinned(expected)?;
            if inspect(&pair, expected)? != [Original, Original] {
                return Err(hold("released file already moved"));
            }
            Ok(())
        };
        flock(lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| hold("released file busy"))?;
        check()?;
        final_check()?;
        check()?;
        let mut current = expected.clone();
        for side in pair.iter().rev() {
            if !present(&side.from, side.source, &current)? {
                return Err(hold("released name vanished before purge"));
            }
            unlinkat(&side.from, side.source, AtFlags::empty()).map_err(IoError::from)?;
            fsync(&side.from).map_err(IoError::from)?;
            current.nlink -= 1;
            pinned(&current)?;
            let mut dirs = Vec::with_capacity(4);
            for (index, other) in pair.iter().enumerate() {
                if other.names(&current, &mut dirs)? != ((index as u64) < current.nlink, false) {
                    return Err(hold("released name reused during purge"));
                }
            }
        }
        Ok(())
    }

    // After removing the download, only the library's staged name may remain.
    // Check even the emptied side for directory swaps or reappearing names.
    fn check_purge(sides: &[Side<'_>], expected: &FileIdentity) -> Result<()> {
        let mut dirs = Vec::with_capacity(4);
        for (index, side) in sides.iter().enumerate() {
            if side.names(expected, &mut dirs)? != (false, (index as u64) < expected.nlink) {
                return Err(hold(
                    "original reappeared or staged name changed during purge",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn purge(
        first: (&Path, &Path),
        second: Option<(&Path, &Path)>,
        expected: &FileIdentity,
    ) -> Result<()> {
        let mut sides = vec![Side::open(first)?];
        if let Some(paths) = second {
            sides.push(Side::open(paths)?);
        }
        check_purge(&sides, expected)?;
        // Both names refer to the same inode. Keep it pinned and locked even
        // after the last unlink so the final zero link count is observable.
        let lock = sides[0].lock(Staged, expected)?;
        let mut current = expected.clone();
        check_purge(&sides, &current)?;
        for side in sides.iter().rev() {
            let to = side.destination()?;
            if !present(to, side.target, &current)? {
                return Err(hold("staged file vanished before purge"));
            }
            unlinkat(to, side.target, AtFlags::empty()).map_err(IoError::from)?;
            fsync(to).map_err(IoError::from)?;
            current.nlink -= 1;
            if StorageEngine::identity_from_stat(&fstat(&lock).map_err(IoError::from)?) != current {
                return Err(hold("unexpected file revision or link count after purge"));
            }
            check_purge(&sides, &current)?;
        }
        Ok(())
    }

    pub(super) fn run(
        paths: [(&Path, &Path); 2],
        expected: &FileIdentity,
        stage: bool,
    ) -> Result<RecycleLocation> {
        let mut pair = [Side::open(paths[0])?, Side::open(paths[1])?];
        let mut locations = inspect(&pair, expected)?;
        if !stage {
            return if locations[0] == locations[1] {
                Ok(locations[0])
            } else {
                Err(hold("partial staging needs journal recovery"))
            };
        }

        let _lock = pair[0].lock(locations[0], expected)?;
        for side in &mut pair {
            side.prepare()?;
        }
        // Move the download first, keeping the library name until the last
        // possible point. Sync both sides even on retries after a crash.
        for index in [1, 0] {
            if inspect(&pair, expected)? != locations {
                return Err(hold("pair changed during staging"));
            }
            let side = &pair[index];
            let to = side.destination()?;
            if locations[index] == Original {
                if !present(&side.from, side.source, expected)? {
                    return Err(hold("source vanished before staging"));
                }
                renameat_with(
                    &side.from,
                    side.source,
                    to,
                    side.target,
                    RenameFlags::NOREPLACE,
                )
                .map_err(IoError::from)?;
                locations[index] = Staged;
            }
            fsync(to).map_err(IoError::from)?;
            fsync(&side.from).map_err(IoError::from)?;
            if inspect(&pair, expected)? != locations {
                return Err(hold("could not confirm exclusive staging"));
            }
        }
        Ok(Staged)
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_vendor = "apple", target_os = "android")
))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};
    use tempfile::{tempdir, TempDir};

    fn fixture() -> Result<(TempDir, PathBuf, PathBuf, FileIdentity)> {
        let dir = tempdir()?;
        let root = dir.path().canonicalize()?;
        let lib = root.join("library/episode.mkv");
        let dl = root.join("downloads/file.mkv");
        fs::create_dir(lib.parent().unwrap())?;
        fs::create_dir(dl.parent().unwrap())?;
        fs::write(&dl, b"video")?;
        fs::hard_link(&dl, &lib)?;
        let expected = StorageEngine::inspect_file(&lib)?;
        Ok((dir, lib, dl, expected))
    }

    #[test]
    fn archive_purge_binds_lock_owner_names_and_final_authority() -> Result<()> {
        let (_dir, old, link, _) = fixture()?;
        fs::remove_file(&link)?;
        let expected = StorageEngine::inspect_file(&old)?;
        let recovery = old.parent().unwrap().join(BIN).join("a".repeat(64));
        let lock = StorageEngine::lock_recycle_pair(&old, &recovery, &expected)?;
        let purge =
            || StorageEngine::purge_archived_original(&old, &recovery, &expected, &lock, || Ok(()));
        assert!(
            StorageEngine::purge_archived_original(&old, &recovery, &expected, &lock, || Err(
                hold("revoked")
            ))
            .is_err()
        );
        assert_eq!(fs::read(&old)?, b"video");
        fs::hard_link(&old, &link)?;
        assert!(purge().is_err());
        fs::remove_file(&link)?;
        fs::rename(&old, &link)?;
        fs::write(&old, b"other")?;
        assert!(purge().is_err());
        assert_eq!(fs::read(&old)?, b"other");
        fs::remove_file(&old)?;
        fs::rename(&link, &old)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(recovery.parent().unwrap())?;
        fs::write(&recovery, b"held")?;
        assert!(purge().is_err());
        assert_eq!(fs::read(&recovery)?, b"held");
        let other = fs::File::open(&recovery)?;
        fs::remove_file(&recovery)?;
        assert!(
            StorageEngine::purge_archived_original(&old, &recovery, &expected, &other, || Ok(()))
                .is_err()
        );
        assert!(
            StorageEngine::purge_archived_original(&old, &recovery, &expected, &lock, || {
                fs::hard_link(&old, &link)?;
                Ok(())
            })
            .is_err()
        );
        fs::remove_file(&link)?;
        purge()?;
        assert!(!old.exists() && !recovery.exists());
        assert_eq!(std::os::unix::fs::MetadataExt::nlink(&lock.metadata()?), 0);
        assert!(purge().is_err());
        Ok(())
    }

    #[test]
    fn released_purge_needs_exactly_the_two_known_names() -> Result<()> {
        let (_dir, lib, dl, expected) = fixture()?;
        let other = lib.with_file_name("other.mkv");
        fs::write(&other, b"video")?;
        let lock = StorageEngine::lock_released_pair(&lib, &dl, &expected)?;
        let purge = |id: &FileIdentity, lock: &fs::File| {
            StorageEngine::purge_released_pair(&lib, &dl, id, lock, || Ok(()))
        };
        assert!(
            StorageEngine::purge_released_pair(&lib, &dl, &expected, &lock, || Err(hold(
                "revoked"
            )))
            .is_err()
        );
        assert!(purge(&expected, &fs::File::open(&other)?).is_err());
        // A third name belongs to something this review never saw.
        let third = dl.with_file_name("third.mkv");
        fs::hard_link(&dl, &third)?;
        assert!(purge(&expected, &lock).is_err());
        assert!(purge(&StorageEngine::inspect_file(&lib)?, &lock).is_err());
        assert!(StorageEngine::lock_released_pair(&lib, &dl, &expected).is_err());
        fs::remove_file(&third)?;
        // The download name now leads to a different file.
        fs::rename(&dl, &third)?;
        fs::write(&dl, b"video")?;
        assert!(purge(&expected, &lock).is_err());
        assert!(lib.exists() && dl.exists() && third.exists());
        fs::remove_file(&dl)?;
        fs::rename(&third, &dl)?;
        purge(&expected, &lock)?;
        assert!(!lib.exists() && !dl.exists());
        assert_eq!(fs::read(&other)?, b"video");
        assert!(purge(&expected, &lock).is_err());
        Ok(())
    }

    #[test]
    fn purge_requires_both_staged_names_and_removes_only_the_expected_pair() -> Result<()> {
        let (_dir, lib, dl, expected) = fixture()?;
        let (a, b) = StorageEngine::superseded_destinations(&lib, &dl, &expected)?;
        let purge = || StorageEngine::purge_staged_original(&lib, &a, Some((&dl, &b)), &expected);
        assert!(purge().is_err());
        assert!(lib.exists() && dl.exists());
        StorageEngine::recycle_superseded_pair(&lib, &dl, &expected, true)?;
        let kept = lib.with_file_name("replacement.mkv");
        fs::write(&kept, b"new video")?;
        let alternate = b.with_file_name("other");
        fs::rename(&b, &alternate)?;
        assert!(
            StorageEngine::purge_staged_original(&lib, &a, Some((&dl, &alternate)), &expected)
                .is_err()
        );
        assert!(purge().is_err());
        fs::rename(&alternate, &b)?;
        fs::write(&lib, b"new occupant")?;
        assert!(purge().is_err());
        assert_eq!(fs::read(&lib)?, b"new occupant");
        fs::remove_file(&lib)?;
        fs::hard_link(&b, &alternate)?;
        assert!(purge().is_err());
        assert!(a.exists() && b.exists());
        fs::remove_file(&alternate)?;
        purge()?;
        assert!(!a.exists() && !b.exists());
        assert_eq!(fs::read(&kept)?, b"new video");
        assert!(purge().is_err());
        Ok(())
    }

    #[test]
    fn purge_single_requires_private_locked_unaliased_stage_and_unchanged_revision() -> Result<()> {
        let (_dir, lib, dl, _) = fixture()?;
        fs::remove_file(&dl)?;
        let expected = StorageEngine::inspect_file(&lib)?;
        let bin = lib.parent().unwrap().join(BIN);
        let stage = bin.join("receipt");
        let purge = || StorageEngine::purge_staged_original(&lib, &stage, None, &expected);
        StorageEngine::recycle_file(&lib, &stage, &expected, true)?;
        let other = dl.with_file_name("receipt");
        assert!(StorageEngine::purge_staged_original(&lib, &other, None, &expected).is_err());
        let alias = lib.parent().unwrap().with_file_name("alias");
        symlink(lib.parent().unwrap(), &alias)?;
        assert!(StorageEngine::purge_staged_original(
            &alias.join("episode.mkv"),
            &alias.join(BIN).join("receipt"),
            None,
            &expected
        )
        .is_err());
        fs::rename(&stage, &other)?;
        symlink(&other, &stage)?;
        assert!(purge().is_err());
        assert!(stage.is_symlink());
        fs::remove_file(&stage)?;
        fs::rename(&other, &stage)?;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
        assert!(purge().is_err());
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700))?;
        let lock = StorageEngine::lock_recycle_pair(&lib, &stage, &expected)?;
        assert!(purge().is_err());
        drop(lock);
        assert_eq!(fs::read(&stage)?, b"video");
        purge()?;
        assert!(!stage.exists());
        assert!(purge().is_err());
        Ok(())
    }

    #[test]
    fn purge_holds_modified_or_partially_removed_pair_without_retrying() -> Result<()> {
        let (_dir, lib, dl, expected) = fixture()?;
        let (a, b) = StorageEngine::superseded_destinations(&lib, &dl, &expected)?;
        StorageEngine::recycle_superseded_pair(&lib, &dl, &expected, true)?;
        let purge = || StorageEngine::purge_staged_original(&lib, &a, Some((&dl, &b)), &expected);
        fs::write(&b, b"changed revision")?;
        assert!(purge().is_err());
        assert_eq!(fs::read(&b)?, b"changed revision");
        fs::remove_file(&b)?;
        assert!(purge().is_err());
        let remaining = StorageEngine::inspect_file(&a)?;
        assert!(StorageEngine::purge_staged_original(&lib, &a, None, &remaining).is_err());
        assert_eq!(fs::read(&a)?, b"changed revision");
        Ok(())
    }

    #[test]
    fn stages_exact_pair_idempotently_and_leaves_regular_recycle_strict() -> Result<()> {
        let (_dir, lib, dl, expected) = fixture()?;
        let (a, b) = StorageEngine::superseded_destinations(&lib, &dl, &expected)?;
        let run = |stage| StorageEngine::recycle_superseded_pair(&lib, &dl, &expected, stage);
        assert_eq!(run(false)?, RecycleLocation::Original);
        assert!(StorageEngine::recycle_file(&lib, &a, &expected, true).is_err());
        for path in [&a, &b] {
            assert!(!path.parent().unwrap().exists());
        }
        assert_eq!(run(true)?, RecycleLocation::Staged);
        assert_eq!(run(false)?, RecycleLocation::Staged);
        assert_eq!(run(true)?, RecycleLocation::Staged);
        assert!(!lib.exists() && !dl.exists());
        for path in [&a, &b] {
            let parent = path.parent().unwrap();
            assert_eq!(parent.file_name().unwrap(), BIN);
            assert_eq!(fs::metadata(parent)?.permissions().mode() & 0o777, 0o700);
            assert_eq!(StorageEngine::inspect_file(path)?, expected);
            assert_eq!(fs::read(path)?, b"video");
        }
        Ok(())
    }

    #[test]
    fn recovers_each_interrupted_move_only_with_intact_identity() -> Result<()> {
        for download_first in [true, false] {
            let (_dir, lib, dl, expected) = fixture()?;
            let (a, b) = StorageEngine::superseded_destinations(&lib, &dl, &expected)?;
            let run = |stage| StorageEngine::recycle_superseded_pair(&lib, &dl, &expected, stage);
            let (source, target, other) = if download_first {
                (&dl, &b, &lib)
            } else {
                (&lib, &a, &dl)
            };
            fs::DirBuilder::new()
                .mode(0o700)
                .create(target.parent().unwrap())?;
            fs::rename(source, target)?;
            assert!(run(false).is_err());
            fs::write(source, b"replacement")?;
            assert!(run(true).is_err());
            assert_eq!(fs::read(source)?, b"replacement");
            assert_eq!(fs::read(other)?, b"video");
            fs::remove_file(source)?;
            assert_eq!(run(true)?, RecycleLocation::Staged);
            assert_eq!(StorageEngine::inspect_file(&a)?, expected);
            assert_eq!(StorageEngine::inspect_file(&b)?, expected);
        }
        Ok(())
    }

    #[test]
    fn refuses_aliases_extra_or_missing_links_and_revision_changes() -> Result<()> {
        let (_dir, lib, dl, expected) = fixture()?;
        let run = || StorageEngine::recycle_superseded_pair(&lib, &dl, &expected, true);
        let other = lib.with_file_name("other");
        assert!(StorageEngine::superseded_destinations(&lib, &lib, &expected).is_err());
        assert!(
            StorageEngine::superseded_destinations(&lib, Path::new("../dl"), &expected).is_err()
        );
        fs::hard_link(&lib, &other)?;
        assert!(run().is_err());
        fs::remove_file(&dl)?;
        assert_eq!(StorageEngine::inspect_file(&lib)?, expected);
        assert!(run().is_err());
        fs::rename(&other, &dl)?;
        fs::write(&lib, b"changed revision")?;
        assert!(run().is_err());
        assert_eq!(fs::read(&dl)?, b"changed revision");
        assert_eq!(fs::read(&lib)?, b"changed revision");
        Ok(())
    }

    #[test]
    fn refuses_symlinks_nonprivate_bins_and_collisions_before_either_move() -> Result<()> {
        let (_dir, lib, dl, expected) = fixture()?;
        let (a, b) = StorageEngine::superseded_destinations(&lib, &dl, &expected)?;
        let run = || StorageEngine::recycle_superseded_pair(&lib, &dl, &expected, true);
        let alias = dl.parent().unwrap().with_file_name("alias");
        symlink(dl.parent().unwrap(), &alias)?;
        let alternate = alias.join(dl.file_name().unwrap());
        assert!(StorageEngine::recycle_superseded_pair(&lib, &alternate, &expected, true).is_err());
        let parent = a.parent().unwrap();
        symlink(&alias, parent)?;
        assert!(run().is_err());
        fs::remove_file(parent)?;
        fs::create_dir(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
        assert!(run().is_err());
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        symlink(&dl, &a)?;
        assert!(run().is_err());
        fs::remove_file(&a)?;
        fs::write(&a, b"occupied")?;
        assert!(run().is_err());
        assert_eq!(fs::read(&a)?, b"occupied");
        assert_eq!(StorageEngine::inspect_file(&lib)?, expected);
        assert_eq!(StorageEngine::inspect_file(&dl)?, expected);
        assert!(!b.exists());
        Ok(())
    }
}

#[cfg(all(
    test,
    not(any(target_os = "linux", target_vendor = "apple", target_os = "android"))
))]
#[test]
fn purge_unsupported_platform_keeps_the_staged_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let original = dir.path().join("video.mkv");
    let stage = dir.path().join(BIN).join("receipt");
    std::fs::create_dir(stage.parent().unwrap())?;
    std::fs::write(&stage, b"video")?;
    let expected = StorageEngine::inspect_file(&stage)?;
    assert!(StorageEngine::purge_staged_original(&original, &stage, None, &expected).is_err());
    assert_eq!(std::fs::read(&stage)?, b"video");
    Ok(())
}
