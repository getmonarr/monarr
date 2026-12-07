//! SSRF-safe outbound CAPMail v0.1 HTTPS bridge client.

use crate::keys::decode_ed25519_pubkey_b64;
use crate::wire::{
    evaluate_version_compatibility, mint_knock_pow, payload_blake3_hex,
    verify_key_rotation_statement, verify_receipt_for, CapMailErrorResponse, CapMailVersionPolicy,
    DeliveryReceipt, DeliveryRequest, DiscoveryDocument, FrontPorchKnockProof,
    KeyRotationStatement, SemanticCard, SignedCapabilityToken, VersionCompatibility,
    VersionMismatchResponse, DEFAULT_MUDDLE_VERSION, MIN_SUPPORTED_MUDDLE_VERSION,
};
use crate::{
    CAPMAIL_PROTOCOL_EPOCH, HEADER_CAPMAIL_EPOCH, HEADER_MUDDLE_VERSION, MAX_OUTBOUND_POW_BITS,
};
use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use url::{Host, Url};

/// Maximum discovery JSON document response size (`64 KiB`).
pub const MAX_DISCOVERY_BYTES: usize = 64 * 1024;

/// Maximum delivery / error response body size (`256 KiB`).
pub const MAX_DELIVER_BYTES: usize = 256 * 1024;

const HTTP_TIMEOUT: Duration = Duration::from_secs(6);
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_IDENTITY_LEN: usize = 254;

/// Structured, sanitized errors returned by [`CapMailBridgeClient`] and [`PublicOnlyDnsResolver`].
#[derive(Debug, thiserror::Error)]
pub enum CapMailClientError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    SsrfBlocked(String),
    #[error("{0}")]
    DnsFailed(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    KeyMismatch(String),
    #[error("{message}")]
    VersionMismatch {
        local: String,
        peer: String,
        local_is_behind: bool,
        message: String,
    },
    #[error("{message}")]
    CapabilityRevoked {
        peer: String,
        recipient: String,
        message: String,
    },
    #[error("{message}")]
    CapabilityExpired {
        peer: String,
        recipient: String,
        message: String,
    },
}

impl CapMailClientError {
    /// Return `true` for client-side validation, SSRF, or DNS failures.
    pub fn is_client_error(&self) -> bool {
        matches!(
            self,
            Self::InvalidInput(_) | Self::SsrfBlocked(_) | Self::DnsFailed(_)
        )
    }
}

/// Return `true` when `ip` is non-public or reserved (loopback, RFC1918, link-local / IMDS,
/// CGNAT, NAT64, 6to4, Teredo, documentation, multicast, unspecified, ULA, benchmarking,
/// reserved, or IPv4-mapped/compatible/translated equivalents).
pub fn is_restricted_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || v4.is_unspecified()
                // CGNAT 100.64.0.0/10
                || (oct[0] == 100 && (oct[1] & 0b1100_0000) == 64)
                // IETF protocol assignments 192.0.0.0/24
                || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0)
                // Benchmarking 198.18.0.0/15
                || (oct[0] == 198 && (oct[1] == 18 || oct[1] == 19))
                // "This network" 0.0.0.0/8
                || oct[0] == 0
                // Reserved 240.0.0.0/4
                || oct[0] >= 240
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7
                || (seg[0] & 0xfe00) == 0xfc00
                // Link-local fe80::/10
                || (seg[0] & 0xffc0) == 0xfe80
                // Deprecated site-local fec0::/10
                || (seg[0] & 0xffc0) == 0xfec0
                // Discard-only 100::/64 (RFC 6666)
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
                // Documentation 2001:db8::/32
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
                // IETF protocol assignments / Teredo 2001::/23
                || (seg[0] == 0x2001 && (seg[1] & 0xfe00) == 0)
                // 6to4 2002::/16
                || seg[0] == 0x2002
                // Well-known NAT64 prefix 64:ff9b::/96 (RFC 6052)
                || (seg[0] == 0x0064
                    && seg[1] == 0xff9b
                    && seg[2] == 0
                    && seg[3] == 0
                    && seg[4] == 0
                    && seg[5] == 0)
                // Local-use NAT64 prefix 64:ff9b:1::/48 (RFC 8215)
                || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
                // Deprecated IPv4-compatible IPv6 ::a.b.c.d
                || (seg[0] == 0
                    && seg[1] == 0
                    && seg[2] == 0
                    && seg[3] == 0
                    && seg[4] == 0
                    && seg[5] == 0)
                // IPv4-translated IPv6 ::ffff:0:a.b.c.d (RFC 2765)
                || (seg[0] == 0
                    && seg[1] == 0
                    && seg[2] == 0
                    && seg[3] == 0
                    && seg[4] == 0xffff
                    && seg[5] == 0)
        }
    }
}

