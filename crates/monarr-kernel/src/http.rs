use crate::memory::LruCache;
use crate::TokenBucket;
use monarr_core::{redact_embedded_urls, redact_url_secrets, MonarrError, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use reqwest::{Client, Method, RequestBuilder, Response};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use url::Url;

const MAX_HOST_BUCKETS: usize = 256;
pub const MAX_SSRF_REDIRECT_HOPS: usize = 5;

static SHARED_HTTP_POOL: OnceLock<HttpClientPool> = OnceLock::new();

/// Pure-Rust DNS resolver implementing `reqwest::dns::Resolve` that validates every
/// resolved IP address against SSRF targets inside the exact connection lookup (eliminating
/// DNS rebinding / TOCTOU windows).
#[derive(Debug, Clone, Copy)]
pub struct SsrfValidatingResolver {
    allow_private: bool,
}

impl SsrfValidatingResolver {
    pub const fn public_only() -> Self {
        Self {
            allow_private: false,
        }
    }

    pub const fn allow_private() -> Self {
        Self {
            allow_private: true,
        }
    }

    pub const fn allows_private(&self) -> bool {
        self.allow_private
    }
}

impl Resolve for SsrfValidatingResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_private = self.allow_private;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let trimmed = host.trim_matches(['[', ']']);
            let lower = trimmed.to_ascii_lowercase();

            if !allow_private && is_restricted_hostname(&lower) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("SSRF blocked private/local host '{lower}'"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }

            if let Ok(ip) = trimmed.parse::<IpAddr>() {
                if !allow_private && is_restricted_ip(ip) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("SSRF blocked non-public ip '{ip}'"),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }

            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((trimmed, 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();

            if resolved.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("DNS resolution returned no addresses for '{trimmed}'"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }

            if !allow_private {
                for sa in &resolved {
                    if is_restricted_ip(sa.ip()) {
                        return Err(Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            format!(
                                "SSRF blocked DNS resolution of '{trimmed}' to non-public ip '{}'",
                                sa.ip()
                            ),
                        ))
                            as Box<dyn std::error::Error + Send + Sync>);
                    }
                }
            }

            let addrs: Addrs = Box::new(resolved.into_iter());
            Ok(addrs)
        })
    }
}

/// Pooled `reqwest::Client` instances shared across crates to avoid duplicate TLS/connection pools
/// inside `--memory=256m` containers (~4-5 MiB RSS savings).
#[derive(Clone)]
pub struct HttpClientPool {
    standard: Client,
    no_proxy: Client,
    no_redirect: Client,
    streaming: Client,
    no_redirect_ssrf: Arc<OnceLock<Client>>,
    streaming_private: Arc<OnceLock<Client>>,
    no_redirect_private: Arc<OnceLock<Client>>,
}

pub type SharedHttpPool = HttpClientPool;

