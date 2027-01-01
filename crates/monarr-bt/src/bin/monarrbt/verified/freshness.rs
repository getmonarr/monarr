//! Cheap checks before claiming a complete seed. Never reopen a path or
//! require a live broker to keep an already verified registration serving.
use super::{Job, Result};
use sha2::{Digest, Sha256};
use std::{fs::Metadata, os::unix::fs::MetadataExt};
use tokio::sync::Semaphore;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(m: &Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

impl Job {
    async fn snapshot(&self, readers: &Semaphore) -> Result<Vec<Stamp>> {
        let _permit = readers.acquire().await.map_err(|_| "unavailable")?;
        let files = self
            .slots
            .iter()
            .filter_map(|slot| slot.binding.as_ref().map(|b| b.0.clone()))
            .collect::<Vec<_>>();
        tokio::task::spawn_blocking(move || {
            files
                .iter()
                .map(|file| {
                    file.metadata()
                        .map(|m| Stamp::from(&m))
                        .map_err(|_| "read_failed")
                })
                .collect()
        })
        .await
        .map_err(|_| "read_failed")?
    }

    // Each saved digest was checked together with the torrent's piece
    // hashes at admission. Identical file bytes preserve even the pieces
    // shared with adjacent files. Hard links and chmod can change ctime
    // without changing a single byte. Only reread the affected files.
    async fn check_pins(&self, readers: &Semaphore) -> Result<()> {
        let mut verified = self.verified_stamps.lock().await;
        let mut before = self.snapshot(readers).await?;
        for _ in 0..3 {
            if before == *verified {
                return Ok(());
            }
            let bindings = self.slots.iter().filter_map(|s| s.binding.as_ref());
            for (i, (file, receipt)) in bindings.zip(&self.receipts).enumerate() {
                let stamp = before[i];
                if stamp == verified[i] {
                    continue;
                }
                if (stamp.device, stamp.inode, stamp.size)
                    != (receipt.device, receipt.inode, receipt.size)
                {
                    return Err("object_changed");
                }
                let mut digest = Sha256::new();
                let mut offset = 0;
                while offset < stamp.size {
                    let _permit = readers.acquire().await.map_err(|_| "unavailable")?;
                    let len = (stamp.size - offset).min(1024 * 1024) as usize;
                    digest.update(file.read(offset, len).await?);
                    offset += len as u64;
                }
                if hex::encode(digest.finalize()) != receipt.sha256 {
                    return Err("file_digest_mismatch");
                }
            }
            // A sibling can change while we read an earlier slot. Never
            // certify metadata that was first observed after hashing.
            let after = self.snapshot(readers).await?;
            if after == before {
                *verified = before;
                return Ok(());
            }
            before = after;
        }
        Err("object_changed")
    }

    pub(crate) async fn ensure_current(&self, readers: &Semaphore) -> Result<()> {
        let result = tokio::select! {
            biased;
            _ = self.retired.cancelled() => return Err("job_held"),
            result = self.check_pins(readers) => result,
        };
        if result.is_err() {
            self.hold();
        }
        result
    }
}
