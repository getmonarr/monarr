//! What deleting one transfer's files would really give back.
//!
//! A link count alone cannot say. A pack is often listed as one folder, and the
//! links of a folder say nothing about the files inside it. Two transfers can
//! also seed one path. This measures the files themselves and answers only when
//! it saw all of them. It informs the screen and never decides a removal.
use monarr_core::TransferInfo;
use monarr_storage::StorageEngine;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// More files than any real pack. Beyond it the folder is not one transfer's.
const MOST_FILES: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Space {
    pub on_disk: u64,
    /// The part that no other name and no other transfer holds.
    pub only_here: u64,
}

struct File {
    inode: (u64, u64),
    links: u64,
    bytes: u64,
}

/// Every real file under a path, or nothing when any of it could not be read.
fn files(path: &Path) -> Option<HashMap<PathBuf, File>> {
    let mut found = HashMap::new();
    for entry in WalkDir::new(path).follow_links(false) {
        let entry = entry.ok()?;
        let kind = entry.file_type();
        if kind.is_dir() {
            continue;
        }
        // Following a link could count files that belong to something else.
        if !kind.is_file() || found.len() == MOST_FILES {
            return None;
        }
        let id = StorageEngine::inspect_file(entry.path()).ok()?;
        if id.ino == 0 {
            return None;
        }
        found.insert(
            entry.into_path(),
            File {
                inode: (id.dev, id.ino),
                links: id.nlink,
                bytes: id.size_bytes,
            },
        );
    }
    (!found.is_empty()).then_some(found)
}

/// A transfer without a folder of its own reports the shared one it sits in. Its
/// size gives that away, and so do files that have gone.
fn plausible(on_disk: u64, expected: u64) -> bool {
    let slack = expected / 50 + (4 << 20);
    expected > 0 && on_disk.abs_diff(expected) <= slack
}

pub(crate) fn measure(transfers: &[TransferInfo]) -> Vec<Option<Space>> {
    let mut seen: HashMap<&Path, Option<HashMap<PathBuf, File>>> = HashMap::new();
    for file in transfers.iter().flat_map(|t| &t.files) {
        seen.entry(&file.path).or_insert_with(|| files(&file.path));
    }
    // Every transfer that holds a file, whether by the same name or another.
    let mut holders: HashMap<(u64, u64), HashSet<usize>> = HashMap::new();
    for (at, t) in transfers.iter().enumerate() {
        for path in &t.files {
            for file in seen[path.path.as_path()].iter().flat_map(HashMap::values) {
                holders.entry(file.inode).or_default().insert(at);
            }
        }
    }
    transfers
        .iter()
        .map(|t| {
            let mut mine: HashMap<(u64, u64), (HashSet<&Path>, &File)> = HashMap::new();
            for path in &t.files {
                for (name, file) in seen[path.path.as_path()].as_ref()? {
                    mine.entry(file.inode)
                        .or_insert_with(|| (HashSet::new(), file))
                        .0
                        .insert(name);
                }
            }
            let mut space = Space {
                on_disk: 0,
                only_here: 0,
            };
            for (inode, (names, file)) in &mine {
                space.on_disk = space.on_disk.saturating_add(file.bytes);
                if file.links <= names.len() as u64 && holders[inode].len() == 1 {
                    space.only_here = space.only_here.saturating_add(file.bytes);
                }
            }
            plausible(space.on_disk, t.total_bytes).then_some(space)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{TransferFile, TransferInfo};
    use std::fs;

    const MB: usize = 1 << 20;

    fn transfer(paths: &[&Path], total: usize) -> TransferInfo {
        TransferInfo {
            total_bytes: total as u64,
            files: paths
                .iter()
                .map(|path| TransferFile {
                    path: path.to_path_buf(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_pack_is_measured_by_its_files_and_not_by_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("Pack");
        fs::create_dir_all(pack.join("Extras")).unwrap();
        fs::write(pack.join("one.mkv"), vec![0; 9 * MB]).unwrap();
        fs::write(pack.join("Extras/two.mkv"), vec![0; 6 * MB]).unwrap();
        fs::hard_link(pack.join("one.mkv"), dir.path().join("library.mkv")).unwrap();

        // One file is in the library, the other is the only copy.
        let space = measure(&[transfer(&[&pack], 15 * MB)])[0].unwrap();
        assert_eq!(space.on_disk, 15 * MB as u64);
        assert_eq!(space.only_here, 6 * MB as u64);

        // Two names inside the same pack are still only one transfer's.
        fs::hard_link(pack.join("Extras/two.mkv"), pack.join("again.mkv")).unwrap();
        let space = measure(&[transfer(&[&pack], 15 * MB)])[0].unwrap();
        assert_eq!(space.only_here, 6 * MB as u64);
    }

    #[test]
    fn two_transfers_on_one_path_free_nothing_alone() {
        let dir = tempfile::tempdir().unwrap();
        let film = dir.path().join("film.mkv");
        fs::write(&film, vec![0; 8 * MB]).unwrap();
        let folder = dir.path().join("Folder");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("other.mkv"), vec![0; 8 * MB]).unwrap();
        let inner = folder.join("other.mkv");
        // One lists the folder and the other lists the file in it.
        let all = [
            transfer(&[&film], 8 * MB),
            transfer(&[&film], 8 * MB),
            transfer(&[&folder], 8 * MB),
            transfer(&[&inner], 8 * MB),
        ];
        for space in measure(&all) {
            assert_eq!(space.unwrap().only_here, 0);
        }
        assert_eq!(
            measure(&all[..1])[0].unwrap().only_here,
            8 * MB as u64,
            "alone it holds everything"
        );
    }

    #[test]
    fn says_nothing_when_it_did_not_see_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let film = dir.path().join("film.mkv");
        fs::write(&film, vec![0; 8 * MB]).unwrap();
        // No files listed, a file that is gone, and part of a transfer.
        assert_eq!(measure(&[transfer(&[], 8 * MB)]), [None]);
        let gone = dir.path().join("gone.mkv");
        assert_eq!(measure(&[transfer(&[&film, &gone], 16 * MB)]), [None]);
        assert_eq!(measure(&[transfer(&[&film], 80 * MB)]), [None]);
        // A folder shared with files that are not this transfer's.
        fs::write(dir.path().join("stranger.mkv"), vec![0; 30 * MB]).unwrap();
        assert_eq!(measure(&[transfer(&[dir.path()], 8 * MB)]), [None]);
        #[cfg(unix)]
        {
            let pack = dir.path().join("Pack");
            fs::create_dir(&pack).unwrap();
            fs::write(pack.join("a.mkv"), vec![0; 8 * MB]).unwrap();
            std::os::unix::fs::symlink(&film, pack.join("b.mkv")).unwrap();
            assert_eq!(measure(&[transfer(&[&pack], 8 * MB)]), [None]);
        }
    }
}
