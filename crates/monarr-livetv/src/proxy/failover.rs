use chrono::Utc;
use monarr_db::livetv::LiveTvBoundStreamRow;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub const MAX_FAILOVER_HOPS: usize = 6;
pub const MAX_FAILOVER_WINDOW: Duration = Duration::from_secs(60);
pub const MAX_SAME_PROVIDER_RETRIES: usize = 3;
pub const STARVATION_MIN_BPS: u64 = 16 * 1024;
pub const STARVATION_WINDOW: Duration = Duration::from_secs(10);
pub const HEALTHY_RESET_DURATION: Duration = Duration::from_secs(60);
pub const MAX_COOLDOWN_SECS: i64 = 900;
pub const BASE_COOLDOWN_SECS: i64 = 30;

/// Bounded exponential backoff (`100ms, 200ms, 400ms, ... <= 1500ms`) used before
/// reconnecting to the same `max_connections == 1` upstream provider after its dead
/// stream and provider permit have been explicitly closed/dropped.
pub fn same_provider_backoff(attempt: usize) -> Duration {
    let shift = u32::try_from(attempt.max(1).saturating_sub(1))
        .unwrap_or(4)
        .min(4);
    Duration::from_millis(100u64.saturating_mul(1u64 << shift).min(1_500))
}

/// Explicit failover state machine states per active channel session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverState {
    Connecting,
    Streaming,
    FailingOver,
    Draining,
    Exhausted,
}

/// Compute exponential stream failure cooldown: `min(30s * 2^(failures - 1), 900s)`.
pub fn cooldown_secs_for_failures(consecutive_failures: i64) -> i64 {
    let n = consecutive_failures.max(1);
    let shift = u32::try_from(n.saturating_sub(1)).unwrap_or(10).min(10);
    BASE_COOLDOWN_SECS
        .saturating_mul(1i64 << shift)
        .min(MAX_COOLDOWN_SECS)
}

/// Tracks failover attempts, hop limits, starvation windows, and health recovery for a channel.
#[derive(Debug)]
pub struct FailoverTracker {
    pub state: FailoverState,
    pub tried_streams: HashSet<String>,
    pub hop_count: usize,
    pub same_provider_retries: usize,
    pub failover_window_start: Option<Instant>,
    pub healthy_since: Option<Instant>,
    pub health_reset_done: bool,
    pub window_started_at: Instant,
    pub bytes_in_window: u64,
}

impl Default for FailoverTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FailoverTracker {
    pub fn new() -> Self {
        Self {
            state: FailoverState::Connecting,
            tried_streams: HashSet::new(),
            hop_count: 0,
            same_provider_retries: 0,
            failover_window_start: None,
            healthy_since: None,
            health_reset_done: false,
            window_started_at: Instant::now(),
            bytes_in_window: 0,
        }
    }

    pub fn begin_streaming(&mut self) {
        self.state = FailoverState::Streaming;
        self.healthy_since = Some(Instant::now());
        self.health_reset_done = false;
        self.window_started_at = Instant::now();
        self.bytes_in_window = 0;
    }

    /// Record incoming healthy bytes; returns `true` once when sustained healthy playback
    /// crosses `HEALTHY_RESET_DURATION` (`60s`), signalling that `tried_streams` and DB failure
    /// counters should be cleared.
    pub fn record_bytes(&mut self, byte_count: u64) -> bool {
        self.bytes_in_window = self.bytes_in_window.saturating_add(byte_count);
        if !self.health_reset_done {
            if let Some(since) = self.healthy_since {
                if since.elapsed() >= HEALTHY_RESET_DURATION {
                    self.tried_streams.clear();
                    self.hop_count = 0;
                    self.same_provider_retries = 0;
                    self.failover_window_start = None;
                    self.health_reset_done = true;
                    return true;
                }
            }
        }
        false
    }

    /// Check whether throughput dropped below `16 KiB/s` over the last `10s` window.
    pub fn check_starvation(&mut self) -> bool {
        let elapsed = self.window_started_at.elapsed();
        if elapsed < STARVATION_WINDOW {
            return false;
        }
        let secs = elapsed.as_secs_f64().max(1.0);
        let bps = (self.bytes_in_window as f64 / secs) as u64;
        self.window_started_at = Instant::now();
        self.bytes_in_window = 0;
        bps < STARVATION_MIN_BPS
    }

