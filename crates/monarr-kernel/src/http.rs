use crate::memory::LruCache;
use crate::TokenBucket;
use monarr_core::{redact_embedded_urls, redact_url_secrets, MonarrError, Result};
use reqwest::redirect::Policy;
use reqwest::Client;
use std::future::Future;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use url::Url;

const MAX_HOST_BUCKETS: usize = 256;

static SHARED_HTTP_POOL: OnceLock<HttpClientPool> = OnceLock::new();

/// Pooled `reqwest::Client` instances shared across crates to avoid duplicate TLS/connection pools
/// inside `--memory=256m` containers (~4-5 MiB RSS savings).
#[derive(Clone)]
pub struct HttpClientPool {
    standard: Client,
    no_proxy: Client,
    no_redirect: Client,
}

pub type SharedHttpPool = HttpClientPool;

impl HttpClientPool {
    pub fn new() -> Result<Self> {
        let user_agent = concat!("monarr/", env!("CARGO_PKG_VERSION"));
        let standard = Client::builder()
            .user_agent(user_agent)
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| MonarrError::Network(format!("build standard http client: {e}")))?;
        let no_proxy = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| MonarrError::Network(format!("build no_proxy http client: {e}")))?;
        let no_redirect = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(2)
            .build()
            .map_err(|e| MonarrError::Network(format!("build no_redirect http client: {e}")))?;
        Ok(Self {
            standard,
            no_proxy,
            no_redirect,
        })
    }

    pub fn shared() -> &'static Self {
        SHARED_HTTP_POOL.get_or_init(|| Self::new().expect("default reqwest::Client pool"))
    }

    pub fn standard(&self) -> &Client {
        &self.standard
    }

    pub fn no_proxy(&self) -> &Client {
        &self.no_proxy
    }

    pub fn no_redirect(&self) -> &Client {
        &self.no_redirect
    }
}

impl Default for HttpClientPool {
    fn default() -> Self {
        Self::shared().clone()
    }
}

/// Validate an outbound HTTP(S) URL against SSRF targets.
/// When `allow_private` is `false`, loopback, RFC1918, link-local, ULA, CGNAT, multicast,
/// and `.local`/`.internal`/`localhost` hosts are rejected fail-closed.
pub fn validate_http_url(raw: &str, allow_private: bool) -> Result<Url> {
    let parsed = Url::parse(raw.trim()).map_err(|e| {
        MonarrError::Policy(format!(
            "invalid outbound url '{}': {e}",
            redact_url_secrets(raw)
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Policy(format!(
            "unsupported url scheme '{}'; only http/https allowed",
            parsed.scheme()
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| MonarrError::Policy("outbound url missing host".into()))?;

    if !allow_private {
        let lower = host.trim_matches(['[', ']']).to_ascii_lowercase();
        if lower == "localhost"
            || lower.ends_with(".localhost")
            || lower.ends_with(".local")
            || lower.ends_with(".internal")
        {
            return Err(MonarrError::Policy(format!(
                "refusing private/local outbound host '{lower}'"
            )));
        }
        if let Ok(ip) = lower.parse::<IpAddr>() {
            if is_restricted_ip(ip) {
                return Err(MonarrError::Policy(format!(
                    "refusing non-public outbound ip '{ip}'"
                )));
            }
        }
    }

    Ok(parsed)
}

fn is_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64;
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_cgnat
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_restricted_ip(IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local
        }
    }
}

/// Bounded per-host token bucket registry shared across outbound HTTP callers.
#[derive(Clone)]
pub struct HostRateLimiter {
    buckets: Arc<Mutex<LruCache<String, TokenBucket>>>,
    requests_per_minute: u32,
    burst: u32,
}

impl HostRateLimiter {
    pub fn new(requests_per_minute: u32, burst: u32) -> Self {
        Self {
            buckets: Arc::new(Mutex::new(LruCache::new(MAX_HOST_BUCKETS))),
            requests_per_minute: requests_per_minute.max(1),
            burst: burst.max(1),
        }
    }

    pub async fn acquire_for_url(&self, url: &Url) {
        let host = url.host_str().unwrap_or("unknown").to_ascii_lowercase();
        self.acquire_for_host(&host).await;
    }

    pub async fn acquire_for_host(&self, host: &str) {
        let bucket = {
            let mut guard = self.buckets.lock().expect("host rate limiter lock");
            if let Some(existing) = guard.get(&host.to_ascii_lowercase()) {
                existing.clone()
            } else {
                let b = TokenBucket::new(self.requests_per_minute, self.burst);
                guard.insert(host.to_ascii_lowercase(), b.clone());
                b
            }
        };
        bucket.acquire().await;
    }
}

/// Retry an async network operation with bounded exponential backoff.
pub async fn retry_with_backoff<T, F, Fut>(
    max_attempts: usize,
    base_delay: Duration,
    mut op: F,
) -> Result<T>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let attempts = max_attempts.clamp(1, 5);
    let mut last_err = None;
    for attempt in 1..=attempts {
        match op(attempt).await {
            Ok(val) => return Ok(val),
            Err(err) => {
                let is_retryable = matches!(err, MonarrError::Network(_) | MonarrError::RateLimited { .. });
                last_err = Some(err);
                if !is_retryable || attempt == attempts {
                    break;
                }
                let shift = u32::try_from(attempt - 1).unwrap_or(4).min(4);
                tokio::time::sleep(base_delay.saturating_mul(1u32 << shift)).await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| MonarrError::Internal("retry loop exhausted".into())))
}

pub fn redact_url(raw: &str) -> String {
    redact_url_secrets(raw)
}

pub fn redact_error(err: &dyn std::fmt::Display) -> String {
    redact_embedded_urls(&err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_pool_and_ssrf_guard_work() {
        let pool = HttpClientPool::new().unwrap();
        let _ = pool.standard();
        let _ = pool.no_proxy();
        let _ = pool.no_redirect();

        assert!(validate_http_url("https://api.themoviedb.org/3/movie/1", false).is_ok());
        assert!(validate_http_url("http://127.0.0.1:8989/api", false).is_err());
        assert!(validate_http_url("http://192.168.1.100:8787/", false).is_err());
        assert!(validate_http_url("http://169.254.169.254/latest", false).is_err());
        assert!(validate_http_url("http://localhost:8080/", false).is_err());
        assert!(validate_http_url("file:///etc/passwd", true).is_err());
        assert!(validate_http_url("http://192.168.1.100:8787/", true).is_ok());
    }

    #[test]
    fn redact_error_masks_embedded_credentials() {
        let msg = format!(
            "request failed for https://tracker.example/dl?passkey=supersecret123: timeout"
        );
        let redacted = redact_error(&msg);
        assert!(!redacted.contains("supersecret123"));
        assert!(redacted.contains("passkey=REDACTED"));
    }
}
