use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

pub const MIB: u64 = 1024 * 1024;
pub const DEFAULT_SOFT_RSS_BYTES: u64 = 180 * MIB;
pub const DEFAULT_HARD_RSS_BYTES: u64 = 216 * MIB;

/// Container cgroup memory budget detected at boot to keep steady-state + burst RSS
/// safely inside NAS container ceilings (e.g. `--memory=256m`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerMemoryBudget {
    pub limit_bytes: Option<u64>,
    pub constrained_256m: bool,
    pub allow_ffsubsync: bool,
    pub soft_rss_bytes: u64,
    pub hard_rss_bytes: u64,
    pub bt_in_flight_mem_budget_mib: usize,
    pub bt_write_queue_max_mib: usize,
    pub bt_read_cache_mib: usize,
    pub bt_rss_hard_ceiling_mib: usize,
    pub heavy_slot_permits: usize,
    pub medium_slot_permits: usize,
}

pub type MemoryBudget = ContainerMemoryBudget;

impl ContainerMemoryBudget {
    /// Detect container memory limit from Linux cgroup v2 (`/sys/fs/cgroup/memory.max`)
    /// or cgroup v1 (`/sys/fs/cgroup/memory/memory.limit_in_bytes`), falling back to
    /// unconstrained defaults on non-Linux hosts (e.g. macOS dev environments).
    pub fn detect() -> Self {
        let raw = std::fs::read_to_string("/sys/fs/cgroup/memory.max")
            .ok()
            .or_else(|| {
                std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes").ok()
            });
        let limit_bytes = raw.as_deref().and_then(Self::parse_cgroup_limit_str);
        Self::from_cgroup_limit(limit_bytes)
    }

    pub fn parse_cgroup_limit_str(raw: &str) -> Option<u64> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("max") {
            return None;
        }
        let parsed = trimmed.parse::<u64>().ok()?;
        // Kernel cgroup v1 reports ~2^63 when unlimited; ignore >= 1 TiB.
        if parsed == 0 || parsed >= 1024 * 1024 * MIB {
            None
        } else {
            Some(parsed)
        }
    }

    pub fn from_cgroup_limit(limit_bytes: Option<u64>) -> Self {
        let constrained_256m = limit_bytes.is_some_and(|b| b <= 384 * MIB);
        let allow_ffsubsync = limit_bytes.is_none_or(|b| b >= 512 * MIB);
        let (soft_rss_bytes, hard_rss_bytes) = match limit_bytes {
            Some(limit) if limit <= 384 * MIB => {
                let soft = (limit.saturating_mul(70) / 100).min(DEFAULT_SOFT_RSS_BYTES);
                let hard = (limit.saturating_mul(84) / 100).min(DEFAULT_HARD_RSS_BYTES);
                (soft.max(64 * MIB), hard.max(96 * MIB))
            }
            Some(limit) => (
                (limit.saturating_mul(70) / 100).max(DEFAULT_SOFT_RSS_BYTES),
                (limit.saturating_mul(84) / 100).max(DEFAULT_HARD_RSS_BYTES),
            ),
            None => (DEFAULT_SOFT_RSS_BYTES, DEFAULT_HARD_RSS_BYTES),
        };

        if constrained_256m {
            Self {
                limit_bytes,
                constrained_256m: true,
                allow_ffsubsync,
                soft_rss_bytes,
                hard_rss_bytes,
                bt_in_flight_mem_budget_mib: 32,
                bt_write_queue_max_mib: 24,
                bt_read_cache_mib: 8,
                bt_rss_hard_ceiling_mib: 200,
                heavy_slot_permits: 1,
                medium_slot_permits: 1,
            }
        } else {
            Self {
                limit_bytes,
                constrained_256m: false,
                allow_ffsubsync,
                soft_rss_bytes,
                hard_rss_bytes,
                bt_in_flight_mem_budget_mib: 96,
                bt_write_queue_max_mib: 64,
                bt_read_cache_mib: 32,
                bt_rss_hard_ceiling_mib: 512,
                heavy_slot_permits: 1,
                medium_slot_permits: 2,
            }
        }
    }
}

impl Default for ContainerMemoryBudget {
    fn default() -> Self {
        Self::detect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPressureLevel {
    Normal,
    Soft,
    Hard,
}

/// Samples current process RSS and classifies memory pressure against `ContainerMemoryBudget`.
#[derive(Debug, Clone)]
pub struct MemoryPressureMonitor {
    budget: ContainerMemoryBudget,
}

impl MemoryPressureMonitor {
    pub fn new(budget: ContainerMemoryBudget) -> Self {
        Self { budget }
    }

    pub fn detect() -> Self {
        Self::new(ContainerMemoryBudget::detect())
    }

    pub fn budget(&self) -> &ContainerMemoryBudget {
        &self.budget
    }

    /// Reads resident set size in bytes from `/proc/self/statm` on Linux.
    /// Returns `None` on platforms without procfs (e.g. macOS).
    pub fn sample_rss_bytes(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
                if let Some(bytes) = Self::parse_proc_status_vmrss_bytes(&status) {
                    return Some(bytes);
                }
            }
            if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
                return Self::parse_proc_statm_rss_bytes(&statm, 4096);
            }
            None
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    pub fn parse_proc_statm_rss_bytes(raw: &str, page_size: u64) -> Option<u64> {
        let mut parts = raw.split_whitespace();
        let _total_pages = parts.next()?;
        let resident_pages = parts.next()?.parse::<u64>().ok()?;
        Some(resident_pages.saturating_mul(page_size))
    }

    pub fn parse_proc_status_vmrss_bytes(raw: &str) -> Option<u64> {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb_str = rest.split_whitespace().next()?;
                let kb = kb_str.parse::<u64>().ok()?;
                return Some(kb.saturating_mul(1024));
            }
        }
        None
    }

    pub fn evaluate_rss(&self, rss_bytes: Option<u64>) -> MemoryPressureLevel {
        match rss_bytes {
            Some(rss) if rss >= self.budget.hard_rss_bytes => MemoryPressureLevel::Hard,
            Some(rss) if rss >= self.budget.soft_rss_bytes => MemoryPressureLevel::Soft,
            _ => MemoryPressureLevel::Normal,
        }
    }

    pub fn pressure_level(&self) -> MemoryPressureLevel {
        self.evaluate_rss(self.sample_rss_bytes())
    }

    pub fn is_under_pressure(&self) -> bool {
        self.pressure_level() != MemoryPressureLevel::Normal
    }
}

