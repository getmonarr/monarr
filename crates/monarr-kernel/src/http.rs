use crate::memory::LruCache;
use crate::{lock_recover, TokenBucket};
use monarr_core::{redact_embedded_urls, redact_url_secrets, MonarrError, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use reqwest::{Client, Method, RequestBuilder, Response};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use url::Url;

pub use monarr_core::net::{
    is_ip_blocked, is_link_local_or_metadata_ip, is_non_public_ip, is_restricted_hostname,
    IpScopePolicy,
};

const MAX_HOST_BUCKETS: usize = 256;
pub const MAX_SSRF_REDIRECT_HOPS: usize = 5;
pub const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);

static SHARED_HTTP_POOL: OnceLock<std::result::Result<HttpClientPool, String>> = OnceLock::new();

/// Pure-Rust DNS resolver implementing `reqwest::dns::Resolve` that validates every
/// resolved IP address against SSRF targets inside the exact connection lookup (eliminating
/// DNS rebinding / TOCTOU windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SsrfValidatingResolver {
    policy: IpScopePolicy,
    dns_timeout: Duration,
}

impl SsrfValidatingResolver {
    pub const fn new(policy: IpScopePolicy) -> Self {
        Self {
            policy,
            dns_timeout: DNS_LOOKUP_TIMEOUT,
        }
    }

    pub const fn public_only() -> Self {
        Self::new(IpScopePolicy::PublicOnly)
    }

    pub const fn allow_private_block_metadata() -> Self {
        Self::new(IpScopePolicy::AllowPrivateButBlockMetadata)
    }

    pub const fn policy(&self) -> IpScopePolicy {
        self.policy
    }

    pub const fn allows_private(&self) -> bool {
        matches!(self.policy, IpScopePolicy::AllowPrivateButBlockMetadata)
    }
}

async fn resolve_host_with_lookup<F, Fut, I>(
    host: &str,
    policy: IpScopePolicy,
    dns_timeout: Duration,
    lookup: F,
) -> std::result::Result<Addrs, Box<dyn std::error::Error + Send + Sync>>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = std::io::Result<I>>,
    I: Iterator<Item = SocketAddr> + Send + 'static,
{
    let raw_trimmed = host.trim().trim_matches(['[', ']']);
    let check_host = raw_trimmed.trim_end_matches('.');

    if is_restricted_hostname(check_host, policy) {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "SSRF blocked restricted host",
        )) as Box<dyn std::error::Error + Send + Sync>);
    }

    if let Ok(ip) = check_host.parse::<IpAddr>() {
        if is_ip_blocked(ip, policy) {
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "SSRF blocked disallowed IP address",
            )) as Box<dyn std::error::Error + Send + Sync>);
        }
        let addrs: Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
        return Ok(addrs);
    }

    let resolved_iter = tokio::time::timeout(dns_timeout, lookup(raw_trimmed.to_string()))
        .await
        .map_err(|_| {
            Box::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "DNS resolution timed out after {}ms for '{raw_trimmed}'",
                    dns_timeout.as_millis()
                ),
            )) as Box<dyn std::error::Error + Send + Sync>
        })?
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;

    let resolved: Vec<SocketAddr> = resolved_iter.collect();

    if resolved.is_empty() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("DNS resolution returned no addresses for '{raw_trimmed}'"),
        )) as Box<dyn std::error::Error + Send + Sync>);
    }

    for sa in &resolved {
        if is_ip_blocked(sa.ip(), policy) {
            return Err(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "SSRF blocked DNS resolution to disallowed IP address",
            )) as Box<dyn std::error::Error + Send + Sync>);
        }
    }

    let addrs: Addrs = Box::new(resolved.into_iter());
    Ok(addrs)
}

impl Resolve for SsrfValidatingResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.policy;
        let dns_timeout = self.dns_timeout;
        let host = name.as_str().to_string();
        Box::pin(async move {
            resolve_host_with_lookup(&host, policy, dns_timeout, |h| {
                tokio::net::lookup_host((h, 0))
            })
            .await
        })
    }
}

/// Pooled `reqwest::Client` instances shared across crates to avoid duplicate TLS/connection pools
/// inside `--memory=256m` containers (~4-5 MiB RSS savings). All pooled clients disable ambient
/// environment proxies (`.no_proxy()`) so `SsrfValidatingResolver` cannot be bypassed by proxy env vars.
#[derive(Clone)]
pub struct HttpClientPool {
    no_proxy: Client,
    no_redirect: Client,
    streaming: Client,
    no_redirect_ssrf: Client,
    streaming_private: Client,
}

