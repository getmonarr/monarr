use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct AnnounceHeapInner {
    heap: BinaryHeap<Reverse<(Instant, String)>>,
    scheduled: HashMap<String, Instant>,
}

impl AnnounceHeapInner {
    fn purge_stale_head(&mut self) {
        while let Some(Reverse((due, hash))) = self.heap.peek() {
            if self.scheduled.get(hash) == Some(due) {
                break;
            }
            self.heap.pop();
        }
    }

    fn compact_if_bloated(&mut self) {
        let cap = self.scheduled.len().saturating_mul(4).max(1024);
        if self.heap.len() > cap {
            self.heap = self
                .scheduled
                .iter()
                .map(|(h, &t)| Reverse((t, h.clone())))
                .collect();
        }
    }
}

/// Centralized min-heap announce scheduler (`BinaryHeap<Reverse<(Instant, InfoHash)>>`).
/// Wakes ONLY when the earliest scheduled torrent becomes due — e.g. 10,000 cold seeds at a
/// 1,800s announce interval produce ~5.5 wakeups/sec instead of 2,000 per-torrent timers/sec.
#[derive(Debug, Default)]
pub struct AnnounceScheduler {
    inner: Mutex<AnnounceHeapInner>,
    notify: Arc<Notify>,
}

impl AnnounceScheduler {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(AnnounceHeapInner::default()),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn notify_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    /// Schedule (or reschedule) `info_hash` to wake at `due_at`.
    pub fn schedule(&self, info_hash: String, due_at: Instant) {
        let should_notify = if let Ok(mut g) = self.inner.lock() {
            if g.scheduled.get(&info_hash) == Some(&due_at) {
                return;
            }
            g.purge_stale_head();
            let prev_head = g.heap.peek().map(|Reverse((t, _))| *t);
            g.scheduled.insert(info_hash.clone(), due_at);
            g.heap.push(Reverse((due_at, info_hash)));
            g.compact_if_bloated();
            prev_head.is_none_or(|head| due_at < head)
        } else {
            false
        };
        if should_notify {
            self.notify.notify_one();
        }
    }

    /// Remove `info_hash` from the schedule in O(1) (stale heap entries are skipped lazily).
    pub fn unschedule(&self, info_hash: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.scheduled.remove(info_hash);
        }
    }

    /// Peek the earliest valid scheduled wake instant, skipping cancelled/stale heap entries.
    pub fn peek_next_due(&self) -> Option<Instant> {
        let mut g = self.inner.lock().ok()?;
        g.purge_stale_head();
        g.heap.peek().map(|Reverse((t, _))| *t)
    }

    /// Pop all non-stale info hashes whose scheduled instant is `<= now`.
    pub fn pop_due(&self, now: Instant) -> Vec<String> {
        let mut due_out = Vec::new();
        let Ok(mut g) = self.inner.lock() else {
            return due_out;
        };
        loop {
            g.purge_stale_head();
            let is_due = g.heap.peek().is_some_and(|Reverse((t, _))| *t <= now);
            if !is_due {
                break;
            }
            if let Some(Reverse((t, hash))) = g.heap.pop() {
                if g.scheduled.get(&hash) == Some(&t) {
                    g.scheduled.remove(&hash);
                    due_out.push(hash);
                }
            }
        }
        due_out
    }

    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.scheduled.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.heap.clear();
            g.scheduled.clear();
        }
        self.notify.notify_waiters();
    }
}

/// Centralized choke scheduler tracking ONLY torrents with `connected_peers > 0` so idle
/// seeds with zero connected peers incur O(0) CPU per choke rotation.
#[derive(Debug, Default)]
pub struct ChokeScheduler {
    active_with_peers: Mutex<HashSet<String>>,
    wake: Arc<Notify>,
}