impl HttpClientPool {
    fn default_user_agent() -> &'static str {
        concat!("monarr/", env!("CARGO_PKG_VERSION"))
    }

    pub fn new() -> Result<Self> {
        let user_agent = Self::default_user_agent();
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
        let streaming = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .dns_resolver(Arc::new(SsrfValidatingResolver::public_only()))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| MonarrError::Network(format!("build streaming http client: {e}")))?;
        Ok(Self {
            standard,
            no_proxy,
            no_redirect,
            streaming,
            no_redirect_ssrf: Arc::new(OnceLock::new()),
            streaming_private: Arc::new(OnceLock::new()),
            no_redirect_private: Arc::new(OnceLock::new()),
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

    /// Public-only SSRF-validating streaming client: `connect_timeout = 10s`, NO total timeout,
    /// `Policy::none()`, `no_proxy()`, `allow_private = false`.
    pub fn streaming(&self) -> &Client {
        &self.streaming
    }

    /// Lazily initialized public-only SSRF-validating non-streaming client (`connect_timeout = 10s`,
    /// total `timeout = 30s`, `Policy::none()`, `no_proxy()`).
    pub fn no_redirect_ssrf(&self) -> &Client {
        self.no_redirect_ssrf.get_or_init(|| {
            Client::builder()
                .user_agent(Self::default_user_agent())
                .no_proxy()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .dns_resolver(Arc::new(SsrfValidatingResolver::public_only()))
                .pool_max_idle_per_host(2)
                .build()
                .expect("build no_redirect_ssrf http client")
        })
    }

    /// Lazily initialized streaming client permitting private/LAN targets (only used when
    /// a source explicitly sets `allow_private_ip = 1`).
    pub fn streaming_private(&self) -> &Client {
        self.streaming_private.get_or_init(|| {
            Client::builder()
                .user_agent(Self::default_user_agent())
                .no_proxy()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .dns_resolver(Arc::new(SsrfValidatingResolver::allow_private()))
                .pool_max_idle_per_host(4)
                .build()
                .expect("build streaming_private http client")
        })
    }

    /// Lazily initialized non-redirect client permitting private/LAN targets (only used when
    /// a source explicitly sets `allow_private_ip = 1`).
    pub fn no_redirect_private(&self) -> &Client {
        self.no_redirect_private.get_or_init(|| {
            Client::builder()
                .user_agent(Self::default_user_agent())
                .no_proxy()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .dns_resolver(Arc::new(SsrfValidatingResolver::allow_private()))
                .pool_max_idle_per_host(2)
                .build()
                .expect("build no_redirect_private http client")
        })
    }
}

impl Default for HttpClientPool {
    fn default() -> Self {
        Self::shared().clone()
    }
}

/// Execute an HTTP request with manual redirect following (`<=5` hops), re-validating every
/// `Location` target with `validate_http_url` and SSRF-pinned DNS resolution on every hop.
pub async fn send_with_ssrf_redirects<F>(
    pool: &HttpClientPool,
    method: Method,
    initial_url: &str,
    allow_private: bool,
    streaming: bool,
    max_redirects: usize,
    configure: F,
) -> Result<Response>
where
    F: Fn(RequestBuilder, bool) -> RequestBuilder,
{
    let max_hops = max_redirects.min(MAX_SSRF_REDIRECT_HOPS);
    let initial = validate_http_url(initial_url, allow_private)?;
    let initial_origin = (
        initial.scheme().to_string(),
        initial.host_str().unwrap_or("").to_ascii_lowercase(),
        initial.port_or_known_default(),
    );
    let mut current_url = initial;
    let mut current_method = method;

    let client = match (streaming, allow_private) {
        (true, false) => pool.streaming(),
        (true, true) => pool.streaming_private(),
        (false, false) => pool.no_redirect_ssrf(),
        (false, true) => pool.no_redirect_private(),
    };

    for hop in 0..=max_hops {
        let is_same_origin = (
            current_url.scheme().to_string(),
            current_url.host_str().unwrap_or("").to_ascii_lowercase(),
            current_url.port_or_known_default(),
        ) == initial_origin;

        let req = configure(
            client.request(current_method.clone(), current_url.clone()),
            is_same_origin,
        );
        let resp = req
            .send()
            .await
            .map_err(|e| MonarrError::Network(redact_error(&e)))?;

        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop == max_hops {
                return Err(MonarrError::Policy(format!(
                    "outbound request exceeded maximum redirect limit ({max_hops}) for '{}'",
                    redact_url_secrets(current_url.as_str())
                )));
            }
            let Some(loc_hdr) = resp.headers().get(reqwest::header::LOCATION) else {
                return Ok(resp);
            };
            let loc_str = loc_hdr.to_str().map_err(|_| {
                MonarrError::Policy("invalid non-ASCII redirect Location header".into())
            })?;
            let next_url = current_url.join(loc_str.trim()).map_err(|e| {
                MonarrError::Policy(format!(
                    "invalid redirect Location '{}': {e}",
                    redact_url_secrets(loc_str)
                ))
            })?;
            // Re-validate every redirect target before dialing.
            let validated_next = validate_http_url(next_url.as_str(), allow_private)?;
            if status.as_u16() == 303 && current_method != Method::HEAD {
                current_method = Method::GET;
            }
            current_url = validated_next;
            continue;
        }

        return Ok(resp);
    }

    Err(MonarrError::Internal(
        "SSRF redirect loop terminated unexpectedly".into(),
    ))
}

fn is_restricted_hostname(lower: &str) -> bool {
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
}

