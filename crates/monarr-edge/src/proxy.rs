use crate::cache::{
    etag_matches_if_none_match, CachedResponse, EdgeCache, InflightAcquire, InflightGuard,
};
use crate::capmail_auth::{redact_edge_log, CapmailEdgeAuthenticator};
use crate::error::EdgeError;
use crate::filter::{
    empty_body, full_body, BoxBody, BoxError, CacheStatus, EdgeCtx, EdgeFilter, FilterAction,
};
use crate::health::{maintenance_response, HealthRegistry};
use crate::rate_limit::IpRateLimiter;
use crate::router::{
    canonicalize_request_path, is_probe_bypass_path, validate_and_normalize_host, EdgeRouter,
};
use bytes::Bytes;
use http::{
    header, HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri, Version,
};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use monarr_core::net::{canonicalize_ip, parse_xff_right_to_left};
use monarr_core::EdgeConfig;
use rustls::{ClientConfig, RootCertStore};
use serde_json::json;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};
use uuid::Uuid;

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

const SPOOFABLE_PROXY_HEADERS: &[&str] = &[
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-real-ip",
    "forwarded",
    "cf-connecting-ip",
    "true-client-ip",
];

#[derive(Debug, Clone, Copy)]
struct IpCidr {
    network: IpAddr,
    prefix_len: u8,
}

impl IpCidr {
    fn parse(raw: &str) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        let (ip_str, prefix_opt) = match trimmed.split_once('/') {
            Some((a, b)) => (a.trim(), Some(b.trim())),
            None => (trimmed, None),
        };
        let ip = ip_str
            .parse::<IpAddr>()
            .map(canonicalize_ip)
            .map_err(|_| format!("invalid IP address in trusted_proxy_cidrs: '{raw}'"))?;
        let max_prefix: u8 = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix_len = match prefix_opt {
            Some(p) => {
                let parsed = p
                    .parse::<u8>()
                    .map_err(|_| format!("invalid CIDR prefix in trusted_proxy_cidrs: '{raw}'"))?;
                if parsed > max_prefix {
                    return Err(format!(
                        "CIDR prefix out of range in trusted_proxy_cidrs: '{raw}'"
                    ));
                }
                parsed
            }
            None => max_prefix,
        };
        Ok(Self {
            network: ip,
            prefix_len,
        })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, canonicalize_ip(ip)) {
            (IpAddr::V4(net), IpAddr::V4(addr)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = !0u32 << (32 - self.prefix_len);
                (u32::from(net) & mask) == (u32::from(addr) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(addr)) => {
                if self.prefix_len == 0 {
                    return true;
                }
                let mask = !0u128 << (128 - self.prefix_len);
                (u128::from(net) & mask) == (u128::from(addr) & mask)
            }
            _ => false,
        }
    }
}

#[derive(Debug)]
struct BodyIdleTimeoutError(Duration);

impl std::fmt::Display for BodyIdleTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "HTTP body read timed out after {}s of inactivity",
            self.0.as_secs()
        )
    }
}

impl std::error::Error for BodyIdleTimeoutError {}

/// Streaming `http_body::Body` wrapper that resets a pinned idle timer on every received frame
/// and fails cleanly if no frame arrives within `idle_timeout`.
pub struct IdleTimeoutBody<B> {
    inner: Pin<Box<B>>,
    idle_timeout: Duration,
    sleep: Pin<Box<tokio::time::Sleep>>,
    timed_out: bool,
}

impl<B> IdleTimeoutBody<B> {
    pub fn new(inner: B, idle_timeout: Duration) -> Self {
        Self {
            inner: Box::pin(inner),
            idle_timeout,
            sleep: Box::pin(tokio::time::sleep(idle_timeout)),
            timed_out: false,
        }
    }
}

impl<B> http_body::Body for IdleTimeoutBody<B>
where
    B: http_body::Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.timed_out {
            return Poll::Ready(None);
        }
        match this.inner.as_mut().poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                this.sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + this.idle_timeout);
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err.into()))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                if this.sleep.as_mut().poll(cx).is_ready() {
                    this.timed_out = true;
                    Poll::Ready(Some(Err(Box::new(BodyIdleTimeoutError(this.idle_timeout)))))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.timed_out || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Build the shared upstream HTTP/HTTPS client using explicit pure-Rust `rustls` + `ring`
/// with both HTTP/1.1 and HTTP/2 ALPN enabled.
pub fn build_upstream_client(
    connect_timeout: Duration,
    idle_keepalive: Duration,
) -> Client<HttpsConnector<HttpConnector>, BoxBody> {
    let mut http = HttpConnector::new();
    http.set_connect_timeout(Some(connect_timeout));
    http.enforce_http(false);

    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Workspace pins rustls with pure-Rust ring provider (no openssl-sys / aws-lc-rs).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("default TLS protocol versions valid")
        .with_root_certificates(roots)
        .with_no_client_auth();

    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls_cfg)
        .https_or_http()
        .enable_all_versions()
        .wrap_connector(http);

    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(idle_keepalive)
        .build(connector)
}

