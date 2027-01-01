use monarr_core::{MonarrError, Result};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PRESSURE_CACHE_TTL: Duration = Duration::from_millis(200);

pub const MIB: u64 = 1024 * 1024;
pub const DEFAULT_SOFT_RSS_BYTES: u64 = 180 * MIB;
pub const DEFAULT_HARD_RSS_BYTES: u64 = 216 * MIB;

/// Container cgroup memory budget detected at boot to keep steady-state + burst RSS
/// safely inside NAS container ceilings (e.g. `--memory=256m`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerMemoryBudget {
    pub limit_bytes: Option<u64>,
    pub constrained_256m: bool,
    pub allow_audio_sync: bool,
    pub soft_rss_bytes: u64,
    pub hard_rss_bytes: u64,
    pub heavy_slot_permits: usize,
    pub medium_slot_permits: usize,
}

pub type MemoryBudget = ContainerMemoryBudget;

/// Read only controller roots and validated descendants of the current cgroup.
/// A private cgroup namespace reports "/" here. A host namespace can instead
/// put a container several levels below the mount or hide some ancestors.
fn cgroup_roots(controller: &str) -> Vec<PathBuf> {
    let base = Path::new("/sys/fs/cgroup");
    let mut roots = vec![base.to_owned(), base.join(controller)];
    if let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in groups.lines() {
            let mut fields = line.splitn(3, ':');
            let (Some(_), Some(controllers), Some(group)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let root = if controllers.is_empty() {
                base.to_owned()
            } else if controllers.split(',').any(|c| c == controller) {
                base.join(controller)
            } else {
                continue;
            };
            let relative = Path::new(group.trim_start_matches('/'));
            if relative
                .components()
                .all(|p| matches!(p, std::path::Component::Normal(_)))
            {
                for part in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
                    roots.push(root.join(part));
                }
            }
        }
    }
    roots
}

#[derive(Debug, Clone)]
struct MemoryCgroup {
    path: PathBuf,
    v2: bool,
    limit: u64,
}