/// Validate an outbound HTTP(S) URL against SSRF targets.
/// When `allow_private` is `false`, loopback, RFC1918, link-local, IMDS `169.254.0.0/16`,
/// ULA `fc00::/7`, link-local `fe80::/10`, CGNAT `100.64.0.0/10`, multicast, IPv4-mapped
/// IPv6 (`::ffff:a.b.c.d`), and `.local`/`.internal`/`localhost` hosts are rejected fail-closed.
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
        if is_restricted_hostname(&lower) {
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

/// Return `true` when `ip` is non-public (loopback, RFC1918, link-local / IMDS `169.254.0.0/16`,
/// CGNAT `100.64.0.0/10`, ULA `fc00::/7`, IPv6 link-local `fe80::/10`, IPv4-mapped IPv6 of any
/// restricted IPv4, unspecified, broadcast, or multicast).
pub fn is_restricted_ip(ip: IpAddr) -> bool {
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
            v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || is_ula || is_link_local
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
                let is_retryable = matches!(
                    err,
                    MonarrError::Network(_) | MonarrError::RateLimited { .. }
                );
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn http_pool_and_ssrf_guard_work() {
        let pool = HttpClientPool::new().unwrap();
        let _ = pool.standard();
        let _ = pool.no_proxy();
        let _ = pool.no_redirect();
        let _ = pool.streaming();
        let _ = pool.no_redirect_ssrf();
        let _ = pool.streaming_private();
        let _ = pool.no_redirect_private();

        assert!(validate_http_url("https://api.themoviedb.org/3/movie/1", false).is_ok());
        assert!(validate_http_url("http://127.0.0.1:8989/api", false).is_err());
        assert!(validate_http_url("http://192.168.1.100:8787/", false).is_err());
        assert!(validate_http_url("http://10.0.0.1/internal", false).is_err());
        assert!(validate_http_url("http://172.16.0.1/internal", false).is_err());
        assert!(validate_http_url("http://169.254.169.254/latest", false).is_err());
        assert!(validate_http_url("http://100.64.0.1/cgnat", false).is_err());
        assert!(validate_http_url("http://[fc00::1]/ula", false).is_err());
        assert!(validate_http_url("http://[fe80::1]/link-local", false).is_err());
        assert!(validate_http_url("http://[::1]/loopback", false).is_err());
        assert!(validate_http_url("http://[::ffff:127.0.0.1]/mapped-loopback", false).is_err());
        assert!(validate_http_url("http://[::ffff:169.254.169.254]/mapped-imds", false).is_err());
        assert!(validate_http_url("http://localhost:8080/", false).is_err());
        assert!(validate_http_url("file:///etc/passwd", true).is_err());
        assert!(validate_http_url("http://192.168.1.100:8787/", true).is_ok());
    }

    #[tokio::test]
    async fn ssrf_resolver_blocks_loopback_and_ipv4_mapped_ipv6() {
        let pool = HttpClientPool::new().unwrap();
        // Public-only streaming client rejects loopback and IPv4-mapped IPv6 before dialing.
        let err1 = pool
            .streaming()
            .get("http://127.0.0.1:9/")
            .send()
            .await
            .unwrap_err();
        assert!(
            err1.is_connect() || err1.to_string().to_ascii_lowercase().contains("ssrf"),
            "expected SSRF connect block, got: {err1}"
        );

        let err2 = pool
            .streaming()
            .get("http://[::ffff:127.0.0.1]:9/")
            .send()
            .await
            .unwrap_err();
        assert!(
            err2.is_connect() || err2.to_string().to_ascii_lowercase().contains("ssrf"),
            "expected SSRF connect block for IPv4-mapped IPv6, got: {err2}"
        );
    }

    #[tokio::test]
    async fn send_with_ssrf_redirects_blocks_private_targets_and_allows_private_when_opted_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                if req_str.starts_with("GET /hop ") {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let pool = HttpClientPool::new().unwrap();
        let url = format!("http://{addr}/hop");

        // Public-only fails closed immediately on loopback.
        let blocked =
            send_with_ssrf_redirects(&pool, Method::GET, &url, false, false, 5, |rb, _| rb).await;
        assert!(blocked.is_err());

        // When allow_private=true, manual redirect follows 302 -> 200 cleanly.
        let ok_resp =
            send_with_ssrf_redirects(&pool, Method::GET, &url, true, false, 5, |rb, _| rb)
                .await
                .unwrap();
        assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(ok_resp.text().await.unwrap(), "ok");

        let _ = server.await;
    }

    #[tokio::test]
    async fn send_with_ssrf_redirects_enforces_hop_limit_and_validates_redirect_targets() {
        // Verify redirect target validation rejects loopback, IMDS, and IPv4-mapped IPv6.
        for bad_target in [
            "http://127.0.0.1/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]/admin",
            "http://[::ffff:169.254.169.254]/imds",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_http_url(bad_target, false).is_err(),
                "expected SSRF target '{bad_target}' to be rejected"
            );
        }

        // Verify redirect loop exceeding MAX_SSRF_REDIRECT_HOPS fails closed.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let pool = HttpClientPool::new().unwrap();
        let url = format!("http://{addr}/loop");
        let err = send_with_ssrf_redirects(&pool, Method::GET, &url, true, false, 10, |rb, _| rb)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("maximum redirect limit (5)"),
            "expected max redirect limit error, got: {err}"
        );
        server.abort();
    }

    #[test]
    fn redact_error_masks_embedded_credentials() {
        let msg = "request failed for https://tracker.example/dl?passkey=supersecret123: timeout"
            .to_string();
        let redacted = redact_error(&msg);
        assert!(!redacted.contains("supersecret123"));
        assert!(redacted.contains("passkey=REDACTED"));
    }
}