/// Core reverse-proxy handler integrating filters, CAPMail auth, rate limiting,
/// drain-aware maintenance pages, WebSocket upgrades, edge caching, and zero-copy streaming.
pub struct EdgeProxy {
    pub router: EdgeRouter,
    pub auth: CapmailEdgeAuthenticator,
    pub cache: EdgeCache,
    pub rate_limiter: IpRateLimiter,
    pub health: Arc<HealthRegistry>,
    pub client: Client<HttpsConnector<HttpConnector>, BoxBody>,
    pub trusted_downstream_proxies: usize,
    trusted_proxy_cidrs: Vec<IpCidr>,
    pub response_header_timeout: Duration,
    pub body_idle_timeout: Duration,
    pub maintenance_retry_after_secs: u64,
    pub hsts_max_age_secs: u64,
    pub extra_filters: Vec<Arc<dyn EdgeFilter>>,
}

impl EdgeProxy {
    pub fn new(
        cfg: &EdgeConfig,
        health: Arc<HealthRegistry>,
        client: Client<HttpsConnector<HttpConnector>, BoxBody>,
        auth: CapmailEdgeAuthenticator,
    ) -> crate::error::Result<Self> {
        let mut trusted_proxy_cidrs = Vec::with_capacity(cfg.trusted_proxy_cidrs.len());
        for raw in &cfg.trusted_proxy_cidrs {
            trusted_proxy_cidrs.push(IpCidr::parse(raw).map_err(EdgeError::Config)?);
        }

        Ok(Self {
            router: EdgeRouter::new(cfg)?,
            auth,
            cache: EdgeCache::new(&cfg.cache),
            rate_limiter: IpRateLimiter::new(&cfg.rate_limit),
            health,
            client,
            trusted_downstream_proxies: cfg.trusted_downstream_proxies,
            trusted_proxy_cidrs,
            response_header_timeout: Duration::from_secs(
                cfg.timeouts.response_header_timeout_secs.max(1),
            ),
            body_idle_timeout: Duration::from_secs(cfg.timeouts.body_idle_timeout_secs.max(1)),
            maintenance_retry_after_secs: cfg.health.maintenance_retry_after_secs.max(1),
            hsts_max_age_secs: cfg.tls.hsts_max_age_secs,
            extra_filters: Vec::new(),
        })
    }

    pub async fn handle(
        self: Arc<Self>,
        req: Request<Incoming>,
        peer_ip: IpAddr,
        is_tls: bool,
    ) -> Response<BoxBody> {
        self.handle_with_conn(req, peer_ip, is_tls, None, None, CancellationToken::new())
            .await
    }

    pub(crate) async fn handle_with_conn(
        self: Arc<Self>,
        mut req: Request<Incoming>,
        peer_ip: IpAddr,
        is_tls: bool,
        permit_slot: Option<Arc<Mutex<Option<OwnedSemaphorePermit>>>>,
        tracker: Option<TaskTracker>,
        cancel: CancellationToken,
    ) -> Response<BoxBody> {
        let request_id = Uuid::new_v4().to_string();
        let method = req.method().clone();
        let version = req.version();
        let raw_uri = req.uri().clone();
        let query = raw_uri.query().map(ToOwned::to_owned);

        // Preserve HTTP/2 `:authority` seamlessly and reject mismatched `Host` vs `:authority`.
        let header_host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let authority_host = raw_uri
            .authority()
            .map(|a| a.as_str().trim())
            .filter(|s| !s.is_empty());
        let raw_host = match (header_host, authority_host) {
            (Some(h), Some(a)) if !h.eq_ignore_ascii_case(a) => String::new(),
            (Some(h), _) => h.to_string(),
            (None, Some(a)) => a.to_string(),
            (None, None) => String::new(),
        };

        let (effective_client_ip, effective_is_tls) = resolve_effective_client_context(
            peer_ip,
            is_tls,
            req.headers(),
            self.trusted_downstream_proxies,
            &self.trusted_proxy_cidrs,
        );

        let mut ctx = EdgeCtx::new(
            request_id.clone(),
            effective_client_ip,
            effective_is_tls,
            raw_host.clone(),
            method.clone(),
            raw_uri.path().to_string(),
        );

        // 1. Canonicalize request path FIRST before routing, auth, caching, or upstream URI construction.
        let canonical_path = match canonicalize_request_path(raw_uri.path()) {
            Ok(p) => p,
            Err(_) => {
                let mut resp = json_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_path",
                    "request path is malformed or contains disallowed traversal",
                );
                self.apply_security_headers(&mut resp, &ctx);
                self.finish(&ctx, resp.status()).await;
                return resp;
            }
        };
        ctx.path = canonical_path.clone();

        let canonical_uri =
            build_canonical_uri(&canonical_path, query.as_deref()).unwrap_or(raw_uri);