/// Return `true` when `host` is a local/internal/special-use hostname that must be blocked.
pub fn is_restricted_hostname(raw_host: &str) -> bool {
    let host = raw_host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host.is_empty()
        || !host.contains('.')
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".arpa")
}

/// Connect-time `reqwest` DNS resolver using `tokio::net::lookup_host` and failing closed
/// on restricted IPs and local/internal hostnames to eliminate DNS-rebinding TOCTOU.
#[derive(Debug, Clone, Copy, Default)]
pub struct PublicOnlyDnsResolver;

impl PublicOnlyDnsResolver {
    /// Resolve `raw_host` using `tokio::net::lookup_host`, rejecting local hostnames and
    /// any resolved address matching [`is_restricted_ip`].
    pub async fn resolve_public_host(
        raw_host: &str,
    ) -> std::result::Result<Vec<SocketAddr>, CapMailClientError> {
        let host = raw_host
            .trim()
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if host.is_empty() {
            return Err(CapMailClientError::SsrfBlocked(
                "SSRF guard rejected empty host".into(),
            ));
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if is_restricted_ip(ip) {
                return Err(CapMailClientError::SsrfBlocked(format!(
                    "SSRF guard rejected restricted IP: {ip}"
                )));
            }
            return Ok(vec![SocketAddr::new(ip, 0)]);
        }
        if is_restricted_hostname(&host) {
            return Err(CapMailClientError::SsrfBlocked(format!(
                "SSRF guard rejected local host: {host}"
            )));
        }

        let lookup = tokio::time::timeout(
            DNS_LOOKUP_TIMEOUT,
            tokio::net::lookup_host((host.as_str(), 0)),
        )
        .await
        .map_err(|_| CapMailClientError::DnsFailed(format!("DNS lookup timed out for '{host}'")))?
        .map_err(|_| {
            CapMailClientError::DnsFailed(format!("DNS resolution failed for '{host}'"))
        })?;

        let mut verified = Vec::new();
        for addr in lookup {
            if is_restricted_ip(addr.ip()) {
                return Err(CapMailClientError::SsrfBlocked(format!(
                    "SSRF guard: '{host}' resolved to restricted IP {}",
                    addr.ip()
                )));
            }
            verified.push(SocketAddr::new(addr.ip(), 0));
        }
        if verified.is_empty() {
            return Err(CapMailClientError::DnsFailed(format!(
                "host '{host}' resolved to no IP addresses"
            )));
        }
        Ok(verified)
    }
}

impl Resolve for PublicOnlyDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = Self::resolve_public_host(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Configuration for [`CapMailBridgeClient`].
#[derive(Debug, Clone)]
pub struct CapMailBridgeConfig {
    /// Must remain `false` in production; tests over loopback `127.0.0.1` may enable it.
    pub allow_private_endpoints: bool,
    /// Outbound PoW ceiling (clamped to `<= MAX_OUTBOUND_POW_BITS`).
    pub max_outbound_pow_bits: u32,
    pub muddle_version: String,
    pub protocol_epoch: u32,
    pub min_supported_muddle_version: String,
    pub version_policy: CapMailVersionPolicy,
}

impl Default for CapMailBridgeConfig {
    fn default() -> Self {
        Self {
            allow_private_endpoints: false,
            max_outbound_pow_bits: 20,
            muddle_version: DEFAULT_MUDDLE_VERSION.to_string(),
            protocol_epoch: CAPMAIL_PROTOCOL_EPOCH,
            min_supported_muddle_version: MIN_SUPPORTED_MUDDLE_VERSION.to_string(),
            version_policy: CapMailVersionPolicy::EpochFloor,
        }
    }
}

/// Discovery metadata returned by [`CapMailBridgeClient::probe_peer`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredCapMailPeer {
    pub domain: String,
    pub base_url: String,
    pub deliver_endpoint: String,
    pub keypackages_endpoint: String,
    pub identity_pubkey_b64: String,
    #[serde(default)]
    pub muddle_version: String,
    #[serde(default)]
    pub protocol_epoch: u32,
    #[serde(default)]
    pub min_supported_muddle_version: String,
    #[serde(default)]
    pub renew_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_rotation: Option<KeyRotationStatement>,
    pub cold_knock_pow_bits: u32,
}