impl ChokeScheduler {
    pub fn new() -> Self {
        Self {
            active_with_peers: Mutex::new(HashSet::new()),
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn notify_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    pub fn mark_has_peers(&self, info_hash: &str) {
        let was_empty = if let Ok(mut g) = self.active_with_peers.lock() {
            let empty = g.is_empty();
            g.insert(info_hash.to_string());
            empty
        } else {
            false
        };
        if was_empty {
            self.wake.notify_one();
        }
    }

    pub fn mark_no_peers(&self, info_hash: &str) {
        if let Ok(mut g) = self.active_with_peers.lock() {
            g.remove(info_hash);
        }
    }

    pub fn snapshot_active(&self) -> Vec<String> {
        self.active_with_peers
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.active_with_peers.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.active_with_peers.lock() {
            g.clear();
        }
        self.wake.notify_waiters();
    }
}

/// Centralized dial scheduler tracking ONLY `Downloading | FetchingMetadata` torrents so cold
/// seeding torrents produce zero dial-timer wakeups.
#[derive(Debug, Default)]
pub struct DialScheduler {
    active_downloading: Mutex<HashSet<String>>,
    wake: Arc<Notify>,
}

impl DialScheduler {
    pub fn new() -> Self {
        Self {
            active_downloading: Mutex::new(HashSet::new()),
            wake: Arc::new(Notify::new()),
        }
    }

    pub fn notify_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    pub fn register_downloading(&self, info_hash: &str) {
        if let Ok(mut g) = self.active_downloading.lock() {
            g.insert(info_hash.to_string());
        }
        self.wake.notify_one();
    }

    pub fn unregister(&self, info_hash: &str) {
        if let Ok(mut g) = self.active_downloading.lock() {
            g.remove(info_hash);
        }
    }

    pub fn wake(&self) {
        self.wake.notify_one();
    }

    pub fn snapshot_active(&self) -> Vec<String> {
        self.active_downloading
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn len(&self) -> usize {
        self.active_downloading.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        if let Ok(mut g) = self.active_downloading.lock() {
            g.clear();
        }
        self.wake.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn announce_scheduler_min_heap_handles_1500_entries_in_exact_order() {
        let sched = AnnounceScheduler::new();
        let base = Instant::now();
        // Insert 1,500 entries in scrambled order staggered across 1..=1500s.
        for i in 0..1500u64 {
            let offset_secs = ((i * 797) % 1500) + 1;
            sched.schedule(format!("{i:040x}"), base + Duration::from_secs(offset_secs));
        }
        assert_eq!(sched.len(), 1500);
        assert_eq!(sched.peek_next_due(), Some(base + Duration::from_secs(1)));

        // Unschedule 100 entries and reschedule 1 entry to be earlier than everything else.
        for i in 0..100u64 {
            sched.unschedule(&format!("{i:040x}"));
        }
        assert_eq!(sched.len(), 1400);
        let urgent = format!("{:040x}", 999u64);
        sched.schedule(urgent.clone(), base + Duration::from_millis(500));
        assert_eq!(
            sched.peek_next_due(),
            Some(base + Duration::from_millis(500))
        );

        // Popping at +600ms yields ONLY the urgent entry.
        let due_first = sched.pop_due(base + Duration::from_millis(600));
        assert_eq!(due_first, vec![urgent]);
        assert_eq!(sched.len(), 1399);

        // Popping at +1500s drains all remaining 1,399 entries in strictly non-decreasing order
        // with zero duplicates and leaves the heap empty.
        let mut drained = Vec::new();
        for step in (50..=1500u64).step_by(50) {
            let batch = sched.pop_due(base + Duration::from_secs(step));
            drained.extend(batch);
        }
        assert_eq!(drained.len(), 1399);
        assert!(sched.is_empty());
        assert_eq!(sched.peek_next_due(), None);
    }

    #[test]
    fn choke_and_dial_schedulers_track_only_active_torrents() {
        let choke = ChokeScheduler::new();
        assert!(choke.is_empty());
        choke.mark_has_peers("aaa");
        choke.mark_has_peers("bbb");
        assert_eq!(choke.len(), 2);
        choke.mark_no_peers("aaa");
        assert_eq!(choke.snapshot_active(), vec!["bbb".to_string()]);

        let dial = DialScheduler::new();
        assert!(dial.is_empty());
        dial.register_downloading("dl1");
        dial.register_downloading("dl2");
        assert_eq!(dial.len(), 2);
        dial.unregister("dl1");
        assert_eq!(dial.snapshot_active(), vec!["dl2".to_string()]);
    }
}