        // 2. Host validation & allowlist check (DNS-rebinding defense) BEFORE /_edge/healthz.
        let Some(normalized_host) = validate_and_normalize_host(&raw_host) else {
            let mut resp = json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_host",
                "Host header is malformed or not permitted by edge allowed_hosts",
            );
            self.apply_security_headers(&mut resp, &ctx);
            self.finish(&ctx, resp.status()).await;
            return resp;
        };
        if !self.router.is_host_allowed(&raw_host) {
            let mut resp = json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_host",
                "Host header is not permitted by edge allowed_hosts",
            );
            self.apply_security_headers(&mut resp, &ctx);
            self.finish(&ctx, resp.status()).await;
            return resp;
        }

        // 3. Per-IP token-bucket rate limiter BEFORE /_edge/healthz.
        if let Err(retry_after) = self.rate_limiter.check(effective_client_ip) {
            let secs = retry_after.as_secs().max(1);
            let mut resp = json_error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many requests; retry shortly",
            );
            if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            self.apply_security_headers(&mut resp, &ctx);
            self.finish(&ctx, resp.status()).await;
            return resp;
        }

        // 4. Edge-local health endpoint (minimal sanitized response, never leaks upstream/cache internals).
        if canonical_path == "/_edge/healthz" {
            let payload = json!({
                "status": "ok",
                "service": "monarr-edge",
            });
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CACHE_CONTROL, "no-store")
                .body(full_body(payload.to_string()))
                .unwrap();
            self.apply_security_headers(&mut resp, &ctx);
            self.finish(&ctx, resp.status()).await;
            return resp;
        }

        // 5. Strip spoofable CAPMail identity headers BEFORE custom early filters.
        CapmailEdgeAuthenticator::strip_identity_headers(req.headers_mut());

        // 6. Custom early filters (Pingora-style phase hook).
        for filter in &self.extra_filters {
            if let FilterAction::Respond(mut resp) = filter
                .early_request_filter(&canonical_uri, req.headers_mut(), &mut ctx)
                .await
            {
                self.apply_security_headers(&mut resp, &ctx);
                self.finish(&ctx, resp.status()).await;
                return resp;
            }
        }

        // 7. Route selection on canonicalized path & validated host.
        let route = self
            .router
            .resolve(&raw_host, &canonical_path, query.as_deref());
        ctx.route_name = route.name.clone();
        ctx.unbuffered = route.unbuffered;

        // 8. Enforce cross-plane & CAPMail cap1.* authentication.
        match self.auth.evaluate(
            &method,
            &canonical_uri,
            req.headers(),
            route.auth_mode,
            route.required_cap1_scope.as_deref(),
        ) {
            Ok(Some(principal)) => {
                ctx.cap_subject = Some(principal.subject.clone());
                ctx.cap_token_id = Some(principal.token_id.clone());
                self.auth
                    .apply_identity_headers(req.headers_mut(), &principal);
            }
            Ok(None) => {}
            Err(rej) => {
                let mut resp = json_error_response(rej.status, rej.code, &rej.message);
                self.apply_security_headers(&mut resp, &ctx);
                self.finish(&ctx, resp.status()).await;
                return resp;
            }
        }

        // Strip raw `Authorization: Bearer cap1.*` and `X-Api-Key: cap1.*` before forwarding
        // to non-primary upstreams while preserving unrelated upstream credentials.
        if !route.is_primary && self.auth.strip_token_upstream() {
            CapmailEdgeAuthenticator::strip_cap1_credentials(req.headers_mut());
        }

        // 9. Drain-aware maintenance response (bypass probe endpoints).
        let is_upgrade = version != Version::HTTP_2 && is_upgrade_request(&method, req.headers());
        if route.has_health_probe && !is_probe_bypass_path(&canonical_path) {
            let state = self.health.get(&route.name).await;
            if !state.is_serving() {
                let accept = req
                    .headers()
                    .get(header::ACCEPT)
                    .and_then(|v| v.to_str().ok());
                let mut resp =
                    maintenance_response(accept, &state, self.maintenance_retry_after_secs);
                self.apply_security_headers(&mut resp, &ctx);
                self.finish(&ctx, resp.status()).await;
                return resp;
            }
        }

        // 10. WebSocket bidirectional tunnel (strictly GET + Connection: upgrade + Upgrade: websocket).
        if is_upgrade {
            ctx.unbuffered = true;
            let mut resp = self
                .handle_upgrade(
                    req,
                    &route,
                    &mut ctx,
                    &raw_host,
                    effective_client_ip,
                    effective_is_tls,
                    permit_slot,
                    tracker,
                    cancel,
                )
                .await;
            if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
                self.apply_security_headers(&mut resp, &ctx);
            }
            self.finish(&ctx, resp.status()).await;
            return resp;
        }

        // 11. Edge cache lookup + singleflight coalescing on concurrent GET misses
        // (never for authenticated, Cookie, Range, non-primary, API/MCP, or .m3u8).
        let cache_eligible = self.cache.is_request_cacheable(
            &method,
            &canonical_path,
            query.as_deref(),
            req.headers(),
            route.is_primary,
        );
        let mut inflight_guard: Option<InflightGuard> = None;
        let pending_cache = if cache_eligible {
            let accept_encoding = req
                .headers()
                .get(header::ACCEPT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned);
            let cache_key_varied = self.cache.build_key(
                &normalized_host,
                &route.name,
                &route.upstream_path_and_query,
                accept_encoding.as_deref(),
            );
            let cache_key_plain = self.cache.build_plain_key(
                &normalized_host,
                &route.name,
                &route.upstream_path_and_query,
            );
            if let Some(hit) = self.cache.get(&cache_key_varied, Some(&cache_key_plain)) {
                ctx.cache_status = CacheStatus::Hit;
                let mut resp = build_cached_response(&method, req.headers(), &hit);
                self.apply_security_headers(&mut resp, &ctx);
                self.finish(&ctx, resp.status()).await;
                return resp;
            }
            if method == Method::GET {
                match self.cache.acquire_inflight(&cache_key_varied) {
                    InflightAcquire::Leader(guard) => {
                        inflight_guard = Some(guard);
                    }
                    InflightAcquire::Wait(notify) => {
                        self.cache
                            .wait_inflight(&cache_key_varied, notify, self.response_header_timeout)
                            .await;
                        if let Some(hit) = self.cache.get(&cache_key_varied, Some(&cache_key_plain))
                        {
                            ctx.cache_status = CacheStatus::Hit;
                            let mut resp = build_cached_response(&method, req.headers(), &hit);
                            self.apply_security_headers(&mut resp, &ctx);
                            self.finish(&ctx, resp.status()).await;
                            return resp;
                        }
                    }
                }
            }
            ctx.cache_status = CacheStatus::Miss;
            Some((accept_encoding, cache_key_varied, cache_key_plain))
        } else {
            self.cache.record_bypass();
            ctx.cache_status = CacheStatus::Bypass;
            None
        };

        // 12. Build upstream request preserving streaming body with idle read timeout.
        let upstream_uri: Uri =
            match build_upstream_uri(&route.upstream_base, &route.upstream_path_and_query) {
                Ok(u) => u,
                Err(e) => {
                    warn!(
                        request_id = %ctx.request_id,
                        route = %ctx.route_name,
                        error = %redact_edge_log(&e),
                        "failed to build upstream URI"
                    );
                    let mut resp = json_error_response(
                        StatusCode::BAD_GATEWAY,
                        "bad_upstream_uri",
                        "failed to construct upstream request URI",
                    );
                    self.apply_security_headers(&mut resp, &ctx);
                    self.finish(&ctx, resp.status()).await;
                    return resp;
                }
            };

        let (parts, incoming_body) = req.into_parts();
        let boxed_body: BoxBody =
            IdleTimeoutBody::new(incoming_body, self.body_idle_timeout).boxed();
        let mut up_req = Request::builder()
            .method(parts.method)
            .uri(upstream_uri)
            .body(boxed_body)
            .unwrap();

        copy_request_headers(&parts.headers, up_req.headers_mut(), false);
        inject_forwarding_headers(
            up_req.headers_mut(),
            effective_client_ip,
            effective_is_tls,
            &raw_host,
            route.preserve_host,
            &route.upstream_base,
            &request_id,
        );

        for filter in &self.extra_filters {
            filter.upstream_request_filter(&mut up_req, &mut ctx).await;
        }

        // 13. Dispatch upstream request with header timeout (body streams with zero buffering).
        let up_resp =
            match tokio::time::timeout(self.response_header_timeout, self.client.request(up_req))
                .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    warn!(
                        request_id = %ctx.request_id,
                        route = %ctx.route_name,
                        error = %redact_edge_log(&e.to_string()),
                        "upstream request failed"
                    );
                    let mut resp = json_error_response(
                        StatusCode::BAD_GATEWAY,
                        "upstream_error",
                        "failed to reach upstream service",
                    );
                    self.apply_security_headers(&mut resp, &ctx);
                    self.finish(&ctx, resp.status()).await;
                    return resp;
                }
                Err(_) => {
                    let mut resp = json_error_response(
                        StatusCode::GATEWAY_TIMEOUT,
                        "upstream_timeout",
                        "upstream response headers timed out",
                    );
                    self.apply_security_headers(&mut resp, &ctx);
                    self.finish(&ctx, resp.status()).await;
                    return resp;
                }
            };

        let status = up_resp.status();
        let up_headers = up_resp.headers().clone();
        let content_length = up_headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok());

        let is_hls_segment = {
            let low = canonical_path.to_ascii_lowercase();
            low.starts_with("/media/hls/") && (low.ends_with(".m4s") || low.ends_with(".ts"))
        };
        let allow_buffer = !ctx.unbuffered || (is_hls_segment && self.cache.cache_hls_segments());
        // ONLY buffer for caching when Content-Length is known and <= max_entry_bytes.
        // All chunked / unknown-length / large responses stream directly with zero buffering.
        let cache_keys_for_store = pending_cache.filter(|(accept_encoding, _, _)| {
            method == Method::GET
                && allow_buffer
                && content_length.is_some_and(|len| len <= self.cache.max_entry_bytes())
                && EdgeCache::response_encoding_compatible(&up_headers, accept_encoding.as_deref())
        });

        let ttl_opt = cache_keys_for_store.as_ref().and_then(|_| {
            self.cache
                .response_ttl(&canonical_path, status, &up_headers)
        });

        let mut resp = if let (Some(ttl), Some((_, cache_key_varied, cache_key_plain))) =
            (ttl_opt, cache_keys_for_store)
        {
            // Bounded collection strictly for known-length cache-eligible responses <= max_entry_bytes,
            // guarded by body_idle_timeout so stalled upstreams cannot pin singleflight leaders.
            let max_bytes = self.cache.max_entry_bytes();
            let body_stream = IdleTimeoutBody::new(up_resp.into_body(), self.body_idle_timeout);
            let collected_res = Limited::new(body_stream, max_bytes).collect().await;
            let built = match collected_res {
                Ok(collected) => {
                    let bytes = collected.to_bytes();
                    let key = if EdgeCache::varies_by_accept_encoding(&up_headers) {
                        cache_key_varied
                    } else {
                        cache_key_plain
                    };
                    self.cache
                        .insert(key, status, &up_headers, bytes.clone(), ttl);
                    build_downstream_response(status, &up_headers, full_body(bytes))
                }
                Err(_) => {
                    ctx.cache_status = CacheStatus::Bypass;
                    json_error_response(
                        StatusCode::BAD_GATEWAY,
                        "upstream_body_error",
                        "failed to read cacheable upstream response",
                    )
                }
            };
            drop(inflight_guard);
            built
        } else {
            // Release singleflight guard immediately before streaming an uncacheable response.
            drop(inflight_guard);
            // True zero-copy unbuffered streaming directly from upstream to downstream
            // with per-frame idle read timeout.
            let body: BoxBody =
                IdleTimeoutBody::new(up_resp.into_body(), self.body_idle_timeout).boxed();
            build_downstream_response(status, &up_headers, body)
        };

        for filter in &self.extra_filters {
            filter.upstream_response_filter(&mut resp, &mut ctx).await;
        }
        self.apply_security_headers(&mut resp, &ctx);
        self.finish(&ctx, resp.status()).await;
        resp
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_upgrade(
        &self,
        mut req: Request<Incoming>,
        route: &crate::router::ResolvedRoute,
        ctx: &mut EdgeCtx,
        raw_host: &str,
        client_ip: IpAddr,
        is_tls: bool,
        permit_slot: Option<Arc<Mutex<Option<OwnedSemaphorePermit>>>>,
        tracker: Option<TaskTracker>,
        cancel: CancellationToken,
    ) -> Response<BoxBody> {
        let client_upgrade = hyper::upgrade::on(&mut req);
        let upstream_uri =
            match build_upstream_uri(&route.upstream_base, &route.upstream_path_and_query) {
                Ok(u) => u,
                Err(e) => {
                    warn!(
                        request_id = %ctx.request_id,
                        route = %ctx.route_name,
                        error = %redact_edge_log(&e),
                        "failed to build upstream upgrade URI"
                    );
                    return json_error_response(
                        StatusCode::BAD_GATEWAY,
                        "bad_upstream_uri",
                        "failed to construct upstream upgrade URI",
                    );
                }
            };

        let mut up_req = Request::builder()
            .method(req.method().clone())
            .uri(upstream_uri)
            .body(empty_body())
            .unwrap();
        copy_request_headers(req.headers(), up_req.headers_mut(), true);
        inject_forwarding_headers(
            up_req.headers_mut(),
            client_ip,
            is_tls,
            raw_host,
            route.preserve_host,
            &route.upstream_base,
            &ctx.request_id,
        );

        for filter in &self.extra_filters {
            filter.upstream_request_filter(&mut up_req, ctx).await;
        }

        let mut up_resp =
            match tokio::time::timeout(self.response_header_timeout, self.client.request(up_req))
                .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    warn!(
                        request_id = %ctx.request_id,
                        error = %redact_edge_log(&e.to_string()),
                        "upgrade upstream request failed"
                    );
                    return json_error_response(
                        StatusCode::BAD_GATEWAY,
                        "upgrade_failed",
                        "failed to establish upstream upgrade connection",
                    );
                }
                Err(_) => {
                    return json_error_response(
                        StatusCode::GATEWAY_TIMEOUT,
                        "upgrade_timeout",
                        "upstream upgrade handshake timed out",
                    );
                }
            };

        if up_resp.status() != StatusCode::SWITCHING_PROTOCOLS {
            let status = up_resp.status();
            let headers = up_resp.headers().clone();
            let body: BoxBody =
                IdleTimeoutBody::new(up_resp.into_body(), self.body_idle_timeout).boxed();
            let mut resp = build_downstream_response(status, &headers, body);
            for filter in &self.extra_filters {
                filter.upstream_response_filter(&mut resp, ctx).await;
            }
            return resp;
        }

        let up_headers = up_resp.headers().clone();
        let upstream_upgrade = hyper::upgrade::on(&mut up_resp);
        let req_id = ctx.request_id.clone();

        // Transfer connection semaphore permit into the upgrade tunnel so WebSockets count
        // against MAX_CONCURRENT_CONNECTIONS and close cleanly on shutdown.
        let upgrade_permit =
            permit_slot.and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take());

        let tunnel_fut = async move {
            let _permit = upgrade_permit;
            let req_id_cancel = req_id.clone();
            let tunnel = async move {
                match tokio::try_join!(client_upgrade, upstream_upgrade) {
                    Ok((client_io, upstream_io)) => {
                        let mut c = TokioIo::new(client_io);
                        let mut u = TokioIo::new(upstream_io);
                        if let Err(e) = tokio::io::copy_bidirectional(&mut c, &mut u).await {
                            debug!(request_id = %req_id, error = %e, "upgrade tunnel closed");
                        }
                    }
                    Err(e) => {
                        debug!(request_id = %req_id, error = %e, "upgrade handshake failed");
                    }
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => {
                    debug!(request_id = %req_id_cancel, "closing upgrade tunnel on shutdown");
                }
                _ = tunnel => {}
            }
        };

        if let Some(t) = tracker {
            t.spawn(tunnel_fut);
        } else {
            tokio::spawn(tunnel_fut);
        }

        let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
        if let Some(h) = builder.headers_mut() {
            copy_response_headers(&up_headers, h, true);
        }
        builder.body(empty_body()).unwrap()
    }

    fn apply_security_headers(&self, resp: &mut Response<BoxBody>, ctx: &EdgeCtx) {
        if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            return;
        }
        let headers = resp.headers_mut();
        if let Ok(v) = HeaderValue::from_str(&ctx.request_id) {
            headers.insert(HeaderName::from_static("x-request-id"), v);
        }
        headers.insert(
            HeaderName::from_static("x-edge-cache"),
            HeaderValue::from_static(ctx.cache_status.as_header_value()),
        );
        if !headers.contains_key(header::X_CONTENT_TYPE_OPTIONS) {
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
        }
        if ctx.is_tls
            && self.hsts_max_age_secs > 0
            && !headers.contains_key(header::STRICT_TRANSPORT_SECURITY)
        {
            if let Ok(hsts) = HeaderValue::from_str(&format!("max-age={}", self.hsts_max_age_secs))
            {
                headers.insert(header::STRICT_TRANSPORT_SECURITY, hsts);
            }
        }
    }

    async fn finish(&self, ctx: &EdgeCtx, status: StatusCode) {
        for filter in &self.extra_filters {
            filter.on_complete(status, ctx).await;
        }
        let elapsed_ms = ctx.started_at.elapsed().as_millis() as u64;
        info!(
            request_id = %ctx.request_id,
            method = %ctx.method,
            path = %redact_edge_log(&ctx.path),
            route = %ctx.route_name,
            status = status.as_u16(),
            cache = ctx.cache_status.as_header_value(),
            unbuffered = ctx.unbuffered,
            elapsed_ms,
            cap_subject = ctx.cap_subject.as_deref().unwrap_or(""),
            "edge request"
        );
    }
}

