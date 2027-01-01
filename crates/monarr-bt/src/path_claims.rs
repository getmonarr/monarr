//! A pack and an episode can own the same directory entry. Renaming or
//! unlinking that entry would silently unseed the other job after a restart.
//! Distinct hard links, however, can safely be renamed independently.
use super::*;

// Disk writes can arrive after a recheck, or from jobs persisted by builds
// predating admission checks. Keep only the overlapping names on the write
// path. Ordinary peer reads never consult this table.
#[derive(Debug, Default)]
pub(crate) struct SharedPaths(std::sync::RwLock<HashMap<PathBuf, HashSet<[u8; 20]>>>);

pub(crate) type Claims = Vec<(PathBuf, PathBuf, [u8; 20])>;

impl SharedPaths {
    pub(crate) fn contains(&self, path: &Path) -> bool {
        self.0.read().map_or(true, |index| index.contains_key(path))
    }

    pub(crate) fn register(&self, hash: [u8; 20], claims: Claims) {
        if claims.is_empty() {
            return;
        }
        let mut index = self.0.write().unwrap_or_else(|e| e.into_inner());
        for (incoming, existing, owner) in claims {
            for path in [incoming, existing] {
                index.entry(path).or_default().extend([hash, owner]);
            }
        }
    }

    pub(crate) fn detach(&self, hash: [u8; 20]) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, owners| !owners.remove(&hash) || owners.len() > 1);
    }

    pub(super) fn restore(&self, entries: &HashMap<String, Arc<TorrentRuntimeEntry>>) {
        if entries.len() < 2 {
            return;
        }
        let mut directories = HashMap::new();
        let mut by_slot = HashMap::<Slot, Vec<_>>::new();
        let mut index = self.0.write().unwrap_or_else(|e| e.into_inner());
        for entry in entries.values() {
            let hash = entry.metainfo_arc().info_hash_v1;
            for file in entry
                .piece_map_arc()
                .files
                .iter()
                .filter(|file| !file.is_padding)
            {
                match slot(&file.path, &mut directories) {
                    Ok(key) => by_slot
                        .entry(key)
                        .or_default()
                        .push((file.path.clone(), hash)),
                    Err(_) => {
                        // An offline or ambiguous path must not disable unrelated seeds.
                        index.entry(file.path.clone()).or_default().insert(hash);
                    }
                }
            }
        }
        for group in by_slot.values().filter(|group| group.len() > 1) {
            for (path, _) in group {
                index
                    .entry(path.clone())
                    .or_default()
                    .extend(group.iter().map(|(_, hash)| *hash));
            }
        }
    }
}

impl NativeBtEngine {
    // The path_changes writer spans this snapshot and the final mutation.
    // Keep paused transfers in the snapshot and release entries before I/O.
    async fn other_maps(&self, key: &str) -> Vec<Arc<PieceMap>> {
        self.entries
            .read()
            .await
            .iter()
            .filter(|(hash, _)| hash.as_str() != key)
            .map(|(_, entry)| entry.piece_map_arc())
            .collect()
    }