pub type SharedHttpPool = HttpClientPool;

impl HttpClientPool {
    fn default_user_agent() -> &'static str {
        concat!("monarr/", env!("CARGO_PKG_VERSION"))
    }

    pub fn new() -> Result<Self> {
        let user_agent = Self::default_user_agent();
        let lan_safe_resolver = Arc::new(SsrfValidatingResolver::allow_private_block_metadata());
        let public_resolver = Arc::new(SsrfValidatingResolver::public_only());
        let no_proxy = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .dns_resolver(Arc::clone(&lan_safe_resolver))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| MonarrError::Network(format!("build no_proxy http client: {e}")))?;
        let no_redirect = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .redirect(Policy::none())
            .dns_resolver(Arc::clone(&lan_safe_resolver))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(2)
            .build()
            .map_err(|e| MonarrError::Network(format!("build no_redirect http client: {e}")))?;
        let streaming = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .dns_resolver(Arc::clone(&public_resolver))
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| MonarrError::Network(format!("build streaming http client: {e}")))?;
        let no_redirect_ssrf = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .dns_resolver(public_resolver)
            .pool_max_idle_per_host(2)
            .build()
            .map_err(|e| {
                MonarrError::Network(format!("build no_redirect_ssrf http client: {e}"))
            })?;
        let streaming_private = Client::builder()
            .user_agent(user_agent)
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .dns_resolver(lan_safe_resolver)
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| {
                MonarrError::Network(format!("build streaming_private http client: {e}"))
            })?;
        Ok(Self {
            no_proxy,
            no_redirect,
            streaming,
            no_redirect_ssrf,
            streaming_private,
        })
    }

    /// Fallibly initialize or fetch the process-wide shared HTTP client pool.
    pub fn try_shared() -> Result<&'static Self> {
        match SHARED_HTTP_POOL.get_or_init(|| Self::new().map_err(|e| e.to_string())) {
            Ok(pool) => Ok(pool),
            Err(msg) => Err(MonarrError::Network(msg.clone())),
        }
    }

    pub fn shared() -> &'static Self {
        Self::try_shared().expect("default reqwest::Client pool")
    }

    /// Public-only SSRF-validating client with `Policy::none()` and `no_proxy()`
    /// (decoupled from `no_proxy()`, which permits private LAN targets and redirects).
    /// Callers requiring LAN/loopback access must explicitly opt into `no_redirect_private()`
    /// / `no_redirect_lan_safe()` or `no_proxy()`, and callers requiring validated redirects
    /// must use [`send_with_ssrf_redirects_with_policy`].
    pub fn standard(&self) -> &Client {
        &self.no_redirect_ssrf
    }

    /// Explicit alias for the public-only, non-redirecting client (`IpScopePolicy::PublicOnly`,
    /// `Policy::none()`, `no_proxy()`).
    pub fn public_no_redirect(&self) -> &Client {
        &self.no_redirect_ssrf
    }

    /// Shared `no_proxy()` client with connect-time link-local/cloud-metadata SSRF blocking.
    pub fn no_proxy(&self) -> &Client {
        &self.no_proxy
    }

    /// Shared `no_proxy()` + `Policy::none()` client with connect-time link-local/cloud-metadata
    /// SSRF blocking.
    pub fn no_redirect(&self) -> &Client {
        &self.no_redirect
    }

    /// Public-only SSRF-validating streaming client: `connect_timeout = 10s`, NO total timeout,
    /// `Policy::none()`, `no_proxy()`, `IpScopePolicy::PublicOnly`.
    pub fn streaming(&self) -> &Client {
        &self.streaming
    }

    /// Public-only SSRF-validating non-streaming client (`connect_timeout = 10s`,
    /// total `timeout = 30s`, `Policy::none()`, `no_proxy()`).
    pub fn no_redirect_ssrf(&self) -> &Client {
        &self.no_redirect_ssrf
    }

    /// Streaming client permitting private/LAN targets while blocking
    /// link-local and cloud metadata addresses at connect time (`Policy::none()`, `no_proxy()`).
    pub fn streaming_private(&self) -> &Client {
        &self.streaming_private
    }

    /// Explicit LAN-safe streaming alias (`Policy::none()`, `no_proxy()`, connect-time IMDS guard).
    pub fn streaming_lan_safe(&self) -> &Client {
        &self.streaming_private
    }

    /// Non-redirect client permitting private/LAN targets while blocking
    /// link-local and cloud metadata addresses at connect time (`Policy::none()`, `no_proxy()`).
    pub fn no_redirect_private(&self) -> &Client {
        &self.no_redirect
    }

    /// Explicit LAN-safe non-redirect alias (`Policy::none()`, `no_proxy()`, connect-time IMDS guard).
    pub fn no_redirect_lan_safe(&self) -> &Client {
        &self.no_redirect
    }

    /// Build a non-redirecting [`RequestBuilder`] after validating `raw_url` (including IP literals,
    /// which Hyper does not route through `reqwest::dns::Resolve`) against `policy`.
    pub fn request(
        &self,
        method: Method,
        raw_url: &str,
        policy: IpScopePolicy,
    ) -> Result<RequestBuilder> {
        let url = validate_http_url_with_policy(raw_url, policy)?;
        let client = match policy {
            IpScopePolicy::PublicOnly => &self.no_redirect_ssrf,
            IpScopePolicy::AllowPrivateButBlockMetadata => &self.no_redirect,
        };
        Ok(client.request(method, url))
    }

    /// Build a streaming, non-redirecting [`RequestBuilder`] after validating `raw_url`
    /// (including IP literals) against `policy`.
    pub fn request_streaming(
        &self,
        method: Method,
        raw_url: &str,
        policy: IpScopePolicy,
    ) -> Result<RequestBuilder> {
        let url = validate_http_url_with_policy(raw_url, policy)?;
        let client = match policy {
            IpScopePolicy::PublicOnly => &self.streaming,
            IpScopePolicy::AllowPrivateButBlockMetadata => &self.streaming_private,
        };
        Ok(client.request(method, url))
    }
}