fn is_trusted_proxy_peer(peer_ip: IpAddr, trusted_cidrs: &[IpCidr]) -> bool {
    let canonical = canonicalize_ip(peer_ip);
    canonical.is_loopback() || trusted_cidrs.iter().any(|cidr| cidr.contains(canonical))
}

fn resolve_effective_client_context(
    peer_ip: IpAddr,
    is_tls: bool,
    headers: &HeaderMap,
    trusted_downstream_proxies: usize,
    trusted_proxy_cidrs: &[IpCidr],
) -> (IpAddr, bool) {
    let canonical_peer = canonicalize_ip(peer_ip);
    if trusted_downstream_proxies == 0
        || !is_trusted_proxy_peer(canonical_peer, trusted_proxy_cidrs)
    {
        return (canonical_peer, is_tls);
    }

    let xff: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let effective_ip = if xff.is_empty() {
        canonical_peer
    } else {
        parse_xff_right_to_left(xff, trusted_downstream_proxies).unwrap_or(canonical_peer)
    };

    let effective_is_tls = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .and_then(|proto| {
            if proto.eq_ignore_ascii_case("https") {
                Some(true)
            } else if proto.eq_ignore_ascii_case("http") {
                Some(false)
            } else {
                None
            }
        })
        .unwrap_or(is_tls);

    (effective_ip, effective_is_tls)
}