impl MemoryCgroup {
    fn detect() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        cgroup_roots("memory")
            .into_iter()
            .filter_map(|path| {
                let (v2, raw) = match std::fs::read_to_string(path.join("memory.max")) {
                    Ok(raw) => (true, raw),
                    Err(_) => (
                        false,
                        std::fs::read_to_string(path.join("memory.limit_in_bytes")).ok()?,
                    ),
                };
                let limit = ContainerMemoryBudget::parse_cgroup_limit_str(&raw)?;
                Some(Self { path, v2, limit })
            })
            .min_by_key(|g| g.limit)
    }

    fn working_set(&self) -> Option<u64> {
        let file = if self.v2 {
            "memory.current"
        } else {
            "memory.usage_in_bytes"
        };
        let total = std::fs::read_to_string(self.path.join(file))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let stats = std::fs::read_to_string(self.path.join("memory.stat")).unwrap_or_default();
        Some(Self::active_bytes(total, &stats, self.v2))
    }

    // Include worker processes, shared mappings and kernel charges. Reclaimable
    // inactive file cache grows while streaming and would otherwise stop all jobs.
    fn active_bytes(total: u64, stats: &str, v2: bool) -> u64 {
        let key = if v2 {
            "inactive_file"
        } else {
            "total_inactive_file"
        };
        let inactive = stats
            .lines()
            .find_map(|line| {
                let mut values = line.split_whitespace();
                if values.next()? == key {
                    values.next()?.parse::<u64>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        total.saturating_sub(inactive)
    }
}

/// Live cgroup counters for diagnostics, including groups without a hard limit.
/// Prefer the process's own group to its ancestors in a shared namespace.
pub fn cgroup_diagnostics() -> serde_json::Value {
    use serde_json::json;
    let paths = cgroup_roots("memory");
    let mut ceiling = None::<u64>;
    let mut counters = None;
    let mut unlimited = false;
    for path in paths.iter().skip(2).chain(paths.iter().take(2)) {
        for (v2, usage, limit) in [
            (true, "memory.current", "memory.max"),
            (false, "memory.usage_in_bytes", "memory.limit_in_bytes"),
        ] {
            if let Ok(raw) = std::fs::read_to_string(path.join(limit)) {
                let raw = raw.trim();
                if raw == "max" || (!v2 && raw.parse::<u64>().is_ok_and(|v| v >= (1 << 60))) {
                    unlimited = true;
                } else if let Ok(bytes) = raw.parse::<u64>() {
                    ceiling = Some(ceiling.map_or(bytes, |prev| prev.min(bytes)));
                }
            }
            if counters.is_some() {
                continue;
            }
            let Some(bytes) = std::fs::read_to_string(path.join(usage))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
            else {
                continue;
            };
            let key = if v2 {
                "inactive_file"
            } else {
                "total_inactive_file"
            };
            let inactive = std::fs::read_to_string(path.join("memory.stat"))
                .ok()
                .and_then(|raw| {
                    raw.lines().find_map(|line| {
                        let (field, value) = line.split_once(' ')?;
                        (field == key)
                            .then(|| value.trim().parse::<u64>().ok())
                            .flatten()
                    })
                });
            counters = Some(json!({
                "source": usage, "usage_bytes": bytes,
                "working_set_bytes": inactive.map(|v| bytes.saturating_sub(v))
            }));
        }
    }
    let mut result = counters.unwrap_or_else(|| json!({}));
    result["limit_bytes"] = json!(ceiling);
    result["unlimited"] = json!(ceiling.is_none() && unlimited);
    result
}

/// Check the host and container limits before loading a local model.
pub fn check_model_headroom(required_mib: u64) -> Result<()> {
    // Keep room for other services. The host and this process's cgroup can have different limits.
    let cg = cgroup_diagnostics();
    let container = cg["limit_bytes"]
        .as_u64()
        .zip(cg["usage_bytes"].as_u64())
        .map(|(max, used)| max.saturating_sub(used) / MIB);
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("MemAvailable:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
        })
        .map(|kb| kb / 1024);
    if let Some(free) = host.into_iter().chain(container).min() {
        if free < required_mib + 512 {
            return Err(MonarrError::Policy(format!("Only {free} MiB available. This model needs about {required_mib} MiB plus 512 MiB free. Choose a smaller model or try later.")));
        }
    }
    Ok(())
}

fn quota_cpus(quota: &str, period: &str) -> Option<usize> {
    let quota = quota.trim().parse::<u64>().ok().filter(|n| *n > 0)?;
    let period = period.trim().parse::<u64>().ok()?;
    usize::try_from(quota.checked_div(period)?.max(1)).ok()
}

fn detected_cpus() -> usize {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    if !cfg!(target_os = "linux") || available == 1 {
        return available;
    }
    cgroup_roots("cpu")
        .into_iter()
        .filter_map(|path| {
            if let Ok(max) = std::fs::read_to_string(path.join("cpu.max")) {
                let mut parts = max.split_whitespace();
                quota_cpus(parts.next()?, parts.next()?)
            } else {
                quota_cpus(
                    &std::fs::read_to_string(path.join("cpu.cfs_quota_us")).ok()?,
                    &std::fs::read_to_string(path.join("cpu.cfs_period_us")).ok()?,
                )
            }
        })
        .fold(available, usize::min)
}

/// Parse host physical RAM (`MemTotal:`) in bytes from Linux `/proc/meminfo`.
pub fn parse_proc_meminfo_memtotal_bytes(raw: &str) -> Option<u64> {
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let mut parts = rest.split_whitespace();
            let value = parts.next()?.parse::<u64>().ok()?;
            if value == 0 {
                return None;
            }
            let multiplier = match parts.next() {
                None | Some("kB" | "KB" | "KiB") => 1024,
                Some("B") => 1,
                Some("mB" | "MB" | "MiB") => MIB,
                Some("gB" | "GB" | "GiB") => 1024 * MIB,
                Some(_) => return None,
            };
            return Some(value.saturating_mul(multiplier));
        }
    }
    None
}

