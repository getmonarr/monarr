//! Root and path capabilities. No command opens a raw caller-supplied path.

use super::{
    invalid, linkat, mkdirat, openat, AtFlags, Component, File, MetadataExt, Mode, OFlags,
    OpenOptions, Path, PathBuf,
};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use walkdir::WalkDir;

const MARKER: &str = ".monarr-storage-pool";
const FILE_FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

pub(super) struct Pool {
    root: PathBuf,
    configured: PathBuf,
    dir: File,
    _parents: Vec<File>,
    pub dev: u64,
    pub ino: u64,
    uid: u32,
}

pub(super) struct Location {
    dir: File,
    name: OsString,
    uid: u32,
}

fn check_owner(meta: &fs::Metadata, uid: u32) -> io::Result<()> {
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(invalid(
            "pool entries must be user-owned and private to writers",
        ));
    }
    Ok(())
}

// The kernel may accept a different case or Unicode representation for a
// name. Only a name returned by the directory can be rediscovered after a
// restart. Never guess which of several hardlinks the caller intended.
fn entry_name(dir: &File, requested: &OsStr, opened: &File) -> io::Result<OsString> {
    let meta = opened.metadata()?;
    let mut alternate = None;
    let mut ambiguous = false;
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == requested {
            return Ok(name.to_owned());
        }
        if entry.ino() == meta.ino() && name != "." && name != ".." {
            ambiguous |= alternate.replace(name.to_owned()).is_some();
        }
    }
    if ambiguous {
        return Err(super::hold());
    }
    alternate.ok_or_else(super::hold)
}

impl Location {
    fn open(&self, flags: OFlags) -> io::Result<File> {
        let file = File::from(openat(
            &self.dir,
            &self.name,
            flags | FILE_FLAGS,
            Mode::from_raw_mode(0o600),
        )?);
        let metadata = file.metadata()?;
        check_owner(&metadata, self.uid)?;
        if !metadata.is_file() || metadata.dev() != self.dir.metadata()?.dev() {
            return Err(invalid("regular files required"));
        }
        Ok(file)
    }

    pub fn parent_inode(&self) -> io::Result<u64> {
        Ok(self.dir.metadata()?.ino())
    }

    pub fn sync_parent(&self) -> io::Result<()> {
        self.dir.sync_all()
    }

    pub fn reader(&self) -> io::Result<File> {
        self.open(OFlags::RDONLY)
    }
    pub fn writer(&self) -> io::Result<File> {
        self.open(OFlags::RDWR)
    }
    pub fn create(&self) -> io::Result<File> {
        let file = self.open(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL)?;
        file.sync_all()?;
        self.sync_parent()?;
        Ok(file)
    }

    pub fn link_from(&self, source: &Location) -> io::Result<File> {
        match linkat(
            &source.dir,
            &source.name,
            &self.dir,
            &self.name,
            AtFlags::empty(),
        ) {
            Ok(()) => (),
            Err(e) if e == rustix::io::Errno::EXIST => (),
            Err(e) => return Err(e.into()),
        }
        let target = self.reader()?;
        self.sync_parent()?;
        Ok(target)
    }
}

impl Pool {
    pub fn acquire(root: &Path, state: &Path, uid: u32) -> io::Result<Self> {
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(invalid("expected a payload directory"));
        }
        let configured = std::path::absolute(root)?;
        let root = root.canonicalize()?;
        let state = state.canonicalize()?;
        if root.starts_with(&state) || state.starts_with(&root) {
            return Err(invalid("pool and state must be disjoint"));
        }
        crate::payload::guard_legacy_path(
            root.parent()
                .ok_or_else(|| invalid("cannot enroll filesystem root"))?,
        )?;
        // Installers with different state directories still contend on the
        // physical root. Shared parent locks reject enclosing or nested pools.
        let mut parents = Vec::new();
        for path in root.ancestors().skip(1) {
            let f = File::open(path)?;
            f.try_lock_shared()?;
            parents.push(f);
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags((FILE_FLAGS | OFlags::DIRECTORY).bits() as i32)
            .open(&root)?;
        dir.try_lock()?;
        let m = dir.metadata()?;
        check_owner(&m, uid)?;
        Ok(Self {
            root,
            configured,
            dir,
            _parents: parents,
            dev: m.dev(),
            ino: m.ino(),
            uid,
        })
    }

