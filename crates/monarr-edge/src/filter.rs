use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::{combinators::BoxBody as HttpBoxBody, BodyExt, Full};
use std::net::IpAddr;
use std::time::Instant;

/// Boxed error type for streaming HTTP bodies.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Type-erased HTTP body used throughout `monarr-edge` for both buffered and streaming payloads.
pub type BoxBody = HttpBoxBody<Bytes, BoxError>;

/// Build a `BoxBody` from static/owned bytes with no extra allocation or buffering overhead.
pub fn full_body(bytes: impl Into<Bytes>) -> BoxBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

/// Build an empty `BoxBody`.
pub fn empty_body() -> BoxBody {
    full_body(Bytes::new())
}

/// Cache disposition recorded on `EdgeCtx` and emitted via `X-Edge-Cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStatus {
    Hit,
    Miss,
    Bypass,
}

impl CacheStatus {
    pub const fn as_header_value(self) -> &'static str {
        match self {
            Self::Hit => "HIT",
            Self::Miss => "MISS",
            Self::Bypass => "BYPASS",
        }
    }
}

/// Per-request context passed through each phase of the `EdgeFilter` pipeline.
#[derive(Debug, Clone)]
pub struct EdgeCtx {
    pub request_id: String,
    pub client_ip: IpAddr,
    pub is_tls: bool,
    pub host: String,
    pub method: Method,
    pub path: String,
    pub route_name: String,
    pub unbuffered: bool,
    pub cache_status: CacheStatus,
    pub cap_subject: Option<String>,
    pub cap_token_id: Option<String>,
    pub started_at: Instant,
}

impl EdgeCtx {
    pub fn new(
        request_id: String,
        client_ip: IpAddr,
        is_tls: bool,
        host: String,
        method: Method,
        path: String,
    ) -> Self {
        Self {
            request_id,
            client_ip,
            is_tls,
            host,
            method,
            path,
            route_name: "primary".to_string(),
            unbuffered: false,
            cache_status: CacheStatus::Bypass,
            cap_subject: None,
            cap_token_id: None,
            started_at: Instant::now(),
        }
    }
}

/// Control decision returned by `EdgeFilter` hooks.
pub enum FilterAction {
    Continue,
    Respond(Response<BoxBody>),
}

/// Pingora-inspired phase filter trait for `monarr-edge`.
#[async_trait]
pub trait EdgeFilter: Send + Sync {
    /// Runs before upstream selection, cache lookup, or forwarding.
    async fn early_request_filter(
        &self,
        _uri: &Uri,
        _headers: &mut HeaderMap,
        _ctx: &mut EdgeCtx,
    ) -> FilterAction {
        FilterAction::Continue
    }

    /// Runs after route selection and before transmitting headers to upstream.
    async fn upstream_request_filter(&self, _req: &mut Request<BoxBody>, _ctx: &mut EdgeCtx) {}

    /// Runs after upstream response headers arrive and before sending to downstream.
    async fn upstream_response_filter(&self, _resp: &mut Response<BoxBody>, _ctx: &mut EdgeCtx) {}

    /// Runs once the request finishes (or is short-circuited) for structured logging/metrics.
    async fn on_complete(&self, _status: StatusCode, _ctx: &EdgeCtx) {}
}
