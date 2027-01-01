use crate::error::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use url::Url;

fn default_max_entries() -> usize {
    4096
}

fn default_true() -> bool {
    true
}

fn default_body_idle_timeout_secs() -> u64 {
    60
}

/// Default Let's Encrypt production ACME v2 directory URL.
pub const DEFAULT_ACME_DIRECTORY_URL: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// Pure-Rust ACME v2 (RFC 8555) automatic HTTPS provisioning and renewal settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeAcmeConfig {
    /// Enable automatic certificate issuance and renewal via ACME HTTP-01.
    pub enabled: bool,
    /// DNS domain names to include in the certificate (no wildcards or IP literals).
    pub domains: Vec<String>,
    /// Optional ACME account contact email addresses (e.g. `admin@example.com`).
    pub contact_emails: Vec<String>,
    /// ACME v2 directory URL (defaults to Let's Encrypt production).
    pub directory_url: String,
    /// When true, use Let's Encrypt staging directory instead of production when `directory_url` is default.
    pub staging: bool,
    /// Directory where `account.json`, `cert.pem`, and `key.pem` are persisted (`0700`/`0600` on Unix).
    pub cache_dir: PathBuf,
    /// Renew certificates when fewer than this many days remain before expiry.
    pub renew_before_days: u32,
    /// Explicit acknowledgement of the ACME CA's Terms of Service (required when `enabled = true`).
    pub agree_tos: bool,
}

impl Default for EdgeAcmeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            domains: Vec::new(),
            contact_emails: Vec::new(),
            directory_url: DEFAULT_ACME_DIRECTORY_URL.to_string(),
            staging: false,
            cache_dir: PathBuf::from("./monarr-edge-acme"),
            renew_before_days: 30,
            agree_tos: false,
        }
    }
}

/// Authorization mode applied by `monarr-edge` to an incoming HTTP route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeAuthMode {
    /// No edge authentication gate (used for `/livez`, `/readyz`, public assets).
    Public,
    /// Pass browser/session/API auth straight to upstream; validate `cap1.*` early if enabled
    /// and always reject cross-plane `scap1.*`/`svch1.*` tokens.
    #[default]
    Passthrough,
    /// Require a valid CAPMail `cap1.*` capability token signed by a trusted issuer pubkey
    /// and matching the route's required HTTP scope (if configured).
    RequireCap1,
}

/// Per-path-prefix CAPMail authentication rule evaluated at `monarr-edge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeAuthRule {
    pub path_prefix: String,
    pub mode: EdgeAuthMode,
    #[serde(default)]
    pub required_scope: Option<String>,
}

/// TLS termination and hot-reload configuration for `monarr-edge`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeTlsConfig {
    /// Path to PEM certificate chain file. Must be paired with `key_path`.
    pub cert_path: Option<PathBuf>,
    /// Path to PEM private key file. Must be paired with `cert_path`.
    pub key_path: Option<PathBuf>,
    /// Interval (seconds) between certificate file change checks for zero-downtime reload.
    pub reload_interval_secs: u64,
    /// `Strict-Transport-Security` max-age in seconds (0 disables HSTS header).
    pub hsts_max_age_secs: u64,
    /// Optional automatic HTTPS via ACME v2 HTTP-01 (mutually exclusive with manual PEM files).
    #[serde(default)]
    pub acme: EdgeAcmeConfig,
}

impl Default for EdgeTlsConfig {
    fn default() -> Self {
        Self {
            cert_path: None,
            key_path: None,
            reload_interval_secs: 30,
            hsts_max_age_secs: 31_536_000,
            acme: EdgeAcmeConfig::default(),
        }
    }
}

/// Active upstream `/readyz` health probing and drain-aware maintenance settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeHealthConfig {
    pub readyz_path: String,
    pub poll_interval_secs: u64,
    pub probe_timeout_ms: u64,
    pub unhealthy_threshold: u32,
    pub maintenance_retry_after_secs: u64,
}

