//! A prepared sibling is invisible to catalog readers. The caller must durably
//! store its receipt before publication and commit ownership before retirement.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreparedFile {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub original: FileIdentity,
    pub staged: FileIdentity,
    pub sha256: String,
    temporary: PathBuf,
    source_parent: (u64, u64),
    dest_parent: (u64, u64),
}

/// Transfer strategy recorded inside a durable [`PublicationReceipt`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PublicationMode {
    Hardlink,
    Copy,
    Move,
    Reflink,
    HardlinkOrCopy,
}

impl TryFrom<ImportMode> for PublicationMode {
    type Error = MonarrError;

    fn try_from(mode: ImportMode) -> Result<Self> {
        match mode {
            ImportMode::Hardlink => Ok(Self::Hardlink),
            ImportMode::Copy => Ok(Self::Copy),
            ImportMode::Move => Ok(Self::Move),
            ImportMode::Reflink => Ok(Self::Reflink),
            ImportMode::HardlinkOrCopy => Ok(Self::HardlinkOrCopy),
            ImportMode::Symlink => Err(MonarrError::Policy(
                "catalog publication requires an independent regular file or hardlink".into(),
            )),
        }
    }
}

/// Durable receipt persisted prior to filesystem placement and updated on DB commit.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicationReceipt {
    pub version: u32,
    pub prepared: PreparedFile,
    pub mode: PublicationMode,
    #[serde(default)]
    pub committed: bool,
    #[serde(default)]
    pub retire: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence_key: Option<String>,
}

/// Result of verifying or recovering an installed destination from a receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPlacement {
    pub destination: PathBuf,
    pub identity: FileIdentity,
    pub sha256: String,
    pub recovered_existing: bool,
}

fn is_lower_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn conflict(path: &Path) -> MonarrError {
    MonarrError::Storage(format!("publication conflict at '{}'", path.display()))
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent().ok_or_else(|| conflict(path))
}

fn parent_identity(path: &Path) -> Result<(u64, u64)> {
    let dir = parent(path)?;
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(conflict(dir));
    }
    let id = StorageEngine::identity_from_metadata(&meta);
    Ok((id.dev, id.ino))
}

impl FileIdentity {
    /// Publication can add or drop a link without changing the file revision.
    pub fn same_revision(&self, other: &Self) -> bool {
        self.dev == other.dev
            && self.ino == other.ino
            && self.size_bytes == other.size_bytes
            && self.modified_at == other.modified_at
    }
}

fn regular(path: &Path) -> Result<FileIdentity> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(conflict(path));
    }
    Ok(StorageEngine::identity_from_metadata(&meta))
}

/// Evidence from the open file during a single preparation. This is deliberately
/// separate from PreparedFile so a serialized receipt can never grant this shortcut.
pub struct StagedDigest {
    #[cfg(unix)]
    stamp: StageStamp,
    #[cfg(unix)]
    sha256: String,
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct StageStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl StageStamp {
    fn read(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    fn matches_path(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && *self == Self::read(&meta))
    }

    fn settled(&self, now: DateTime<Utc>) -> bool {
        // A subsequent write must move ctime, even if a writer restores mtime.
        // Decline the shortcut for new or coarse stamps and clock skew.
        let (sec, nanos) = self.changed;
        sec > 0
            && (1..1_000_000_000).contains(&nanos)
            && DateTime::from_timestamp(sec, nanos as u32)
                .is_some_and(|t| now.signed_duration_since(t) > chrono::Duration::seconds(2))
    }
}

impl StagedDigest {
    #[cfg(unix)]
    fn matches(self, prepared: &PreparedFile) -> bool {
        self.sha256 == prepared.sha256 && self.stamp.matches_path(&prepared.temporary)
    }

