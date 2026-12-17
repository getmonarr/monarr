//! Short-lived handoffs between local workers. Nothing here is serialized.
//! A DB stat token by itself never authorizes a verified operation.
use super::Revision;
use std::fs::File;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use watched::Recent;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use watched::Watch;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod watched {
    use super::*;
    #[cfg(target_os = "macos")]
    use nix::sys::event::{EventFilter, EventFlag, FilterFlag, KEvent, Kqueue};
    #[cfg(target_os = "linux")]
    use rustix::fs::inotify::{add_watch, init, CreateFlags, WatchFlags};
    use std::collections::{HashSet, VecDeque};
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    // Each entry owns one fd on Linux and two on macOS. Failure or eviction
    // simply costs another full read.
    const LIMIT: usize = 32;
    const MAX_AGE: Duration = Duration::from_secs(15 * 60);

    #[cfg(target_os = "linux")]
    pub(in super::super) struct Watch(std::os::fd::OwnedFd);

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "macos")]
    pub(in super::super) struct Watch {
        queue: Kqueue,
        // Closing the registered descriptor would silently remove its filter.
        _file: File,
        event: KEvent,
    }

    #[cfg(target_os = "macos")]
    impl Watch {
        pub(in super::super) fn start(file: &File) -> Option<Self> {
            let fs = nix::sys::statfs::fstatfs(file).ok()?;
            if !fs.flags().contains(nix::mount::MntFlags::MNT_LOCAL)
                || fs.filesystem_type_name() != "apfs"
            {
                return None;
            }
            let file = file.try_clone().ok()?;
            let queue = Kqueue::new().ok()?;
            rustix::io::fcntl_setfd(&queue, rustix::io::FdFlags::CLOEXEC).ok()?;
            let event = KEvent::new(
                file.as_raw_fd() as usize,
                EventFilter::EVFILT_VNODE,
                EventFlag::EV_ADD | EventFlag::EV_CLEAR,
                FilterFlag::NOTE_WRITE
                    | FilterFlag::NOTE_EXTEND
                    | FilterFlag::NOTE_ATTRIB
                    | FilterFlag::NOTE_LINK
                    | FilterFlag::NOTE_RENAME
                    | FilterFlag::NOTE_DELETE
                    | FilterFlag::NOTE_REVOKE,
                0,
                0,
            );
            queue.kevent(&[event], &mut [], None).ok()?;
            Some(Self {
                queue,
                _file: file,
                event,
            })
        }

        pub(in super::super) fn clean(&self) -> bool {
            // Zero timeout. Any event or poll error invalidates the proof.
            let timeout = nix::libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            matches!(
                self.queue.kevent(&[], &mut [self.event], Some(timeout)),
                Ok(0)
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
        entries: std::sync::Arc<Mutex<VecDeque<Entry>>>,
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
            // A vnode watch holds a descriptor even after the name is unlinked.
            // Release deleted or expired files even if playback goes idle.
            #[cfg(target_os = "macos")]
            if std::sync::Arc::weak_count(&self.entries) == 0 {
                let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                    return;
                };
                let weak = std::sync::Arc::downgrade(&self.entries);
                runtime.spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        let Some(cache) = weak.upgrade() else { break };
                        let Ok(mut entries) = cache.lock() else { break };
                        entries.retain(|e| e.at.elapsed() <= MAX_AGE && e.watch.clean());
                    }
                });
            }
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

// Unwatched platforms still get incremental library discovery and metadata
// lookups. Verified operations there always stream the file.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Default)]
pub(crate) struct Recent;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) struct Watch;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Watch {
    pub(super) fn start(_: &File) -> Option<Self> {
        None
    }
    pub(super) fn clean(&self) -> bool {
        false
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Recent {
    pub(super) fn lookup(&self, _: &Revision) -> bool {
        false
    }
    pub(super) fn remember(&self, _: &Revision, _: Watch) {}
}