impl Default for HttpClientPool {
    fn default() -> Self {
        Self::shared().clone()
    }
}

/// Execute an HTTP request with manual redirect following (`<=5` hops), re-validating every
/// `Location` target with `validate_http_url_with_policy` and SSRF-pinned DNS resolution on every hop.
pub async fn send_with_ssrf_redirects_with_policy<F>(
    pool: &HttpClientPool,
    method: Method,
    initial_url: &str,
    policy: IpScopePolicy,
    streaming: bool,
    max_redirects: usize,
    configure: F,
) -> Result<Response>
where
    F: Fn(RequestBuilder, bool) -> RequestBuilder,
{
    let max_hops = max_redirects.min(MAX_SSRF_REDIRECT_HOPS);
    let initial = validate_http_url_with_policy(initial_url, policy)?;
    let initial_origin = (
        initial.scheme().to_string(),
        initial.host_str().unwrap_or("").to_ascii_lowercase(),
        initial.port_or_known_default(),
    );
    let mut current_url = initial;
    let mut current_method = method;

    let client = match (streaming, policy) {
        (true, IpScopePolicy::PublicOnly) => pool.streaming(),
        (true, IpScopePolicy::AllowPrivateButBlockMetadata) => pool.streaming_lan_safe(),
        (false, IpScopePolicy::PublicOnly) => pool.no_redirect_ssrf(),
        (false, IpScopePolicy::AllowPrivateButBlockMetadata) => pool.no_redirect_lan_safe(),
    };

    for hop in 0..=max_hops {
        let is_same_origin = (
            current_url.scheme().to_string(),
            current_url.host_str().unwrap_or("").to_ascii_lowercase(),
            current_url.port_or_known_default(),
        ) == initial_origin;

        let mut built_req = configure(
            client.request(current_method.clone(), current_url.clone()),
            is_same_origin,
        )
        .build()
        .map_err(|e| MonarrError::Network(redact_error(&e)))?;
        if !is_same_origin {
            let headers = built_req.headers_mut();
            headers.remove(reqwest::header::AUTHORIZATION);
            headers.remove(reqwest::header::PROXY_AUTHORIZATION);
            headers.remove(reqwest::header::COOKIE);
            headers.remove("x-api-key");
            headers.remove("x-plex-token");
        }
        let resp = client
            .execute(built_req)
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
            let validated_next = validate_http_url_with_policy(next_url.as_str(), policy)?;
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

/// Legacy boolean compatibility wrapper forwarding to [`send_with_ssrf_redirects_with_policy`].
#[deprecated(note = "use send_with_ssrf_redirects_with_policy")]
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
    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    send_with_ssrf_redirects_with_policy(
        pool,
        method,
        initial_url,
        policy,
        streaming,
        max_redirects,
        configure,
    )
    .await
}

/// Validate an outbound HTTP(S) URL against SSRF targets under `policy`.
/// Rejects non-HTTP(S) schemes, missing hosts, port `0`, restricted hostnames, and
/// blocked IP addresses (always blocking link-local / cloud metadata endpoints even
/// under `IpScopePolicy::AllowPrivateButBlockMetadata`).
pub fn validate_http_url_with_policy(raw: &str, policy: IpScopePolicy) -> Result<Url> {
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
    if parsed.port() == Some(0) {
        return Err(MonarrError::Policy(format!(
            "refusing outbound url '{}' with port 0",
            redact_url_secrets(parsed.as_str())
        )));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| MonarrError::Policy("outbound url missing host".into()))?;
    let clean_host = host.trim_matches(['[', ']']).trim_end_matches('.');

    if is_restricted_hostname(clean_host, policy) {
        return Err(MonarrError::Policy(
            "refusing restricted outbound host".into(),
        ));
    }
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_ip_blocked(ip, policy) {
            return Err(MonarrError::Policy(
                "refusing disallowed outbound IP address".into(),
            ));
        }
    }

    Ok(parsed)
}