/// Pinned peer state consumed by [`CapMailBridgeClient::deliver_card`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinnedCapMailPeer {
    pub domain: String,
    pub base_url: String,
    pub deliver_endpoint: String,
    pub identity_pubkey_b64: String,
    pub cold_knock_pow_bits: u32,
    #[serde(default)]
    pub blocked: bool,
}

impl PinnedCapMailPeer {
    pub fn from_discovered(peer: &DiscoveredCapMailPeer) -> Self {
        Self {
            domain: peer.domain.clone(),
            base_url: peer.base_url.clone(),
            deliver_endpoint: peer.deliver_endpoint.clone(),
            identity_pubkey_b64: peer.identity_pubkey_b64.clone(),
            cold_knock_pow_bits: peer.cold_knock_pow_bits,
            blocked: false,
        }
    }

    /// Validate a newly discovered peer against this pin, accepting a key change ONLY if a
    /// valid dual-signed [`KeyRotationStatement`] chains from the currently pinned key.
    pub fn verify_or_rotate(
        &self,
        probed: &DiscoveredCapMailPeer,
    ) -> std::result::Result<Self, CapMailClientError> {
        if !probed.domain.eq_ignore_ascii_case(&self.domain) {
            return Err(CapMailClientError::KeyMismatch(format!(
                "discovered domain '{}' does not match pinned '{}'",
                probed.domain, self.domain
            )));
        }
        let pinned_pk = decode_ed25519_pubkey_b64(&self.identity_pubkey_b64).map_err(|e| {
            CapMailClientError::KeyMismatch(format!("invalid pinned peer key: {e}"))
        })?;
        let probed_pk = decode_ed25519_pubkey_b64(&probed.identity_pubkey_b64).map_err(|e| {
            CapMailClientError::KeyMismatch(format!("invalid probed peer key: {e}"))
        })?;

        if pinned_pk != probed_pk {
            let Some(ref rot) = probed.key_rotation else {
                return Err(CapMailClientError::KeyMismatch(format!(
                    "CAPMail peer key mismatch for pinned domain '{}' without KeyRotationStatement",
                    self.domain
                )));
            };
            let rot_new_pk = decode_ed25519_pubkey_b64(&rot.new_public_key).map_err(|e| {
                CapMailClientError::KeyMismatch(format!("invalid rotation new_public_key: {e}"))
            })?;
            if rot_new_pk != probed_pk {
                return Err(CapMailClientError::KeyMismatch(format!(
                    "key rotation new_public_key does not match discovered identity_public_key for '{}'",
                    self.domain
                )));
            }
            verify_key_rotation_statement(rot, &self.domain, &self.identity_pubkey_b64).map_err(
                |e| {
                    CapMailClientError::KeyMismatch(format!(
                        "key rotation verification failed: {e}"
                    ))
                },
            )?;
        }

        Ok(Self {
            domain: self.domain.clone(),
            base_url: probed.base_url.clone(),
            deliver_endpoint: probed.deliver_endpoint.clone(),
            identity_pubkey_b64: probed.identity_pubkey_b64.clone(),
            cold_knock_pow_bits: probed.cold_knock_pow_bits,
            blocked: self.blocked,
        })
    }
}

/// SSRF-safe outbound CAPMail HTTPS client.
#[derive(Debug, Clone)]
pub struct CapMailBridgeClient {
    http: reqwest::Client,
    cfg: CapMailBridgeConfig,
}

impl CapMailBridgeClient {
    pub fn new(mut cfg: CapMailBridgeConfig) -> Result<Self> {
        cfg.max_outbound_pow_bits = cfg.max_outbound_pow_bits.min(MAX_OUTBOUND_POW_BITS);
        let ua = format!("monarr-capmail/{}", cfg.muddle_version);
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .timeout(HTTP_TIMEOUT)
            .https_only(!cfg.allow_private_endpoints)
            .user_agent(ua);
        if !cfg.allow_private_endpoints {
            builder = builder.dns_resolver(Arc::new(PublicOnlyDnsResolver));
        }
        let http = builder.build().context("build CAPMail HTTPS client")?;
        Ok(Self { http, cfg })
    }