fn is_upgrade_request(method: &Method, headers: &HeaderMap) -> bool {
    if method != Method::GET {
        return false;
    }
    let has_upgrade_conn = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
        });
    let has_websocket_upgrade = headers
        .get_all(header::UPGRADE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("websocket"))
        });
    has_upgrade_conn && has_websocket_upgrade
}

fn build_canonical_uri(canonical_path: &str, query: Option<&str>) -> std::result::Result<Uri, ()> {
    let pq = match query.filter(|q| !q.is_empty()) {
        Some(q) => format!("{canonical_path}?{q}"),
        None => canonical_path.to_string(),
    };
    pq.parse::<Uri>().map_err(|_| ())
}

fn build_upstream_uri(base: &url::Url, path_and_query: &str) -> std::result::Result<Uri, String> {
    let scheme = base.scheme();
    let authority = url_authority(base).ok_or_else(|| "upstream URL missing host".to_string())?;
    let pq = if path_and_query.starts_with('/') {
        path_and_query.to_string()
    } else {
        format!("/{path_and_query}")
    };
    format!("{scheme}://{authority}{pq}")
        .parse::<Uri>()
        .map_err(|e| format!("failed to construct upstream URI: {e}"))
}

fn url_authority(base: &url::Url) -> Option<String> {
    let host = base.host_str()?;
    match base.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_string()),
    }
}

