#![forbid(unsafe_code)]

//! Pure-Rust HTTP/1.1 + HTTP/2 (`h2`) Monarr Edge Gateway (`monarr edge`).
//!
//! Combines Pingora-style phase filtering, Caddy-style hot-reloading PEM and optional
//! Let's Encrypt ACME HTTP-01 TLS termination, drain-aware `/readyz` maintenance pages,
//! zero-copy streaming with slow-body idle timeouts for `/media/hls/*` and `/livetv/*`,
//! WebSocket upgrade tunneling, bounded LRU edge caching with singleflight coalescing,
//! per-IP rate limiting, multi-upstream routing, and offline Ed25519 CAPMail `cap1.*`
//! authentication without adding any `openssl-sys` or C TLS dependencies.

pub mod acme;
pub mod cache;
pub mod capmail_auth;
pub mod error;
pub mod filter;
pub mod health;
pub mod proxy;
pub mod rate_limit;
pub mod router;
pub mod server;
pub mod tls;

pub use acme::{start_acme_tls, validate_acme_config, AcmeChallengeStore, AcmeManager};
pub use cache::{
    etag_matches_if_none_match, normalize_accept_encoding, CacheStats, EdgeCache, InflightAcquire,
    InflightGuard,
};
pub use capmail_auth::{
    redact_edge_log, validate_capmail_auth_config, CapmailEdgeAuthenticator, EdgeAuthRejection,
    HotReloadRevocationStore, VerifiedCapPrincipal, HEADER_CAP_SUBJECT, HEADER_CAP_TOKEN_ID,
};
pub use error::{EdgeError, Result};
pub use filter::{
    empty_body, full_body, BoxBody, BoxError, CacheStatus, EdgeCtx, EdgeFilter, FilterAction,
};
pub use health::{maintenance_response, HealthRegistry, UpstreamHealth};
pub use proxy::{build_upstream_client, json_error_response, EdgeProxy, IdleTimeoutBody};
pub use rate_limit::IpRateLimiter;
pub use router::{
    canonicalize_request_path, is_local_or_private_ip, normalize_host, path_matches_prefix,
    validate_and_normalize_host, EdgeRouter, ResolvedRoute,
};
pub use server::{
    check_edge_config, run_edge_server, start_edge_server, start_edge_server_with_filters,
    EdgeRunningHandle,
};
pub use tls::{build_tls_acceptor, validate_tls_files, HotReloadCertResolver};