impl Default for EdgeHealthConfig {
    fn default() -> Self {
        Self {
            readyz_path: "/readyz".to_string(),
            poll_interval_secs: 2,
            probe_timeout_ms: 1500,
            unhealthy_threshold: 2,
            maintenance_retry_after_secs: 5,
        }
    }
}

/// Bounded in-memory LRU edge cache settings (restricted to safe public/immutable routes).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeCacheConfig {
    pub enabled: bool,
    pub max_bytes: usize,
    pub max_entry_bytes: usize,
    /// Maximum number of cached entries (bounds metadata memory even for tiny/empty bodies).
    #[serde(default = "default_max_entries")]
    pub max_entries: usize,
    pub default_ttl_secs: u64,
    pub max_ttl_secs: u64,
    /// Explicit opt-in to buffer and cache known-length HLS segments; `false` keeps `/media/hls/*` unbuffered.
    pub cache_hls_segments: bool,
}

impl Default for EdgeCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: 64 * 1024 * 1024,
            max_entry_bytes: 8 * 1024 * 1024,
            max_entries: default_max_entries(),
            default_ttl_secs: 60,
            max_ttl_secs: 3600,
            cache_hls_segments: false,
        }
    }
}

/// Per-IP token-bucket rate limiter settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeRateLimitConfig {
    pub enabled: bool,
    pub requests_per_sec: u32,
    pub burst: u32,
    pub max_tracked_ips: usize,
}

impl Default for EdgeRateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            requests_per_sec: 120,
            burst: 240,
            max_tracked_ips: 16_384,
        }
    }
}

/// Timeout and graceful shutdown settings for `monarr-edge`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeTimeoutsConfig {
    pub connect_timeout_secs: u64,
    pub response_header_timeout_secs: u64,
    pub idle_keepalive_secs: u64,
    pub shutdown_grace_secs: u64,
    /// Maximum idle gap between streaming request or response body frames (seconds).
    #[serde(default = "default_body_idle_timeout_secs")]
    pub body_idle_timeout_secs: u64,
}

impl Default for EdgeTimeoutsConfig {
    fn default() -> Self {
        Self {
            connect_timeout_secs: 5,
            response_header_timeout_secs: 30,
            idle_keepalive_secs: 60,
            shutdown_grace_secs: 15,
            body_idle_timeout_secs: default_body_idle_timeout_secs(),
        }
    }
}

/// Offline Ed25519 CAPMail `cap1.*` capability authentication at `monarr-edge`.
///
/// Only **public** verifying keys are accepted here; signing private keys never reside on the edge.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeCapmailAuthConfig {
    pub enabled: bool,
    /// Base64-encoded (standard or URL-safe unpadded) raw 32-byte Ed25519 public verifying keys.
    pub trusted_issuer_pubkeys: Vec<String>,
    /// Optional issuer domain allowlist matched case-insensitively against `claims.issuer_domain`.
    pub trusted_issuer_domains: Vec<String>,
    /// Optional newline-delimited list of revoked `token_id` / `parent_token_id` entries.
    /// Fails closed if configured and unreadable.
    pub revocation_file: Option<PathBuf>,
    pub revocation_reload_secs: u64,
    /// When true, inject `x-monarr-cap-subject` and `x-monarr-cap-token-id` after verification.
    pub forward_identity_headers: bool,
    /// When true (default), strip raw `Authorization: Bearer cap1.*` before forwarding to non-primary upstreams.
    #[serde(default = "default_true")]
    pub strip_token_upstream: bool,
    pub default_mode: EdgeAuthMode,
    pub route_rules: Vec<EdgeAuthRule>,
}

