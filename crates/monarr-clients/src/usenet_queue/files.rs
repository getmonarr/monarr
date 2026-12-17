//! The destination is data from an external client. A mount mapping alone
//! never authorizes importing the contents of a shared download folder.
use crate::verified_output::{changed, fingerprint_entry, hash_files, open_media};
use monarr_core::{is_media_path, MonarrError, Result, TransferFile};
use monarr_usenet::handoff::VerifiedOutput;
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use tokio_util::sync::CancellationToken;

pub(super) fn clean(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|s| !s.chars().any(char::is_control))
        && !path.components().any(|c| c == Component::ParentDir)
}

pub(super) fn mapped(path: &Path, from: &Path, to: &Path) -> Result<PathBuf> {
    if clean(path) {
        if let Ok(rel) = path.strip_prefix(from) {
            return Ok(to.join(rel));
        }
    }
    Err(MonarrError::Policy(
        "path outside configured Usenet mount".into(),
    ))
}

pub(super) struct Inventory {
    pub directory: PathBuf,
    pub fingerprint: String,
    pub local_content_sha256: Option<String>,
    pub files: Vec<TransferFile>,
    pub observed: Vec<fs::Metadata>,
}

pub(super) fn inventory(local_root: &Path, output: PathBuf, marker: &str) -> Result<Inventory> {
    let invalid = || MonarrError::Storage("missing, shared or unsafe Usenet destination".into());
    // SABnzbd can report the one completed file instead of the job directory.
    // That authorizes only the named file, never other files in its parent.
    let single = output.file_name().and_then(|n| n.to_str()) != Some(marker);
    let dir = if single {
        output.parent().ok_or_else(invalid)?.to_path_buf()
    } else {
        output.clone()
    };
    let relative = dir.strip_prefix(local_root).map_err(|_| invalid())?;
    if !clean(&output)
        || dir == local_root
        || dir.file_name().and_then(|n| n.to_str()) != Some(marker)
    {
        return Err(invalid());
    }
    let mut path = local_root.to_path_buf();
    let mut directory = fs::symlink_metadata(&path)?;
    if !directory.is_dir() {
        return Err(invalid());
    }
    for component in relative.components() {
        path.push(component);
        directory = fs::symlink_metadata(&path)?;
        if !directory.is_dir() {
            return Err(invalid());
        }
    }
    let canonical = dir.canonicalize()?;
    if canonical != local_root.canonicalize()?.join(relative) {
        return Err(invalid());
    }
    // The same file list can result from two different grants. Scope this
    // pre-receipt fingerprint to the exact target and job directory. A new
    // sibling must not invalidate an explicitly selected single file.
    let mut scope = Sha256::new();
    scope.update(b"monarr:ordinary-inventory:v2\0");
    scope.update([u8::from(single)]);
    #[cfg(unix)]
    {
        scope.update(directory.dev().to_be_bytes());
        scope.update(directory.ino().to_be_bytes());
    }
    let mut seen = 0;
    let mut stack = vec![(output, 0)];
    let mut entries = Vec::new();
    while let Some((path, depth)) = stack.pop() {
        let meta = fs::symlink_metadata(&path)?;
        let relative = path.strip_prefix(&dir).map_err(|_| invalid())?;
        if !clean(&path) || meta.is_symlink() || (single && !meta.is_file()) {
            return Err(invalid());
        }
        if meta.is_dir() {
            if depth > 24 || path.canonicalize()? != canonical.join(relative) {
                return Err(invalid());
            }
            for entry in fs::read_dir(&path)? {
                seen += 1;
                if seen > 10_000 {
                    return Err(invalid());
                }
                stack.push((entry?.path(), depth + 1));
            }
        } else if !meta.is_file() {
            return Err(invalid());
        } else if is_media_path(&path)
            && !relative.components().any(|c| {
                let name = c.as_os_str().to_string_lossy();
                name.starts_with('.') || name.to_ascii_lowercase().contains("sample")
            })
        {
            if meta.len() == 0 || path.canonicalize()? != canonical.join(relative) {
                return Err(invalid());
            }
            entries.push((path, meta, None));
        }
    }
    if entries.is_empty() {
        return Err(MonarrError::Storage(
            "no finished media, verify the external client's unpack settings".into(),
        ));
    }
    finish(dir, entries, scope)
}

fn finish(
    dir: PathBuf,
    mut entries: Vec<(PathBuf, fs::Metadata, Option<&str>)>,
    mut hash: Sha256,
) -> Result<Inventory> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut files = Vec::with_capacity(entries.len());
    let mut observed = Vec::with_capacity(entries.len());
    for (path, meta, digest) in entries {
        fingerprint_entry(&mut hash, &path, &meta, digest)?;
        // A same-inode rewrite can preserve length and mtime. Include the
        // change stamp only while ordinary output is settling. A sealed
        // proof must survive later library hardlinks and native peer replay.
        #[cfg(unix)]
        if digest.is_none() {
            hash.update(meta.ctime().to_be_bytes());
            hash.update(meta.ctime_nsec().to_be_bytes());
            hash.update(meta.nlink().to_be_bytes());
        }
        files.push(TransferFile {
            index: files.len(),
            path,
            size_bytes: meta.len(),
            verified_bytes: meta.len(),
            progress: 1.0,
            ..Default::default()
        });
        observed.push(meta);
    }
    Ok(Inventory {
        directory: dir,
        fingerprint: hex::encode(hash.finalize()),
        local_content_sha256: None,
        files,
        observed,
    })
}

