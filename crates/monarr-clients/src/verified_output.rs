//! The peer proof must have the same encoding when the queue observes
//! completion and when a media worker recovers it without the queue.
use monarr_core::{MonarrError, QueueMount, Result, TransferInfo};
use monarr_db::Database;
use monarr_kernel::{AdmissionKind, SharedAdmissionController};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Component, Path};
use tokio_util::sync::CancellationToken;

pub(crate) fn changed() -> MonarrError {
    MonarrError::Storage("missing, redirected or changed verified Usenet output".into())
}

// Anchor every lookup at the configured mount. A concurrent directory swap
// must not redirect a read through a symlink, or block it on a FIFO.
#[cfg(unix)]
pub(crate) fn open_media(root: &Path, relative: &Path) -> Result<fs::File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut fd = open(root, flags | OFlags::DIRECTORY, Mode::empty()).map_err(|_| changed())?;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(changed());
        };
        let next = if parts.peek().is_some() {
            flags | OFlags::DIRECTORY
        } else {
            flags
        };
        fd = openat(fd, name, next, Mode::empty()).map_err(|_| changed())?;
    }
    Ok(fd.into())
}

#[cfg(not(unix))]
pub(crate) fn open_media(root: &Path, relative: &Path) -> Result<fs::File> {
    let path = root.join(relative);
    if path.canonicalize()? != root.canonicalize()?.join(relative) {
        return Err(changed());
    }
    Ok(fs::File::open(path)?)
}

pub(crate) fn fingerprint_entry(
    hash: &mut Sha256,
    path: &Path,
    meta: &fs::Metadata,
    digest: Option<&str>,
) -> Result<()> {
    hash.update(path.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(meta.len().to_be_bytes());
    hash.update(
        meta.modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| changed())?
            .as_nanos()
            .to_be_bytes(),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hash.update(meta.dev().to_be_bytes());
        hash.update(meta.ino().to_be_bytes());
    }
    if let Some(digest) = digest {
        hash.update(digest.as_bytes());
    }
    Ok(())
}

fn hash_media(
    root: &Path,
    relative: &Path,
    size: u64,
    buf: &mut [u8],
    cancelled: &mut impl FnMut() -> bool,
) -> Result<(fs::Metadata, String)> {
    let input = open_media(root, relative)?;
    let before = input.metadata()?;
    if !before.is_file() || before.len() != size {
        return Err(changed());
    }
    let mut reader = input.take(size.checked_add(1).ok_or_else(changed)?);
    let mut sha = Sha256::new();
    loop {
        if cancelled() {
            return Err(changed());
        }
        let len = reader.read(buf)?;
        if len == 0 {
            break;
        }
        sha.update(&buf[..len]);
    }
    let after = reader.get_ref().metadata()?;
    if reader.limit() != 1 {
        return Err(changed());
    }
    same_revision(&before, &after)?;
    Ok((before, hex::encode(sha.finalize())))
}

fn same_revision(before: &fs::Metadata, after: &fs::Metadata) -> Result<()> {
    if !after.is_file() || before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(changed());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let revision = |m: &fs::Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
        if revision(before) != revision(after) {
            return Err(changed());
        }
    }
    Ok(())
}

/// Hash each entry with one shared buffer and keep its opened revision.
/// While reading the last episode an earlier episode or the entire root
/// can change. Reopen every entry and check the root before releasing a
/// proof. A pre-existing hardlink can preserve every file identity across
/// a directory swap, so checking only the individual handles is insufficient.
pub(crate) fn hash_files<'a>(
    root: &Path,
    entries: impl IntoIterator<Item = (&'a Path, u64, Option<&'a str>)>,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Vec<(fs::Metadata, String)>> {
    let mount = QueueMount::capture(root)?;
    let mut buf = vec![0; 256 * 1024];
    let mut reads = Vec::new();
    for (path, size, expected) in entries {
        if !reads.is_empty() && QueueMount::capture(root)? != mount {
            return Err(changed());
        }
        let relative = path.strip_prefix(root).map_err(|_| changed())?;
        let (meta, digest) = hash_media(root, relative, size, &mut buf, &mut cancelled)?;
        if expected.is_some_and(|expected| expected != digest) {
            return Err(changed());
        }
        reads.push((relative, meta, digest));
    }
    let mut proof = Vec::with_capacity(reads.len());
    for (relative, meta, digest) in reads {
        if cancelled() {
            return Err(changed());
        }
        same_revision(&meta, &open_media(root, relative)?.metadata()?)?;
        proof.push((meta, digest));
    }
    if cancelled() || QueueMount::capture(root)? != mount {
        return Err(changed());
    }
    Ok(proof)
}