fn connection_nominated_headers(src: &HeaderMap) -> Vec<String> {
    let mut nominated = Vec::new();
    for val in src.get_all(header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                let lower = token.trim().to_ascii_lowercase();
                if !lower.is_empty() {
                    nominated.push(lower);
                }
            }
        }
    }
    nominated
}

fn copy_request_headers(src: &HeaderMap, dst: &mut HeaderMap, preserve_upgrade: bool) {
    let nominated = connection_nominated_headers(src);
    for (name, value) in src.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if SPOOFABLE_PROXY_HEADERS.contains(&lower.as_str()) || lower == "host" || lower == "expect"
        {
            continue;
        }
        let is_hop =
            HOP_BY_HOP_HEADERS.contains(&lower.as_str()) || nominated.iter().any(|n| n == &lower);
        if is_hop {
            if preserve_upgrade && lower == "upgrade" {
                dst.append(name.clone(), value.clone());
            }
            continue;
        }
        dst.append(name.clone(), value.clone());
    }
    if preserve_upgrade {
        dst.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
}

fn copy_response_headers(src: &HeaderMap, dst: &mut HeaderMap, preserve_upgrade: bool) {
    let nominated = connection_nominated_headers(src);
    for (name, value) in src.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        let is_hop =
            HOP_BY_HOP_HEADERS.contains(&lower.as_str()) || nominated.iter().any(|n| n == &lower);
        if is_hop {
            if preserve_upgrade && lower == "upgrade" {
                dst.append(name.clone(), value.clone());
            }
            continue;
        }
        dst.append(name.clone(), value.clone());
    }
    if preserve_upgrade {
        dst.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
}