/// Read host physical RAM (`MemTotal:`) from `/proc/meminfo` on Linux.
/// Returns `None` on platforms without procfs (e.g. macOS).
pub fn detect_linux_memtotal_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read_to_string("/proc/meminfo").ok()?;
        parse_proc_meminfo_memtotal_bytes(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

impl ContainerMemoryBudget {
    /// Detect container memory limit from Linux cgroup v2 (`/sys/fs/cgroup/memory.max`)
    /// or cgroup v1 (`/sys/fs/cgroup/memory/memory.limit_in_bytes`). On uncapped Linux
    /// hosts, derive a bounded process budget from `/proc/meminfo` `MemTotal:`; fall
    /// back to unconstrained defaults on non-Linux hosts (e.g. macOS dev environments).
    pub fn detect() -> Self {
        let limit = MemoryCgroup::detect().map(|cg| cg.limit);
        let host_mem_total = if limit.is_none() {
            detect_linux_memtotal_bytes()
        } else {
            None
        };
        Self::from_cgroup_and_host_memory(limit, host_mem_total).with_cpu_limit(detected_cpus())
    }

    /// Build a budget from an explicit cgroup limit when set, or scale an uncapped
    /// host budget from `MemTotal` (`(mem_total / 8)` clamped to `[512 MiB, 2048 MiB]`,
    /// capped at half of host RAM on tiny systems).
    pub fn from_cgroup_and_host_memory(
        cgroup_limit: Option<u64>,
        host_mem_total: Option<u64>,
    ) -> Self {
        let effective_limit = cgroup_limit.or_else(|| {
            host_mem_total.map(|mem_total| {
                let scaled = (mem_total / 8).clamp(512 * MIB, 2048 * MIB);
                let half_host = (mem_total / 2).max(1);
                scaled.min(half_host)
            })
        });
        Self::from_cgroup_limit(effective_limit)
    }

    fn with_cpu_limit(mut self, cpus: usize) -> Self {
        self.medium_slot_permits = self.medium_slot_permits.min(cpus.max(1));
        self.heavy_slot_permits = self.heavy_slot_permits.min(cpus.max(1));
        self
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
        let allow_audio_sync = limit_bytes.is_none_or(|b| b >= 512 * MIB);
        let (soft_rss_bytes, hard_rss_bytes) = match limit_bytes {
            Some(limit) if limit <= 384 * MIB => {
                let soft = (limit.saturating_mul(70) / 100).min(DEFAULT_SOFT_RSS_BYTES);
                let hard = (limit.saturating_mul(84) / 100).min(DEFAULT_HARD_RSS_BYTES);
                // Even the smallest cgroup must reach Hard before the OOM limit.
                (soft, hard)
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
                allow_audio_sync,
                soft_rss_bytes,
                hard_rss_bytes,
                heavy_slot_permits: 1,
                medium_slot_permits: 1,
            }
        } else {
            Self {
                limit_bytes,
                constrained_256m: false,
                allow_audio_sync,
                soft_rss_bytes,
                hard_rss_bytes,
                heavy_slot_permits: 1,
                medium_slot_permits: 2,
            }
        }
    }

    /// Conservative concurrent child-process cap scaled to container headroom.
    pub fn max_child_processes(&self) -> usize {
        if self.constrained_256m {
            2
        } else {
            (self.heavy_slot_permits + self.medium_slot_permits + 1).clamp(3, 6)
        }
    }

    /// Aggregate transient working-memory reservation ceiling inside this budget.
    pub fn max_reserved_memory_bytes(&self) -> u64 {
        if self.constrained_256m {
            self.limit_bytes
                .unwrap_or(256 * MIB)
                .saturating_mul(3)
                .saturating_div(8)
                .clamp(48 * MIB, 96 * MIB)
        } else if let Some(limit) = self.limit_bytes {
            (limit / 2).clamp(128 * MIB, 1024 * MIB)
        } else {
            512 * MIB
        }
    }

    /// Minimum unreserved free disk floor retained when issuing scratch reservations.
    pub fn default_scratch_floor_bytes(&self) -> u64 {
        if self.constrained_256m {
            256 * MIB
        } else {
            512 * MIB
        }
    }

    /// Total waiting queue ceiling across priority classes.
    pub fn max_queue_waiters(&self) -> usize {
        if self.constrained_256m {
            32
        } else {
            128
        }
    }

    /// Queue entries held back exclusively for playback, tracker deadlines, and interactive work.
    pub fn reserved_queue_waiters(&self) -> usize {
        if self.constrained_256m {
            4
        } else {
            8
        }
    }

    /// Bounded concurrency for 0%-CPU native packet-copy/remux HLS streams, decoupled
    /// from the 1-permit `Heavy`/`Ffmpeg` video-transcode semaphore.
    pub fn hls_remux_slot_permits(&self) -> usize {
        if self.constrained_256m {
            2
        } else {
            4
        }
    }
}

impl Default for ContainerMemoryBudget {
    fn default() -> Self {
        Self::detect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum MemoryPressureLevel {
    Normal,
    Soft,
    Hard,
}

const NO_SIMULATED_RSS: u64 = u64::MAX;

/// Samples current process RSS and classifies memory pressure against `ContainerMemoryBudget`.
#[derive(Debug, Clone)]
pub struct MemoryPressureMonitor {
    budget: ContainerMemoryBudget,
    cgroup: Option<MemoryCgroup>,
    simulated_rss_bytes: Arc<AtomicU64>,
    cached_sample: Arc<Mutex<Option<(Instant, MemoryPressureLevel)>>>,
    #[cfg(test)]
    sample_count: Arc<AtomicU64>,
}

impl MemoryPressureMonitor {
    pub fn new(budget: ContainerMemoryBudget) -> Self {
        let cgroup = budget
            .limit_bytes
            .and_then(|limit| MemoryCgroup::detect().filter(|group| group.limit == limit));
        Self {
            budget,
            cgroup,
            simulated_rss_bytes: Arc::new(AtomicU64::new(NO_SIMULATED_RSS)),
            cached_sample: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            sample_count: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn detect() -> Self {
        Self::new(ContainerMemoryBudget::detect())
    }

    /// Override sampled RSS for deterministic pressure and recovery testing.
    pub fn with_simulated_rss_bytes(self, rss_bytes: Option<u64>) -> Self {
        self.set_simulated_rss_bytes(rss_bytes);
        self
    }

    /// Update or clear the simulated RSS override seen by `pressure_level()`.
    pub fn set_simulated_rss_bytes(&self, rss_bytes: Option<u64>) {
        let encoded = rss_bytes.map_or(NO_SIMULATED_RSS, |b| b.min(NO_SIMULATED_RSS - 1));
        self.simulated_rss_bytes.store(encoded, Ordering::SeqCst);
        let mut cache = self.cached_sample.lock().unwrap_or_else(|e| e.into_inner());
        *cache = None;
    }

    pub fn simulated_rss_bytes(&self) -> Option<u64> {
        match self.simulated_rss_bytes.load(Ordering::SeqCst) {
            NO_SIMULATED_RSS => None,
            val => Some(val),
        }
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
                return Self::parse_proc_statm_rss_bytes(&statm, Self::os_page_size_bytes());
            }
            None
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    #[cfg(any(target_os = "linux", test))]
    fn os_page_size_bytes() -> u64 {
        #[cfg(unix)]
        {
            u64::try_from(rustix::param::page_size())
                .ok()
                .filter(|&sz| sz > 0)
                .unwrap_or(4096)
        }
        #[cfg(not(unix))]
        {
            4096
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
        if let Some(simulated) = self.simulated_rss_bytes() {
            return self.evaluate_rss(Some(simulated));
        }
        {
            let cache = self.cached_sample.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((sampled_at, level)) = *cache {
                if sampled_at.elapsed() < PRESSURE_CACHE_TTL {
                    return level;
                }
            }
        }
        #[cfg(test)]
        self.sample_count.fetch_add(1, Ordering::Relaxed);
        let group = self.cgroup.as_ref().and_then(MemoryCgroup::working_set);
        let level = self.evaluate_rss(self.sample_rss_bytes().max(group));
        {
            let mut cache = self.cached_sample.lock().unwrap_or_else(|e| e.into_inner());
            *cache = Some((Instant::now(), level));
        }
        level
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
    fn quota_and_working_set_respect_controller_limits() {
        assert_eq!(quota_cpus("max", "100000"), None);
        assert_eq!(quota_cpus("-1", "100000"), None);
        assert_eq!(quota_cpus("100000", "0"), None);
        assert_eq!(quota_cpus("50000", "100000"), Some(1));
        assert_eq!(quota_cpus("250000", "100000"), Some(2));
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(1024 * MIB));
        assert_eq!(budget.clone().with_cpu_limit(1).medium_slot_permits, 1);
        assert_eq!(budget.with_cpu_limit(16).medium_slot_permits, 2);
        let tiny = ContainerMemoryBudget::from_cgroup_limit(Some(64 * MIB));
        assert!(tiny.soft_rss_bytes < tiny.hard_rss_bytes);
        assert!(tiny.hard_rss_bytes < 64 * MIB);
        let stats = "inactive_file 12\ntotal_inactive_file 34\n";
        assert_eq!(MemoryCgroup::active_bytes(100, stats, true), 88);
        assert_eq!(MemoryCgroup::active_bytes(100, stats, false), 66);
        assert_eq!(
            MemoryCgroup::active_bytes(100, "inactive_file bad", true),
            100
        );
    }

    #[test]
    fn budget_clamps_for_256m_container() {
        assert_eq!(
            ContainerMemoryBudget::parse_cgroup_limit_str("268435456\n"),
            Some(256 * MIB)
        );
        assert_eq!(ContainerMemoryBudget::parse_cgroup_limit_str("max\n"), None);

        let b256 = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        assert!(b256.constrained_256m);
        assert!(!b256.allow_audio_sync);
        assert_eq!(b256.medium_slot_permits, 1);
        assert_eq!(b256.heavy_slot_permits, 1);

        let page_sz = MemoryPressureMonitor::os_page_size_bytes();
        assert!(page_sz >= 4096 && page_sz.is_power_of_two());

        let b1024 = ContainerMemoryBudget::from_cgroup_limit(Some(1024 * MIB));
        assert!(!b1024.constrained_256m);
        assert!(b1024.allow_audio_sync);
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
    fn uncapped_host_memtotal_scales_budget_while_cgroup_limit_wins() {
        let meminfo = "MemTotal:       16108928 kB\nMemFree:         1781060 kB\n";
        assert_eq!(
            parse_proc_meminfo_memtotal_bytes(meminfo),
            Some(16_108_928 * 1024)
        );
        assert_eq!(parse_proc_meminfo_memtotal_bytes("MemTotal: 0 kB\n"), None);
        assert_eq!(
            parse_proc_meminfo_memtotal_bytes("MemFree: 1024 kB\n"),
            None
        );
        assert_eq!(
            parse_proc_meminfo_memtotal_bytes("MemTotal: 16 bananas\n"),
            None
        );

        // Uncapped 16 GiB host derives a 2048 MiB budget (~1433 MiB soft / ~1720 MiB hard).
        let host16g =
            ContainerMemoryBudget::from_cgroup_and_host_memory(None, Some(16 * 1024 * MIB));
        assert_eq!(host16g.limit_bytes, Some(2048 * MIB));
        assert!(!host16g.constrained_256m);
        assert!(host16g.allow_audio_sync);
        assert_eq!(
            host16g.soft_rss_bytes,
            (2048 * MIB).saturating_mul(70) / 100
        );
        assert_eq!(
            host16g.hard_rss_bytes,
            (2048 * MIB).saturating_mul(84) / 100
        );
        let mon16g = MemoryPressureMonitor::new(host16g);
        assert_eq!(
            mon16g.evaluate_rss(Some(226 * MIB)),
            MemoryPressureLevel::Normal
        );
        assert_eq!(
            mon16g.evaluate_rss(Some(1500 * MIB)),
            MemoryPressureLevel::Soft
        );
        assert_eq!(
            mon16g.evaluate_rss(Some(1800 * MIB)),
            MemoryPressureLevel::Hard
        );

        // Uncapped 16108928 kB NAS host keeps 226 MiB steady-state RSS in Normal pressure.
        let nas = ContainerMemoryBudget::from_cgroup_and_host_memory(
            None,
            parse_proc_meminfo_memtotal_bytes(meminfo),
        );
        assert_eq!(
            MemoryPressureMonitor::new(nas).evaluate_rss(Some(226 * MIB)),
            MemoryPressureLevel::Normal
        );

        // Clamp bounds on small, large, and tiny uncapped hosts.
        let host2g = ContainerMemoryBudget::from_cgroup_and_host_memory(None, Some(2 * 1024 * MIB));
        assert_eq!(host2g.limit_bytes, Some(512 * MIB));
        let host64g =
            ContainerMemoryBudget::from_cgroup_and_host_memory(None, Some(64 * 1024 * MIB));
        assert_eq!(host64g.limit_bytes, Some(2048 * MIB));
        let tiny512m = ContainerMemoryBudget::from_cgroup_and_host_memory(None, Some(512 * MIB));
        assert_eq!(tiny512m.limit_bytes, Some(256 * MIB));
        assert!(tiny512m.constrained_256m);

        // Explicit 256 MiB cgroup strictly overrides a 16 GiB host's MemTotal.
        let capped256m = ContainerMemoryBudget::from_cgroup_and_host_memory(
            Some(256 * MIB),
            Some(16 * 1024 * MIB),
        );
        assert_eq!(capped256m.limit_bytes, Some(256 * MIB));
        assert!(capped256m.constrained_256m);
        assert!(!capped256m.allow_audio_sync);
        assert!(capped256m.hard_rss_bytes < 216 * MIB);
        assert_eq!(
            MemoryPressureMonitor::new(capped256m).evaluate_rss(Some(220 * MIB)),
            MemoryPressureLevel::Hard
        );

        // Without either cgroup or host MemTotal, preserve the 180/216 MiB baseline contract.
        let fallback = ContainerMemoryBudget::from_cgroup_and_host_memory(None, None);
        assert_eq!(fallback.limit_bytes, None);
        assert_eq!(fallback.soft_rss_bytes, DEFAULT_SOFT_RSS_BYTES);
        assert_eq!(fallback.hard_rss_bytes, DEFAULT_HARD_RSS_BYTES);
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

    #[test]
    fn memory_and_scratch_reservations_bound_and_release_cleanly() {
        let b256 = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let b1024 = ContainerMemoryBudget::from_cgroup_limit(Some(1024 * MIB));
        assert!(b256.max_child_processes() < b1024.max_child_processes());
        assert!(b256.max_reserved_memory_bytes() < b1024.max_reserved_memory_bytes());
        assert!(b256.max_queue_waiters() < b1024.max_queue_waiters());

        let mon = MemoryPressureMonitor::new(b256.clone());
        assert_eq!(mon.pressure_level(), MemoryPressureLevel::Normal);
        mon.set_simulated_rss_bytes(Some(b256.soft_rss_bytes));
        assert_eq!(mon.pressure_level(), MemoryPressureLevel::Soft);
        mon.set_simulated_rss_bytes(Some(b256.hard_rss_bytes));
        assert_eq!(mon.pressure_level(), MemoryPressureLevel::Hard);
        mon.set_simulated_rss_bytes(Some(32 * MIB));
        assert_eq!(mon.pressure_level(), MemoryPressureLevel::Normal);
        mon.set_simulated_rss_bytes(None);

        let ttl_mon = MemoryPressureMonitor::new(b256.clone());
        for _ in 0..1000 {
            let _ = ttl_mon.pressure_level();
        }
        assert_eq!(ttl_mon.sample_count.load(Ordering::Relaxed), 1);
        // Simulated override bypasses cache immediately without counting as a procfs sample.
        ttl_mon.set_simulated_rss_bytes(Some(b256.hard_rss_bytes));
        assert_eq!(ttl_mon.pressure_level(), MemoryPressureLevel::Hard);
        assert_eq!(ttl_mon.sample_count.load(Ordering::Relaxed), 1);
        // Clearing simulated override invalidates the cache so the next call re-samples.
        ttl_mon.set_simulated_rss_bytes(None);
        let _ = ttl_mon.pressure_level();
        assert_eq!(ttl_mon.sample_count.load(Ordering::Relaxed), 2);

        let mem_pool = MemoryReservationPool::new(64 * MIB);
        let g1 = mem_pool.try_reserve(40 * MIB).unwrap();
        assert!(matches!(
            mem_pool.try_reserve(32 * MIB),
            Err(MonarrError::RateLimited { .. })
        ));
        assert!(matches!(
            mem_pool.try_reserve(128 * MIB),
            Err(MonarrError::Policy(_))
        ));
        drop(g1);
        let g2 = mem_pool.try_reserve(64 * MIB).unwrap();
        drop(g2);
        let msnap = mem_pool.snapshot();
        assert_eq!(msnap.reserved_bytes, 0);
        assert_eq!(msnap.active_reservations, 0);
        assert_eq!(msnap.peak_reserved_bytes, 64 * MIB);
        assert_eq!(msnap.rejections, 2);

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir_path = std::env::temp_dir().join(format!(
            "monarr-kernel-mem-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir_path).unwrap();
        let dir = TempDirGuard(dir_path.clone());
        let scratch = ScratchPool::new(0, Some(100));
        let p1 = dir.0.join("alpha");
        let p2 = dir.0.join("beta");
        let s1 = scratch.reserve_many(&[(&p2, 40), (&p1, 30)]).unwrap();
        assert_eq!(scratch.snapshot().total_reserved_bytes, 70);
        assert!(matches!(
            scratch.reserve(&p1, 40),
            Err(MonarrError::RateLimited { .. })
        ));
        drop(s1);
        let ssnap = scratch.snapshot();
        assert_eq!(ssnap.total_reserved_bytes, 0);
        assert_eq!(ssnap.active_devices, 0);
        assert_eq!(ssnap.commits, 1);
        assert_eq!(ssnap.releases, 1);
        assert_eq!(ssnap.rejections, 1);

        // ParentDir suffix traversal must be rejected.
        let escaped = dir.0.join("nonexistent/../escape");
        assert!(matches!(
            scratch.reserve(&escaped, 10),
            Err(MonarrError::Storage(_))
        ));
    }
}

/// Snapshot of bounded working-memory reservations.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct MemoryReservationSnapshot {
    pub limit_bytes: u64,
    pub reserved_bytes: u64,
    pub active_reservations: usize,
    pub peak_reserved_bytes: u64,
    pub rejections: u64,
}

#[derive(Debug)]
struct MemoryReservationState {
    limit_bytes: u64,
    reserved_bytes: u64,
    active_reservations: usize,
    peak_reserved_bytes: u64,
    rejections: u64,
}

/// Drop-safe RAII guard holding a bounded memory reservation in `MemoryReservationPool`.
#[derive(Debug)]
pub struct MemoryReservationGuard {
    state: Arc<Mutex<MemoryReservationState>>,
    bytes: u64,
}

impl MemoryReservationGuard {
    pub fn reserved_bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for MemoryReservationGuard {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.reserved_bytes = guard.reserved_bytes.saturating_sub(self.bytes);
        guard.active_reservations = guard.active_reservations.saturating_sub(1);
    }
}

/// Bounded transient-memory reservation pool that prevents unguarded heap bursts.
#[derive(Debug, Clone)]
pub struct MemoryReservationPool {
    state: Arc<Mutex<MemoryReservationState>>,
}

impl MemoryReservationPool {
    pub fn new(limit_bytes: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(MemoryReservationState {
                limit_bytes,
                reserved_bytes: 0,
                active_reservations: 0,
                peak_reserved_bytes: 0,
                rejections: 0,
            })),
        }
    }

    pub fn try_reserve(&self, bytes: u64) -> Result<MemoryReservationGuard> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if bytes > guard.limit_bytes {
            guard.rejections = guard.rejections.saturating_add(1);
            return Err(MonarrError::Policy(format!(
                "requested memory reservation {bytes} bytes exceeds {} byte limit",
                guard.limit_bytes
            )));
        }
        let next = guard
            .reserved_bytes
            .checked_add(bytes)
            .filter(|&sum| sum <= guard.limit_bytes);
        let Some(next) = next else {
            guard.rejections = guard.rejections.saturating_add(1);
            return Err(MonarrError::RateLimited {
                retry_after_ms: 500,
            });
        };
        guard.reserved_bytes = next;
        guard.active_reservations = guard.active_reservations.saturating_add(1);
        guard.peak_reserved_bytes = guard.peak_reserved_bytes.max(next);
        Ok(MemoryReservationGuard {
            state: Arc::clone(&self.state),
            bytes,
        })
    }

    pub fn snapshot(&self) -> MemoryReservationSnapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        MemoryReservationSnapshot {
            limit_bytes: guard.limit_bytes,
            reserved_bytes: guard.reserved_bytes,
            active_reservations: guard.active_reservations,
            peak_reserved_bytes: guard.peak_reserved_bytes,
            rejections: guard.rejections,
        }
    }
}

/// Snapshot of bounded per-device scratch reservations.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ScratchSnapshot {
    pub total_reserved_bytes: u64,
    pub peak_reserved_bytes: u64,
    pub active_devices: usize,
    pub rejections: u64,
    pub commits: u64,
    pub releases: u64,
}

#[derive(Debug, Default)]
struct DeviceScratchState {
    reserved_bytes: u64,
    active_count: usize,
    free_floor_override: Option<u64>,
}

#[derive(Debug)]
struct ScratchLedger {
    default_floor_bytes: u64,
    max_total_reserved_bytes: Option<u64>,
    devices: BTreeMap<u64, DeviceScratchState>,
    total_reserved_bytes: u64,
    peak_reserved_bytes: u64,
    rejections: u64,
    commits: u64,
    releases: u64,
}

impl ScratchLedger {
    fn device_floor(&self, dev_id: u64) -> u64 {
        self.devices
            .get(&dev_id)
            .and_then(|d| d.free_floor_override)
            .unwrap_or(self.default_floor_bytes)
    }

    fn cleanup_if_idle(&mut self, dev_id: u64) {
        let remove = self.devices.get(&dev_id).is_some_and(|d| {
            d.reserved_bytes == 0 && d.active_count == 0 && d.free_floor_override.is_none()
        });
        if remove {
            self.devices.remove(&dev_id);
        }
    }
}

/// Drop-safe RAII guard releasing scratch reservations across one or more devices.
#[derive(Debug)]
pub struct ScratchReservationGuard {
    ledger: Arc<Mutex<ScratchLedger>>,
    allocations: Vec<(u64, u64)>,
}

impl ScratchReservationGuard {
    pub fn total_reserved_bytes(&self) -> u64 {
        self.allocations.iter().map(|(_, b)| *b).sum()
    }
}

impl Drop for ScratchReservationGuard {
    fn drop(&mut self) {
        let mut guard = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        for (dev_id, bytes) in &self.allocations {
            if let Some(dev) = guard.devices.get_mut(dev_id) {
                dev.reserved_bytes = dev.reserved_bytes.saturating_sub(*bytes);
                dev.active_count = dev.active_count.saturating_sub(1);
            }
            guard.cleanup_if_idle(*dev_id);
            guard.total_reserved_bytes = guard.total_reserved_bytes.saturating_sub(*bytes);
        }
        guard.releases = guard.releases.saturating_add(1);
    }
}

/// Bounded per-device scratch/staging reservation pool with deterministic `dev_id` ordering.
#[derive(Debug, Clone)]
pub struct ScratchPool {
    ledger: Arc<Mutex<ScratchLedger>>,
}

impl ScratchPool {
    pub fn new(default_floor_bytes: u64, max_total_reserved_bytes: Option<u64>) -> Self {
        Self {
            ledger: Arc::new(Mutex::new(ScratchLedger {
                default_floor_bytes,
                max_total_reserved_bytes,
                devices: BTreeMap::new(),
                total_reserved_bytes: 0,
                peak_reserved_bytes: 0,
                rejections: 0,
                commits: 0,
                releases: 0,
            })),
        }
    }

    pub fn set_device_free_floor(&self, path: &Path, floor_bytes: u64) -> Result<u64> {
        let (dev_id, _avail) = resolve_scratch_device(path)?;
        let mut guard = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        guard.devices.entry(dev_id).or_default().free_floor_override = Some(floor_bytes);
        Ok(dev_id)
    }

    pub fn clear_device_free_floor(&self, path: &Path) -> Result<()> {
        let (dev_id, _avail) = resolve_scratch_device(path)?;
        let mut guard = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.devices.get_mut(&dev_id) {
            entry.free_floor_override = None;
        }
        guard.cleanup_if_idle(dev_id);
        Ok(())
    }

    pub fn reserve(&self, path: &Path, bytes: u64) -> Result<ScratchReservationGuard> {
        self.reserve_many(&[(path, bytes)])
    }

    /// Atomically reserve scratch space across one or more paths ordered deterministically by `dev_id`.
    pub fn reserve_many(&self, targets: &[(&Path, u64)]) -> Result<ScratchReservationGuard> {
        let mut by_dev: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        for (path, bytes) in targets {
            let (dev_id, avail) = resolve_scratch_device(path)?;
            let entry = by_dev.entry(dev_id).or_insert((avail, 0));
            entry.0 = entry.0.min(avail);
            entry.1 = entry
                .1
                .checked_add(*bytes)
                .ok_or_else(|| MonarrError::Storage("scratch reservation byte overflow".into()))?;
        }

        let mut total_req = 0u64;
        for &(_avail, dev_bytes) in by_dev.values() {
            total_req = total_req
                .checked_add(dev_bytes)
                .ok_or_else(|| MonarrError::Storage("total scratch reservation overflow".into()))?;
        }

        let mut guard = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cap) = guard.max_total_reserved_bytes {
            if guard
                .total_reserved_bytes
                .checked_add(total_req)
                .is_none_or(|sum| sum > cap)
            {
                guard.rejections = guard.rejections.saturating_add(1);
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 1000,
                });
            }
        }

        for (&dev_id, &(avail, dev_bytes)) in &by_dev {
            let floor = guard.device_floor(dev_id);
            let cur_reserved = guard.devices.get(&dev_id).map_or(0, |d| d.reserved_bytes);
            let projected = cur_reserved.checked_add(dev_bytes).ok_or_else(|| {
                MonarrError::Storage("device scratch reservation overflow".into())
            })?;
            if avail < projected.saturating_add(floor) {
                guard.rejections = guard.rejections.saturating_add(1);
                if cur_reserved == 0 && avail < dev_bytes.saturating_add(floor) {
                    return Err(MonarrError::Storage(format!(
                        "insufficient scratch disk space on device {dev_id}: need {dev_bytes} + floor {floor}, have {avail} bytes"
                    )));
                }
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 1000,
                });
            }
        }

        let mut allocations = Vec::with_capacity(by_dev.len());
        for (dev_id, (_avail, dev_bytes)) in by_dev {
            let entry = guard.devices.entry(dev_id).or_default();
            entry.reserved_bytes = entry.reserved_bytes.saturating_add(dev_bytes);
            entry.active_count = entry.active_count.saturating_add(1);
            allocations.push((dev_id, dev_bytes));
        }
        guard.total_reserved_bytes = guard.total_reserved_bytes.saturating_add(total_req);
        guard.peak_reserved_bytes = guard.peak_reserved_bytes.max(guard.total_reserved_bytes);
        guard.commits = guard.commits.saturating_add(1);

        Ok(ScratchReservationGuard {
            ledger: Arc::clone(&self.ledger),
            allocations,
        })
    }

    pub fn device_reserved_bytes(&self, path: &Path) -> Result<u64> {
        let (dev_id, _avail) = resolve_scratch_device(path)?;
        let guard = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.devices.get(&dev_id).map_or(0, |d| d.reserved_bytes))
    }

    pub fn snapshot(&self) -> ScratchSnapshot {
        let guard = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        let active_devices = guard
            .devices
            .values()
            .filter(|d| d.active_count > 0 || d.reserved_bytes > 0)
            .count();
        ScratchSnapshot {
            total_reserved_bytes: guard.total_reserved_bytes,
            peak_reserved_bytes: guard.peak_reserved_bytes,
            active_devices,
            rejections: guard.rejections,
            commits: guard.commits,
            releases: guard.releases,
        }
    }
}

