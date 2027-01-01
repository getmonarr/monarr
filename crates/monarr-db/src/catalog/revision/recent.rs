//! Short-lived handoffs between local workers. Nothing here is serialized.
//! A DB stat token by itself never authorizes a verified operation.
use super::Revision;
use std::fs::File;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use watched::Recent;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use watched::Watch;

/// Live kernel modification watch on an open local regular-file inode.
/// Used by both `monarr-db` (`Recent`) and `monarr-storage` (`StagedDigest`)
/// so fast reads need no wall-clock `ctime` settling heuristic while any
/// concurrent write, attribute change, unlink, or queue overflow invalidates
/// immediately and fail-closed.
pub struct InodeWatch(Watch);

impl InodeWatch {
    pub fn start(file: &File) -> Option<Self> {
        Watch::start(file).map(Self)
    }

    /// Watch an open file descriptor exclusively for byte-content modifications
    /// (writes, truncations, revocations) without invalidating on same-directory
    /// atomic `rename` during staged installation.
    pub fn start_content(file: &File) -> Option<Self> {
        Watch::start_content(file).map(Self)
    }

    pub fn clean(&self) -> bool {
        self.0.clean()
    }
}

#[cfg(any(target_os = "linux", test))]
mod mux_bookkeeper {
    use std::collections::{HashMap, HashSet};

    struct WatchSlot {
        dirty_gen: u64,
        ignored: bool,
        holders: HashSet<u64>,
    }

    #[derive(Default)]
    pub(super) struct MuxBookkeeper {
        next_id: u64,
        overflow_gen: u64,
        slots: HashMap<i32, WatchSlot>,
    }

    impl MuxBookkeeper {
        pub(super) fn register(&mut self, wd: i32) -> (u64, u64, u64) {
            self.next_id = self.next_id.wrapping_add(1);
            let id = self.next_id;
            let slot = self.slots.entry(wd).or_insert_with(|| WatchSlot {
                dirty_gen: 0,
                ignored: false,
                holders: HashSet::new(),
            });
            if slot.ignored && slot.holders.is_empty() {
                slot.ignored = false;
                slot.dirty_gen = slot.dirty_gen.wrapping_add(1);
            }
            slot.holders.insert(id);
            (id, slot.dirty_gen, self.overflow_gen)
        }

        pub(super) fn record_event(
            &mut self,
            wd: i32,
            overflow_or_unmount: bool,
            is_ignored: bool,
        ) {
            if wd < 0 || overflow_or_unmount {
                self.overflow_gen = self.overflow_gen.wrapping_add(1);
                for slot in self.slots.values_mut() {
                    slot.dirty_gen = slot.dirty_gen.wrapping_add(1);
                    if is_ignored {
                        slot.ignored = true;
                    }
                }
                return;
            }
            if let Some(slot) = self.slots.get_mut(&wd) {
                slot.dirty_gen = slot.dirty_gen.wrapping_add(1);
                if is_ignored {
                    slot.ignored = true;
                }
            }
        }

        pub(super) fn record_error(&mut self) {
            self.overflow_gen = self.overflow_gen.wrapping_add(1);
            for slot in self.slots.values_mut() {
                slot.dirty_gen = slot.dirty_gen.wrapping_add(1);
            }
        }

        pub(super) fn is_clean(
            &self,
            wd: i32,
            id: u64,
            expected_dirty: u64,
            expected_overflow: u64,
        ) -> bool {
            self.overflow_gen == expected_overflow
                && self.slots.get(&wd).is_some_and(|slot| {
                    !slot.ignored && slot.dirty_gen == expected_dirty && slot.holders.contains(&id)
                })
        }

        /// Removes `id` from `wd` and returns `true` when the last holder exited
        /// and the kernel watch has not already emitted `IN_IGNORED`.
        pub(super) fn unregister(&mut self, wd: i32, id: u64) -> bool {
            let Some(slot) = self.slots.get_mut(&wd) else {
                return false;
            };
            slot.holders.remove(&id);
            if !slot.holders.is_empty() {
                return false;
            }
            let should_rm = !slot.ignored;
            self.slots.remove(&wd);
            should_rm
        }