    fn marker(&self) -> io::Result<Location> {
        Ok(Location {
            dir: self.dir.try_clone()?,
            name: MARKER.into(),
            uid: self.uid,
        })
    }

    // The first 32 bytes always identify the pool. A different pool cannot
    // serve even reads. A missing or torn suffix can only hold new mutations.
    fn marker_matches(file: &File, pool_id: &str, generation: Option<&str>) -> io::Result<bool> {
        let meta = file.metadata()?;
        let mut bytes = [0; 32];
        file.read_exact_at(&mut bytes, 0)?;
        if meta.nlink() != 1 || bytes != pool_id.as_bytes() {
            return Err(invalid("pool already enrolled with other state"));
        }
        match generation {
            None => Ok(meta.len() == 32),
            Some(expected) if meta.len() == 64 => {
                file.read_exact_at(&mut bytes, 32)?;
                Ok(bytes == expected.as_bytes())
            }
            Some(_) => Ok(false),
        }
    }

    pub fn check_enrollment(
        &self,
        pool_id: &str,
        generation: Option<&str>,
        create: bool,
    ) -> io::Result<bool> {
        let marker = self.marker()?;
        match marker.reader() {
            Ok(file) => Self::marker_matches(&file, pool_id, generation),
            Err(e) if create && e.kind() == ErrorKind::NotFound => {
                let generation =
                    generation.ok_or_else(|| invalid("missing allocation generation"))?;
                let file = marker.create()?;
                file.write_all_at(pool_id.as_bytes(), 0)?;
                file.write_all_at(generation.as_bytes(), 32)?;
                file.sync_all()?;
                self.dir.sync_all()?;
                crate::payload::invalidate_legacy_path_cache();
                Self::marker_matches(&file, pool_id, Some(generation))
            }
            Err(e) => Err(e),
        }
    }

    pub fn record_allocation(&self, pool_id: &str, prior: &str, next: &str) -> io::Result<()> {
        let file = self.marker()?.writer()?;
        if !Self::marker_matches(&file, pool_id, Some(prior))? {
            return Err(invalid("allocation generation changed"));
        }
        file.write_all_at(next.as_bytes(), 32)?;
        file.sync_all()?;
        crate::payload::invalidate_legacy_path_cache();
        if !Self::marker_matches(&file, pool_id, Some(next))? {
            return Err(invalid("allocation generation not recorded"));
        }
        Ok(())
    }

    pub fn relative(&self, path: &Path) -> io::Result<PathBuf> {
        let p = if path.is_absolute() {
            path.strip_prefix(&self.root)
                .or_else(|_| path.strip_prefix(&self.configured))
                .map_err(|_| invalid("outside storage root"))?
        } else {
            path
        };
        if p.as_os_str().is_empty()
            || p.components()
                .any(|c| !matches!(c,Component::Normal(s) if !s.eq_ignore_ascii_case(MARKER)))
        {
            return Err(invalid("invalid storage path"));
        }
        Ok(p.components().collect())
    }

    pub fn locate(&self, path: &Path) -> io::Result<Location> {
        self.locate_guarded(path, |_| Err(ErrorKind::NotFound.into()))
    }

