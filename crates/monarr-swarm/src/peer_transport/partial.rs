//! Private per-file receive slots. Never join legacy pieces by copying. A
//! complete slot is linked into place only after both hash checks pass.
use super::*;
use monarr_metainfo::metainfo::MetainfoFile;
use monarr_storage::payload::guard_legacy_path;

pub(super) fn slot(hash: &str, file: &MetainfoFile) -> Result<PathBuf> {
    crate::ingest::validate_safe_seed_rel_path(&file.relative_path)?;
    if file.relative_path.starts_with(".parts") {
        return Err(transport_err("Reserved path in torrent."));
    }
    let root = match file.pieces_root {
        Some(root) => hex::encode(root),
        None if file.length == 0 => "empty".to_owned(),
        None => return Err(transport_err("Missing BEP-52 root.")),
    };
    Ok(Path::new(hash)
        .join(".parts")
        .join(format!("{root}-{}.incoming", file.length)))
}

pub(super) fn optional(root: &Path, rel: &Path) -> Result<Option<File>> {
    guard_legacy_path(root.join(rel))?;
    match open_seed_nofollow(root, rel) {
        Ok(f) => Ok(Some(f)),
        Err(MonarrError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn matches(file: File, spec: &MetainfoFile, piece: u64) -> Result<bool> {
    if file.metadata()?.len() != spec.length {
        return Ok(false);
    }
    let (digest, length) =
        crate::ingest::hash_seed_descriptor(file, &spec.relative_path, Some(piece))?;
    Ok(length == spec.length && digest == spec.pieces_root.map(hex::encode).unwrap_or_default())
}

pub(super) fn local_file(root: &Path, hash: &str, file: &MetainfoFile) -> Result<File> {
    let path = slot(hash, file)?;
    if let Some(fd) = optional(root, &Path::new(hash).join(&file.relative_path))? {
        return Ok(fd);
    }
    guard_legacy_path(root.join(&path))?;
    open_seed_nofollow(root, &path)
}

// A hybrid piece ending in BEP-47 padding spans two entries. The generic
// verifier checks v1 in this case. Verify the non-padding prefix against the
// file's v2 tree as well, both before storing it and before sharing it.
pub(super) fn verify(meta: &TorrentMetainfo, index: u32, data: &[u8]) -> Result<()> {
    verify_piece_bytes(meta, index, data)?;
    if meta.files.len() == 1 {
        return Ok(());
    }
    let start = u64::from(index)
        .checked_mul(meta.piece_length)
        .ok_or_else(|| transport_err("Invalid piece offset."))?;
    let mut at = 0u64;
    for f in &meta.files {
        let next = at
            .checked_add(f.length)
            .ok_or_else(|| transport_err("Invalid file length."))?;
        if start >= at && start < next {
            if f.is_padding || !(start - at).is_multiple_of(meta.piece_length) {
                return Err(transport_err("Unaligned hybrid file."));
            }
            let len = (next - start).min(meta.piece_length) as usize;
            if len == data.len() {
                return Ok(());
            }
            if len > data.len() || data[len..].iter().any(|b| *b != 0) {
                return Err(transport_err("Invalid hybrid padding."));
            }
            let root = f
                .pieces_root
                .ok_or_else(|| transport_err("Missing BEP-52 root."))?;
            let valid = if f.length <= meta.piece_length {
                compute_single_piece_file_merkle_root(&data[..len]) == root
            } else {
                let i = ((start - at) / meta.piece_length) as usize;
                let hash = compute_piece_merkle_root(&data[..len], meta.piece_length as usize);
                meta.piece_layers.get(&root).and_then(|layer| layer.get(i)) == Some(&hash)
            };
            if !valid {
                return Err(transport_err("Invalid BEP-52 piece before padding."));
            }
            return Ok(());
        }
        at = next;
    }
    Err(transport_err("Invalid hybrid piece."))
}

pub(super) fn write_piece(
    root: &Path,
    hash: &str,
    meta: &TorrentMetainfo,
    index: u32,
    data: &[u8],
) -> Result<()> {
    // SHA-1 and v2 piece validation happens in the receiver before this write.
    let start = u64::from(index)
        .checked_mul(meta.piece_length)
        .ok_or_else(|| transport_err("Invalid piece offset."))?;
    let end = start
        .checked_add(data.len() as u64)
        .filter(|n| *n <= meta.total_size)
        .ok_or_else(|| transport_err("Invalid piece length."))?;
    let mut at = 0u64;
    for file in &meta.files {
        let next = at
            .checked_add(file.length)
            .ok_or_else(|| transport_err("Invalid file length."))?;
        let lo = at.max(start);
        let hi = next.min(end);
        if hi > lo {
            let bytes = &data[(lo - start) as usize..(hi - start) as usize];
            if file.is_padding {
                if bytes.iter().any(|b| *b != 0) {
                    return Err(transport_err("Invalid torrent padding."));
                }
            } else {
                store(root, hash, meta.piece_length, file, lo - at, bytes)?;
            }
        }
        at = next;
        if at >= end {
            return Ok(());
        }
    }
    Err(transport_err("Incomplete torrent layout."))
}

#[cfg(unix)]
fn same_inode(a: &File, b: &File) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

// Only a first claim scans other releases. Reject concurrent ownership,
// symlinks and duplicate incumbent inodes instead of picking an arbitrary one.
#[cfg(unix)]
fn existing(
    root: &Path,
    pending: &Path,
    spec: &MetainfoFile,
    piece: u64,
) -> Result<Option<PathBuf>> {
    use std::os::unix::fs::MetadataExt;
    let mut dirs = vec![PathBuf::new()];
    let mut match_path: Option<PathBuf> = None;
    let mut seen = BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        guard_legacy_path(root.join(&dir))?;
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let path = dir.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(path);
                continue;
            }
            if !kind.is_file() {
                return Err(transport_err(
                    "Cannot establish a unique legacy seed identity.",
                ));
            }
            if dir.ends_with(".parts") && path.file_name() == pending.file_name() {
                return Err(transport_err("Another release holds this pending file."));
            }
            let m = entry.metadata()?;
            if m.len() != spec.length || !seen.insert((m.dev(), m.ino())) {
                continue;
            }
            if matches(open_seed_nofollow(root, &path)?, spec, piece)? {
                if dir.ends_with(".parts") || match_path.is_some() {
                    return Err(transport_err(
                        "An existing file requires storage owner review.",
                    ));
                }
                match_path = Some(path);
            }
        }
    }
    Ok(match_path)
}