    #[cfg(not(unix))]
    fn matches(self, _: &PreparedFile) -> bool {
        false
    }
}

fn digest(path: &Path) -> Result<String> {
    hash_file(StorageEngine::open_source_for_read(path, true)?)
}

fn preparation_digest(path: &Path) -> Result<(String, Option<StagedDigest>)> {
    #[cfg(unix)]
    {
        let file = StorageEngine::open_source_for_read(path, true)?;
        let stamp = StageStamp::read(&file.metadata()?);
        let sha256 = hash_file(&file)?;
        if stamp != StageStamp::read(&file.metadata()?) || !stamp.matches_path(path) {
            return Err(conflict(path));
        }
        let proof = stamp.settled(Utc::now()).then(|| StagedDigest {
            stamp,
            sha256: sha256.clone(),
        });
        Ok((sha256, proof))
    }
    #[cfg(not(unix))]
    {
        Ok((digest(path)?, None))
    }
}

fn hash_file(mut file: impl Read) -> Result<String> {
    let mut hasher = Sha256::new();
    // Small reads can fetch the same storage record repeatedly on a NAS
    // that caches only metadata. Keep the full, independent pass at each
    // publication boundary, using a bounded buffer per active reader.
    let mut buf = vec![0_u8; 1024 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

fn validated(path: &Path, roots: &[PathBuf], role: &str) -> Result<ValidatedRootPath> {
    if !roots.is_empty() {
        return StorageEngine::validate_path_under_roots(path, roots, role);
    }
    // An explicitly unconfigured manual import still forbids traversal and
    // symlinks below the nearest existing real parent.
    let dir = StorageEngine::existing_ancestor(parent(path)?);
    if fs::symlink_metadata(&dir)?.file_type().is_symlink() {
        return Err(conflict(&dir));
    }
    StorageEngine::validate_path_under_roots(path, &[dir], role)
}

fn check_spelling(path: &Path, allow_exact: bool) -> Result<()> {
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| conflict(path))?;
    let folded = name.to_lowercase();
    for entry in fs::read_dir(parent(path)?)? {
        let other = entry?.file_name();
        if (!allow_exact || other != name) && other.to_string_lossy().to_lowercase() == folded {
            return Err(conflict(path));
        }
    }
    Ok(())
}

impl StorageEngine {
    pub fn catalog_source_identity(path: &Path, roots: &[PathBuf]) -> Result<FileIdentity> {
        validated(path, roots, "source")?;
        regular(path)
    }
}

impl PreparedFile {
    pub fn prepare(
        source: &Path,
        destination: &Path,
        expected: &FileIdentity,
        mode: ImportMode,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
    ) -> Result<Self> {
        Self::prepare_with_digest(
            source,
            destination,
            expected,
            mode,
            source_roots,
            dest_roots,
        )
        .map(|(prepared, _)| prepared)
    }

    /// Return an optional, single-use proof for the staged inode. Copies still
    /// need independent digests of the input and the freshly written output.
    pub fn prepare_with_digest(
        source: &Path,
        destination: &Path,
        expected: &FileIdentity,
        mode: ImportMode,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
    ) -> Result<(Self, Option<StagedDigest>)> {
        let original = StorageEngine::catalog_source_identity(source, source_roots)?;
        if !expected.same_revision(&original) || source == destination {
            return Err(conflict(source));
        }
        let source_parent = parent_identity(source)?;
        let dst = validated(destination, dest_roots, "dest")?;
        StorageEngine::create_dest_parent_under_root(&dst)?;
        let dest_parent = parent_identity(destination)?;
        check_spelling(destination, false)?;
        let dir = parent(destination)?;
        let temporary = StorageEngine::make_unique_tmp_dest(dir, destination)?;
        let copy = || StorageEngine::copy_to_new_temp_and_sync(source, &temporary, true);
        let mut guard = match mode {
            ImportMode::Hardlink | ImportMode::HardlinkOrCopy | ImportMode::Move => {
                match fs::hard_link(source, &temporary) {
                    Ok(()) => TempFileGuard::new(temporary.clone()),
                    Err(e) if mode == ImportMode::Hardlink => return Err(e.into()),
                    Err(_) => copy()?,
                }
            }
            ImportMode::Copy => copy()?,
            ImportMode::Reflink => {
                StorageEngine::reflink_to_new_temp_and_sync(source, destination, &temporary, true)?
            }
            ImportMode::Symlink => {
                return Err(MonarrError::Policy(
                    "catalog publication requires an independent regular file or hardlink".into(),
                ))
            }
        };
        let staged = regular(&temporary)?;
        let (sha256, mut proof) = preparation_digest(source)?;
        if !original.same_revision(&staged) {
            let (copied, copy_proof) = preparation_digest(&temporary)?;
            if copied != sha256 {
                return Err(conflict(&temporary));
            }
            proof = copy_proof;
        }
        let receipt = Self {
            source: source.to_owned(),
            destination: destination.to_owned(),
            original,
            staged,
            sha256,
            temporary,
            source_parent,
            dest_parent,
        };
        receipt.validate(source_roots, dest_roots)?;
        receipt.check_source()?;
        receipt.check(&receipt.temporary)?;
        StorageEngine::sync_existing_temp_file(&receipt.temporary)?;
        StorageEngine::sync_parent_dir(dir)?;
        guard.disarm();
        Ok((receipt, proof))
    }

    pub fn validate(&self, source_roots: &[PathBuf], dest_roots: &[PathBuf]) -> Result<()> {
        validated(&self.source, source_roots, "source")?;
        validated(&self.destination, dest_roots, "dest")?;
        if parent_identity(&self.source)? != self.source_parent
            || parent_identity(&self.destination)? != self.dest_parent
            || self.temporary.parent() != self.destination.parent()
            || self.temporary == self.destination
            || self.source == self.destination
        {
            return Err(conflict(&self.destination));
        }
        Ok(())
    }

    /// Returns the staged temporary path associated with this preparation.
    #[must_use]
    pub fn temporary_path(&self) -> &Path {
        &self.temporary
    }

    /// Constructs a durable serializable [`PublicationReceipt`] before placement.
    #[must_use]
    pub fn to_receipt(
        &self,
        mode: PublicationMode,
        owner_id: Option<String>,
        revision_token: Option<String>,
        occurrence_key: Option<String>,
    ) -> PublicationReceipt {
        PublicationReceipt {
            version: 1,
            prepared: self.clone(),
            mode,
            committed: false,
            retire: false,
            owner_id,
            revision_token,
            occurrence_key,
        }
    }

    /// Reconstructs and validates a [`PreparedFile`] from a persisted [`PublicationReceipt`].
    pub fn from_receipt(
        receipt: &PublicationReceipt,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
    ) -> Result<Self> {
        receipt.validate_paths(source_roots, dest_roots)?;
        Ok(receipt.prepared.clone())
    }

    pub fn check_source(&self) -> Result<()> {
        // The final catalog check runs after hashing the installed file. A
        // replacement directory can present hardlinks to the exact old inodes.
        if !regular(&self.source)?.same_revision(&self.original)
            || parent_identity(&self.source)? != self.source_parent
        {
            return Err(conflict(&self.source));
        }
        Ok(())
    }

    fn check(&self, path: &Path) -> Result<FileIdentity> {
        let actual = regular(path)?;
        if !actual.same_revision(&self.staged) || parent_identity(path)? != self.dest_parent {
            return Err(conflict(path));
        }
        Ok(actual)
    }

    pub fn installed(&self) -> Result<FileIdentity> {
        self.check(&self.destination)
    }

    /// An interrupted same-device rename owns one additional link until
    /// the committed original can be removed.
    pub fn owns_link(&self) -> bool {
        self.original.same_revision(&self.staged)
            && self.check_source().is_ok()
            && (self.check(&self.temporary).is_ok() || self.installed().is_ok())
    }

    pub fn verify_bytes(&self) -> Result<()> {
        self.installed()?;
        if digest(&self.destination)? != self.sha256 {
            return Err(conflict(&self.destination));
        }
        self.installed()?;
        Ok(())
    }

    fn unlink_dest_staged(&self, path: &Path, dest_roots: &[PathBuf]) -> Result<bool> {
        if (path != self.temporary && path != self.destination)
            || path == self.source
            || self.temporary == self.destination
            || self.source == self.destination
            || self.temporary.parent() != self.destination.parent()
        {
            return Err(conflict(path));
        }
        let root = validated(path, dest_roots, "dest")?;
        #[cfg(unix)]
        {
            use rustix::fs::{fstat, unlinkat, AtFlags, FileType};
            use rustix::io::Errno;
            let Some((fd, leaf, actual, file_type)) =
                StorageEngine::open_parent_dirfd_under_root_inner(&root.matched_root, path, false)?
            else {
                return Ok(false);
            };
            let directory =
                StorageEngine::identity_from_stat(&fstat(&fd).map_err(std::io::Error::from)?);
            if (directory.dev, directory.ino) != self.dest_parent
                || file_type != FileType::RegularFile
                || !actual.same_revision(&self.staged)
            {
                return Err(conflict(path));
            }
            match unlinkat(&fd, &leaf, AtFlags::empty()) {
                Ok(()) => Ok(true),
                Err(Errno::NOENT) => Ok(false),
                Err(e) => Err(std::io::Error::from(e).into()),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = root;
            match fs::symlink_metadata(path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(conflict(path));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.into()),
            }
            self.check(path)?;
            match fs::remove_file(path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            }
        }
    }

    /// Dropping the preparation is safe only before persisting a receipt.
    pub fn discard_uncommitted(&self) -> Result<()> {
        self.discard_uncommitted_under_roots(&[])
    }

    /// Dropping the preparation is safe only before persisting a receipt,
    /// confining the unlink to validated `dest_roots` and pinned parent identity.
    pub fn discard_uncommitted_under_roots(&self, dest_roots: &[PathBuf]) -> Result<()> {
        self.unlink_dest_staged(&self.temporary, dest_roots)?;
        Ok(())
    }

    /// Roll back an uncommitted publication's staged temporary and any
    /// un-committed destination link owned by this receipt.
    pub fn rollback_uncommitted(&self, dest_roots: &[PathBuf]) -> Result<()> {
        self.unlink_dest_staged(&self.temporary, dest_roots)?;
        self.unlink_dest_staged(&self.destination, dest_roots)?;
        Ok(())
    }

    /// Replaying an interrupted operation requires the exact inode originally
    /// staged for this name. Equal content from a competing writer is insufficient.
    pub fn publish(&self, source_roots: &[PathBuf], dest_roots: &[PathBuf]) -> Result<()> {
        self.publish_checked(source_roots, dest_roots, || Ok(()))
    }

    /// Check an external owner's authority on the blocking thread, after
    /// preparation and before installing or adopting the destination. A refusal
    /// leaves the staged file untouched.
    pub fn publish_checked(
        &self,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.install_checked(source_roots, dest_roots, None, authorize)?;
        self.verify_bytes()?;
        self.finish_install()
    }

    /// Capture the required post-install digest through the database's bounded
    /// verifier. The returned revision is for the immediately following commit.
    /// Neither a staged proof nor a saved receipt can replace that read.
    pub async fn publish_video_checked(
        &self,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
        proof: Option<StagedDigest>,
        authorize: impl FnOnce() -> Result<()> + Send + 'static,
        db: &Database,
        file: &monarr_db::MediaFileEntry,
    ) -> Result<monarr_db::MediaRevision> {
        if file.path != self.destination
            || (file.dev, file.ino, file.size_bytes)
                != (self.staged.dev, self.staged.ino, self.staged.size_bytes)
        {
            return Err(conflict(&self.destination));
        }
        let prepared = self.clone();
        let src = source_roots.to_vec();
        let dst = dest_roots.to_vec();
        let installed = tokio::task::spawn_blocking(move || {
            prepared.install_checked(&src, &dst, proof, authorize)?;
            prepared.installed()?;
            Ok::<_, MonarrError>(prepared)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let revision = db.capture_file_revision(file).await?;
        if revision.sha256() != self.sha256 {
            return Err(conflict(&self.destination));
        }
        tokio::task::spawn_blocking(move || {
            installed.installed()?;
            installed.finish_install()
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
        Ok(revision)
    }

    fn install_checked(
        &self,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
        proof: Option<StagedDigest>,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.validate(source_roots, dest_roots)?;
        self.check_source()?;
        check_spelling(&self.destination, true)?;
        // Enforce ownership BEFORE inspecting or adopting an already-placed destination.
        authorize()?;
        if !self.destination.try_exists()? {
            self.check(&self.temporary)?;
            if !proof.is_some_and(|p| p.matches(self)) && digest(&self.temporary)? != self.sha256 {
                return Err(conflict(&self.temporary));
            }
            self.install_temporary_to_destination(dest_roots)?;
        }
        Ok(())
    }

    fn finish_install(&self) -> Result<()> {
        self.check_source()?;
        check_spelling(&self.destination, true)?;
        StorageEngine::sync_parent_dir(parent(&self.destination)?)?;
        Ok(())
    }

    fn install_temporary_to_destination(&self, dest_roots: &[PathBuf]) -> Result<()> {
        #[cfg(unix)]
        {
            use rustix::fs::{linkat, unlinkat, AtFlags};
            let root = validated(&self.temporary, dest_roots, "dest")?;
            let (fd, leaf, actual) =
                StorageEngine::open_parent_dirfd_under_root(&root.matched_root, &self.temporary)?
                    .ok_or_else(|| conflict(&self.temporary))?;
            let directory = StorageEngine::identity_from_stat(
                &rustix::fs::fstat(&fd).map_err(std::io::Error::from)?,
            );
            if (directory.dev, directory.ino) != self.dest_parent
                || !actual.same_revision(&self.staged)
            {
                return Err(conflict(&self.temporary));
            }
            let name = self
                .destination
                .file_name()
                .ok_or_else(|| conflict(&self.destination))?;
            #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
            let renamed = {
                use rustix::fs::{renameat_with, RenameFlags};
                use rustix::io::Errno;
                match renameat_with(&fd, &leaf, &fd, name, RenameFlags::NOREPLACE) {
                    Ok(()) => true,
                    Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS) => false,
                    Err(e) => return Err(std::io::Error::from(e).into()),
                }
            };
            #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
            let renamed = false;
            if !renamed {
                linkat(&fd, &leaf, &fd, name, AtFlags::empty()).map_err(std::io::Error::from)?;
                self.installed()?;
                self.check(&self.temporary)?;
                unlinkat(&fd, &leaf, AtFlags::empty()).map_err(std::io::Error::from)?;
            }
        }
        #[cfg(not(unix))]
        StorageEngine::publish_exclusive(&self.temporary, &self.destination)?;
        Ok(())
    }

    /// Verify an already-placed destination or recover placement from `temporary`
    /// after an interruption without re-downloading.
    pub fn verify_placed_or_recover(
        &self,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<VerifiedPlacement> {
        if !is_lower_sha256_hex(&self.sha256) || self.staged.size_bytes == 0 {
            return Err(conflict(&self.destination));
        }
        validated(&self.destination, dest_roots, "dest")?;
        if parent_identity(&self.destination)? != self.dest_parent
            || self.temporary.parent() != self.destination.parent()
            || self.temporary == self.destination
            || self.source == self.destination
        {
            return Err(conflict(&self.destination));
        }
        check_spelling(&self.destination, true)?;
        authorize()?;

        if self.destination.try_exists()? {
            self.verify_bytes()?;
            let identity = self.installed()?;
            // Clean up a leftover temporary clone only if it belongs to this same staging inode.
            if self.temporary.try_exists()? {
                let _ = self.unlink_dest_staged(&self.temporary, dest_roots);
            }
            return Ok(VerifiedPlacement {
                destination: self.destination.clone(),
                identity,
                sha256: self.sha256.clone(),
                recovered_existing: true,
            });
        }

        if self.temporary.try_exists()? {
            self.check(&self.temporary)?;
            if digest(&self.temporary)? != self.sha256 {
                return Err(conflict(&self.temporary));
            }
            self.install_temporary_to_destination(dest_roots)?;
            self.verify_bytes()?;
            let identity = self.installed()?;
            StorageEngine::sync_parent_dir(parent(&self.destination)?)?;
            return Ok(VerifiedPlacement {
                destination: self.destination.clone(),
                identity,
                sha256: self.sha256.clone(),
                recovered_existing: true,
            });
        }

        // Neither destination nor temporary exists; fall back only if original source is intact.
        validated(&self.source, source_roots, "source")?;
        self.check_source()?;
        if digest(&self.source)? != self.sha256 {
            return Err(conflict(&self.source));
        }
        Err(MonarrError::NotFound(format!(
            "staged destination '{}' missing; source remains intact for re-stage",
            self.destination.display()
        )))
    }

    /// Only after the catalog owner has switched. A missing original means a
    /// prior cleanup finished. A different occupant always requires review.
    pub fn retire_original(&self, source_roots: &[PathBuf], dest_roots: &[PathBuf]) -> Result<()> {
        self.validate(source_roots, dest_roots)?;
        self.verify_bytes()?;
        if !self.source.try_exists()? {
            return Ok(());
        }
        self.check_source()?;
        if digest(&self.source)? != self.sha256 {
            return Err(conflict(&self.source));
        }
        #[cfg(unix)]
        {
            let root = validated(&self.source, source_roots, "source")?;
            let (fd, leaf, actual) =
                StorageEngine::open_parent_dirfd_under_root(&root.matched_root, &self.source)?
                    .ok_or_else(|| conflict(&self.source))?;
            let directory = StorageEngine::identity_from_stat(
                &rustix::fs::fstat(&fd).map_err(std::io::Error::from)?,
            );
            if (directory.dev, directory.ino) != self.source_parent
                || !actual.same_revision(&self.original)
            {
                return Err(conflict(&self.source));
            }
            self.installed()?;
            rustix::fs::unlinkat(&fd, &leaf, rustix::fs::AtFlags::empty())
                .map_err(std::io::Error::from)?;
            StorageEngine::sync_parent_dir(parent(&self.source)?)
        }
        #[cfg(not(unix))]
        Err(MonarrError::Storage(
            "identity-bound retirement unavailable".into(),
        ))
    }
}

impl PublicationReceipt {
    /// Marks this receipt as DB-committed with original retirement pending/done.
    pub fn mark_committed(&mut self) {
        self.committed = true;
        self.retire = true;
    }

    /// Validates receipt structure and root safety; allows retired sources when committed.
    pub fn validate_paths(&self, source_roots: &[PathBuf], dest_roots: &[PathBuf]) -> Result<()> {
        if self.version != 1
            || !is_lower_sha256_hex(&self.prepared.sha256)
            || self.prepared.staged.size_bytes == 0
        {
            return Err(conflict(&self.prepared.destination));
        }
        validated(&self.prepared.destination, dest_roots, "dest")?;
        if self.committed {
            validated(&self.prepared.source, source_roots, "source")?;
            if self.prepared.temporary.parent() != self.prepared.destination.parent()
                || self.prepared.temporary == self.prepared.destination
                || self.prepared.source == self.prepared.destination
            {
                return Err(conflict(&self.prepared.destination));
            }
            Ok(())
        } else {
            self.prepared.validate(source_roots, dest_roots)
        }
    }

    /// Verifies placed destination or recovers interrupted staging without re-downloading.
    pub fn recover_placed(
        &self,
        source_roots: &[PathBuf],
        dest_roots: &[PathBuf],
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<VerifiedPlacement> {
        self.validate_paths(source_roots, dest_roots)?;
        self.prepared
            .verify_placed_or_recover(source_roots, dest_roots, authorize)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn publication_digest_covers_short_tail_after_multiple_buffers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("sample");
        let mut bytes = vec![0x5a; 2 * 1024 * 1024];
        bytes.extend_from_slice(b"final partial block");
        fs::write(&path, &bytes)?;
        assert_eq!(digest(&path)?, hex::encode(Sha256::digest(&bytes)));
        Ok(())
    }

    #[tokio::test]
    async fn video_checks_authority_and_installed_bytes_even_with_preparation_proof() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("input.mkv");
        let dst = tmp.path().join("movie.mkv");
        fs::write(&src, b"original")?;
        let id = StorageEngine::inspect_file(&src)?;
        let (staged, _) =
            PreparedFile::prepare_with_digest(&src, &dst, &id, ImportMode::Hardlink, &[], &[])?;
        let db = Database::open_in_memory()?;
        let file = monarr_db::MediaFileEntry::discovered("movie", dst.clone(), &src.metadata()?);
        let proof = || -> Result<StagedDigest> {
            Ok(StagedDigest {
                stamp: StageStamp::read(&staged.temporary.metadata()?),
                sha256: staged.sha256.clone(),
            })
        };
        let stamp = proof()?.stamp;
        let (sec, nanos) = stamp.changed;
        let changed = DateTime::from_timestamp(sec, nanos as u32).unwrap();
        assert!(!stamp.settled(changed + chrono::Duration::seconds(2)));
        assert_eq!(
            stamp.settled(changed + chrono::Duration::seconds(3)),
            nanos > 0
        );
        assert!(matches!(
            staged
                .publish_video_checked(
                    &[],
                    &[],
                    Some(proof()?),
                    || Err(MonarrError::Policy("lease lost".into())),
                    &db,
                    &file
                )
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!dst.exists());

        let modified = src.metadata()?.modified()?;
        fs::write(&src, b"tampered")?;
        File::options()
            .write(true)
            .open(&src)?
            .set_modified(modified)?;
        // Restart cannot use the transient proof. Restored mtime is insufficient
        // to authorize installation from a tampered temporary.
        let restored = PreparedFile::from_receipt(
            &staged.to_receipt(PublicationMode::Hardlink, None, None, None),
            &[],
            &[],
        )?;
        assert!(restored
            .publish_video_checked(&[], &[], None, || Ok(()), &db, &file)
            .await
            .is_err());
        assert!(!dst.exists());

        // Simulate an undetectable pre-install metadata collision. The destination
        // must still be hashed independently and no revision may be returned.
        assert!(proof()?.matches(&staged));
        assert!(staged
            .publish_video_checked(&[], &[], Some(proof()?), || Ok(()), &db, &file)
            .await
            .is_err());
        assert_eq!(fs::read(&dst)?, b"tampered");
        fs::write(&src, b"original")?;
        File::options()
            .write(true)
            .open(&src)?
            .set_modified(modified)?;
        let revision = restored
            .publish_video_checked(&[], &[], None, || Ok(()), &db, &file)
            .await?;
        assert_eq!(revision.sha256(), staged.sha256);
        Ok(())
    }

    #[test]
    fn publication_holds_missing_roots_aliases_competing_writers_and_directory_swaps() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source.mkv");
        let mount = dir.path().join("mount");
        let dst = mount.join("library/new.mkv");
        let roots = std::slice::from_ref(&mount);
        fs::write(&src, b"original")?;
        let seed = dir.path().join("seed.mkv");
        fs::hard_link(&src, &seed)?;
        let id = StorageEngine::inspect_file(&src)?;
        let prepare = || PreparedFile::prepare(&src, &dst, &id, ImportMode::Hardlink, &[], roots);
        assert!(prepare().is_err());
        assert!(!mount.exists());
        fs::create_dir_all(parent(&dst)?)?;
        fs::hard_link(&src, &dst)?;
        assert!(prepare().is_err());
        fs::remove_file(&dst)?;
        let alias = dst.with_file_name("NEW.mkv");
        fs::write(&alias, b"alias")?;
        assert!(prepare().is_err());
        assert_eq!(fs::read(&alias)?, b"alias");
        fs::remove_file(alias)?;
        let staged = prepare()?;
        let moved = mount.join("away");
        fs::rename(parent(&dst)?, &moved)?;
        fs::create_dir(parent(&dst)?)?;
        assert!(staged.publish(&[], roots).is_err());
        assert!(!dst.exists());
        fs::remove_dir(parent(&dst)?)?;
        fs::rename(moved, parent(&dst)?)?;
        fs::write(&dst, b"original")?;
        assert!(staged.publish(&[], roots).is_err());
        assert_ne!(StorageEngine::inspect_file(&dst)?.ino, id.ino);
        fs::remove_file(&dst)?;
        assert!(matches!(
            staged.publish_checked(&[], roots, || Err(MonarrError::Policy("lease lost".into()))),
            Err(MonarrError::Policy(_))
        ));
        assert!(!dst.exists());
        assert!(staged.temporary.exists());
        staged.publish(&[], roots)?;
        staged.publish(&[], roots)?;
        staged.retire_original(&[], roots)?;
        staged.retire_original(&[], roots)?;
        assert_eq!(fs::read(&seed)?, b"original");
        assert_eq!(StorageEngine::inspect_file(&seed)?.nlink, 2);
        assert_eq!(StorageEngine::inspect_file(&dst)?.ino, id.ino);
        Ok(())
    }

    #[test]
    fn publication_cross_device_preserves_original_until_commit() -> Result<()> {
        let source_root = tempfile::tempdir()?;
        let dest_root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
        let src = source_root.path().join("source.mkv");
        let dst = dest_root.path().join("library/movie.mkv");
        fs::write(&src, b"cross mount")?;
        let id = StorageEngine::inspect_file(&src)?;
        let same = StorageEngine::same_filesystem(&src, &dst)?;
        let mode = if same {
            ImportMode::Copy
        } else {
            ImportMode::Move
        };
        let staged = PreparedFile::prepare(&src, &dst, &id, mode, &[], &[])?;
        eprintln!("publication devices {} -> {}", id.dev, staged.staged.dev);
        assert_eq!(id.dev == staged.staged.dev, same);
        assert_ne!((id.dev, id.ino), (staged.staged.dev, staged.staged.ino));
        assert!(!dst.exists());
        staged.publish(&[], &[])?;
        assert_eq!(fs::read(&dst)?, fs::read(&src)?);
        let held = src.with_extension("held");
        fs::rename(&src, &held)?;
        fs::write(&src, b"competitor!")?;
        assert!(staged.retire_original(&[], &[]).is_err());
        assert_eq!(fs::read(&src)?, b"competitor!");
        fs::remove_file(&src)?;
        fs::rename(&held, &src)?;
        staged.retire_original(&[], &[])?;
        assert!(!src.exists());
        staged.verify_bytes()?;
        Ok(())
    }

    #[test]
    fn publication_rollback_uncommitted_refuses_swapped_parent_symlink_and_substituted_target_while_cleaning_owned(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source.epub");
        let mount = dir.path().join("mount");
        let dst = mount.join("library/book.epub");
        let roots = std::slice::from_ref(&mount);
        fs::write(&src, b"original-epub")?;
        let seed = dir.path().join("seed.epub");
        fs::hard_link(&src, &seed)?;
        let id = StorageEngine::inspect_file(&src)?;
        fs::create_dir_all(parent(&dst)?)?;

        let staged = PreparedFile::prepare(&src, &dst, &id, ImportMode::Hardlink, &[], roots)?;

        // Swapped parent directory must be rejected without touching the replacement directory.
        let away = mount.join("away");
        fs::rename(parent(&dst)?, &away)?;
        fs::create_dir(parent(&dst)?)?;
        let swapped_name = parent(&dst)?.join(staged.temporary.file_name().unwrap());
        fs::write(&swapped_name, b"operator-swapped-dir-file")?;
        assert!(staged.rollback_uncommitted(roots).is_err());
        assert_eq!(fs::read(&swapped_name)?, b"operator-swapped-dir-file");
        fs::remove_file(&swapped_name)?;
        fs::remove_dir(parent(&dst)?)?;
        fs::rename(&away, parent(&dst)?)?;

        // Symlink at destination must be rejected and preserved.
        std::os::unix::fs::symlink(&seed, &dst)?;
        assert!(staged.rollback_uncommitted(roots).is_err());
        assert!(fs::symlink_metadata(&dst)?.file_type().is_symlink());
        fs::remove_file(&dst)?;

        // Substituted file at destination must not be deleted.
        fs::write(&dst, b"operator-edit")?;
        assert!(staged.rollback_uncommitted(roots).is_err());
        assert_eq!(fs::read(&dst)?, b"operator-edit");
        fs::remove_file(&dst)?;

        // Owned installed destination is cleaned up while preserving original and seed.
        let staged2 = PreparedFile::prepare(&src, &dst, &id, ImportMode::Hardlink, &[], roots)?;
        staged2.publish(&[], roots)?;
        assert!(dst.exists());
        staged2.rollback_uncommitted(roots)?;
        assert!(!dst.exists());
        assert!(!staged2.temporary.exists());
        assert_eq!(fs::read(&src)?, b"original-epub");
        assert_eq!(fs::read(&seed)?, b"original-epub");
        assert_eq!(StorageEngine::inspect_file(&src)?.nlink, 2);
        Ok(())
    }

    #[test]
    fn publication_rejects_expired_claim_on_placed_file_altered_bytes_and_recovers_from_receipt(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source.mp4");
        let mount = dir.path().join("library");
        let dst = mount.join("Channel/video.mp4");
        let roots = std::slice::from_ref(&mount);
        fs::write(&src, b"original-video-bytes-01")?;
        fs::create_dir_all(parent(&dst)?)?;
        let id = StorageEngine::inspect_file(&src)?;

        let staged = PreparedFile::prepare(&src, &dst, &id, ImportMode::Copy, &[], roots)?;
        let mut receipt = staged.to_receipt(
            PublicationMode::Copy,
            Some("yt-owner".into()),
            Some(staged.sha256.clone()),
            Some("occ:pl-1:vid-1".into()),
        );
        let reloaded = PreparedFile::from_receipt(&receipt, &[], roots)?;
        assert_eq!(reloaded, staged);

        // Simulate crash immediately after placement (destination exists, temporary gone).
        staged.publish(&[], roots)?;
        assert!(dst.exists());

        // Expired/revoked claim MUST be rejected even though destination already exists.
        let expired_err = staged
            .publish_checked(&[], roots, || {
                Err(MonarrError::Policy("expired lease".into()))
            })
            .unwrap_err();
        assert!(matches!(expired_err, MonarrError::Policy(_)));

        // Valid claim recovers placed destination from persisted receipt without re-downloading.
        let verified = receipt.recover_placed(&[], roots, || Ok(()))?;
        assert!(verified.recovered_existing);
        assert_eq!(verified.sha256, staged.sha256);

        // Alter destination bytes in place with identical length & restored mtime -> fail closed!
        let orig_meta = fs::symlink_metadata(&dst)?;
        fs::write(&dst, b"tampered-video-bytes-01")?;
        let times = fs::FileTimes::new().set_modified(orig_meta.modified()?);
        fs::File::options()
            .write(true)
            .open(&dst)?
            .set_times(times)?;
        assert!(receipt.recover_placed(&[], roots, || Ok(())).is_err());
        assert!(staged.publish_checked(&[], roots, || Ok(())).is_err());

        // Restore authentic bytes and verify double-reopen retirement idempotency.
        fs::write(&dst, b"original-video-bytes-01")?;
        fs::File::options()
            .write(true)
            .open(&dst)?
            .set_times(fs::FileTimes::new().set_modified(orig_meta.modified()?))?;
        receipt.mark_committed();
        receipt.prepared.retire_original(&[], roots)?;
        assert!(!src.exists());
        // Second reopen retire remains idempotent and still verifies destination bytes.
        receipt.prepared.retire_original(&[], roots)?;
        Ok(())
    }
}
