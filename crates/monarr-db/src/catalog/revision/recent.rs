//! Short-lived handoffs between local workers. Nothing here is serialized.
//! A DB stat token by itself never authorizes a verified operation.
use super::Revision;
use std::fs::File;

#[cfg(target_os = "linux")]
pub(crate) use linux::Recent;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use rustix::fs::inotify::{add_watch, init, CreateFlags, WatchFlags};
    use std::collections::{HashSet, VecDeque};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    // A small number of active imports, independent of library size. Each
    // watch owns one fd. Failure or eviction simply costs another full read.
    const LIMIT: usize = 32;
    const MAX_AGE: Duration = Duration::from_secs(15 * 60);

    pub(in super::super) struct Watch(OwnedFd);

    impl Watch {
        pub(in super::super) fn start(file: &File) -> Option<Self> {
            // Only local filesystems. Remote writers need not generate any
            // notifications on the machine doing the verification.
            let magic = rustix::fs::fstatfs(file).ok()?.f_type as u32;
            // Linux magic numbers for ZFS, ext*, XFS, Btrfs, tmpfs, overlay.
            if !matches!(
                magic,
                0x2fc12fc1 | 0xef53 | 0x58465342 | 0x9123683e | 0x01021994 | 0x794c7630
            ) {
                return None;
            }
            let fd = init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
            // Watch the open inode, including writes via a different hardlink.
            add_watch(
                &fd,
                format!("/proc/self/fd/{}", file.as_raw_fd()),
                WatchFlags::MODIFY
                    | WatchFlags::CLOSE_WRITE
                    | WatchFlags::ATTRIB
                    | WatchFlags::DELETE_SELF
                    | WatchFlags::MOVE_SELF,
            )
            .ok()?;
            Some(Self(fd))
        }

        pub(in super::super) fn clean(&self) -> bool {
            // Any event (including overflow, unmount, watch removal) or
            // unexpected error invalidates the entire entry.
            matches!(
                rustix::io::read(&self.0, &mut [0u8; 512][..]),
                Err(rustix::io::Errno::AGAIN)
            )
        }
    }

    struct Entry {
        stamp: String,
        digest: Vec<u8>,
        watch: Watch,
        at: Instant,
    }

    #[derive(Default)]
    pub(crate) struct Recent {
        entries: Mutex<VecDeque<Entry>>,
        reading: Mutex<HashSet<String>>,
        done: Condvar,
    }

    pub(in super::super) struct Reading<'a> {
        cache: &'a Recent,
        stamp: &'a str,
    }

    impl Drop for Reading<'_> {
        fn drop(&mut self) {
            if let Ok(mut reading) = self.cache.reading.lock() {
                reading.remove(self.stamp);
            }
            self.cache.done.notify_all();
        }
    }

    impl Recent {
        // At most one shared verification per identity. Do not hold a lock
        // across a file read, or serialize unrelated files. Waiters re-stat
        // their own descriptors and check the DB again before returning.
        pub(in super::super) fn begin<'a>(
            &'a self,
            stamp: &'a str,
            cancelled: &AtomicBool,
        ) -> Option<Reading<'a>> {
            let mut reading = self.reading.lock().ok()?;
            while reading.contains(stamp) {
                if cancelled.load(Ordering::Acquire) {
                    return None;
                }
                reading = self
                    .done
                    .wait_timeout(reading, Duration::from_millis(100))
                    .ok()?
                    .0;
            }
            reading.insert(stamp.to_owned());
            Some(Reading { cache: self, stamp })
        }

        pub(in super::super) fn lookup(&self, revision: &Revision) -> bool {
            let Ok(mut entries) = self.entries.lock() else {
                return false;
            };
            let Some(pos) = entries.iter().position(|e| e.stamp == revision.token) else {
                return false;
            };
            let entry = &entries[pos];
            if entry.at.elapsed() <= MAX_AGE
                && entry.digest == revision.digest
                && entry.watch.clean()
            {
                return true;
            }
            entries.remove(pos);
            false
        }

        pub(in super::super) fn remember(&self, revision: &Revision, watch: Watch) {
            let Ok(mut entries) = self.entries.lock() else {
                return;
            };
            entries.retain(|e| e.stamp != revision.token && e.at.elapsed() <= MAX_AGE);
            if entries.len() >= LIMIT {
                entries.pop_front();
            }
            entries.push_back(Entry {
                stamp: revision.token.clone(),
                digest: revision.digest.clone(),
                watch,
                at: Instant::now(),
            });
        }
    }
}
#[cfg(target_os = "linux")]
pub(super) use linux::Watch;

// Unwatched platforms still get incremental library discovery and metadata
// lookups. Verified operations there always stream the file.
#[cfg(not(target_os = "linux"))]
#[derive(Default)]
pub(crate) struct Recent;
#[cfg(not(target_os = "linux"))]
pub(super) struct Watch;
#[cfg(not(target_os = "linux"))]
impl Watch {
    pub(super) fn start(_: &File) -> Option<Self> {
        None
    }
    pub(super) fn clean(&self) -> bool {
        false
    }
}
#[cfg(not(target_os = "linux"))]
impl Recent {
    pub(super) fn lookup(&self, _: &Revision) -> bool {
        false
    }
    pub(super) fn remember(&self, _: &Revision, _: Watch) {}
}