// Only the reserved pair of names may be written. A moved unrelated file,
// a published seed and a partial linked anywhere else are all read-only.
#[cfg(unix)]
pub(super) fn store(
    root: &Path,
    hash: &str,
    piece: u64,
    spec: &MetainfoFile,
    offset: u64,
    bytes: &[u8],
) -> Result<()> {
    use rustix::fs::{linkat, openat, AtFlags, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;
    let pending = slot(hash, spec)?;
    let owner = pending.with_extension("owner");
    guard_legacy_path(root.join(&pending))?;
    let target = Path::new(hash).join(&spec.relative_path);
    let unchanged = |mut file: File| -> Result<()> {
        if file.metadata()?.len() != spec.length {
            return Err(transport_err("An existing file is different."));
        }
        let mut original = vec![0; bytes.len()];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut original)?;
        if original != bytes {
            return Err(transport_err(
                "An existing file is different. Seed left in place.",
            ));
        }
        Ok(())
    };
    if let Some(file) = optional(root, &target)? {
        return unchanged(file);
    }
    let parts = pending
        .parent()
        .ok_or_else(|| transport_err("Missing parts folder."))?;
    if optional(root, &pending)?.is_none() {
        let lock = File::open(root)?;
        lock.try_lock()
            .map_err(|_| transport_err("A file reservation is in progress."))?;
        if let Some(file) = optional(root, &target)? {
            return unchanged(file);
        }
        if optional(root, &pending)?.is_none() {
            let path = ensure_safe_subdir_0700(root, parts)?;
            for e in fs::read_dir(&path)? {
                let name = e?.file_name();
                if name
                    .to_str()
                    .and_then(|v| v.strip_suffix(".part"))
                    .is_some_and(|s| s.parse::<u32>().is_ok())
                {
                    return Err(transport_err(
                        "Legacy fragments retained. A second payload cannot be allocated.",
                    ));
                }
            }
            let (dir, name) = crate::backend::seed_parent(root, &pending)?;
            if let Some(source) = existing(root, &pending, spec, piece)? {
                // Reuse a completed file elsewhere in this private seed tree.
                let (from, leaf) = crate::backend::seed_parent(root, &source)?;
                linkat(from, leaf, &dir, name, AtFlags::empty()).map_err(std::io::Error::from)?;
                dir.sync_all()?;
                return unchanged(open_seed_nofollow(root, &pending)?);
            }
            let owner_name = owner
                .file_name()
                .ok_or_else(|| transport_err("Missing slot name."))?;
            let file = match openat(
                &dir,
                owner_name,
                OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::RDWR,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(fd) => File::from(fd),
                Err(rustix::io::Errno::EXIST) => {
                    // Power loss between creating the empty owner and linking
                    // the incoming name. Never truncate a recovered file.
                    let fd = crate::backend::open_seed_at(&dir, owner_name, true)?;
                    let m = fd.metadata()?;
                    if m.nlink() != 1 || m.len() != 0 || m.mode() & 0o077 != 0 {
                        return Err(transport_err("Unexpected pre-existing owner file."));
                    }
                    fd
                }
                Err(e) => return Err(std::io::Error::from(e).into()),
            };
            file.sync_all()?;
            linkat(&dir, owner_name, &dir, name, AtFlags::empty()).map_err(std::io::Error::from)?;
            dir.sync_all()?;
        }
    }
    let Some(witness) = optional(root, &owner)? else {
        return unchanged(open_seed_nofollow(root, &pending)?);
    };
    let (dir, name) = crate::backend::seed_parent(root, &pending)?;
    let mut file = crate::backend::open_seed_at(&dir, name, true)?;
    file.try_lock()
        .map_err(|_| transport_err("A writer already holds this file."))?;
    if file.metadata()?.nlink() != 2
        || !same_inode(&file, &witness)?
        || file.metadata()?.len() > spec.length
    {
        return Err(transport_err(
            "Pending file ownership changed. Recheck the seed.",
        ));
    }
    if let Some(incumbent) = optional(root, &target)? {
        return unchanged(incumbent);
    }
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)?;
    file.sync_data()?;
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn store(_: &Path, _: &str, _: u64, _: &MetainfoFile, _: u64, _: &[u8]) -> Result<()> {
    Err(transport_err(
        "Cannot verify exclusive ownership on this platform.",
    ))
}