    pub(super) async fn preflight_moves(
        &self,
        key: &str,
        old_root: &Path,
        new_root: &Path,
        pairs: &[(PathBuf, PathBuf)],
    ) -> Result<()> {
        let others = self.other_maps(key).await;
        let old_root = old_root.to_owned();
        let new_root = new_root.to_owned();
        let pairs = pairs.to_vec();
        tokio::task::spawn_blocking(move || {
            check_relocation(&old_root, &new_root, &pairs)?;
            require_exclusive(
                &others,
                pairs
                    .iter()
                    .filter(|(src, dst)| src != dst)
                    .flat_map(|(src, dst)| [src.as_path(), dst.as_path()]),
            )
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?
    }

    pub(super) async fn preflight_removal(&self, key: &str) -> Result<()> {
        let owner = self
            .entries
            .read()
            .await
            .get(key)
            .map(|entry| entry.piece_map_arc())
            .ok_or_else(|| MonarrError::NotFound(format!("torrent '{key}' not found")))?;
        let others = self.other_maps(key).await;
        tokio::task::spawn_blocking(move || {
            for file in &owner.files {
                guard_legacy_path(&file.path)?;
            }
            require_exclusive(&others, owner.files.iter().map(|file| file.path.as_path()))
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?
    }
}

impl SwarmCoordinator {
    // Must run under the path_changes writer, before allocating files or
    // publishing the new map. A paused or still-queued job also owns its names.
    pub(crate) async fn verify_shared_admission(
        &self,
        incoming: Arc<PieceMap>,
        admission: Option<&SharedAdmissionController>,
    ) -> Result<(Option<Bitfield>, Claims)> {
        if incoming.files.is_empty() {
            return Ok((None, Vec::new()));
        }
        let owners: Vec<_> = self.entries.read().await.values().cloned().collect();
        let paths = Arc::clone(&incoming);
        let (shared, claims) = tokio::task::spawn_blocking(move || shared_files(&paths, &owners))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        if shared.is_empty() {
            return Ok((None, Vec::new()));
        }

        // Hash ordinary file bytes, never a cached have bit, a partfile or
        // a skip_hash_check assertion. This must precede even a sparse open.
        let _permit = match admission {
            Some(control) => Some(control.acquire(AdmissionKind::TorrentVerify).await?),
            None => None,
        };
        let verified = self.disk.verify_bitfield(Arc::clone(&incoming)).await?;
        if shared
            .into_iter()
            .any(|idx| !covered(&incoming, idx, &verified))
        {
            return Err(shared_hold());
        }
        Ok((Some(verified), claims))
    }
}

fn shared_hold() -> MonarrError {
    MonarrError::Policy(
        "shared payload requires verified pieces before admission; existing seeds left in place"
            .into(),
    )
}

fn covered(map: &PieceMap, file: usize, have: &Bitfield) -> bool {
    map.files[file].length == 0
        || map.piece_range_for_file(file).is_some_and(|(first, last)| {
            first <= last && (first..=last).all(|piece| have.has(piece))
        })
}

fn shared_files(
    incoming: &PieceMap,
    owners: &[Arc<TorrentRuntimeEntry>],
) -> Result<(HashSet<usize>, Claims)> {
    let mut shared = HashSet::new();
    let mut claims = Vec::new();
    let mut directories = HashMap::new();
    let mut slots = HashMap::new();
    let mut names = HashSet::new();
    for file in incoming.files.iter().filter(|file| !file.is_padding) {
        guard_legacy_path(&file.path)?;
        // Includes library aliases and other clients outside the native table.
        if let Err(err) = storage_io::check_piece_destination(&file.path) {
            let err = MonarrError::Io(err);
            if !storage_io::is_protected_payload_error(&err) {
                return Err(err);
            }
            shared.insert(file.file_idx);
        }
        if !owners.is_empty() {
            let key = slot(&file.path, &mut directories)?;
            names.insert(leaf(&file.path));
            if slots.insert(key, file.file_idx).is_some() {
                return Err(shared_hold());
            }
        }
    }
    for owner in owners {
        let map = owner.piece_map_arc();
        for file in map.files.iter().filter(|file| !file.is_padding) {
            if !names.contains(&leaf(&file.path)) {
                continue;
            }
            if let Some(&idx) = slots.get(&slot(&file.path, &mut directories)?) {
                // A waiting owner could otherwise write this file after our check.
                if file.length != incoming.files[idx].length
                    || !owner
                        .picker
                        .lock()
                        .is_ok_and(|picker| covered(&map, file.file_idx, picker.have()))
                {
                    return Err(shared_hold());
                }
                shared.insert(idx);
                claims.push((
                    incoming.files[idx].path.clone(),
                    file.path.clone(),
                    owner.metainfo_arc().info_hash_v1,
                ));
            }
        }
    }
    for &idx in &shared {
        let file = &incoming.files[idx];
        ensure_no_symlink_escape(&incoming.save_root, &file.path)?;
        if !file
            .path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == file.length)
        {
            return Err(shared_hold());
        }
    }
    Ok((shared, claims))
}

// Avoid stat'ing every unrelated save directory on each admission.
#[cfg(any(windows, target_os = "macos"))]
fn leaf(path: &Path) -> String {
    folded(path.file_name().unwrap_or_default())
}

#[cfg(any(windows, target_os = "macos"))]
fn folded(name: &std::ffi::OsStr) -> String {
    let lowercase = name.to_string_lossy().to_lowercase();
    // macOS may resolve both the composed and decomposed spelling of
    // an episode name to one directory entry, even on a case-sensitive
    // volume. Include the missing suffix of a paused transfer as well.
    #[cfg(target_os = "macos")]
    if !lowercase.is_ascii() {
        return icu_normalizer::DecomposingNormalizerBorrowed::new_nfd()
            .normalize(&lowercase)
            .into_owned();
    }
    lowercase
}
#[cfg(not(any(windows, target_os = "macos")))]
fn leaf(path: &Path) -> &std::ffi::OsStr {
    path.file_name().unwrap_or_default()
}

fn require_exclusive<'a>(
    others: &[Arc<PieceMap>],
    changed: impl Iterator<Item = &'a Path>,
) -> Result<()> {
    if others.is_empty() {
        return Ok(());
    }
    let mut directories = HashMap::new();
    let mut slots = HashSet::new();
    let mut names = HashSet::new();
    for path in changed {
        names.insert(leaf(path));
        slots.insert(slot(path, &mut directories)?);
    }
    if slots.is_empty() {
        return Ok(());
    }
    for file in others.iter().flat_map(|map| &map.files) {
        if !file.is_padding
            && names.contains(&leaf(&file.path))
            && slots.contains(&slot(&file.path, &mut directories)?)
        {
            return Err(MonarrError::Policy(
                "refusing to alter a path used by another torrent; remove the torrent without deleting data instead".into(),
            ));
        }
    }
    Ok(())
}

// Identify a name in its parent directory, even if a save root is an alias
// or a paused job has not created the destination tree yet. Never use the
// file's inode as the key. Cache parent lookups for large packs.
#[cfg(unix)]
type Slot = (u64, u64, PathBuf);
#[cfg(not(unix))]
type Slot = ((), (), PathBuf);

fn slot(path: &Path, directories: &mut HashMap<PathBuf, Slot>) -> Result<Slot> {
    let path = std::path::absolute(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| MonarrError::Storage("missing file parent".into()))?;
    let (device, inode, mut suffix) = if let Some(dir) = directories.get(parent) {
        dir.clone()
    } else {
        let dir = directory(parent)?;
        directories.insert(parent.to_owned(), dir.clone());
        dir
    };
    suffix.push(
        path.file_name()
            .ok_or_else(|| MonarrError::Storage("missing file name".into()))?,
    );
    #[cfg(any(windows, target_os = "macos"))]
    let suffix = PathBuf::from(folded(suffix.as_os_str()));
    Ok((device, inode, suffix))
}

fn directory(parent: &Path) -> Result<Slot> {
    for ancestor in parent.ancestors() {
        match std::fs::metadata(ancestor) {
            Ok(_metadata) => {
                let remainder = parent.strip_prefix(ancestor).expect("ancestor is a prefix");
                if remainder
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                {
                    return Err(MonarrError::Policy(
                        "ambiguous path through a missing directory".into(),
                    ));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    return Ok((_metadata.dev(), _metadata.ino(), remainder.to_owned()));
                }
                #[cfg(not(unix))]
                return Ok(((), (), ancestor.canonicalize()?.join(remainder)));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Err(MonarrError::Storage(
        "missing volume for torrent path".into(),
    ))
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn equivalent_apple_names_protect_existing_and_pending_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut parents = HashMap::new();
    let composed = dir.path().join("Épisode/Café.mkv");
    let split = dir.path().join("E\u{301}pisode/Cafe\u{301}.mkv");
    assert_eq!(leaf(&composed), leaf(&split));
    assert_eq!(
        slot(&composed, &mut parents).unwrap(),
        slot(&split, &mut parents).unwrap()
    );
    std::fs::create_dir(composed.parent().unwrap()).unwrap();
    std::fs::write(&composed, b"existing").unwrap();
    if split.exists() {
        parents.clear();
        assert_eq!(
            slot(&composed, &mut parents).unwrap(),
            slot(&split, &mut parents).unwrap()
        );
    }
}