fn copy_not_modified_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    const KEEP_304: &[HeaderName] = &[
        header::ETAG,
        header::CACHE_CONTROL,
        header::VARY,
        header::LAST_MODIFIED,
    ];
    for name in KEEP_304 {
        for val in src.get_all(name) {
            dst.append(name.clone(), val.clone());
        }
    }
    for (name, val) in src.iter() {
        if name
            .as_str()
            .to_ascii_lowercase()
            .starts_with("access-control-allow-")
        {
            dst.append(name.clone(), val.clone());
        }
    }
}

fn build_cached_response(
    method: &Method,
    req_headers: &HeaderMap,
    hit: &CachedResponse,
) -> Response<BoxBody> {
    let age_secs = hit.inserted_at.elapsed().as_secs();
    let is_not_modified = hit
        .headers
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|etag| etag_matches_if_none_match(etag, req_headers));

    if is_not_modified {
        let mut builder = Response::builder().status(StatusCode::NOT_MODIFIED);
        if let Some(h) = builder.headers_mut() {
            copy_not_modified_headers(&hit.headers, h);
            if let Ok(age_val) = HeaderValue::from_str(&age_secs.to_string()) {
                h.insert(header::AGE, age_val);
            }
        }
        builder.body(empty_body()).unwrap()
    } else {
        let mut builder = Response::builder().status(hit.status);
        if let Some(h) = builder.headers_mut() {
            h.extend(hit.headers.iter().map(|(k, v)| (k.clone(), v.clone())));
            if let Ok(age_val) = HeaderValue::from_str(&age_secs.to_string()) {
                h.insert(header::AGE, age_val);
            }
        }
        let body = if *method == Method::HEAD {
            empty_body()
        } else {
            full_body(hit.body.clone())
        };
        builder.body(body).unwrap()
    }
}

fn build_downstream_response(
    status: StatusCode,
    src_headers: &HeaderMap,
    body: BoxBody,
) -> Response<BoxBody> {
    let mut builder = Response::builder().status(status);
    if let Some(h) = builder.headers_mut() {
        copy_response_headers(src_headers, h, false);
    }
    builder.body(body).unwrap()
}

fn inject_forwarding_headers(
    dst: &mut HeaderMap,
    client_ip: IpAddr,
    is_tls: bool,
    original_host: &str,
    preserve_host: bool,
    upstream_base: &url::Url,
    request_id: &str,
) {
    if preserve_host {
        if !original_host.is_empty() {
            if let Ok(v) = HeaderValue::from_str(original_host) {
                dst.insert(header::HOST, v);
            }
        }
    } else if let Some(authority) = url_authority(upstream_base) {
        if let Ok(v) = HeaderValue::from_str(&authority) {
            dst.insert(header::HOST, v);
        }
    }
    if !original_host.is_empty() {
        if let Ok(v) = HeaderValue::from_str(original_host) {
            dst.insert(HeaderName::from_static("x-forwarded-host"), v);
        }
    }
    if let Ok(v) = HeaderValue::from_str(&client_ip.to_string()) {
        dst.insert(HeaderName::from_static("x-forwarded-for"), v);
    }
    dst.insert(
        HeaderName::from_static("x-forwarded-proto"),
        HeaderValue::from_static(if is_tls { "https" } else { "http" }),
    );
    if let Ok(v) = HeaderValue::from_str(request_id) {
        dst.insert(HeaderName::from_static("x-request-id"), v);
    }
}