    pub fn production(max_outbound_pow_bits: u32) -> Result<Self> {
        Self::new(CapMailBridgeConfig {
            allow_private_endpoints: false,
            max_outbound_pow_bits: max_outbound_pow_bits.min(MAX_OUTBOUND_POW_BITS),
            ..Default::default()
        })
    }

    pub fn config(&self) -> &CapMailBridgeConfig {
        &self.cfg
    }

    /// Validate an outbound endpoint URL against scheme, credential, hostname, and SSRF rules.
    pub async fn validate_endpoint_url(
        &self,
        raw: &str,
    ) -> std::result::Result<Url, CapMailClientError> {
        let url = Url::parse(raw.trim())
            .map_err(|_| CapMailClientError::InvalidInput("invalid CAPMail endpoint URL".into()))?;
        let scheme = url.scheme();
        if self.cfg.allow_private_endpoints {
            if scheme != "https" && scheme != "http" {
                return Err(CapMailClientError::InvalidInput(format!(
                    "unsupported CAPMail URL scheme: {scheme}"
                )));
            }
            if url.host().is_none() {
                return Err(CapMailClientError::InvalidInput(
                    "CAPMail URL missing host".into(),
                ));
            }
            return Ok(url);
        }

        if scheme != "https" {
            return Err(CapMailClientError::SsrfBlocked(format!(
                "CAPMail federation requires https:// (got {scheme})"
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(CapMailClientError::InvalidInput(
                "CAPMail endpoint URL must not embed credentials".into(),
            ));
        }
        let host = url
            .host()
            .ok_or_else(|| CapMailClientError::InvalidInput("CAPMail URL missing host".into()))?;
        match host {
            Host::Ipv4(v4) => {
                let ip = IpAddr::V4(v4);
                if is_restricted_ip(ip) {
                    return Err(CapMailClientError::SsrfBlocked(format!(
                        "SSRF guard rejected restricted IP: {ip}"
                    )));
                }
                Ok(url)
            }
            Host::Ipv6(v6) => {
                let ip = IpAddr::V6(v6);
                if is_restricted_ip(ip) {
                    return Err(CapMailClientError::SsrfBlocked(format!(
                        "SSRF guard rejected restricted IP: {ip}"
                    )));
                }
                Ok(url)
            }
            Host::Domain(domain_host) => {
                let _ = PublicOnlyDnsResolver::resolve_public_host(domain_host).await?;
                Ok(url)
            }
        }
    }

    /// Probe a remote peer's `/.well-known/capmail.json` discovery document, validating SSRF
    /// rules, endpoint authority, protocol compatibility, Ed25519 key format, and (when
    /// `pinned_pubkey_b64` is supplied) either key equality or a dual-signed [`KeyRotationStatement`].
    pub async fn probe_peer(
        &self,
        domain: &str,
        explicit_base_url: Option<&str>,
        pinned_pubkey_b64: Option<&str>,
    ) -> std::result::Result<DiscoveredCapMailPeer, CapMailClientError> {
        let domain_lc = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        if !is_valid_dns_hostname(&domain_lc) {
            return Err(CapMailClientError::InvalidInput(format!(
                "invalid peer domain: {domain}"
            )));
        }
        let candidates: Vec<String> = if let Some(base) = explicit_base_url {
            vec![format!(
                "{}/.well-known/capmail.json",
                base.trim_end_matches('/')
            )]
        } else {
            vec![
                format!("https://{domain_lc}/.well-known/capmail.json"),
                format!("https://mail.{domain_lc}/.well-known/capmail.json"),
            ]
        };

        let mut last_err = CapMailClientError::DnsFailed(format!(
            "no CAPMail discovery endpoint found for '{domain_lc}'"
        ));
        for candidate in candidates {
            let url = match self.validate_endpoint_url(&candidate).await {
                Ok(u) => u,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            let mut resp = match self
                .http
                .get(url.clone())
                .header(HEADER_MUDDLE_VERSION, &self.cfg.muddle_version)
                .header(HEADER_CAPMAIL_EPOCH, self.cfg.protocol_epoch.to_string())
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => r,
                Ok(r) => {
                    last_err = CapMailClientError::Transport(format!(
                        "{candidate} returned HTTP {}",
                        r.status().as_u16()
                    ));
                    continue;
                }
                Err(e) => {
                    let msg = if e.is_timeout() {
                        format!("request to {candidate} timed out")
                    } else if e.is_connect() {
                        format!("connection to {candidate} failed")
                    } else {
                        format!("GET {candidate} failed")
                    };
                    last_err = CapMailClientError::Transport(msg);
                    continue;
                }
            };
            let header_ver = resp
                .headers()
                .get(HEADER_MUDDLE_VERSION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let header_epoch = resp
                .headers()
                .get(HEADER_CAPMAIL_EPOCH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u32>().ok());
            let bytes = read_bounded_response(&mut resp, MAX_DISCOVERY_BYTES)
                .await
                .map_err(|e| {
                    if e.contains("exceeds") {
                        CapMailClientError::Protocol(e)
                    } else {
                        CapMailClientError::Transport(format!(
                            "failed to read discovery response from {candidate}"
                        ))
                    }
                })?;
            let doc: DiscoveryDocument = serde_json::from_slice(&bytes).map_err(|_| {
                CapMailClientError::Protocol("invalid capmail.json discovery document".into())
            })?;
            if doc.protocol != "capmail" {
                return Err(CapMailClientError::Protocol(format!(
                    "unexpected discovery protocol: {}",
                    doc.protocol
                )));
            }
            if !doc.domain.trim().is_empty() && !doc.domain.trim().eq_ignore_ascii_case(&domain_lc)
            {
                return Err(CapMailClientError::Protocol(format!(
                    "discovery document domain '{}' does not match target '{domain_lc}'",
                    doc.domain
                )));
            }

            let base_url = url
                .as_str()
                .trim_end_matches("/.well-known/capmail.json")
                .to_string();
            let advertised_ver = if !doc.muddle_version.trim().is_empty() {
                Some(doc.muddle_version.trim())
            } else {
                header_ver.as_deref()
            };
            let advertised_epoch = if doc.protocol_epoch > 0 {
                Some(doc.protocol_epoch)
            } else {
                header_epoch
            };
            let peer_floor = if !doc.min_supported_muddle_version.trim().is_empty() {
                Some(doc.min_supported_muddle_version.trim())
            } else {
                None
            };
            if let VersionCompatibility::Incompatible {
                local,
                peer,
                local_is_behind,
                reason,
            } = evaluate_version_compatibility(
                &self.cfg.muddle_version,
                self.cfg.protocol_epoch,
                &self.cfg.min_supported_muddle_version,
                self.cfg.version_policy,
                advertised_ver,
                advertised_epoch,
                peer_floor,
            ) {
                return Err(CapMailClientError::VersionMismatch {
                    message: format!(
                        "CAPMail refused peer '{domain_lc}' ({reason}): local v{local}, peer v{peer}"
                    ),
                    local,
                    peer,
                    local_is_behind,
                });
            }

            let deliver_url = self.validate_endpoint_url(&doc.deliver_endpoint).await?;
            if !endpoint_matches_peer_authority(&deliver_url, &url, &domain_lc) {
                return Err(CapMailClientError::Protocol(format!(
                    "CAPMail deliver_endpoint '{}' is outside authority for '{domain_lc}'",
                    doc.deliver_endpoint
                )));
            }
            if !doc.keypackages_endpoint.trim().is_empty() {
                let kp_url = self
                    .validate_endpoint_url(&doc.keypackages_endpoint)
                    .await?;
                if !endpoint_matches_peer_authority(&kp_url, &url, &domain_lc) {
                    return Err(CapMailClientError::Protocol(format!(
                        "CAPMail keypackages_endpoint '{}' is outside authority for '{domain_lc}'",
                        doc.keypackages_endpoint
                    )));
                }
            }
            if !doc.renew_endpoint.trim().is_empty() {
                let renew_url = self.validate_endpoint_url(&doc.renew_endpoint).await?;
                if !endpoint_matches_peer_authority(&renew_url, &url, &domain_lc) {
                    return Err(CapMailClientError::Protocol(format!(
                        "CAPMail renew_endpoint '{}' is outside authority for '{domain_lc}'",
                        doc.renew_endpoint
                    )));
                }
            }

            let discovered_pk = decode_ed25519_pubkey_b64(&doc.identity_public_key)
                .map_err(|e| CapMailClientError::Protocol(e.to_string()))?;

            if let Some(pinned_b64) = pinned_pubkey_b64 {
                let pinned_pk = decode_ed25519_pubkey_b64(pinned_b64).map_err(|e| {
                    CapMailClientError::KeyMismatch(format!("invalid pinned peer key: {e}"))
                })?;
                if pinned_pk != discovered_pk {
                    let Some(ref rot) = doc.key_rotation else {
                        return Err(CapMailClientError::KeyMismatch(format!(
                            "peer '{domain_lc}' key mismatch without KeyRotationStatement"
                        )));
                    };
                    let rot_new_pk =
                        decode_ed25519_pubkey_b64(&rot.new_public_key).map_err(|e| {
                            CapMailClientError::KeyMismatch(format!(
                                "invalid rotation new_public_key: {e}"
                            ))
                        })?;
                    if rot_new_pk != discovered_pk {
                        return Err(CapMailClientError::KeyMismatch(format!(
                            "key rotation new_public_key does not match advertised key for '{domain_lc}'"
                        )));
                    }
                    verify_key_rotation_statement(rot, &domain_lc, pinned_b64).map_err(|e| {
                        CapMailClientError::KeyMismatch(format!(
                            "key rotation verification failed: {e}"
                        ))
                    })?;
                }
            }

            return Ok(DiscoveredCapMailPeer {
                domain: domain_lc,
                base_url,
                deliver_endpoint: doc.deliver_endpoint,
                keypackages_endpoint: doc.keypackages_endpoint,
                identity_pubkey_b64: doc.identity_public_key,
                muddle_version: doc.muddle_version,
                protocol_epoch: doc.protocol_epoch,
                min_supported_muddle_version: doc.min_supported_muddle_version,
                renew_endpoint: doc.renew_endpoint,
                key_rotation: doc.key_rotation,
                cold_knock_pow_bits: doc.cold_knock_pow_bits,
            });
        }
        Err(last_err)
    }

    /// Deliver a typed [`SemanticCard`] to a pinned peer and verify its Ed25519 [`DeliveryReceipt`].
    #[allow(clippy::too_many_arguments)]
    pub async fn deliver_card(
        &self,
        peer: &PinnedCapMailPeer,
        sender: &str,
        recipient: &str,
        card: &SemanticCard,
        capability: Option<SignedCapabilityToken>,
        knock_reason: Option<String>,
        vouch_by: Option<String>,
    ) -> std::result::Result<DeliveryReceipt, CapMailClientError> {
        let (receipt, _) = self
            .deliver_card_with_rollover(
                peer,
                sender,
                recipient,
                card,
                capability,
                knock_reason,
                vouch_by,
            )
            .await?;
        Ok(receipt)
    }

    /// Deliver a typed [`SemanticCard`], returning an updated [`PinnedCapMailPeer`] if the peer
    /// rolled its Ed25519 key with a verified dual-signed [`KeyRotationStatement`].
    #[allow(clippy::too_many_arguments)]
    pub async fn deliver_card_with_rollover(
        &self,
        peer: &PinnedCapMailPeer,
        sender: &str,
        recipient: &str,
        card: &SemanticCard,
        capability: Option<SignedCapabilityToken>,
        knock_reason: Option<String>,
        vouch_by: Option<String>,
    ) -> std::result::Result<(DeliveryReceipt, Option<PinnedCapMailPeer>), CapMailClientError> {
        if peer.blocked {
            return Err(CapMailClientError::Protocol(format!(
                "CAPMail peer '{}' is blocked",
                peer.domain
            )));
        }
        if !valid_sender(sender) {
            return Err(CapMailClientError::InvalidInput(
                "invalid CAPMail sender identity".into(),
            ));
        }
        if !valid_recipient(recipient) {
            return Err(CapMailClientError::InvalidInput(
                "invalid CAPMail recipient mailbox".into(),
            ));
        }
        if capability.is_some() && knock_reason.is_some() {
            return Err(CapMailClientError::InvalidInput(
                "provide either capability or knock_reason, not both".into(),
            ));
        }

        let deliver_url = self.validate_endpoint_url(&peer.deliver_endpoint).await?;
        let domain_lc = peer
            .domain
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !peer.base_url.trim().is_empty() {
            let base_url = self.validate_endpoint_url(&peer.base_url).await?;
            if !endpoint_matches_peer_authority(&deliver_url, &base_url, &domain_lc) {
                return Err(CapMailClientError::Protocol(format!(
                    "CAPMail deliver_endpoint '{}' is outside authority for '{domain_lc}'",
                    peer.deliver_endpoint
                )));
            }
        }

        let payload = serde_json::to_vec(card)
            .map_err(|e| CapMailClientError::InvalidInput(format!("serialize card: {e}")))?;
        let payload_b64 = B64URL.encode(&payload);
        let payload_blake3 = payload_blake3_hex(&payload);

        let knock = if capability.is_none() {
            let reason = knock_reason.ok_or_else(|| {
                CapMailClientError::InvalidInput(
                    "either a capability token or a front porch knock reason is required".into(),
                )
            })?;
            let max_bits = self.cfg.max_outbound_pow_bits.min(MAX_OUTBOUND_POW_BITS);
            if peer.cold_knock_pow_bits > max_bits {
                return Err(CapMailClientError::Protocol(format!(
                    "peer '{}' requires {} PoW bits, exceeding outbound cap ({max_bits})",
                    peer.domain, peer.cold_knock_pow_bits
                )));
            }
            let s = sender.to_string();
            let r = recipient.to_string();
            let h = payload_blake3.clone();
            let bits = peer.cold_knock_pow_bits;
            let nonce = tokio::task::spawn_blocking(move || mint_knock_pow(&s, &r, &h, bits))
                .await
                .map_err(|e| {
                    CapMailClientError::Protocol(format!("PoW solver task failed: {e}"))
                })?;
            Some(FrontPorchKnockProof {
                reason,
                nonce,
                vouch_by,
            })
        } else {
            None
        };

        let has_capability = capability.is_some();
        let req = DeliveryRequest {
            recipient: recipient.to_string(),
            sender: sender.to_string(),
            card_type: card.card_type().to_string(),
            payload_b64,
            capability,
            knock,
            sender_muddle_version: Some(self.cfg.muddle_version.clone()),
        };

        let req_bytes = serde_json::to_vec(&req)
            .map_err(|e| CapMailClientError::InvalidInput(format!("serialize request: {e}")))?;
        let mut resp = self
            .http
            .post(deliver_url)
            .header("content-type", "application/json")
            .header(HEADER_MUDDLE_VERSION, &self.cfg.muddle_version)
            .header(HEADER_CAPMAIL_EPOCH, self.cfg.protocol_epoch.to_string())
            .body(req_bytes)
            .send()
            .await
            .map_err(|e| {
                CapMailClientError::Transport(format!("POST /capmail/deliver failed: {e}"))
            })?;

        let status = resp.status();
        let resp_ver_hdr = resp
            .headers()
            .get(HEADER_MUDDLE_VERSION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let resp_epoch_hdr = resp
            .headers()
            .get(HEADER_CAPMAIL_EPOCH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u32>().ok());
        let body = read_bounded_response(&mut resp, MAX_DELIVER_BYTES)
            .await
            .map_err(|e| {
                CapMailClientError::Protocol(format!("read /capmail/deliver body: {e}"))
            })?;

        if status == reqwest::StatusCode::UPGRADE_REQUIRED {
            let parsed = serde_json::from_slice::<VersionMismatchResponse>(&body).ok();
            let peer_ver = parsed
                .as_ref()
                .map(|p| p.server_muddle_version.clone())
                .or(resp_ver_hdr)
                .unwrap_or_else(|| "unknown".into());
            let local_is_behind = parsed
                .as_ref()
                .is_some_and(|p| p.upgrade_required_by == "server");
            return Err(CapMailClientError::VersionMismatch {
                local: self.cfg.muddle_version.clone(),
                peer: peer_ver.clone(),
                local_is_behind,
                message: format!(
                    "CAPMail delivery refused by '{}' (426 Upgrade Required; peer v{peer_ver})",
                    peer.domain
                ),
            });
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            if let Ok(err_obj) = serde_json::from_slice::<CapMailErrorResponse>(&body) {
                if err_obj.error == "capability_revoked" {
                    return Err(CapMailClientError::CapabilityRevoked {
                        peer: peer.domain.clone(),
                        recipient: recipient.to_string(),
                        message: err_obj.message,
                    });
                }
                if err_obj.error == "capability_expired" {
                    return Err(CapMailClientError::CapabilityExpired {
                        peer: peer.domain.clone(),
                        recipient: recipient.to_string(),
                        message: err_obj.message,
                    });
                }
            }
        }
        if !status.is_success() {
            let err_txt = String::from_utf8_lossy(&body);
            return Err(CapMailClientError::Protocol(format!(
                "remote CAPMail delivery rejected ({status}): {err_txt}"
            )));
        }

        let receipt: DeliveryReceipt = serde_json::from_slice(&body)
            .map_err(|e| CapMailClientError::Protocol(format!("parse DeliveryReceipt: {e}")))?;
        let remote_ver = if !receipt.server_muddle_version.trim().is_empty() {
            Some(receipt.server_muddle_version.trim())
        } else {
            resp_ver_hdr.as_deref()
        };
        if let VersionCompatibility::Incompatible {
            local,
            peer: pv,
            local_is_behind,
            reason,
        } = evaluate_version_compatibility(
            &self.cfg.muddle_version,
            self.cfg.protocol_epoch,
            &self.cfg.min_supported_muddle_version,
            self.cfg.version_policy,
            remote_ver,
            resp_epoch_hdr,
            None,
        ) {
            return Err(CapMailClientError::VersionMismatch {
                message: format!(
                    "CAPMail refused receipt from incompatible peer '{}' ({reason}; v{pv}, local v{local})",
                    peer.domain
                ),
                local,
                peer: pv,
                local_is_behind,
            });
        }

        let expected_disposition = if has_capability {
            "delivered"
        } else {
            "quarantined_front_porch"
        };
        let pinned_pk = decode_ed25519_pubkey_b64(&peer.identity_pubkey_b64).map_err(|e| {
            CapMailClientError::KeyMismatch(format!("invalid pinned peer key: {e}"))
        })?;

        if let Err(first_err) = verify_receipt_for(
            &pinned_pk,
            &receipt,
            &peer.domain,
            recipient,
            expected_disposition,
            &payload_blake3,
        ) {
            if !peer.base_url.trim().is_empty() {
                if let Ok(probed) = self
                    .probe_peer(
                        &peer.domain,
                        Some(&peer.base_url),
                        Some(&peer.identity_pubkey_b64),
                    )
                    .await
                {
                    if let Ok(rotated) = peer.verify_or_rotate(&probed) {
                        if rotated.identity_pubkey_b64 != peer.identity_pubkey_b64 {
                            let new_pk = decode_ed25519_pubkey_b64(&rotated.identity_pubkey_b64)
                                .map_err(|e| {
                                    CapMailClientError::KeyMismatch(format!(
                                        "invalid rotated peer key: {e}"
                                    ))
                                })?;
                            verify_receipt_for(
                                &new_pk,
                                &receipt,
                                &peer.domain,
                                recipient,
                                expected_disposition,
                                &payload_blake3,
                            )
                            .map_err(|e| {
                                CapMailClientError::KeyMismatch(format!(
                                    "receipt verification failed after key rotation: {e}"
                                ))
                            })?;
                            return Ok((receipt, Some(rotated)));
                        }
                    }
                }
            }
            return Err(CapMailClientError::KeyMismatch(first_err.to_string()));
        }

        Ok((receipt, None))
    }
}

async fn read_bounded_response(
    resp: &mut reqwest::Response,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!("response exceeds {max_bytes} bytes"));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response exceeds {max_bytes} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn valid_sender(sender: &str) -> bool {
    !sender.is_empty()
        && sender.len() <= MAX_IDENTITY_LEN
        && sender != "*"
        && sender.trim() == sender
        && !sender.chars().any(char::is_control)
}

fn valid_recipient(recipient: &str) -> bool {
    !recipient.is_empty()
        && recipient.len() <= MAX_IDENTITY_LEN
        && recipient.trim() == recipient
        && !recipient
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
        && recipient.contains('@')
}

fn is_valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    if bytes.first() == Some(&b'-') || bytes.last() == Some(&b'-') {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn is_valid_dns_hostname(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    if domain
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '?' | '#' | ':' | '/' | '@'))
    {
        return false;
    }
    domain.split('.').all(is_valid_dns_label)
}

fn endpoint_matches_peer_authority(endpoint: &Url, discovery_url: &Url, domain_lc: &str) -> bool {
    if endpoint.origin() == discovery_url.origin() {
        return true;
    }
    if endpoint.scheme() != discovery_url.scheme() {
        return false;
    }
    match endpoint.host() {
        Some(Host::Domain(host)) => {
            let h = host.trim_end_matches('.').to_ascii_lowercase();
            h == domain_lc || h.ends_with(&format!(".{domain_lc}"))
        }
        _ => false,
    }
}
