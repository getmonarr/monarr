use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Sliding-window async rate limiter with server Retry-After support.
#[derive(Debug)]
pub struct ProviderRateLimiter {
    max_requests: usize,
    window: Duration,
    state: Mutex<LimiterState>,
}

#[derive(Debug)]
struct LimiterState {
    timestamps: VecDeque<Instant>,
    blocked_until: Option<Instant>,
}

impl ProviderRateLimiter {
    pub fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            max_requests: max_requests.max(1),
            window,
            state: Mutex::new(LimiterState {
                timestamps: VecDeque::with_capacity(max_requests.max(1)),
                blocked_until: None,
            }),
        }
    }

    pub async fn acquire(&self) {
        loop {
            let sleep_for = {
                let mut g = self.state.lock().await;
                let now = Instant::now();
                if let Some(until) = g.blocked_until {
                    if until > now {
                        Some(until.duration_since(now))
                    } else {
                        g.blocked_until = None;
                        None
                    }
                } else {
                    while let Some(&front) = g.timestamps.front() {
                        if now.duration_since(front) >= self.window {
                            g.timestamps.pop_front();
                        } else {
                            break;
                        }
                    }
                    if g.timestamps.len() < self.max_requests {
                        g.timestamps.push_back(now);
                        return;
                    }
                    let oldest = *g.timestamps.front().expect("non-empty window");
                    Some(
                        self.window
                            .saturating_sub(now.duration_since(oldest))
                            .max(Duration::from_millis(25)),
                    )
                }
            };
            if let Some(dur) = sleep_for {
                tokio::time::sleep(dur).await;
            }
        }
    }

    pub async fn note_retry_after(&self, secs: u64) {
        let dur = Duration::from_secs(secs.clamp(1, 120));
        let mut g = self.state.lock().await;
        let until = Instant::now() + dur;
        g.blocked_until = Some(match g.blocked_until {
            Some(prev) => prev.max(until),
            None => until,
        });
    }
}