fn canonicalize_scratch_anchor(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(MonarrError::Storage("scratch path cannot be empty".into()));
    }
    let anchor = if path.exists() {
        path
    } else {
        path.ancestors().find(|p| p.exists()).ok_or_else(|| {
            MonarrError::Storage(format!(
                "scratch path has no existing ancestor: {}",
                path.display()
            ))
        })?
    };
    let tail = path.strip_prefix(anchor).unwrap_or_else(|_| Path::new(""));
    if tail.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(MonarrError::Storage(format!(
            "parent traversal disallowed in uncreated scratch path: {}",
            path.display()
        )));
    }
    std::fs::canonicalize(anchor).map_err(|e| {
        MonarrError::Storage(format!(
            "failed to canonicalize scratch path {}: {e}",
            anchor.display()
        ))
    })
}

fn resolve_scratch_device(path: &Path) -> Result<(u64, u64)> {
    let canonical = canonicalize_scratch_anchor(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&canonical).map_err(|e| {
            MonarrError::Storage(format!(
                "failed to stat scratch path {}: {e}",
                canonical.display()
            ))
        })?;
        let v = rustix::fs::statvfs(&canonical).map_err(|e| {
            MonarrError::Storage(format!(
                "failed to statvfs scratch path {}: {e}",
                canonical.display()
            ))
        })?;
        #[allow(clippy::unnecessary_cast)]
        let block_size = if v.f_frsize > 0 {
            v.f_frsize as u64
        } else {
            v.f_bsize as u64
        };
        #[allow(clippy::unnecessary_cast)]
        let avail = (v.f_bavail as u64).saturating_mul(block_size);
        Ok((meta.dev(), avail))
    }
    #[cfg(not(unix))]
    {
        let _ = canonical;
        Ok((0, u64::MAX / 2))
    }
}