/// Hash only stable ordinary jobs. Existing handles cannot tell us about
/// another episode arriving during the read, so rescan the original target.
/// For SAB's single-file form, its parent is never a directory grant.
pub(super) fn local_inventory(
    root: &Path,
    output: PathBuf,
    marker: &str,
    previous: Option<&str>,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Inventory> {
    let mut snapshot = inventory(root, output.clone(), marker)?;
    // An ordinary server supplies no content proof for an alias to an
    // unrelated file. Do not adopt it, even after two identical scans.
    #[cfg(unix)]
    if snapshot.observed.iter().any(|meta| meta.nlink() != 1) {
        return Err(MonarrError::Storage(
            "shared Usenet output, verify file ownership".into(),
        ));
    }
    if previous != Some(&snapshot.fingerprint) {
        return Ok(snapshot);
    }
    let manifest = monarr_core::TransferInfo {
        files: snapshot.files.clone(),
        save_path: snapshot.directory.clone(),
        ..Default::default()
    };
    let digest = crate::verified_output::fingerprint(&manifest, &mut cancelled)?;
    let current = inventory(root, output, marker)?;
    if cancelled() || current.fingerprint != snapshot.fingerprint {
        return Err(changed());
    }
    // Retain original metadata so the DB also checks for an intervening
    // rewrite that restores the same mtime, size and inode.
    snapshot.local_content_sha256 = Some(digest);
    Ok(snapshot)
}

/// The first poll inspects only the declared files. Hash their bytes once
/// the mount settles. Retain the identities of the handles actually hashed
/// so the database can check the entire set again before publication.
pub(super) fn verified_inventory(
    root: &Path,
    expected_hash: &str,
    output: &VerifiedOutput,
    previous: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Inventory> {
    let directory = output.directory(expected_hash)?;
    let mut entries = Vec::with_capacity(output.files.len());
    for file in &output.files {
        let relative = Path::new(&directory).join(&file.path);
        let meta = open_media(root, &relative)?.metadata()?;
        if !meta.is_file() || meta.len() != file.size {
            return Err(changed());
        }
        entries.push((root.join(&relative), meta, Some(file.sha256.as_str())));
    }
    let inventory = finish(root.join(&directory), entries, Sha256::new())?;
    if previous != Some(&inventory.fingerprint) {
        return Ok(inventory);
    }
    let paths: Vec<_> = output
        .files
        .iter()
        .map(|file| inventory.directory.join(&file.path))
        .collect();
    let entries = paths
        .iter()
        .zip(&output.files)
        .map(|(path, file)| (path.as_path(), file.size, Some(file.sha256.as_str())));
    let reads = hash_files(root, entries, || cancel.is_cancelled())?;
    let checked = paths
        .into_iter()
        .zip(reads)
        .zip(&output.files)
        .map(|((path, (meta, _)), file)| (path, meta, Some(file.sha256.as_str())))
        .collect();
    let verified = finish(inventory.directory, checked, Sha256::new())?;
    if verified.fingerprint != inventory.fingerprint {
        return Err(changed());
    }
    Ok(verified)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use monarr_core::{QueueMount, TransferInfo};
    use monarr_usenet::handoff::VerifiedMedia;

    #[test]
    fn usenet_mount_replaced_mid_hash_rejects_identical_hardlinks_for_local_and_peer() {
        for peer in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("complete");
            let other = temp.path().join("alternate");
            let original = temp.path().join("original");
            let data = vec![3; 512 * 1024 + 1];
            let output = VerifiedOutput {
                version: 1,
                info_hash: "a".repeat(40),
                generation: 1,
                files: vec![VerifiedMedia {
                    path: "clip.mkv".into(),
                    size: data.len() as u64,
                    sha256: hex::encode(Sha256::digest(&data)),
                }],
            };
            let directory = if peer {
                output.directory(&output.info_hash).unwrap()
            } else {
                "marker".into()
            };
            let dir = root.join(&directory);
            let media = dir.join("clip.mkv");
            fs::create_dir_all(&dir).unwrap();
            fs::write(&media, &data).unwrap();
            fs::create_dir_all(other.join(&directory)).unwrap();
            fs::hard_link(&media, other.join(&directory).join("clip.mkv")).unwrap();
            let mount = QueueMount::capture(&root).unwrap();
            let cancel = CancellationToken::new();
            let inspect = |previous: Option<&str>| {
                if peer {
                    verified_inventory(&root, &output.info_hash, &output, previous, &cancel)
                } else {
                    inventory(&root, dir.clone(), "marker")
                }
            };
            let first = inspect(None).unwrap();
            let proof = |inv: &Inventory| {
                crate::verified_output_fingerprint(&TransferInfo {
                    save_path: inv.directory.clone(),
                    files: inv.files.clone(),
                    ..Default::default()
                })
                .unwrap()
            };
            let initial = proof(&first);

            // The peer reads from the configured mount. A local baseline
            // reads from the exact job directory. Neither may move during
            // hashing, even if the handle and its replacement are identical.
            let anchor = if peer { &root } else { &first.directory };
            let claim = peer.then_some(output.files[0].sha256.as_str());
            let entries = [(media.as_path(), data.len() as u64, claim)];
            let mut checks = 0;
            let result = hash_files(anchor, entries, || {
                checks += 1;
                if checks == 2 {
                    // The first 256 KiB passed through the real reader.
                    fs::rename(&root, &original).unwrap();
                    fs::rename(&other, &root).unwrap();
                }
                false
            });
            assert!(checks >= 2);
            assert!(result.is_err());
            assert!(mount.verify(&dir).is_err());
            fs::rename(&root, &other).unwrap();
            fs::rename(&original, &root).unwrap();
            mount.verify(&dir).unwrap();
            let restored = inspect(Some(&first.fingerprint)).unwrap();
            assert_eq!(restored.fingerprint, first.fingerprint);
            assert_eq!(proof(&restored), initial);
            if peer {
                assert_eq!(restored.fingerprint, initial);
            }
        }
    }
}