/// Rebuild the queue's path-ordered SHA-256 proof using the declared files
/// alone. This reads all their bytes. Run it outside async and SQLite workers.
pub fn verified_output_fingerprint(info: &TransferInfo) -> Result<String> {
    fingerprint(info, || false)
}

pub(crate) fn fingerprint(info: &TransferInfo, cancelled: impl FnMut() -> bool) -> Result<String> {
    // Match the peer's VerifiedOutput bounds even in media-only builds.
    if !(1..=1024).contains(&info.files.len()) || !info.save_path.is_absolute() {
        return Err(changed());
    }
    let mut remaining = 64u64 * 1024 * 1024 * 1024;
    for (index, file) in info.files.iter().enumerate() {
        let relative = file
            .path
            .strip_prefix(&info.save_path)
            .map_err(|_| changed())?;
        if file.index != index
            || file.size_bytes == 0
            || relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            || (index > 0 && info.files[index - 1].path >= file.path)
        {
            return Err(changed());
        }
        remaining = remaining.checked_sub(file.size_bytes).ok_or_else(changed)?;
    }
    let entries = info
        .files
        .iter()
        .map(|f| (f.path.as_path(), f.size_bytes, None));
    let reads = hash_files(&info.save_path, entries, cancelled)?;
    let mut hash = Sha256::new();
    for (file, (meta, digest)) in info.files.iter().zip(reads) {
        fingerprint_entry(&mut hash, &file.path, &meta, Some(&digest))?;
    }
    Ok(hex::encode(hash.finalize()))
}

/// Peer proof and locally recorded integrity baselines use the same byte
/// encoding. Only native handoffs carry a peer assertion.
pub async fn recheck_verified_output(
    db: &Database,
    info: &TransferInfo,
    admission: Option<&SharedAdmissionController>,
) -> Result<()> {
    let Some(expected) = db.usenet_content_fingerprint(info).await? else {
        return Ok(());
    };
    // The completion lock also protects other jobs. Never queue for a
    // heavy permit while holding it. A busy job remains durably pending.
    let permit = admission
        .map(|ctrl| {
            ctrl.try_acquire(AdmissionKind::UsenetProcessing)
                .ok_or_else(|| {
                    MonarrError::Storage("Usenet verification busy, retry on the next sweep".into())
                })
        })
        .transpose()?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let manifest = info.clone();
    let actual = tokio::task::spawn_blocking(move || {
        // Cancellation signals the reader but cannot abort spawn_blocking.
        // Retain capacity until it has actually stopped.
        let _permit = permit;
        fingerprint(&manifest, || cancel.is_cancelled())
    })
    .await
    .map_err(|_| changed())??;
    // A remove/re-add or a replaced observation during a long read revokes
    // this permission, even if the payload happens to contain the same bytes.
    if actual != expected
        || !matches!(
            db.usenet_import(&info.info_hash).await?,
            monarr_db::UsenetImport::Ready(_)
        )
        || db.usenet_content_fingerprint(info).await? != Some(expected)
    {
        return Err(changed());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn usenet_pack_rechecks_earlier_member_after_later_reads() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("E01.mkv");
        let second = root.path().join("E02.mkv");
        fs::write(&first, b"good").unwrap();
        fs::write(&second, b"next").unwrap();
        let original = first.metadata().unwrap();
        let modified = original.modified().unwrap();
        let digest = hex::encode(Sha256::digest(b"good"));
        let next = hex::encode(Sha256::digest(b"next"));
        let entries = [
            (first.as_path(), 4, Some(digest.as_str())),
            (second.as_path(), 4, Some(next.as_str())),
        ];
        let replace = |bytes: &[u8]| {
            fs::write(&first, bytes).unwrap();
            let file = fs::File::options().write(true).open(&first).unwrap();
            // Some filesystems only update ctime on a clock tick. Wait for
            // an observable revision before returning to the reader.
            let stamp = |meta: &fs::Metadata| (meta.ctime(), meta.ctime_nsec());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                file.set_modified(modified).unwrap();
                if stamp(&file.metadata().unwrap()) != stamp(&original) {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        // Iteration advances only after the first complete digest. Change the
        // earlier member in place while the second member is being selected.
        let mut changed = false;
        let pending = entries.into_iter().inspect(|(path, _, _)| {
            if *path == second.as_path() {
                replace(b"evil");
                changed = true;
            }
        });
        let result = hash_files(root.path(), pending, || false);
        assert!(changed);
        let altered = first.metadata().unwrap();
        assert_eq!(altered.ino(), original.ino());
        assert_eq!(altered.len(), original.len());
        assert_eq!(altered.modified().unwrap(), modified);
        assert!(result.is_err());
        replace(b"good");
        assert_eq!(hash_files(root.path(), entries, || false).unwrap().len(), 2);
    }
}