    pub fn locate_guarded(
        &self,
        path: &Path,
        before_mkdir: impl Fn(u64) -> io::Result<()>,
    ) -> io::Result<Location> {
        let root = fs::symlink_metadata(&self.root)?;
        if !root.is_dir() || root.dev() != self.dev || root.ino() != self.ino {
            return Err(invalid("storage mount changed"));
        }
        check_owner(&root, self.uid)?;
        let rel = self.relative(path)?;
        let mut parts = rel.iter();
        let name = parts
            .next_back()
            .ok_or_else(|| invalid("missing file name"))?
            .to_owned();
        let mut dir = self.dir.try_clone()?;
        for component in parts {
            let flags = FILE_FLAGS | OFlags::RDONLY | OFlags::DIRECTORY;
            let next = match openat(&dir, component, flags, Mode::empty()) {
                Ok(f) => f,
                Err(e) if e == rustix::io::Errno::NOENT => {
                    before_mkdir(dir.metadata()?.ino())?;
                    mkdirat(&dir, component, Mode::RWXU)?;
                    dir.sync_all()?;
                    openat(&dir, component, flags, Mode::empty())?
                }
                Err(e) => return Err(e.into()),
            };
            dir = File::from(next);
            check_owner(&dir.metadata()?, self.uid)?;
            if dir.metadata()?.dev() != self.dev {
                return Err(invalid("unsupported nested mount"));
            }
        }
        Ok(Location {
            dir,
            name,
            uid: self.uid,
        })
    }

    /// Resolve a locator once at admission, never on the hot piece path.
    /// The caller has already opened the requested file without following
    /// links. Check each directory name against that same descriptor walk.
    pub fn stored_path(&self, path: &Path, opened: &File) -> io::Result<PathBuf> {
        let rel = self.relative(path)?;
        let mut exact = PathBuf::new();
        let mut dir = self.dir.try_clone()?;
        let mut parts = rel.iter();
        let leaf = parts.next_back().ok_or_else(super::hold)?;
        for component in parts {
            let flags = FILE_FLAGS | OFlags::RDONLY | OFlags::DIRECTORY;
            let child = File::from(openat(&dir, component, flags, Mode::empty())?);
            let meta = child.metadata()?;
            check_owner(&meta, self.uid)?;
            if meta.dev() != self.dev {
                return Err(super::hold());
            }
            let name = entry_name(&dir, component, &child)?;
            let checked = File::from(openat(&dir, &name, flags, Mode::empty())?).metadata()?;
            if (checked.dev(), checked.ino()) != (meta.dev(), meta.ino()) {
                return Err(super::hold());
            }
            exact.push(name);
            dir = child;
        }
        exact.push(entry_name(&dir, leaf, opened)?);
        let checked = self.locate(&exact)?.reader()?.metadata()?;
        let original = opened.metadata()?;
        if (checked.dev(), checked.ino()) != (original.dev(), original.ino()) {
            return Err(super::hold());
        }
        if exact != rel {
            let current = self.locate(&rel)?.reader()?.metadata()?;
            if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
                return Err(super::hold());
            }
        }
        Ok(exact)
    }

    /// Missing or uninspectable occupants prevent a new write. Symlinks and
    /// mount changes are outside this first implementation's supported pool.
    pub fn inventory(&self) -> io::Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        let mut links = HashMap::new();
        for item in WalkDir::new(&self.root).follow_links(false).min_depth(1) {
            let entry = item.map_err(|_| invalid("incomplete storage inventory"))?;
            let metadata = fs::symlink_metadata(entry.path())
                .map_err(|_| invalid("unreadable storage entry"))?;
            if metadata.dev() != self.dev || (!metadata.is_file() && !metadata.is_dir()) {
                return Err(invalid("unmanaged mount or link in storage inventory"));
            }
            check_owner(&metadata, self.uid)?;
            if metadata.is_file() && !(entry.depth() == 1 && entry.file_name() == MARKER) {
                let counts = links
                    .entry(metadata.ino())
                    .or_insert((0_u64, metadata.nlink()));
                if counts.1 != metadata.nlink() {
                    return Err(invalid("storage inventory changed"));
                }
                counts.0 += 1;
                paths.push(self.relative(entry.path())?);
            }
        }
        // A legacy path outside this pool could still copy or retire a hardlink.
        // Require an explicit common ancestor covering every existing alias.
        if links.values().any(|(seen, total)| seen != total) {
            return Err(invalid("external hardlink outside managed pool"));
        }
        Ok(paths)
    }
}