pub fn json_error_response(status: StatusCode, code: &str, message: &str) -> Response<BoxBody> {
    let body = json!({
        "ok": false,
        "error": message,
        "code": code,
        "service": "monarr-edge",
    });
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(full_body(Bytes::from(body.to_string())))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hop_by_hop_stripping_honors_connection_nominated_and_upgrade_rules() {
        let mut src = HeaderMap::new();
        src.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, x-custom-hop, upgrade"),
        );
        src.insert(
            HeaderName::from_static("x-custom-hop"),
            HeaderValue::from_static("secret"),
        );
        src.insert(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_static("Basic abc"),
        );
        src.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        src.insert(
            HeaderName::from_static("x-safe"),
            HeaderValue::from_static("keep-me"),
        );

        let mut normal = HeaderMap::new();
        copy_request_headers(&src, &mut normal, false);
        assert!(!normal.contains_key("x-custom-hop"));
        assert!(!normal.contains_key(header::PROXY_AUTHORIZATION));
        assert!(!normal.contains_key(header::CONNECTION));
        assert!(!normal.contains_key(header::UPGRADE));
        assert_eq!(normal.get("x-safe").unwrap(), "keep-me");

        let mut ws = HeaderMap::new();
        copy_request_headers(&src, &mut ws, true);
        assert!(!ws.contains_key("x-custom-hop"));
        assert!(!ws.contains_key(header::PROXY_AUTHORIZATION));
        assert_eq!(ws.get(header::CONNECTION).unwrap(), "upgrade");
        assert_eq!(ws.get(header::UPGRADE).unwrap(), "websocket");
        assert_eq!(ws.get("x-safe").unwrap(), "keep-me");
    }

    #[test]
    fn upgrade_detection_requires_get_and_websocket() {
        let mut ws_headers = HeaderMap::new();
        ws_headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        ws_headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        assert!(is_upgrade_request(&Method::GET, &ws_headers));
        assert!(!is_upgrade_request(&Method::POST, &ws_headers));

        let mut h2c_headers = HeaderMap::new();
        h2c_headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        h2c_headers.insert(header::UPGRADE, HeaderValue::from_static("h2c"));
        assert!(!is_upgrade_request(&Method::GET, &h2c_headers));
    }

    #[test]
    fn trusted_proxy_cidr_and_xff_proto_resolution() {
        let cidrs = vec![IpCidr::parse("10.0.0.0/8").unwrap()];
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.7"));
        h.insert("x-forwarded-proto", HeaderValue::from_static("https"));

        // Untrusted public peer cannot spoof XFF or XFP.
        let (ip, tls) =
            resolve_effective_client_context("203.0.113.5".parse().unwrap(), false, &h, 1, &cidrs);
        assert_eq!(ip, "203.0.113.5".parse::<IpAddr>().unwrap());
        assert!(!tls);

        // Trusted CIDR peer honors XFF and valid XFP.
        let (ip2, tls2) =
            resolve_effective_client_context("10.1.2.3".parse().unwrap(), false, &h, 1, &cidrs);
        assert_eq!(ip2, "198.51.100.7".parse::<IpAddr>().unwrap());
        assert!(tls2);

        // Loopback peer (even IPv4-mapped IPv6) is always trusted when hops > 0.
        let (ip3, tls3) = resolve_effective_client_context(
            "::ffff:127.0.0.1".parse().unwrap(),
            false,
            &h,
            1,
            &[],
        );
        assert_eq!(ip3, "198.51.100.7".parse::<IpAddr>().unwrap());
        assert!(tls3);
    }

    struct ChannelTestBody(tokio::sync::mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>);

    impl http_body::Body for ChannelTestBody {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<http_body::Frame<Self::Data>, Self::Error>>> {
            match self.0.poll_recv(cx) {
                Poll::Ready(Some(Ok(b))) => Poll::Ready(Some(Ok(http_body::Frame::data(b)))),
                Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    #[tokio::test]
    async fn idle_timeout_body_resets_on_progress_and_fails_on_stall() {
        // Active stream sending frames every 40ms succeeds with a 120ms idle timeout.
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            for chunk in [b"one-".as_slice(), b"two-".as_slice(), b"three".as_slice()] {
                tokio::time::sleep(Duration::from_millis(40)).await;
                let _ = tx.send(Ok(Bytes::copy_from_slice(chunk))).await;
            }
        });
        let collected = IdleTimeoutBody::new(ChannelTestBody(rx), Duration::from_millis(120))
            .collect()
            .await
            .expect("active stream must not time out");
        assert_eq!(&collected.to_bytes()[..], b"one-two-three");

        // Stalled stream fails cleanly after 100ms idle timeout.
        let (tx_stall, rx_stall) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let _ = tx_stall.send(Ok(Bytes::from_static(b"partial"))).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(tx_stall);
        });
        let err = IdleTimeoutBody::new(ChannelTestBody(rx_stall), Duration::from_millis(100))
            .collect()
            .await
            .expect_err("stalled stream must time out");
        assert!(err.to_string().contains("timed out"));
    }
}