    /// Mark `stream_id` failed and check if another failover hop is permitted under
    /// `<= 6` hops and `<= 60s` failover window caps.
    pub fn register_failure(&mut self, stream_id: &str) -> bool {
        self.state = FailoverState::FailingOver;
        self.healthy_since = None;
        self.tried_streams.insert(stream_id.to_string());
        self.hop_count += 1;
        let start = *self.failover_window_start.get_or_insert_with(Instant::now);
        self.hop_count <= MAX_FAILOVER_HOPS && start.elapsed() <= MAX_FAILOVER_WINDOW
    }

    /// Pick the next eligible bound stream in priority order, skipping disabled streams,
    /// streams already tried in this failover cycle, stale streams (unless no non-stale exists),
    /// and streams currently in exponential cooldown.
    pub fn pick_next_candidate<'a>(
        &self,
        candidates: &'a [LiveTvBoundStreamRow],
        ignore_cooldown: bool,
    ) -> Option<&'a LiveTvBoundStreamRow> {
        let now_ts = Utc::now().timestamp();
        // First pass: enabled, non-stale, not tried, not in cooldown
        if let Some(found) = candidates.iter().find(|c| {
            c.binding.enabled
                && !c.stream.stale
                && !self.tried_streams.contains(&c.stream.id)
                && (ignore_cooldown || c.stream.cooldown_until.is_none_or(|until| until <= now_ts))
        }) {
            return Some(found);
        }
        // Second pass: allow streams in cooldown, and stale ones when every enabled stream is stale.
        let only_stale = !candidates
            .iter()
            .any(|c| c.binding.enabled && !c.stream.stale);
        candidates.iter().find(|c| {
            c.binding.enabled
                && (only_stale || !c.stream.stale)
                && !self.tried_streams.contains(&c.stream.id)
        })
    }

    /// Reset failover history (used by explicit admin `reconnect` / `force_failover`).
    pub fn reset_for_reconnect(&mut self) {
        self.tried_streams.clear();
        self.hop_count = 0;
        self.same_provider_retries = 0;
        self.failover_window_start = None;
        self.state = FailoverState::Connecting;
    }

    /// When all distinct candidates have been attempted in the current cycle (e.g. a
    /// `max_connections == 1` single-stream provider dropped mid-stream), permit bounded
    /// exponential-backoff reconnects on that same provider after its dead stream slot is freed.
    pub fn begin_same_provider_retry(&mut self) -> Option<Duration> {
        let within_window = self
            .failover_window_start
            .is_none_or(|start| start.elapsed() <= MAX_FAILOVER_WINDOW);
        if self.same_provider_retries >= MAX_SAME_PROVIDER_RETRIES
            || self.hop_count > MAX_FAILOVER_HOPS
            || !within_window
        {
            return None;
        }
        self.same_provider_retries += 1;
        self.tried_streams.clear();
        self.state = FailoverState::FailingOver;
        Some(same_provider_backoff(self.same_provider_retries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_provider_retry_uses_bounded_exponential_backoff_and_caps_retries() {
        let mut tracker = FailoverTracker::new();
        assert!(tracker.register_failure("stream-1"));
        assert!(tracker.tried_streams.contains("stream-1"));

        assert_eq!(
            tracker.begin_same_provider_retry(),
            Some(Duration::from_millis(100))
        );
        assert!(tracker.tried_streams.is_empty());

        assert!(tracker.register_failure("stream-1"));
        assert_eq!(
            tracker.begin_same_provider_retry(),
            Some(Duration::from_millis(200))
        );

        assert!(tracker.register_failure("stream-1"));
        assert_eq!(
            tracker.begin_same_provider_retry(),
            Some(Duration::from_millis(400))
        );

        assert!(tracker.register_failure("stream-1"));
        assert_eq!(tracker.begin_same_provider_retry(), None);
    }
}
