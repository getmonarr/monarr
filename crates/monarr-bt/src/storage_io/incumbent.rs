//! A live torrent can lose its descriptor to normal LRU eviction after its
//! files have been enrolled. Reopen only an original identity on that same
//! live map, read-only, and release bytes only from a fully verified piece.

use super::*;
use std::io;

#[derive(Debug)]
pub(super) struct Incumbent {
    pub(super) generation: u64,
    hash: [u8; 20],
    #[cfg(unix)]
    files: Mutex<HashMap<usize, Identity>>,
    metainfo: OnceLock<PathBuf>,
    reloaded: OnceLock<Arc<[[u8; 20]]>>,
}

impl Incumbent {
    pub(super) fn new(hash: [u8; 20]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            hash,
            #[cfg(unix)]
            files: Mutex::default(),
            metainfo: OnceLock::new(),
            reloaded: OnceLock::new(),
        }
    }
}

#[cfg(unix)]
#[derive(PartialEq, Eq, Debug)]
struct Identity {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
}

#[cfg(unix)]
impl Identity {
    fn from(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        // Adding a library link legitimately changes nlink and ctime.
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        }
    }
}

pub(super) fn enrolled(err: &MonarrError) -> bool {
    cfg!(unix)
        && matches!(err, MonarrError::Io(e) if monarr_storage::payload::is_managed_payload_error(e))
}

fn held() -> MonarrError {
    MonarrError::Storage("incumbent seed identity or piece could not be verified".into())
}

impl PieceMap {
    pub(crate) fn seed_metadata(&self, mapped: &MappedFile) -> Result<std::fs::Metadata> {
        let check = ensure_no_symlink_escape_with_canon(
            &self.save_root,
            self.canonical_save_root(),
            &mapped.path,
        );
        match check {
            Ok(()) => {
                let meta = std::fs::symlink_metadata(&mapped.path)?;
                self.remember_seed(mapped.file_idx, &meta);
                Ok(meta)
            }
            #[cfg(unix)]
            Err(err) if enrolled(&err) => self.original_metadata(mapped.file_idx, &mapped.path),
            Err(err) => Err(err),
        }
    }

    #[cfg(unix)]
    fn original_metadata(&self, index: usize, path: &Path) -> Result<std::fs::Metadata> {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file()
            || self.incumbent.files.lock().map_err(|_| held())?.get(&index)
                != Some(&Identity::from(&meta))
        {
            return Err(held());
        }
        Ok(meta)
    }

    pub(crate) fn remember_seed(&self, index: usize, meta: &std::fs::Metadata) {
        #[cfg(unix)]
        if meta.is_file() && meta.len() == self.files[index].length {
            if let Ok(mut ids) = self.incumbent.files.lock() {
                ids.insert(index, Identity::from(meta));
            }
        }
        #[cfg(not(unix))]
        let _ = (index, meta);
    }

    pub(super) fn remember_handle(&self, index: usize, file: &File) {
        if let Ok(meta) = file.metadata() {
            self.remember_seed(index, &meta);
        }
    }

    pub(super) fn open_for_recheck(&self, canon: Option<&Path>, slice: &FileSlice) -> Result<File> {
        // The enrollment check is last, after all traversal and symlink
        // checks. No generic permission error qualifies for this exception.
        match ensure_no_symlink_escape_with_canon(&self.save_root, canon, &slice.path) {
            Ok(()) => {
                let file = open_existing_nofollow(&slice.path, false)?;
                self.remember_handle(slice.file_idx, &file);
                Ok(file)
            }
            #[cfg(unix)]
            Err(err) if enrolled(&err) => {
                let expected =
                    Identity::from(&self.original_metadata(slice.file_idx, &slice.path)?);
                let file = open_existing_nofollow(&slice.path, false)?;
                let meta = file.metadata()?;
                if !meta.is_file() || expected != Identity::from(&meta) {
                    return Err(held());
                }
                Ok(file)
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) fn remember_metainfo(&self, path: PathBuf) {
        let _ = self.incumbent.metainfo.set(path);
    }

    // Cold seeding drops the piece table. Only reload for an enrolled
    // incumbent, from the existing torrent file, under the original hash.
    fn reload_pieces(&self) -> Result<Arc<[[u8; 20]]>> {
        use io::Read;
        if let Some(hashes) = self.incumbent.reloaded.get() {
            return Ok(Arc::clone(hashes));
        }
        let path = self.incumbent.metainfo.get().ok_or_else(held)?;
        monarr_storage::payload::guard_legacy_path(path)?;
        let mut raw = Vec::new();
        open_existing_nofollow(path, false)?
            .take(crate::metainfo::MAX_TORRENT_BYTES as u64 + 1)
            .read_to_end(&mut raw)?;
        let meta = TorrentMetainfo::from_bytes(&raw)?;
        if meta.info_hash_v1 != self.incumbent.hash || meta.pieces_v1.len() != self.piece_count {
            return Err(held());
        }
        Ok(Arc::clone(
            self.incumbent
                .reloaded
                .get_or_init(|| meta.pieces_v1.into()),
        ))
    }

    pub(super) fn read_incumbent_window(
        &self,
        key: CacheKey,
        priorities: Option<&[TransferFilePriority]>,
        partfile: Option<&(Arc<PartfileStore>, String)>,
        out: &mut [u8],
    ) -> Result<()> {
        if self.incumbent.hash != key.info_hash {
            return Err(held());
        }
        let cold_hash = if !self.is_pure_v2 && self.pieces_v1.is_empty() {
            Some(
                *self
                    .reload_pieces()?
                    .get(key.piece as usize)
                    .ok_or_else(held)?,
            )
        } else {
            None
        };
        out.fill(0); // Virtual padding never has a backing file.
        if !verify_piece_with_partfile_sync(
            self,
            self.canonical_save_root(),
            key.piece,
            priorities,
            partfile,
            None,
            &mut LruMap::new(),
            64,
            &mut Vec::new(),
            &mut vec![0; RECHECK_CHUNK_BYTES.min(self.piece_length as usize)],
            Some(Window {
                cold_hash,
                begin: key.begin as usize,
                out,
            }),
        )? {
            return Err(held());
        }
        Ok(())
    }
}

/// Retain the requested subrange of exactly the bytes fed to verification.
/// A separate read after hashing could observe a concurrent replacement.
pub(super) struct Window<'a> {
    pub(super) cold_hash: Option<[u8; 20]>,
    begin: usize,
    out: &'a mut [u8],
}

impl Window<'_> {
    pub(super) fn collect(&mut self, at: usize, chunk: &[u8]) {
        let start = at.max(self.begin);
        let end = (at + chunk.len()).min(self.begin + self.out.len());
        if start < end {
            self.out[start - self.begin..end - self.begin]
                .copy_from_slice(&chunk[start - at..end - at]);
        }
    }
}