impl Default for MemoryPressureMonitor {
    fn default() -> Self {
        Self::detect()
    }
}

/// Fixed-capacity FIFO ring buffer for bounded telemetry/history without heap creep.
#[derive(Debug, Clone)]
pub struct BoundedRing<T> {
    cap: usize,
    items: VecDeque<T>,
}

impl<T> BoundedRing<T> {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            cap,
            items: VecDeque::with_capacity(cap),
        }
    }

    pub fn push(&mut self, item: T) -> Option<T> {
        let evicted = if self.items.len() >= self.cap {
            self.items.pop_front()
        } else {
            None
        };
        self.items.push_back(item);
        evicted
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        self.items.iter()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

/// Safe, bounded LRU cache backed by `HashMap` + `VecDeque` (`#![forbid(unsafe_code)]`).
#[derive(Debug, Clone)]
pub struct LruCache<K, V> {
    cap: usize,
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> LruCache<K, V>
where
    K: Eq + Hash + Clone,
{
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            cap,
            map: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        if self.map.contains_key(key) {
            self.touch(key);
            self.map.get(key)
        } else {
            None
        }
    }

    pub fn peek(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.map.contains_key(&key) {
            self.touch(&key);
            return self.map.insert(key, value);
        }
        while self.map.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value)
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.map.remove(key)
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn touch(&mut self, key: &K) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_clamps_for_256m_container() {
        assert_eq!(
            ContainerMemoryBudget::parse_cgroup_limit_str("268435456\n"),
            Some(256 * MIB)
        );
        assert_eq!(ContainerMemoryBudget::parse_cgroup_limit_str("max\n"), None);

        let b256 = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        assert!(b256.constrained_256m);
        assert!(!b256.allow_ffsubsync);
        assert_eq!(b256.bt_in_flight_mem_budget_mib, 32);
        assert_eq!(b256.bt_write_queue_max_mib, 24);
        assert_eq!(b256.bt_read_cache_mib, 8);
        assert_eq!(b256.bt_rss_hard_ceiling_mib, 200);
        assert_eq!(b256.medium_slot_permits, 1);
        assert_eq!(b256.heavy_slot_permits, 1);

        let b1024 = ContainerMemoryBudget::from_cgroup_limit(Some(1024 * MIB));
        assert!(!b1024.constrained_256m);
        assert!(b1024.allow_ffsubsync);
        assert_eq!(b1024.medium_slot_permits, 2);
    }

    #[test]
    fn pressure_monitor_parses_proc_and_classifies_thresholds() {
        let mon = MemoryPressureMonitor::new(ContainerMemoryBudget::from_cgroup_limit(None));
        assert_eq!(mon.budget().soft_rss_bytes, 180 * MIB);
        assert_eq!(mon.budget().hard_rss_bytes, 216 * MIB);
        assert_eq!(
            mon.evaluate_rss(Some(100 * MIB)),
            MemoryPressureLevel::Normal
        );
        assert_eq!(mon.evaluate_rss(Some(185 * MIB)), MemoryPressureLevel::Soft);
        assert_eq!(mon.evaluate_rss(Some(220 * MIB)), MemoryPressureLevel::Hard);

        assert_eq!(
            MemoryPressureMonitor::parse_proc_statm_rss_bytes("50000 2048 1000 1 0 100 0", 4096),
            Some(2048 * 4096)
        );
        assert_eq!(
            MemoryPressureMonitor::parse_proc_status_vmrss_bytes(
                "Name:\tmonarr\nVmRSS:\t  81920 kB\n"
            ),
            Some(81920 * 1024)
        );
    }

    #[test]
    fn bounded_ring_and_lru_evict_oldest_deterministically() {
        let mut ring = BoundedRing::new(2);
        assert_eq!(ring.push(1), None);
        assert_eq!(ring.push(2), None);
        assert_eq!(ring.push(3), Some(1));
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![2, 3]);

        let mut lru = LruCache::new(2);
        lru.insert("a", 1);
        lru.insert("b", 2);
        assert_eq!(lru.get(&"a"), Some(&1)); // refreshes "a"
        lru.insert("c", 3); // evicts "b"
        assert_eq!(lru.peek(&"b"), None);
        assert_eq!(lru.peek(&"a"), Some(&1));
        assert_eq!(lru.peek(&"c"), Some(&3));
    }
}
