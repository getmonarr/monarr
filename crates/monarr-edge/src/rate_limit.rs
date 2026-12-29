use monarr_core::EdgeRateLimitConfig;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    last_refill: Instant,
    generation: u64,
}

struct LimiterState {
    buckets: HashMap<IpAddr, Bucket>,
    lru: VecDeque<(u64, IpAddr)>,
    next_gen: u64,
}

/// Canonicalize client IP and mask IPv6 addresses to `/64` so IPv6 suffix rotation
/// cannot bypass per-IP rate limiting or thrash the tracked-IP table.
pub fn normalize_rate_limit_ip(ip: IpAddr) -> IpAddr {
    match monarr_core::net::canonicalize_ip(ip) {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

/// Bounded per-IP token-bucket rate limiter with O(1)-amortized LRU eviction.
pub struct IpRateLimiter {
    enabled: bool,
    rate_per_sec: f64,
    burst: f64,
    max_tracked_ips: usize,
    state: Mutex<LimiterState>,
}

impl IpRateLimiter {
    pub fn new(cfg: &EdgeRateLimitConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            rate_per_sec: cfg.requests_per_sec.max(1) as f64,
            burst: cfg.burst.max(1) as f64,
            max_tracked_ips: cfg.max_tracked_ips.max(64),
            state: Mutex::new(LimiterState {
                buckets: HashMap::new(),
                lru: VecDeque::new(),
                next_gen: 0,
            }),
        }
    }

    /// Returns `Ok(())` when the request is allowed, or `Err(retry_after)` when throttled.
    pub fn check(&self, ip: IpAddr) -> Result<(), Duration> {
        if !self.enabled {
            return Ok(());
        }
        let key = normalize_rate_limit_ip(ip);
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let st = &mut *guard;

        st.next_gen = st.next_gen.wrapping_add(1);
        let gen = st.next_gen;

        if !st.buckets.contains_key(&key) {
            while st.buckets.len() >= self.max_tracked_ips {
                let Some((entry_gen, entry_ip)) = st.lru.pop_front() else {
                    break;
                };
                if st
                    .buckets
                    .get(&entry_ip)
                    .is_some_and(|b| b.generation == entry_gen)
                {
                    st.buckets.remove(&entry_ip);
                }
            }
            st.buckets.insert(
                key,
                Bucket {
                    tokens: self.burst,
                    last_refill: now,
                    generation: gen,
                },
            );
        } else if let Some(bucket) = st.buckets.get_mut(&key) {
            bucket.generation = gen;
        }

        st.lru.push_back((gen, key));
        if st.lru.len() > self.max_tracked_ips.saturating_mul(4) {
            let buckets_ref = &st.buckets;
            st.lru
                .retain(|(g, addr)| buckets_ref.get(addr).is_some_and(|b| b.generation == *g));
        }

        let bucket = st
            .buckets
            .get_mut(&key)
            .expect("bucket inserted or updated above");
        let elapsed = now
            .saturating_duration_since(bucket.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            bucket.tokens = (bucket.tokens + elapsed * self.rate_per_sec).min(self.burst);
            bucket.last_refill = now;
        }

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let deficit = (1.0 - bucket.tokens).max(0.0);
            let wait_secs = (deficit / self.rate_per_sec).max(0.05);
            Err(Duration::from_secs_f64(wait_secs))
        }
    }

    /// Number of currently tracked client IPs.
    pub fn tracked_ips(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buckets
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn enforces_burst_and_recovers_after_refill() {
        let limiter = IpRateLimiter::new(&EdgeRateLimitConfig {
            enabled: true,
            requests_per_sec: 100,
            burst: 2,
            max_tracked_ips: 64,
        });
        let ip: IpAddr = "198.51.100.10".parse().unwrap();
        assert!(limiter.check(ip).is_ok());
        assert!(limiter.check(ip).is_ok());
        assert!(limiter.check(ip).is_err());

        std::thread::sleep(Duration::from_millis(25));
        assert!(limiter.check(ip).is_ok());
    }

    #[test]
    fn canonicalizes_v4_mapped_and_masks_ipv6_to_slash_64() {
        let limiter = IpRateLimiter::new(&EdgeRateLimitConfig {
            enabled: true,
            requests_per_sec: 1,
            burst: 2,
            max_tracked_ips: 64,
        });

        // IPv4 and IPv4-mapped IPv6 share one bucket
        let v4: IpAddr = "198.51.100.5".parse().unwrap();
        let mapped: IpAddr = "::ffff:198.51.100.5".parse().unwrap();
        assert!(limiter.check(v4).is_ok());
        assert!(limiter.check(mapped).is_ok());
        assert!(limiter.check(v4).is_err());
        assert_eq!(limiter.tracked_ips(), 1);

        // Rotating interface IDs within the same IPv6 /64 shares one bucket
        let v6_a: IpAddr = "2001:db8:abcd:1234::1".parse().unwrap();
        let v6_b: IpAddr = "2001:db8:abcd:1234:ffff:eeee:dddd:cccc".parse().unwrap();
        let v6_c: IpAddr = "2001:db8:abcd:1234::dead:beef".parse().unwrap();
        assert!(limiter.check(v6_a).is_ok());
        assert!(limiter.check(v6_b).is_ok());
        assert!(limiter.check(v6_c).is_err());
        assert_eq!(limiter.tracked_ips(), 2);
    }

    #[test]
    fn lru_eviction_stays_bounded_and_evicts_stalest() {
        let limiter = IpRateLimiter::new(&EdgeRateLimitConfig {
            enabled: true,
            requests_per_sec: 1,
            burst: 5,
            max_tracked_ips: 64,
        });

        // Insert 64 distinct IPs (10.0.0.0 .. 10.0.0.63)
        for i in 0u8..64 {
            assert!(limiter
                .check(IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)))
                .is_ok());
        }
        assert_eq!(limiter.tracked_ips(), 64);

        // Touch 10.0.0.0 so 10.0.0.1 becomes the LRU
        assert!(limiter
            .check(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0)))
            .is_ok());

        // Insert 65th IP -> should evict 10.0.0.1, NOT 10.0.0.0
        assert!(limiter
            .check(IpAddr::V4(Ipv4Addr::new(10, 0, 1, 0)))
            .is_ok());
        assert_eq!(limiter.tracked_ips(), 64);

        let st = limiter.state.lock().unwrap();
        assert!(st
            .buckets
            .contains_key(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0))));
        assert!(!st
            .buckets
            .contains_key(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
    }

    #[test]
    fn disabled_limiter_always_allows() {
        let limiter = IpRateLimiter::new(&EdgeRateLimitConfig {
            enabled: false,
            requests_per_sec: 1,
            burst: 1,
            max_tracked_ips: 64,
        });
        let ip: IpAddr = "198.51.100.20".parse().unwrap();
        for _ in 0..10 {
            assert!(limiter.check(ip).is_ok());
        }
    }
}