impl Default for EdgeCapmailAuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            trusted_issuer_pubkeys: Vec::new(),
            trusted_issuer_domains: Vec::new(),
            revocation_file: None,
            revocation_reload_secs: 15,
            forward_identity_headers: false,
            strip_token_upstream: true,
            default_mode: EdgeAuthMode::Passthrough,
            route_rules: Vec::new(),
        }
    }
}

/// Additional named upstream route served by `monarr-edge` alongside primary Monarr.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeUpstreamRoute {
    pub name: String,
    pub path_prefix: String,
    #[serde(default)]
    pub host: Option<String>,
    pub target_url: String,
    #[serde(default)]
    pub strip_prefix: bool,
    /// When true, forward the downstream `Host` header; when false (default), set `Host` to `target_url`'s authority.
    #[serde(default)]
    pub preserve_host: bool,
    #[serde(default)]
    pub health_path: Option<String>,
    #[serde(default)]
    pub unbuffered: bool,
    #[serde(default)]
    pub auth_mode: Option<EdgeAuthMode>,
    #[serde(default)]
    pub required_cap1_scope: Option<String>,
}

/// Top-level `[edge]` configuration for the optional `monarr edge` gateway subcommand.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeConfig {
    pub bind_addr: String,
    /// Optional plain-HTTP listener issuing `308 Permanent Redirect` to HTTPS (only valid with TLS).
    pub http_redirect_bind: Option<String>,
    pub upstream_url: String,
    /// Additional allowed HTTP `Host` entries beyond loopback, private/local IPs, and `.local`.
    pub allowed_hosts: Vec<String>,
    /// Number of trusted downstream reverse proxies in front of `monarr-edge` (0 = ignore incoming XFF).
    pub trusted_downstream_proxies: usize,
    /// IP addresses or CIDR ranges (`ip/prefix`) allowed to supply `X-Forwarded-For`/`X-Forwarded-Proto`
    /// when `trusted_downstream_proxies > 0`. Empty = trust only loopback peer IPs.
    #[serde(default)]
    pub trusted_proxy_cidrs: Vec<String>,
    pub tls: EdgeTlsConfig,
    pub health: EdgeHealthConfig,
    pub cache: EdgeCacheConfig,
    pub rate_limit: EdgeRateLimitConfig,
    pub timeouts: EdgeTimeoutsConfig,
    pub capmail_auth: EdgeCapmailAuthConfig,
    pub upstreams: Vec<EdgeUpstreamRoute>,
}

impl Default for EdgeConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8080".to_string(),
            http_redirect_bind: None,
            upstream_url: "http://127.0.0.1:8787".to_string(),
            allowed_hosts: Vec::new(),
            trusted_downstream_proxies: 0,
            trusted_proxy_cidrs: Vec::new(),
            tls: EdgeTlsConfig::default(),
            health: EdgeHealthConfig::default(),
            cache: EdgeCacheConfig::default(),
            rate_limit: EdgeRateLimitConfig::default(),
            timeouts: EdgeTimeoutsConfig::default(),
            capmail_auth: EdgeCapmailAuthConfig::default(),
            upstreams: Vec::new(),
        }
    }
}

fn validate_http_url(label: &str, raw: &str) -> Result<Url> {
    let parsed = Url::parse(raw.trim())
        .map_err(|e| MonarrError::Config(format!("invalid [edge] {label} URL '{raw}': {e}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(MonarrError::Config(format!(
                "invalid [edge] {label} URL scheme '{other}'; expected http or https"
            )));
        }
    }
    if parsed.host_str().is_none() {
        return Err(MonarrError::Config(format!(
            "invalid [edge] {label} URL '{raw}': missing host"
        )));
    }
    Ok(parsed)
}