/// Validate an outbound HTTP(S) URL against SSRF targets using boolean private-LAN opt-in.
/// Delegates to [`validate_http_url_with_policy`], so link-local and cloud metadata targets
/// remain strictly blocked even when `allow_private` is `true`.
pub fn validate_http_url(raw: &str, allow_private: bool) -> Result<Url> {
    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    validate_http_url_with_policy(raw, policy)
}

/// Read at most `max_bytes` from `resp`, rejecting oversized `Content-Length` headers upfront
/// and aborting streaming chunk accumulation before exceeding `max_bytes`.
pub async fn read_bounded_bytes(mut resp: Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(MonarrError::Policy(format!(
                "response Content-Length ({len} bytes) exceeds {max_bytes} byte cap for '{}'",
                redact_url_secrets(resp.url().as_str())
            )));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes).min(64 * 1024))
        .unwrap_or_else(|| max_bytes.min(16 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(redact_error(&e)))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Policy(format!(
                "response payload exceeded {max_bytes} byte cap for '{}'",
                redact_url_secrets(resp.url().as_str())
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Read at most `max_bytes` from `resp` and deserialize the payload as JSON.
pub async fn read_bounded_json<T: serde::de::DeserializeOwned>(
    resp: Response,
    max_bytes: usize,
) -> Result<T> {
    let url_redacted = redact_url_secrets(resp.url().as_str());
    let bytes = read_bounded_bytes(resp, max_bytes).await?;
    serde_json::from_slice(&bytes).map_err(|e| {
        MonarrError::Parse(format!(
            "failed to decode JSON response from '{url_redacted}': {e}"
        ))
    })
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
            let mut guard = lock_recover(&self.buckets, "host rate limiter lock");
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
        let _ = pool.public_no_redirect();
        assert!(std::ptr::eq(pool.standard(), pool.no_redirect_ssrf()));
        assert!(!std::ptr::eq(pool.standard(), pool.no_proxy()));
        let _ = pool.no_proxy();
        let _ = pool.no_redirect();
        let _ = pool.streaming();
        let _ = pool.no_redirect_ssrf();
        let _ = pool.streaming_private();
        let _ = pool.no_redirect_private();
        let _ = pool.streaming_lan_safe();
        let _ = pool.no_redirect_lan_safe();

        assert!(validate_http_url_with_policy(
            "https://api.themoviedb.org/3/movie/1",
            IpScopePolicy::PublicOnly
        )
        .is_ok());
        assert!(pool
            .request(
                Method::GET,
                "https://api.themoviedb.org/3/movie/1",
                IpScopePolicy::PublicOnly,
            )
            .is_ok());
        assert!(pool
            .request(
                Method::GET,
                "http://169.254.169.254/latest/meta-data/",
                IpScopePolicy::PublicOnly,
            )
            .is_err());
        assert!(pool
            .request(
                Method::GET,
                "http://169.254.169.254/latest/meta-data/",
                IpScopePolicy::AllowPrivateButBlockMetadata,
            )
            .is_err());
        assert!(pool
            .request_streaming(
                Method::GET,
                "http://[fd00:ec2::254]/latest/meta-data/",
                IpScopePolicy::AllowPrivateButBlockMetadata,
            )
            .is_err());

        for public_blocked in [
            "http://0.0.0.0/",
            "http://127.0.0.1:8989/api",
            "http://192.168.1.100:8787/",
            "http://10.0.0.1/internal",
            "http://172.16.0.1/internal",
            "http://169.254.169.254/latest",
            "http://100.100.100.200/latest",
            "http://100.64.0.1/cgnat",
            "http://192.0.2.1/doc",
            "http://198.18.0.1/bench",
            "http://240.0.0.1/reserved",
            "http://[fc00::1]/ula",
            "http://[fe80::1]/link-local",
            "http://[::1]/loopback",
            "http://[::ffff:127.0.0.1]/mapped-loopback",
            "http://[::ffff:169.254.169.254]/mapped-imds",
            "http://[64:ff9b::169.254.169.254]/nat64-imds",
            "http://[2002:a9fe:a9fe::1]/6to4-imds",
            "http://[2001::1]/teredo",
            "http://[100::1]/discard",
            "http://[fd00:ec2::254]/aws-imds-v6",
            "http://localhost:8080/",
            "http://plex.local:32400/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "https://api.themoviedb.org:0/3/movie/1",
        ] {
            assert!(
                validate_http_url_with_policy(public_blocked, IpScopePolicy::PublicOnly).is_err(),
                "expected PublicOnly to reject '{public_blocked}'"
            );
        }

        // AllowPrivateButBlockMetadata allows LAN/loopback but strictly blocks IMDS,
        // link-local, unspecified, metadata hostnames, and port 0.
        for lan_allowed in [
            "http://127.0.0.1:8080/",
            "http://192.168.1.100:8787/",
            "http://10.0.0.5:32400/",
            "http://[::1]:8080/",
            "http://localhost:32400/",
            "http://plex.local:32400/",
        ] {
            assert!(
                validate_http_url_with_policy(
                    lan_allowed,
                    IpScopePolicy::AllowPrivateButBlockMetadata
                )
                .is_ok(),
                "expected AllowPrivateButBlockMetadata to allow '{lan_allowed}'"
            );
        }

        for lan_still_blocked in [
            "file:///etc/passwd",
            "http://0.0.0.0/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.100.100.200/latest/meta-data/",
            "http://[::]/unspecified",
            "http://[fe80::1]/link-local",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://[::ffff:169.254.169.254]/mapped-imds",
            "http://[64:ff9b::169.254.169.254]/nat64-imds",
            "http://[2002:a9fe:a9fe::1]/6to4-imds",
            "http://metadata.google.internal/",
            "http://metadata.goog/",
            "http://metadata/",
            "http://192.168.1.100:0/",
        ] {
            assert!(
                validate_http_url_with_policy(
                    lan_still_blocked,
                    IpScopePolicy::AllowPrivateButBlockMetadata
                )
                .is_err(),
                "expected AllowPrivateButBlockMetadata to reject '{lan_still_blocked}'"
            );
            assert!(
                validate_http_url(lan_still_blocked, true).is_err(),
                "expected validate_http_url(..., true) to reject '{lan_still_blocked}'"
            );
        }
    }

    fn error_chain_contains(err: &(dyn std::error::Error + 'static), needle: &str) -> bool {
        let needle_low = needle.to_ascii_lowercase();
        let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
        while let Some(e) = cur {
            if e.to_string().to_ascii_lowercase().contains(&needle_low) {
                return true;
            }
            cur = e.source();
        }
        false
    }

    #[tokio::test]
    async fn ssrf_resolver_blocks_loopback_and_ipv4_mapped_ipv6() {
        let pool = HttpClientPool::new().unwrap();
        // Public-only streaming client invokes SsrfValidatingResolver on hostnames before dialing.
        let err_host = pool
            .streaming()
            .get("http://localhost:9/")
            .send()
            .await
            .unwrap_err();
        assert!(
            error_chain_contains(&err_host, "ssrf blocked"),
            "expected SSRF resolver block for localhost, got: {err_host:?}"
        );

        // standard() must enforce PublicOnly on hostnames (unlike no_proxy() which allows localhost).
        let err_std_localhost = pool
            .standard()
            .get("http://localhost:9/")
            .send()
            .await
            .unwrap_err();
        assert!(
            error_chain_contains(&err_std_localhost, "ssrf blocked"),
            "expected standard() to block localhost under PublicOnly, got: {err_std_localhost:?}"
        );

        // standard() must NOT auto-follow redirects (Policy::none()). Note: Hyper skips DNS
        // resolution for IP literals, so direct IP-literal SSRF requires
        // validate_http_url_with_policy / send_with_ssrf_redirects_with_policy.
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/nope\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let redir_resp = pool
            .standard()
            .get(format!("http://{redir_addr}/start"))
            .send()
            .await
            .unwrap();
        assert_eq!(redir_resp.status(), reqwest::StatusCode::FOUND);
        let _ = redir_srv.await;

        // Resolver directly blocks loopback and IPv4-mapped IPv6 literals under PublicOnly.
        for blocked in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            let res = resolve_host_with_lookup(
                blocked,
                IpScopePolicy::PublicOnly,
                DNS_LOOKUP_TIMEOUT,
                |_| async {
                    panic!("IP literal must not invoke OS DNS lookup");
                    #[allow(unreachable_code)]
                    Ok(std::iter::empty())
                },
            )
            .await;
            assert!(res.is_err(), "expected resolver to block '{blocked}'");
        }
    }

    #[tokio::test]
    async fn ssrf_resolver_allow_private_blocks_imds_at_connect_time() {
        let pool = HttpClientPool::new().unwrap();
        // Every pooled client must invoke SsrfValidatingResolver and reject metadata hostnames
        // at connect time without dialing out.
        for client in [
            pool.standard(),
            pool.public_no_redirect(),
            pool.no_proxy(),
            pool.no_redirect(),
            pool.streaming_lan_safe(),
            pool.no_redirect_lan_safe(),
        ] {
            let err = client
                .get("http://metadata.google.internal/computeMetadata/v1/")
                .send()
                .await
                .unwrap_err();
            assert!(
                error_chain_contains(&err, "ssrf blocked"),
                "expected connect-time metadata SSRF block, got: {err:?}"
            );
        }

        // Resolver blocks link-local / IMDS IP literals even under AllowPrivateButBlockMetadata.
        for imds_literal in [
            "169.254.169.254",
            "100.100.100.200",
            "fe80::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
        ] {
            let res = resolve_host_with_lookup(
                imds_literal,
                IpScopePolicy::AllowPrivateButBlockMetadata,
                DNS_LOOKUP_TIMEOUT,
                |_| async {
                    panic!("IP literal must not invoke OS DNS lookup");
                    #[allow(unreachable_code)]
                    Ok(std::iter::empty())
                },
            )
            .await;
            assert!(
                res.is_err(),
                "expected AllowPrivateButBlockMetadata resolver to block '{imds_literal}'"
            );
        }

        // Simulate DNS rebinding returning IMDS IPv4 or IPv6 for an arbitrary hostname.
        let imds_v4 = resolve_host_with_lookup(
            "rebind.example",
            IpScopePolicy::AllowPrivateButBlockMetadata,
            DNS_LOOKUP_TIMEOUT,
            |_| async {
                Ok(vec![SocketAddr::new("169.254.169.254".parse().unwrap(), 0)].into_iter())
            },
        )
        .await;
        assert!(imds_v4.is_err());

        let imds_v6 = resolve_host_with_lookup(
            "rebind6.example",
            IpScopePolicy::AllowPrivateButBlockMetadata,
            DNS_LOOKUP_TIMEOUT,
            |_| async {
                Ok(vec![SocketAddr::new("fd00:ec2::254".parse().unwrap(), 0)].into_iter())
            },
        )
        .await;
        assert!(imds_v6.is_err());

        let lan_ip = resolve_host_with_lookup(
            "plex.internal.example",
            IpScopePolicy::AllowPrivateButBlockMetadata,
            DNS_LOOKUP_TIMEOUT,
            |_| async { Ok(vec![SocketAddr::new("192.168.1.50".parse().unwrap(), 0)].into_iter()) },
        )
        .await;
        assert!(lan_ip.is_ok());

        let lan_public_only = resolve_host_with_lookup(
            "plex.internal.example",
            IpScopePolicy::PublicOnly,
            DNS_LOOKUP_TIMEOUT,
            |_| async { Ok(vec![SocketAddr::new("192.168.1.50".parse().unwrap(), 0)].into_iter()) },
        )
        .await;
        assert!(lan_public_only.is_err());
    }

    #[tokio::test]
    async fn ssrf_resolver_times_out_after_4s_on_stalled_dns() {
        assert_eq!(DNS_LOOKUP_TIMEOUT, Duration::from_secs(4));
        assert_eq!(
            SsrfValidatingResolver::public_only().dns_timeout,
            Duration::from_secs(4)
        );
        assert_eq!(
            SsrfValidatingResolver::allow_private_block_metadata().dns_timeout,
            Duration::from_secs(4)
        );

        let err = resolve_host_with_lookup(
            "stalled-dns.example",
            IpScopePolicy::PublicOnly,
            Duration::from_millis(30),
            |_| std::future::pending::<std::io::Result<std::vec::IntoIter<SocketAddr>>>(),
        )
        .await
        .err()
        .expect("stalled DNS lookup must time out");
        assert!(
            err.to_string().contains("timed out"),
            "unexpected timeout error: {err}"
        );
        assert_eq!(
            err.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::TimedOut)
        );
    }

    #[tokio::test]
    async fn send_with_ssrf_redirects_blocks_private_targets_and_allows_private_when_opted_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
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
        let blocked = send_with_ssrf_redirects_with_policy(
            &pool,
            Method::GET,
            &url,
            IpScopePolicy::PublicOnly,
            false,
            5,
            |rb, _| rb,
        )
        .await;
        assert!(blocked.is_err());

        // When AllowPrivateButBlockMetadata, manual redirect follows 302 -> 200 cleanly.
        let ok_resp = send_with_ssrf_redirects_with_policy(
            &pool,
            Method::GET,
            &url,
            IpScopePolicy::AllowPrivateButBlockMetadata,
            false,
            5,
            |rb, _| rb,
        )
        .await
        .unwrap();
        assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(ok_resp.text().await.unwrap(), "ok");

        // Legacy bool shim preserves the exact behavior.
        #[allow(deprecated)]
        let shim_resp =
            send_with_ssrf_redirects(&pool, Method::GET, &url, true, false, 5, |rb, _| rb)
                .await
                .unwrap();
        assert_eq!(shim_resp.status(), reqwest::StatusCode::OK);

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
                validate_http_url_with_policy(bad_target, IpScopePolicy::PublicOnly).is_err(),
                "expected SSRF target '{bad_target}' to be rejected"
            );
        }

        // Cross-origin redirect strips credentials and 302 -> IMDS is blocked even under AllowPrivate.
        let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        let trap_srv = tokio::spawn(async move {
            let Ok((mut sock, _)) = trap_listener.accept().await else {
                return String::new();
            };
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntrap";
            let _ = sock.write_all(resp.as_bytes()).await;
            req
        });

        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_srv = tokio::spawn(async move {
            for idx in 0..2 {
                let Ok((mut sock, _)) = origin_listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let loc = if idx == 0 {
                    format!("http://{trap_addr}/steal")
                } else {
                    "http://169.254.169.254/latest/meta-data/".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let pool = HttpClientPool::new().unwrap();
        let origin_url = format!("http://{origin_addr}/start");
        let resp = send_with_ssrf_redirects_with_policy(
            &pool,
            Method::GET,
            &origin_url,
            IpScopePolicy::AllowPrivateButBlockMetadata,
            false,
            5,
            |rb, _is_same_origin| {
                // Intentionally attach all sensitive headers unconditionally to verify
                // send_with_ssrf_redirects_with_policy strips them on cross-origin redirects.
                rb.header("Authorization", "Bearer bearer-secret")
                    .header("Proxy-Authorization", "Basic proxy-secret")
                    .header("Cookie", "sid=cookie-secret")
                    .header("X-Api-Key", "super-secret-key")
                    .header("X-Plex-Token", "plex-secret-token")
            },
        )
        .await
        .unwrap();
        assert_eq!(resp.text().await.unwrap(), "trap");
        let trap_req = trap_srv.await.unwrap();
        let trap_low = trap_req.to_ascii_lowercase();
        for leaked in [
            "bearer-secret",
            "proxy-secret",
            "cookie-secret",
            "super-secret-key",
            "plex-secret-token",
        ] {
            assert!(
                !trap_low.contains(leaked),
                "cross-origin redirect leaked credential '{leaked}': {trap_req}"
            );
        }

        let imds_redir = send_with_ssrf_redirects_with_policy(
            &pool,
            Method::GET,
            &origin_url,
            IpScopePolicy::AllowPrivateButBlockMetadata,
            false,
            5,
            |rb, _| rb,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(imds_redir, MonarrError::Policy(_)),
            "expected Policy error for 302 -> IMDS, got: {imds_redir}"
        );
        let _ = origin_srv.await;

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

        let url = format!("http://{addr}/loop");
        let err = send_with_ssrf_redirects_with_policy(
            &pool,
            Method::GET,
            &url,
            IpScopePolicy::AllowPrivateButBlockMetadata,
            false,
            10,
            |rb, _| rb,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("maximum redirect limit (5)"),
            "expected max redirect limit error, got: {err}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn read_bounded_bytes_and_json_enforce_content_length_and_streaming_caps() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for mode in ["ok_json", "oversize_cl", "oversize_chunked", "bad_json"] {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let resp = match mode {
                    "ok_json" => {
                        let body = br#"{"ok":true}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            std::str::from_utf8(body).unwrap()
                        )
                    }
                    "oversize_cl" => {
                        "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\nhello"
                            .to_string()
                    }
                    "oversize_chunked" => {
                        let chunk = "a".repeat(200);
                        format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{chunk}\r\n0\r\n\r\n",
                            chunk.len()
                        )
                    }
                    _ => "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n{{{"
                        .to_string(),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let pool = HttpClientPool::new().unwrap();
        let client = pool.no_redirect_lan_safe();
        let url = format!("http://{addr}/test");

        let r1 = client.get(&url).send().await.unwrap();
        let v: serde_json::Value = read_bounded_json(r1, 1024).await.unwrap();
        assert_eq!(v["ok"], serde_json::json!(true));

        let r2 = client.get(&url).send().await.unwrap();
        let err_cl = read_bounded_bytes(r2, 128).await.unwrap_err();
        assert!(matches!(err_cl, MonarrError::Policy(_)));

        let r3 = client.get(&url).send().await.unwrap();
        let err_chunked = read_bounded_bytes(r3, 128).await.unwrap_err();
        assert!(matches!(err_chunked, MonarrError::Policy(_)));

        let r4 = client.get(&url).send().await.unwrap();
        let err_json = read_bounded_json::<serde_json::Value>(r4, 128)
            .await
            .unwrap_err();
        assert!(matches!(err_json, MonarrError::Parse(_)));

        let _ = server.await;
    }

    #[tokio::test]
    async fn host_rate_limiter_recovers_from_poisoned_mutex() {
        let limiter = HostRateLimiter::new(6000, 10);
        let buckets = Arc::clone(&limiter.buckets);
        let _ = std::thread::spawn(move || {
            let _guard = buckets.lock().unwrap();
            panic!("poison host rate limiter");
        })
        .join();
        limiter.acquire_for_host("example.com").await;
    }

    #[test]
    fn redact_error_masks_embedded_credentials() {
        let msg = "request failed for https://tracker.example/dl?passkey=supersecret123: timeout"
            .to_string();
        let redacted = redact_error(&msg);
        assert!(!redacted.contains("supersecret123"));
        assert!(redacted.contains("passkey=REDACTED"));
    }

    #[tokio::test]
    async fn ssrf_errors_do_not_leak_resolved_internal_ips_or_hostnames() {
        let dns_err = resolve_host_with_lookup(
            "secret-internal.example",
            IpScopePolicy::PublicOnly,
            DNS_LOOKUP_TIMEOUT,
            |_| async { Ok(vec![SocketAddr::new("10.42.99.7".parse().unwrap(), 0)].into_iter()) },
        )
        .await
        .err()
        .expect("private DNS resolution must fail");
        let dns_msg = dns_err.to_string();
        assert!(dns_msg.to_ascii_lowercase().contains("ssrf blocked"));
        assert!(
            !dns_msg.contains("10.42.99.7"),
            "SSRF DNS error must not leak internal IP: {dns_msg}"
        );
        assert!(
            !dns_msg.contains("secret-internal.example"),
            "SSRF DNS error must not leak hostname: {dns_msg}"
        );

        let lit_err = resolve_host_with_lookup(
            "169.254.169.254",
            IpScopePolicy::AllowPrivateButBlockMetadata,
            DNS_LOOKUP_TIMEOUT,
            |_| async { Ok(std::iter::empty()) },
        )
        .await
        .err()
        .expect("IMDS literal must fail");
        assert!(!lit_err.to_string().contains("169.254.169.254"));

        let url_err =
            validate_http_url_with_policy("http://10.9.8.7:8080/", IpScopePolicy::PublicOnly)
                .unwrap_err();
        assert!(!url_err.to_string().contains("10.9.8.7"));

        let host_err = validate_http_url_with_policy(
            "http://metadata.google.internal/",
            IpScopePolicy::AllowPrivateButBlockMetadata,
        )
        .unwrap_err();
        assert!(!host_err.to_string().contains("metadata.google.internal"));

        assert!(HttpClientPool::try_shared().is_ok());
    }
}
