//! Only a completed, independently verified copy can become a consumer directory.
//! The operator owns the export root and mounts it read-only for consumers.
use super::{handoff::VerifiedOutput, normalize_with_existing_prefix, processing};
use monarr_core::{MonarrError, Result};
#[cfg(unix)]
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

fn invalid() -> MonarrError {
    MonarrError::Policy("unsafe or unavailable Usenet consumer export".into())
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    let m = path.symlink_metadata()?;
    if !path.is_absolute() || !m.is_dir() || path.canonicalize()? != path {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.mode() & 0o777 != 0o700 || m.uid() != rustix::process::geteuid().as_raw() {
            return Err(invalid());
        }
        Ok((m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    Err(invalid())
}

pub(super) fn validate_root(
    directory: &Path,
    download_dir: &Path,
    worker: Option<&Path>,
) -> Result<()> {
    identity(directory)?;
    for other in std::iter::once(download_dir).chain(worker) {
        let path = normalize_with_existing_prefix(&std::env::current_dir()?.join(other));
        if path.components().any(|c| c == Component::ParentDir)
            || directory.starts_with(&path)
            || path.starts_with(directory)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) struct Staged {
    temp: tempfile::TempDir,
    root: PathBuf,
    root_id: (u64, u64),
    temp_id: (u64, u64),
    tree: Tree,
    cancel: CancellationToken,
}

type Fingerprint = [u8; 32];

// Persist the exact set without duplicating private filenames or an entire
// expanded directory tree in every queue checkpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    root_id: (u64, u64),
    leaf_id: (u64, u64),
    leaf_stamp: Fingerprint,
    tree: Tree,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tree {
    count: usize,
    digest: Fingerprint,
}

impl Tree {
    fn from_entries(entries: &BTreeSet<Fingerprint>) -> Self {
        let mut digest = Sha256::new();
        for entry in entries {
            digest.update(entry);
        }
        Self {
            count: entries.len(),
            digest: digest.finalize().into(),
        }
    }

    #[cfg(unix)]
    fn verify(&self, path: &Path) -> Result<Fingerprint> {
        // At most 1024 files, each with at most 24 components (handoff.rs).
        if !(1..=1024 * 24).contains(&self.count) {
            return Err(invalid());
        }
        let dir = fs::open(path, dir_flags(), Mode::empty()).map_err(std::io::Error::from)?;
        let mut entries = BTreeSet::new();
        let stamp = walk(&dir, Path::new(""), 0, self.count, &mut entries)?;
        if Self::from_entries(&entries) != *self {
            return Err(invalid());
        }
        Ok(stamp)
    }

    #[cfg(not(unix))]
    fn verify(&self, _: &Path) -> Result<Fingerprint> {
        Err(invalid())
    }
}

#[cfg(unix)]
fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC
}

#[cfg(unix)]
fn fingerprint(path: &Path, stat: &fs::Stat) -> Fingerprint {
    let mut h = Sha256::new();
    h.update(path.as_os_str().as_encoded_bytes());
    h.update([0]);
    h.update(stat.st_dev.to_le_bytes());
    h.update(stat.st_ino.to_le_bytes());
    h.update(stat.st_mode.to_le_bytes());
    h.update(stat.st_size.to_le_bytes());
    h.update(stat.st_mtime.to_le_bytes());
    h.update(stat.st_mtime_nsec.to_le_bytes());
    h.update(stat.st_ctime.to_le_bytes());
    h.update(stat.st_ctime_nsec.to_le_bytes());
    h.finalize().into()
}

// Only directories are opened. Never follow a link or open an unexpected
// device, socket or FIFO when checking the export on a later history poll.
#[cfg(unix)]
fn walk(
    dir: &std::os::fd::OwnedFd,
    relative: &Path,
    depth: usize,
    limit: usize,
    entries: &mut BTreeSet<Fingerprint>,
) -> Result<Fingerprint> {
    if depth >= 24 {
        return Err(invalid());
    }
    let stamp = fingerprint(relative, &fs::fstat(dir).map_err(std::io::Error::from)?);
    for entry in fs::Dir::read_from(dir).map_err(std::io::Error::from)? {
        let entry = entry.map_err(std::io::Error::from)?;
        let name = entry.file_name().to_str().map_err(|_| invalid())?;
        if matches!(name, "." | "..") {
            continue;
        }
        if entries.len() >= limit {
            return Err(invalid());
        }
        let path = relative.join(name);
        let stat =
            fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
        let expected = fingerprint(&path, &stat);
        if !entries.insert(expected) {
            return Err(invalid());
        }
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => {}
            FileType::Directory => {
                let child = fs::openat(dir, name, dir_flags(), Mode::empty())
                    .map_err(std::io::Error::from)?;
                if walk(&child, &path, depth + 1, limit, entries)? != expected {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
    }
    if stamp != fingerprint(relative, &fs::fstat(dir).map_err(std::io::Error::from)?) {
        return Err(invalid());
    }
    Ok(stamp)
}

pub(super) fn valid_leaf(leaf: &str) -> bool {
    leaf.strip_prefix("monarr-").is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

impl Receipt {
    pub(super) fn matches(&self, root: &Path, leaf: &str) -> bool {
        if !valid_leaf(leaf) || identity(root).ok() != Some(self.root_id) {
            return false;
        }
        let path = root.join(leaf);
        identity(&path).ok() == Some(self.leaf_id)
            && self.tree.verify(&path).ok() == Some(self.leaf_stamp)
    }
}

#[cfg(unix)]
fn directory_stamp(path: &Path, relative: &Path) -> Result<Fingerprint> {
    let stat =
        fs::statat(fs::CWD, path, AtFlags::SYMLINK_NOFOLLOW).map_err(std::io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(invalid());
    }
    Ok(fingerprint(relative, &stat))
}

#[cfg(not(unix))]
fn directory_stamp(_: &Path, _: &Path) -> Result<Fingerprint> {
    Err(invalid())
}

impl Staged {
    fn unchanged(&self) -> bool {
        identity(&self.root).ok() == Some(self.root_id)
            && identity(self.temp.path()).ok() == Some(self.temp_id)
    }

    pub(super) fn commit(mut self, leaf: &str) -> Result<Receipt> {
        if !valid_leaf(leaf) || !self.unchanged() || self.cancel.is_cancelled() {
            return Err(invalid());
        }
        self.tree.verify(self.temp.path())?;
        let published = self.root.join(leaf);
        if !self.unchanged()
            || self.cancel.is_cancelled()
            || !processing::rename_exclusive(self.temp.path(), &published)?
        {
            return Err(invalid());
        }
        self.temp.disable_cleanup(true);
        processing::sync_directory(&self.root)?;
        if identity(&published)? != self.temp_id {
            return Err(invalid());
        }
        // The exclusive rename can change the leaf's ctime, so its stamp is
        // captured after publication. All child stamps predate publication.
        Ok(Receipt {
            root_id: self.root_id,
            leaf_id: self.temp_id,
            leaf_stamp: directory_stamp(&published, Path::new(""))?,
            tree: self.tree.clone(),
        })
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // TempDir cleans up by path. Never let it remove a replacement tree.
        if !self.unchanged() {
            self.temp.disable_cleanup(true);
        }
    }
}

#[cfg(unix)]
fn source(raw: &Path, relative: &str) -> Result<tokio::fs::File> {
    use rustix::fs::{open, openat};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut fd =
        open(raw, flags | OFlags::DIRECTORY, Mode::empty()).map_err(std::io::Error::from)?;
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        let mode = if parts.peek().is_some() {
            flags | OFlags::DIRECTORY
        } else {
            flags
        };
        fd = openat(&fd, part, mode, Mode::empty()).map_err(std::io::Error::from)?;
    }
    let file = std::fs::File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    Ok(tokio::fs::File::from_std(file))
}

#[cfg(not(unix))]
fn source(_: &Path, _: &str) -> Result<tokio::fs::File> {
    Err(invalid())
}

pub(super) async fn stage(
    directory: &Path,
    raw: &Path,
    output: &VerifiedOutput,
    cancel: &CancellationToken,
) -> Result<Staged> {
    if cancel.is_cancelled()
        || raw.file_name() != Some(output.directory(&output.info_hash)?.as_ref())
        || raw.canonicalize()? != raw
    {
        return Err(invalid());
    }
    validate_root(directory, raw, None)?;
    processing::check_space(directory, output.files.iter().map(|f| f.size).sum())?;
    let root_id = identity(directory)?;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let temp = builder.prefix(".export-").tempdir_in(directory)?;
    let mut staged = Staged {
        temp_id: identity(temp.path())?,
        temp,
        tree: Tree::default(),
        root: directory.to_owned(),
        root_id,
        cancel: cancel.clone(),
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(invalid()),
        result = copy_verified(staged.temp.path(), raw, output) => {
            staged.tree = result?;
            Ok(staged)
        }
    }
}

async fn copy_verified(temp: &Path, raw: &Path, output: &VerifiedOutput) -> Result<Tree> {
    let mut paths = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    let mut entries = BTreeSet::new();
    let mut buf = vec![0; 256 * 1024];
    for file in &output.files {
        // directory() validated the complete manifest, including private prefixes,
        // relative path components, media extensions, file count and total bytes.
        let name = file
            .path
            .split_once('/')
            .map_or(file.path.as_str(), |(_, name)| name);
        if !paths.insert(name.to_lowercase()) {
            return Err(invalid());
        }
        let dest = temp.join(name);
        let parent = dest.parent().ok_or_else(invalid)?;
        std::fs::create_dir_all(parent)?;
        dirs.extend(
            parent
                .ancestors()
                .take_while(|p| p.starts_with(temp))
                .map(Path::to_owned),
        );
        let mut input = source(raw, &file.path)?;
        if input.metadata().await?.len() != file.size {
            return Err(invalid());
        }
        let mut options = tokio::fs::OpenOptions::new();
        #[cfg(unix)]
        options.mode(0o600);
        let mut out = options.create_new(true).write(true).open(&dest).await?;
        let mut remaining = file.size;
        let mut hash = Sha256::new();
        while remaining > 0 {
            let n = remaining.min(buf.len() as u64) as usize;
            input.read_exact(&mut buf[..n]).await?;
            hash.update(&buf[..n]);
            out.write_all(&buf[..n]).await?;
            remaining -= n as u64;
        }
        if input.read(&mut buf[..1]).await? != 0 || hex::encode(hash.finalize()) != file.sha256 {
            return Err(invalid());
        }
        out.flush().await?;
        out.sync_all().await?;
        #[cfg(unix)]
        entries.insert(fingerprint(
            Path::new(name),
            &fs::fstat(&out).map_err(std::io::Error::from)?,
        ));
        if processing::regular(&dest).await? != file.size {
            return Err(invalid());
        }
    }
    for dir in dirs.iter().rev() {
        processing::sync_directory(dir)?;
        if dir != temp {
            let relative = dir.strip_prefix(temp).map_err(|_| invalid())?;
            entries.insert(directory_stamp(dir, relative)?);
        }
    }
    Ok(Tree::from_entries(&entries))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::handoff::VerifiedMedia;
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
    };

    const LEAF: &str = "monarr-0123456789abcdef0123456789abcdef";
    const MEDIA: &str = "verified-abcd0123456789ab/Season/episode.mkv";

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, VerifiedOutput) {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().canonicalize().unwrap();
        let export = root.join("export");
        fs::create_dir(&export).unwrap();
        fs::set_permissions(&export, fs::Permissions::from_mode(0o700)).unwrap();
        let output = VerifiedOutput {
            version: 1,
            info_hash: "a".repeat(40),
            generation: 1,
            files: vec![VerifiedMedia {
                path: MEDIA.into(),
                size: 5,
                sha256: hex::encode(Sha256::digest(b"media")),
            }],
        };
        let raw = root
            .join("download")
            .join(output.directory(&output.info_hash).unwrap());
        fs::create_dir_all(raw.join(MEDIA).parent().unwrap()).unwrap();
        fs::write(raw.join(MEDIA), b"media").unwrap();
        fs::write(raw.join("other.mkv"), b"unlisted").unwrap();
        (base, export, raw, output)
    }

    #[tokio::test]
    async fn publishes_only_detached_verified_media_and_never_replaces() {
        let (_base, export, raw, output) = fixture();
        let cancel = CancellationToken::new();
        let first = stage(&export, &raw, &output, &cancel).await.unwrap();
        assert!(!export.join(LEAF).exists());
        let receipt = first.commit(LEAF).unwrap();
        let published = export.join(LEAF);
        assert_eq!(published.read_dir().unwrap().count(), 1);
        let second = stage(&export, &raw, &output, &cancel).await.unwrap();
        assert!(second.commit(LEAF).is_err());
        assert_eq!(export.read_dir().unwrap().count(), 1);
        fs::write(raw.join(MEDIA), b"other").unwrap();
        assert!(receipt.matches(&export, LEAF));
        assert_eq!(
            fs::read(published.join("Season/episode.mkv")).unwrap(),
            b"media"
        );
    }

    #[tokio::test]
    async fn receipt_rejects_injected_entries_and_changed_media_after_restart() {
        let (_base, export, raw, output) = fixture();
        let cancel = CancellationToken::new();
        let staged = stage(&export, &raw, &output, &cancel).await.unwrap();
        fs::write(staged.temp.path().join("unexpected.mkv"), b"extra").unwrap();
        assert!(staged.commit(LEAF).is_err());
        assert!(!export.join(LEAF).exists());

        let staged = stage(&export, &raw, &output, &cancel).await.unwrap();
        let encoded = serde_json::to_vec(&staged.commit(LEAF).unwrap()).unwrap();
        let receipt: Receipt = serde_json::from_slice(&encoded).unwrap();
        let media = export.join(LEAF).join("Season/episode.mkv");
        // Publishing unrelated jobs changes root timestamps.
        fs::create_dir(export.join("another-job")).unwrap();
        assert!(receipt.matches(&export, LEAF));
        assert!(!receipt.matches(&export, "../export"));
        fs::write(&media, b"other").unwrap();
        fs::File::options()
            .write(true)
            .open(&media)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(!receipt.matches(&export, LEAF));
    }

    #[tokio::test]
    async fn receipt_rejects_redirected_or_expanded_directory() {
        let (_base, export, raw, output) = fixture();
        let cancel = CancellationToken::new();
        let receipt = stage(&export, &raw, &output, &cancel)
            .await
            .unwrap()
            .commit(LEAF)
            .unwrap();
        let dir = export.join(LEAF).join("Season");
        assert!(receipt.matches(&export, LEAF));
        fs::write(dir.join("unexpected.mkv"), b"extra").unwrap();
        assert!(!receipt.matches(&export, LEAF));

        let other = "monarr-123456789abcdef0123456789abcdef0";
        let second = stage(&export, &raw, &output, &cancel)
            .await
            .unwrap()
            .commit(other)
            .unwrap();
        assert!(second.matches(&export, other));
        let other_dir = export.join(other).join("Season");
        fs::rename(&other_dir, export.join("moved")).unwrap();
        symlink(export.join("moved"), &other_dir).unwrap();
        assert!(!second.matches(&export, other));
    }

    #[tokio::test]
    async fn rejects_tampering_redirects_and_cancellation() {
        let (_base, export, raw, output) = fixture();
        let cancel = CancellationToken::new();
        let staged = stage(&export, &raw, &output, &cancel).await.unwrap();
        cancel.cancel();
        assert!(staged.commit(LEAF).is_err());
        assert!(stage(&export, &raw, &output, &cancel).await.is_err());
        let cancel = CancellationToken::new();
        fs::write(raw.join(MEDIA), b"other").unwrap();
        assert!(stage(&export, &raw, &output, &cancel).await.is_err());
        fs::write(raw.join("other.mkv"), b"media").unwrap();
        fs::remove_file(raw.join(MEDIA)).unwrap();
        symlink(raw.join("other.mkv"), raw.join(MEDIA)).unwrap();
        assert!(stage(&export, &raw, &output, &cancel).await.is_err());
        assert_eq!(export.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn rejects_overlapping_redirected_or_writable_roots() {
        let (_base, export, raw, _) = fixture();
        let alias = raw.join("alias");
        symlink(&export, &alias).unwrap();
        assert!(validate_root(&export, &raw, None).is_ok());
        assert!(validate_root(&alias, &raw, None).is_err());
        assert!(validate_root(&export, &alias.join("future"), None).is_err());
        assert!(validate_root(&export, &raw, Some(export.parent().unwrap())).is_err());
        fs::set_permissions(&export, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(validate_root(&export, &raw, None).is_err());
        fs::set_permissions(&export, fs::Permissions::from_mode(0o770)).unwrap();
        assert!(validate_root(&export, &raw, None).is_err());
    }
}