fn validate_ip_or_cidr(raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config(
            "[edge].trusted_proxy_cidrs must not contain blank entries".to_string(),
        ));
    }
    if let Some((ip_part, prefix_part)) = trimmed.split_once('/') {
        let ip: IpAddr = ip_part.parse().map_err(|e| {
            MonarrError::Config(format!(
                "invalid [edge].trusted_proxy_cidrs entry '{raw}': {e}"
            ))
        })?;
        if prefix_part.is_empty() || !prefix_part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(MonarrError::Config(format!(
                "invalid [edge].trusted_proxy_cidrs prefix in '{raw}'"
            )));
        }
        let prefix: u8 = prefix_part.parse().map_err(|_| {
            MonarrError::Config(format!(
                "invalid [edge].trusted_proxy_cidrs prefix in '{raw}'"
            ))
        })?;
        let max_prefix = match ip {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if prefix > max_prefix {
            return Err(MonarrError::Config(format!(
                "invalid [edge].trusted_proxy_cidrs prefix /{prefix} in '{raw}' (max /{max_prefix})"
            )));
        }
    } else {
        trimmed.parse::<IpAddr>().map_err(|e| {
            MonarrError::Config(format!(
                "invalid [edge].trusted_proxy_cidrs entry '{raw}': {e}"
            ))
        })?;
    }
    Ok(())
}

fn validate_acme_domain(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > 253 {
        return Err(MonarrError::Config(format!(
            "invalid [edge.tls.acme].domains entry '{raw}': must be 1..=253 characters"
        )));
    }
    if raw
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '*' | '/' | '?' | '\\' | ':'))
    {
        return Err(MonarrError::Config(format!(
            "invalid [edge.tls.acme].domains entry '{raw}': wildcards, paths, colons, and whitespace are not permitted"
        )));
    }
    if raw.parse::<IpAddr>().is_ok() {
        return Err(MonarrError::Config(format!(
            "invalid [edge.tls.acme].domains entry '{raw}': IP literals are not permitted"
        )));
    }
    for label in raw.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(MonarrError::Config(format!(
                "invalid [edge.tls.acme].domains entry '{raw}': invalid DNS label"
            )));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(MonarrError::Config(format!(
                "invalid [edge.tls.acme].domains entry '{raw}': DNS label cannot start or end with '-'"
            )));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(MonarrError::Config(format!(
                "invalid [edge.tls.acme].domains entry '{raw}': DNS label contains invalid characters"
            )));
        }
    }
    Ok(())
}

fn validate_acme_directory_url(raw: &str) -> Result<()> {
    let parsed = Url::parse(raw.trim()).map_err(|e| {
        MonarrError::Config(format!(
            "invalid [edge.tls.acme].directory_url '{raw}': {e}"
        ))
    })?;
    if parsed.host().is_none() {
        return Err(MonarrError::Config(format!(
            "invalid [edge.tls.acme].directory_url '{raw}': missing host"
        )));
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let is_loopback = match parsed.host() {
                Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if is_loopback {
                Ok(())
            } else {
                Err(MonarrError::Config(format!(
                    "invalid [edge.tls.acme].directory_url '{raw}': http:// is only allowed for loopback hosts (127.0.0.1, localhost, ::1)"
                )))
            }
        }
        other => Err(MonarrError::Config(format!(
            "invalid [edge.tls.acme].directory_url scheme '{other}'; expected https (or http for loopback)"
        ))),
    }
}