        #[cfg(test)]
        pub(super) fn active_watch_descriptors(&self) -> usize {
            self.slots.len()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn shared_inode_refcounts_wd_and_overflow_purges_all_fail_closed() {
            let mut book = MuxBookkeeper::default();
            let (id1, d1, o1) = book.register(7);
            let (id2, d2, o2) = book.register(7);
            let (id3, d3, o3) = book.register(9);
            assert_eq!(book.active_watch_descriptors(), 2);
            assert!(book.is_clean(7, id1, d1, o1));
            assert!(book.is_clean(7, id2, d2, o2));
            assert!(book.is_clean(9, id3, d3, o3));

            // Dropping first holder on shared wd=7 keeps kernel watch alive.
            assert!(!book.unregister(7, id1));
            assert!(!book.is_clean(7, id1, d1, o1));
            assert!(book.is_clean(7, id2, d2, o2));

            //Targeted modification on wd=7 invalidates id2 while leaving wd=9 clean.
            book.record_event(7, false, false);
            assert!(!book.is_clean(7, id2, d2, o2));
            assert!(book.is_clean(9, id3, d3, o3));

            // Re-registering wd=7 after dropping id2 removes old kernel watch and starts clean.
            assert!(book.unregister(7, id2));
            let (id4, d4, o4) = book.register(7);
            assert!(book.is_clean(7, id4, d4, o4));

            // Queue overflow (wd = -1 / IN_Q_OVERFLOW) invalidates EVERY active watch fail-closed.
            book.record_event(-1, true, false);
            assert!(!book.is_clean(7, id4, d4, o4));
            assert!(!book.is_clean(9, id3, d3, o3));

            // IN_IGNORED suppresses redundant remove_watch on drop.
            let (id5, d5, o5) = book.register(11);
            assert!(book.is_clean(11, id5, d5, o5));
            book.record_event(11, false, true);
            assert!(!book.is_clean(11, id5, d5, o5));
            assert!(!book.unregister(11, id5));
            assert_eq!(book.active_watch_descriptors(), 2);

            // Any read error on the inotify descriptor purges all active watches fail-closed.
            let (id6, d6, o6) = book.register(13);
            assert!(book.is_clean(13, id6, d6, o6));
            book.record_error();
            assert!(!book.is_clean(13, id6, d6, o6));
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod watched {
    use super::*;
    #[cfg(target_os = "macos")]
    use nix::sys::event::{EventFilter, EventFlag, FilterFlag, KEvent, Kqueue};
    #[cfg(target_os = "linux")]
    use rustix::fs::inotify::{
        add_watch, init, remove_watch, CreateFlags, ReadFlags, Reader, WatchFlags,
    };
    use std::collections::{HashSet, VecDeque};
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;
    #[cfg(target_os = "macos")]
    use std::time::Instant;

    #[cfg(target_os = "linux")]
    const LIMIT: usize = 4096;
    // On macOS, EVFILT_VNODE holds one kqueue fd + one cloned file fd per entry.
    #[cfg(target_os = "macos")]
    const LIMIT: usize = 32;
    #[cfg(target_os = "macos")]
    const MAX_AGE: Duration = Duration::from_secs(15 * 60);

    #[cfg(target_os = "linux")]
    struct LinuxInotifyMux {
        fd: std::os::fd::OwnedFd,
        book: super::mux_bookkeeper::MuxBookkeeper,
    }

    #[cfg(target_os = "linux")]
    impl LinuxInotifyMux {
        fn open() -> Option<Arc<Mutex<Self>>> {
            let fd = init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
            Some(Arc::new(Mutex::new(Self {
                fd,
                book: super::mux_bookkeeper::MuxBookkeeper::default(),
            })))
        }

        fn global() -> Option<&'static Arc<Mutex<Self>>> {
            static MUX: std::sync::OnceLock<Option<Arc<Mutex<LinuxInotifyMux>>>> =
                std::sync::OnceLock::new();
            MUX.get_or_init(Self::open).as_ref()
        }

        fn drain(&mut self) {
            let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
            let mut reader = Reader::new(&self.fd, &mut buf);
            loop {
                match reader.next() {
                    Err(rustix::io::Errno::AGAIN) => break,
                    Err(_) => {
                        self.book.record_error();
                        break;
                    }
                    Ok(ev) => {
                        let flags = ev.events();
                        let overflow_or_unmount = ev.wd() < 0
                            || flags.contains(ReadFlags::QUEUE_OVERFLOW)
                            || flags.contains(ReadFlags::UNMOUNT);
                        let ignored = flags.contains(ReadFlags::IGNORED)
                            || flags.contains(ReadFlags::UNMOUNT);
                        self.book
                            .record_event(ev.wd(), overflow_or_unmount, ignored);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(in super::super) struct Watch {
        mux: Arc<Mutex<LinuxInotifyMux>>,
        wd: i32,
        id: u64,
        dirty_gen: u64,
        overflow_gen: u64,
    }

    #[cfg(target_os = "linux")]
    impl Watch {
        pub(in super::super) fn start(file: &File) -> Option<Self> {
            Self::start_with_flags(
                LinuxInotifyMux::global()?,
                file,
                WatchFlags::MODIFY
                    | WatchFlags::CLOSE_WRITE
                    | WatchFlags::ATTRIB
                    | WatchFlags::DELETE_SELF
                    | WatchFlags::MOVE_SELF,
            )
        }

        pub(in super::super) fn start_content(file: &File) -> Option<Self> {
            Self::start_with_flags(
                LinuxInotifyMux::global()?,
                file,
                WatchFlags::MODIFY | WatchFlags::CLOSE_WRITE,
            )
        }

        fn start_with_flags(
            mux: &Arc<Mutex<LinuxInotifyMux>>,
            file: &File,
            flags: WatchFlags,
        ) -> Option<Self> {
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
            let mut state = mux.lock().unwrap_or_else(|e| e.into_inner());
            state.drain();
            // Watch the open inode, including writes via a different hardlink.
            let wd = add_watch(
                &state.fd,
                format!("/proc/self/fd/{}", file.as_raw_fd()),
                flags,
            )
            .ok()?;
            let (id, dirty_gen, overflow_gen) = state.book.register(wd);
            drop(state);
            Some(Self {
                mux: Arc::clone(mux),
                wd,
                id,
                dirty_gen,
                overflow_gen,
            })
        }

        pub(in super::super) fn clean(&self) -> bool {
            let mut state = self.mux.lock().unwrap_or_else(|e| e.into_inner());
            state.drain();
            state
                .book
                .is_clean(self.wd, self.id, self.dirty_gen, self.overflow_gen)
        }

        fn is_clean_locked(&self, state: &LinuxInotifyMux) -> bool {
            state
                .book
                .is_clean(self.wd, self.id, self.dirty_gen, self.overflow_gen)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Watch {
        fn drop(&mut self) {
            let mut state = self.mux.lock().unwrap_or_else(|e| e.into_inner());
            state.drain();
            if state.book.unregister(self.wd, self.id) {
                let _ = remove_watch(&state.fd, self.wd);
                state.drain();
            }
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
            Self::start_with_filter(
                file,
                FilterFlag::NOTE_WRITE
                    | FilterFlag::NOTE_EXTEND
                    | FilterFlag::NOTE_ATTRIB
                    | FilterFlag::NOTE_LINK
                    | FilterFlag::NOTE_RENAME
                    | FilterFlag::NOTE_DELETE
                    | FilterFlag::NOTE_REVOKE,
            )
        }

        pub(in super::super) fn start_content(file: &File) -> Option<Self> {
            Self::start_with_filter(
                file,
                FilterFlag::NOTE_WRITE | FilterFlag::NOTE_EXTEND | FilterFlag::NOTE_REVOKE,
            )
        }

        fn start_with_filter(file: &File, fflags: FilterFlag) -> Option<Self> {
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
                fflags,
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
        #[cfg(target_os = "macos")]
        at: Instant,
    }

    #[derive(Default)]
    pub(crate) struct Recent {
        entries: Arc<Mutex<VecDeque<Entry>>>,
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
        pub(in super::super) fn is_reading(&self, stamp: &str) -> bool {
            self.reading
                .lock()
                .map(|r| r.contains(stamp))
                .unwrap_or(false)
        }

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

        #[cfg(target_os = "linux")]
        fn drain_and_prune_entries(entries: &mut VecDeque<Entry>) {
            let Some(mux) = LinuxInotifyMux::global() else {
                entries.clear();
                return;
            };
            // Drain pending kernel events once, then collect invalidated indices
            // BEFORE dropping Watch values (whose Drop also locks `mux`).
            let dirty_flags: Vec<bool> = {
                let mut state = mux.lock().unwrap_or_else(|e| e.into_inner());
                state.drain();
                entries
                    .iter()
                    .map(|e| Arc::ptr_eq(&e.watch.mux, mux) && e.watch.is_clean_locked(&state))
                    .collect()
            };
            let mut idx = 0;
            entries.retain(|_| {
                let keep = dirty_flags.get(idx).copied().unwrap_or(false);
                idx += 1;
                keep
            });
        }

        pub(in super::super) fn lookup(&self, revision: &Revision) -> bool {
            let Ok(mut entries) = self.entries.lock() else {
                return false;
            };
            #[cfg(target_os = "linux")]
            {
                Self::drain_and_prune_entries(&mut entries);
                let Some(pos) = entries.iter().position(|e| e.stamp == revision.token) else {
                    return false;
                };
                if entries[pos].digest == revision.digest {
                    if let Some(hit) = entries.remove(pos) {
                        entries.push_back(hit);
                    }
                    return true;
                }
                entries.remove(pos);
                false
            }
            #[cfg(target_os = "macos")]
            {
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
        }

        pub(in super::super) fn remember(&self, revision: &Revision, watch: Watch) {
            let Ok(mut entries) = self.entries.lock() else {
                return;
            };
            #[cfg(target_os = "linux")]
            {
                Self::drain_and_prune_entries(&mut entries);
                entries.retain(|e| e.stamp != revision.token);
                while entries.len() >= LIMIT {
                    entries.pop_front();
                }
                entries.push_back(Entry {
                    stamp: revision.token.clone(),
                    digest: revision.digest.clone(),
                    watch,
                });
            }
            #[cfg(target_os = "macos")]
            {
                // A vnode watch holds a descriptor even after the name is unlinked.
                // Release deleted or expired files even if playback goes idle.
                if Arc::weak_count(&self.entries) == 0 {
                    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                        return;
                    };
                    let weak = Arc::downgrade(&self.entries);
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

        #[cfg(all(test, target_os = "linux"))]
        pub(in super::super) fn simulate_overflow_for_test(&self) {
            if let Some(mux) = LinuxInotifyMux::global() {
                let mut state = mux.lock().unwrap_or_else(|e| e.into_inner());
                state.book.record_event(-1, true, false);
            }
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
    pub(super) fn start_content(_: &File) -> Option<Self> {
        None
    }
    pub(super) fn clean(&self) -> bool {
        false
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Recent {
    pub(super) fn is_reading(&self, _: &str) -> bool {
        false
    }
    pub(super) fn lookup(&self, _: &Revision) -> bool {
        false
    }
    pub(super) fn remember(&self, _: &Revision, _: Watch) {}
}