impl EdgeConfig {
    /// Validate structural invariants for `[edge]` configuration.
    pub fn validate(&self) -> Result<()> {
        self.bind_addr.parse::<SocketAddr>().map_err(|e| {
            MonarrError::Config(format!(
                "invalid [edge].bind_addr '{}': {e}",
                self.bind_addr
            ))
        })?;

        if let Some(ref redir) = self.http_redirect_bind {
            redir.parse::<SocketAddr>().map_err(|e| {
                MonarrError::Config(format!("invalid [edge].http_redirect_bind '{redir}': {e}"))
            })?;
        }

        for cidr in &self.trusted_proxy_cidrs {
            validate_ip_or_cidr(cidr)?;
        }

        if self.tls.cert_path.is_some() != self.tls.key_path.is_some() {
            return Err(MonarrError::Config(
                "[edge.tls].cert_path and [edge.tls].key_path must both be set or both omitted"
                    .to_string(),
            ));
        }

        let manual_tls = self.tls.cert_path.is_some();
        if manual_tls && self.tls.acme.enabled {
            return Err(MonarrError::Config(
                "[edge.tls] cannot enable both manual cert_path/key_path and [edge.tls.acme]"
                    .to_string(),
            ));
        }

        if self.tls.acme.enabled {
            if !self.tls.acme.agree_tos {
                return Err(MonarrError::Config(
                    "[edge.tls.acme].agree_tos must be true when ACME is enabled".to_string(),
                ));
            }
            if self.tls.acme.domains.is_empty() {
                return Err(MonarrError::Config(
                    "[edge.tls.acme].domains must be non-empty when ACME is enabled".to_string(),
                ));
            }
            for domain in &self.tls.acme.domains {
                validate_acme_domain(domain)?;
            }
            if self.http_redirect_bind.is_none() {
                return Err(MonarrError::Config(
                    "[edge].http_redirect_bind is required when [edge.tls.acme].enabled = true (for HTTP-01 challenges)"
                        .to_string(),
                ));
            }
            validate_acme_directory_url(&self.tls.acme.directory_url)?;
            if self.tls.acme.cache_dir.as_os_str().is_empty() {
                return Err(MonarrError::Config(
                    "[edge.tls.acme].cache_dir must not be empty when ACME is enabled".to_string(),
                ));
            }
        }

        if self.http_redirect_bind.is_some() && !manual_tls && !self.tls.acme.enabled {
            return Err(MonarrError::Config(
                "[edge].http_redirect_bind requires [edge.tls].cert_path/key_path or [edge.tls.acme].enabled = true"
                    .to_string(),
            ));
        }

        if self.timeouts.body_idle_timeout_secs == 0 {
            return Err(MonarrError::Config(
                "[edge.timeouts].body_idle_timeout_secs must be > 0".to_string(),
            ));
        }

        validate_http_url("upstream_url", &self.upstream_url)?;

        if !self.health.readyz_path.starts_with('/') {
            return Err(MonarrError::Config(
                "[edge.health].readyz_path must start with '/'".to_string(),
            ));
        }

        let mut seen_upstream_names = HashSet::new();
        for upstream in &self.upstreams {
            let trimmed_name = upstream.name.trim();
            if trimmed_name.is_empty() {
                return Err(MonarrError::Config(
                    "[edge.upstreams] entry name must not be empty".to_string(),
                ));
            }
            if trimmed_name.eq_ignore_ascii_case("primary") {
                return Err(MonarrError::Config(
                    "[edge.upstreams] entry name 'primary' is reserved".to_string(),
                ));
            }
            if !seen_upstream_names.insert(trimmed_name.to_ascii_lowercase()) {
                return Err(MonarrError::Config(format!(
                    "[edge.upstreams] duplicate upstream name '{}'",
                    upstream.name
                )));
            }
            if !upstream.path_prefix.starts_with('/') {
                return Err(MonarrError::Config(format!(
                    "[edge.upstreams] '{}' path_prefix '{}' must start with '/'",
                    upstream.name, upstream.path_prefix
                )));
            }
            validate_http_url(
                &format!("upstreams.{}", upstream.name),
                &upstream.target_url,
            )?;
            if let Some(ref hp) = upstream.health_path {
                if !hp.starts_with('/') {
                    return Err(MonarrError::Config(format!(
                        "[edge.upstreams] '{}' health_path '{}' must start with '/'",
                        upstream.name, hp
                    )));
                }
            }
        }

        for rule in &self.capmail_auth.route_rules {
            if !rule.path_prefix.starts_with('/') {
                return Err(MonarrError::Config(format!(
                    "[edge.capmail_auth.route_rules] path_prefix '{}' must start with '/'",
                    rule.path_prefix
                )));
            }
        }

        if self.cache.enabled {
            if self.cache.max_entry_bytes > self.cache.max_bytes {
                return Err(MonarrError::Config(
                    "[edge.cache].max_entry_bytes must be <= [edge.cache].max_bytes".to_string(),
                ));
            }
            if self.cache.max_entries == 0 {
                return Err(MonarrError::Config(
                    "[edge.cache].max_entries must be > 0 when cache is enabled".to_string(),
                ));
            }
        }

        if self.rate_limit.enabled
            && (self.rate_limit.requests_per_sec == 0 || self.rate_limit.burst == 0)
        {
            return Err(MonarrError::Config(
                "[edge.rate_limit].requests_per_sec and burst must be > 0 when enabled".to_string(),
            ));
        }

        let requires_cap1 = self.capmail_auth.default_mode == EdgeAuthMode::RequireCap1
            || self
                .capmail_auth
                .route_rules
                .iter()
                .any(|r| r.mode == EdgeAuthMode::RequireCap1)
            || self
                .upstreams
                .iter()
                .any(|u| u.auth_mode == Some(EdgeAuthMode::RequireCap1));

        if self.capmail_auth.enabled && requires_cap1 {
            if self.capmail_auth.trusted_issuer_pubkeys.is_empty() {
                return Err(MonarrError::Config(
                    "[edge.capmail_auth].trusted_issuer_pubkeys must be non-empty when require_cap1 is configured"
                        .to_string(),
                ));
            }
        } else if requires_cap1 && !self.capmail_auth.enabled {
            return Err(MonarrError::Config(
                "[edge.capmail_auth].enabled must be true when any route uses require_cap1"
                    .to_string(),
            ));
        }

        for pk in &self.capmail_auth.trusted_issuer_pubkeys {
            if pk.trim().is_empty() {
                return Err(MonarrError::Config(
                    "[edge.capmail_auth].trusted_issuer_pubkeys must not contain blank entries"
                        .to_string(),
                ));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_upstream(name: &str, prefix: &str) -> EdgeUpstreamRoute {
        EdgeUpstreamRoute {
            name: name.to_string(),
            path_prefix: prefix.to_string(),
            host: None,
            target_url: "http://127.0.0.1:8081".to_string(),
            strip_prefix: false,
            preserve_host: false,
            health_path: None,
            unbuffered: false,
            auth_mode: None,
            required_cap1_scope: None,
        }
    }

    #[test]
    fn defaults_match_hardened_contract() {
        let cfg = EdgeConfig::default();
        assert!(cfg.trusted_proxy_cidrs.is_empty());
        assert_eq!(cfg.cache.max_entries, 4096);
        assert!(!cfg.cache.cache_hls_segments);
        assert!(cfg.capmail_auth.strip_token_upstream);
        assert!(!cfg.tls.acme.enabled);
        assert_eq!(cfg.tls.acme.renew_before_days, 30);
        assert_eq!(cfg.timeouts.body_idle_timeout_secs, 60);
        assert!(cfg.validate().is_ok());

        let route: EdgeUpstreamRoute = toml::from_str(
            r#"
            name = "qbit"
            path_prefix = "/qbit"
            target_url = "http://127.0.0.1:8081"
            "#,
        )
        .unwrap();
        assert!(!route.preserve_host);
    }

    #[test]
    fn validate_rejects_primary_and_duplicate_upstream_names() {
        let mut cfg = EdgeConfig::default();
        cfg.upstreams.push(sample_upstream("PRIMARY", "/p"));
        assert!(cfg.validate().is_err());

        let mut cfg = EdgeConfig::default();
        cfg.upstreams.push(sample_upstream("qbit", "/qbit"));
        cfg.upstreams.push(sample_upstream("QBit", "/qbit2"));
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validate_checks_cache_max_entries_when_enabled() {
        let mut cfg = EdgeConfig::default();
        cfg.cache.max_entries = 0;
        assert!(cfg.validate().is_err());

        cfg.cache.enabled = false;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_checks_trusted_proxy_cidrs() {
        let cfg = EdgeConfig {
            trusted_proxy_cidrs: vec![
                "127.0.0.1".to_string(),
                "10.0.0.0/8".to_string(),
                "172.16.0.1/32".to_string(),
                "::1".to_string(),
                "fd00::/8".to_string(),
                "::1/128".to_string(),
            ],
            ..EdgeConfig::default()
        };
        assert!(cfg.validate().is_ok());

        for bad in [
            "",
            "   ",
            "not-an-ip",
            "10.0.0.0/33",
            "fd00::/129",
            "10.0.0.0/",
            "10.0.0.0/+8",
            "10.0.0.0/8/16",
            "10.0.0.1 /24",
        ] {
            let bad_cfg = EdgeConfig {
                trusted_proxy_cidrs: vec![bad.to_string()],
                ..EdgeConfig::default()
            };
            assert!(
                bad_cfg.validate().is_err(),
                "expected invalid CIDR '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn validate_checks_acme_and_body_idle_timeout() {
        let mut cfg = EdgeConfig::default();
        cfg.timeouts.body_idle_timeout_secs = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = EdgeConfig {
            http_redirect_bind: Some("127.0.0.1:8088".to_string()),
            ..EdgeConfig::default()
        };
        cfg.tls.acme.enabled = true;
        cfg.tls.acme.agree_tos = true;
        cfg.tls.acme.domains = vec!["monarr.example.com".to_string()];
        assert!(cfg.validate().is_ok());

        // Mutual exclusion with manual PEM
        let mut both = cfg.clone();
        both.tls.cert_path = Some(PathBuf::from("/tmp/cert.pem"));
        both.tls.key_path = Some(PathBuf::from("/tmp/key.pem"));
        assert!(both.validate().is_err());

        // Missing agree_tos
        let mut no_tos = cfg.clone();
        no_tos.tls.acme.agree_tos = false;
        assert!(no_tos.validate().is_err());

        // Empty domains
        let mut no_domains = cfg.clone();
        no_domains.tls.acme.domains.clear();
        assert!(no_domains.validate().is_err());

        // Missing http_redirect_bind
        let mut no_redir = cfg.clone();
        no_redir.http_redirect_bind = None;
        assert!(no_redir.validate().is_err());

        // Invalid domains
        for bad_domain in [
            "",
            "*.example.com",
            "127.0.0.1",
            "::1",
            "example.com/path",
            "example.com?q=1",
            "example.com\\x",
            "bad domain.com",
            "-bad.example.com",
            "bad..example.com",
        ] {
            let mut bad = cfg.clone();
            bad.tls.acme.domains = vec![bad_domain.to_string()];
            assert!(
                bad.validate().is_err(),
                "expected invalid ACME domain '{bad_domain}' to fail"
            );
        }

        // Loopback http:// directory_url is allowed; non-loopback http:// is rejected
        for ok_url in [
            "https://acme-v02.api.letsencrypt.org/directory",
            "http://127.0.0.1:14000/dir",
            "http://localhost:14000/dir",
            "http://[::1]:14000/dir",
        ] {
            let mut ok = cfg.clone();
            ok.tls.acme.directory_url = ok_url.to_string();
            assert!(ok.validate().is_ok(), "expected '{ok_url}' to be allowed");
        }
        for bad_url in [
            "http://acme.example.com/dir",
            "ftp://acme.example.com/dir",
            "not-a-url",
        ] {
            let mut bad = cfg.clone();
            bad.tls.acme.directory_url = bad_url.to_string();
            assert!(bad.validate().is_err(), "expected '{bad_url}' to fail");
        }
    }
}
