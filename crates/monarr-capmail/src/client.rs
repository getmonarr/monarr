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
use monarr_core::net::{is_link_local_or_metadata_ip, is_non_public_ip, IpScopePolicy};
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
#[derive(thiserror::Error)]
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

// Callers may need the typed recipient for routing or reauthorization.
// Only locally constructed diagnostics belong in logs.
impl std::fmt::Debug for CapMailClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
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

/// Re-exported canonical public-IP SSRF predicate (`monarr_core::net::is_non_public_ip`).
pub use monarr_core::net::is_non_public_ip as is_restricted_ip;

/// Return `true` when `host` is a single-label, local, internal, metadata, or special-use
/// hostname that must be blocked for CAPMail public federation.
pub fn is_restricted_hostname(raw_host: &str) -> bool {
    let host = raw_host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.');
    !host.contains('.') || monarr_core::net::is_restricted_hostname(host, IpScopePolicy::PublicOnly)
}

/// Connect-time `reqwest` DNS resolver using `tokio::net::lookup_host` and failing closed
/// on restricted IPs and local/internal hostnames to eliminate DNS-rebinding TOCTOU.
#[derive(Debug, Clone, Copy, Default)]
pub struct PublicOnlyDnsResolver;

impl PublicOnlyDnsResolver {
    /// Resolve `raw_host` using `tokio::net::lookup_host`, rejecting local hostnames and
    /// any resolved address matching `monarr_core::net::is_non_public_ip`.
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
            if is_non_public_ip(ip) {
                return Err(CapMailClientError::SsrfBlocked(format!(
                    "SSRF guard rejected restricted IP: {ip}"
                )));
            }
            return Ok(vec![SocketAddr::new(ip, 0)]);
        }
        if is_restricted_hostname(&host) {
            return Err(CapMailClientError::SsrfBlocked(
                "SSRF guard rejected local host".into(),
            ));
        }

        let lookup = tokio::time::timeout(
            DNS_LOOKUP_TIMEOUT,
            tokio::net::lookup_host((host.as_str(), 0)),
        )
        .await
        .map_err(|_| CapMailClientError::DnsFailed("CAPMail DNS lookup timed out".into()))?
        .map_err(|_| CapMailClientError::DnsFailed("CAPMail DNS resolution failed".into()))?;

        let mut verified = Vec::new();
        for addr in lookup {
            if is_non_public_ip(addr.ip()) {
                return Err(CapMailClientError::SsrfBlocked(
                    "SSRF guard rejected a restricted DNS result".into(),
                ));
            }
            verified.push(SocketAddr::new(addr.ip(), 0));
        }
        if verified.is_empty() {
            return Err(CapMailClientError::DnsFailed(
                "CAPMail DNS returned no IP addresses".into(),
            ));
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
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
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
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinnedCapMailPeer {
    pub domain: String,
    pub base_url: String,
    pub deliver_endpoint: String,
    pub identity_pubkey_b64: String,
    pub cold_knock_pow_bits: u32,
    #[serde(default)]
    pub blocked: bool,
}

crate::wire::private_debug!(DiscoveredCapMailPeer, PinnedCapMailPeer);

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
            return Err(CapMailClientError::KeyMismatch(
                "discovered domain does not match pinned domain".into(),
            ));
        }
        let pinned_pk = decode_ed25519_pubkey_b64(&self.identity_pubkey_b64).map_err(|e| {
            CapMailClientError::KeyMismatch(format!("invalid pinned peer key: {e}"))
        })?;
        let probed_pk = decode_ed25519_pubkey_b64(&probed.identity_pubkey_b64).map_err(|e| {
            CapMailClientError::KeyMismatch(format!("invalid probed peer key: {e}"))
        })?;

        if pinned_pk != probed_pk {
            let Some(ref rot) = probed.key_rotation else {
                return Err(CapMailClientError::KeyMismatch(
                    "CAPMail peer key mismatch without KeyRotationStatement".into(),
                ));
            };
            let rot_new_pk = decode_ed25519_pubkey_b64(&rot.new_public_key).map_err(|e| {
                CapMailClientError::KeyMismatch(format!("invalid rotation new_public_key: {e}"))
            })?;
            if rot_new_pk != probed_pk {
                return Err(CapMailClientError::KeyMismatch(
                    "key rotation new_public_key does not match discovered identity_public_key"
                        .into(),
                ));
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

    /// Validate an outbound endpoint URL against scheme, port, credential, hostname, and SSRF rules.
    pub async fn validate_endpoint_url(
        &self,
        raw: &str,
    ) -> std::result::Result<Url, CapMailClientError> {
        let url = Url::parse(raw.trim())
            .map_err(|_| CapMailClientError::InvalidInput("invalid CAPMail endpoint URL".into()))?;
        if url.port() == Some(0) {
            return Err(CapMailClientError::SsrfBlocked(
                "SSRF guard rejected port 0".into(),
            ));
        }
        let scheme = url.scheme();
        if self.cfg.allow_private_endpoints {
            if scheme != "https" && scheme != "http" {
                return Err(CapMailClientError::InvalidInput(format!(
                    "unsupported CAPMail URL scheme: {scheme}"
                )));
            }
            let host = url.host().ok_or_else(|| {
                CapMailClientError::InvalidInput("CAPMail URL missing host".into())
            })?;
            match host {
                Host::Ipv4(v4) if is_link_local_or_metadata_ip(IpAddr::V4(v4)) => {
                    return Err(CapMailClientError::SsrfBlocked(format!(
                        "SSRF guard rejected metadata/link-local IP: {v4}"
                    )));
                }
                Host::Ipv6(v6) if is_link_local_or_metadata_ip(IpAddr::V6(v6)) => {
                    return Err(CapMailClientError::SsrfBlocked(format!(
                        "SSRF guard rejected metadata/link-local IP: {v6}"
                    )));
                }
                Host::Domain(domain_host) => {
                    if monarr_core::net::is_restricted_hostname(
                        domain_host,
                        IpScopePolicy::AllowPrivateButBlockMetadata,
                    ) {
                        return Err(CapMailClientError::SsrfBlocked(format!(
                            "SSRF guard rejected restricted metadata host: {domain_host}"
                        )));
                    }
                    if let Ok(ip) = domain_host
                        .trim_matches(['[', ']'])
                        .trim_end_matches('.')
                        .parse::<IpAddr>()
                    {
                        if is_link_local_or_metadata_ip(ip) {
                            return Err(CapMailClientError::SsrfBlocked(format!(
                                "SSRF guard rejected metadata/link-local IP: {ip}"
                            )));
                        }
                    }
                }
                _ => {}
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
                if is_non_public_ip(ip) {
                    return Err(CapMailClientError::SsrfBlocked(format!(
                        "SSRF guard rejected restricted IP: {ip}"
                    )));
                }
                Ok(url)
            }
            Host::Ipv6(v6) => {
                let ip = IpAddr::V6(v6);
                if is_non_public_ip(ip) {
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
            return Err(CapMailClientError::InvalidInput(
                "invalid peer domain".into(),
            ));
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
                        "CAPMail discovery returned HTTP {}",
                        r.status().as_u16()
                    ));
                    continue;
                }
                Err(e) => {
                    let msg = if e.is_timeout() {
                        "CAPMail discovery request timed out"
                    } else if e.is_connect() {
                        "CAPMail discovery connection failed"
                    } else {
                        "CAPMail discovery GET failed"
                    };
                    last_err = CapMailClientError::Transport(msg.into());
                    continue;
                }
            };
            let header_ver = resp
                .headers()
                .get(HEADER_MUDDLE_VERSION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let header_epoch = parse_optional_strict_epoch_typed(resp.headers())
                .map_err(|(_, msg)| CapMailClientError::Protocol(msg.to_string()))?;
            let bytes = read_bounded_response(&mut resp, MAX_DISCOVERY_BYTES)
                .await
                .map_err(|e| {
                    if e.contains("exceeds") {
                        CapMailClientError::Protocol(e)
                    } else {
                        CapMailClientError::Transport(
                            "failed to read CAPMail discovery response".into(),
                        )
                    }
                })?;
            let doc: DiscoveryDocument = serde_json::from_slice(&bytes).map_err(|_| {
                CapMailClientError::Protocol("invalid capmail.json discovery document".into())
            })?;
            if doc.protocol != "capmail" {
                return Err(CapMailClientError::Protocol(
                    "unexpected discovery protocol, expected capmail".into(),
                ));
            }
            if !doc.domain.trim().is_empty() && !doc.domain.trim().eq_ignore_ascii_case(&domain_lc)
            {
                return Err(CapMailClientError::Protocol(
                    "discovery document domain does not match target".into(),
                ));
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
            if let Some(he) = header_epoch {
                if doc.protocol_epoch > 0 && doc.protocol_epoch != he {
                    return Err(CapMailClientError::Protocol(format!(
                        "x-capmail-epoch header ({he}) disagrees with discovery protocol_epoch ({})",
                        doc.protocol_epoch
                    )));
                }
            }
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
                    message: format!("CAPMail refused incompatible peer ({reason})"),
                    local,
                    peer,
                    local_is_behind,
                });
            }

            let deliver_url = self.validate_endpoint_url(&doc.deliver_endpoint).await?;
            if !endpoint_matches_peer_authority(&deliver_url, &url, &domain_lc) {
                return Err(CapMailClientError::Protocol(
                    "CAPMail deliver_endpoint is outside authority".into(),
                ));
            }
            if !doc.keypackages_endpoint.trim().is_empty() {
                let kp_url = self
                    .validate_endpoint_url(&doc.keypackages_endpoint)
                    .await?;
                if !endpoint_matches_peer_authority(&kp_url, &url, &domain_lc) {
                    return Err(CapMailClientError::Protocol(
                        "CAPMail keypackages_endpoint is outside authority".into(),
                    ));
                }
            }
            if !doc.renew_endpoint.trim().is_empty() {
                let renew_url = self.validate_endpoint_url(&doc.renew_endpoint).await?;
                if !endpoint_matches_peer_authority(&renew_url, &url, &domain_lc) {
                    return Err(CapMailClientError::Protocol(
                        "CAPMail renew_endpoint is outside authority".into(),
                    ));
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
            return Err(CapMailClientError::Protocol(
                "CAPMail peer is blocked".into(),
            ));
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
                return Err(CapMailClientError::Protocol(
                    "CAPMail deliver_endpoint is outside authority".into(),
                ));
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
                    "peer requires {} PoW bits, exceeding outbound cap ({max_bits})",
                    peer.cold_knock_pow_bits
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
                let reason = if e.is_timeout() {
                    "CAPMail delivery timed out"
                } else if e.is_connect() {
                    "CAPMail delivery connection failed"
                } else {
                    "POST /capmail/deliver failed"
                };
                CapMailClientError::Transport(reason.into())
            })?;

        let status = resp.status();
        let resp_ver_hdr = resp
            .headers()
            .get(HEADER_MUDDLE_VERSION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let resp_epoch_hdr = parse_optional_strict_epoch_typed(resp.headers())
            .map_err(|(_, msg)| CapMailClientError::Protocol(msg.to_string()))?;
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
                peer: peer_ver,
                local_is_behind,
                message: "CAPMail delivery refused (426 Upgrade Required)".into(),
            });
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            if let Ok(err_obj) = serde_json::from_slice::<CapMailErrorResponse>(&body) {
                if err_obj.error == "capability_revoked" {
                    return Err(CapMailClientError::CapabilityRevoked {
                        peer: peer.domain.clone(),
                        recipient: recipient.to_string(),
                        message: "CAPMail delivery capability revoked (403)".into(),
                    });
                }
                if err_obj.error == "capability_expired" {
                    return Err(CapMailClientError::CapabilityExpired {
                        peer: peer.domain.clone(),
                        recipient: recipient.to_string(),
                        message: "CAPMail delivery capability expired (403)".into(),
                    });
                }
            }
        }
        if !status.is_success() {
            return Err(CapMailClientError::Protocol(format!(
                "remote CAPMail delivery rejected ({status})"
            )));
        }

        let receipt: DeliveryReceipt = serde_json::from_slice(&body)
            .map_err(|_| CapMailClientError::Protocol("invalid CAPMail delivery receipt".into()))?;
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
                message: format!("CAPMail refused receipt from incompatible peer ({reason})"),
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

/// Strictly parse an optional `x-capmail-epoch` HTTP header.
///
/// Mirrors the MuddleMail CAPMail server strict canonical parser (`MUD-RATCHET-CAPMAIL-EPOCH-002` /
/// `K7-CAP-001`): canonical non-empty ASCII digits only, no sign, no leading zeros, at most 10
/// digits, non-zero `u32`, and no duplicate headers. Malformed values fail closed with
/// `StatusCode::BAD_REQUEST` instead of degrading into "no epoch supplied".
pub fn parse_optional_strict_epoch_typed(
    headers: &reqwest::header::HeaderMap,
) -> std::result::Result<Option<u32>, (reqwest::StatusCode, &'static str)> {
    let mut iter = headers.get_all(HEADER_CAPMAIL_EPOCH).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err((
            reqwest::StatusCode::BAD_REQUEST,
            "Duplicate x-capmail-epoch header",
        ));
    }
    let raw = first.to_str().map_err(|_| {
        (
            reqwest::StatusCode::BAD_REQUEST,
            "Invalid x-capmail-epoch header encoding",
        )
    })?;
    if raw.is_empty()
        || raw.len() > 10
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return Err((
            reqwest::StatusCode::BAD_REQUEST,
            "Invalid x-capmail-epoch header value",
        ));
    }
    let epoch = raw.parse::<u32>().ok().filter(|v: &u32| *v > 0).ok_or((
        reqwest::StatusCode::BAD_REQUEST,
        "Out-of-range x-capmail-epoch header value",
    ))?;
    Ok(Some(epoch))
}

/// Read bounded HTTP response helper.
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
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| "response stream failed".to_owned())?
    {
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

#[cfg(test)]
mod k7_ratchet_tests {
    use super::*;
    use crate::capability::{
        mint_capability, verify_control_capability, CapabilityError, ControlCapabilityClaims,
        RevocationChecker,
    };
    use crate::keys::{decode_ed25519_pubkey_b64, validate_ed25519_pubkey_bytes, DaemonEd25519Key};
    use crate::wire::{
        create_pairing_bundle, mint_mail_capability, pairing_pin_fingerprint, sign_receipt,
        sign_vouch, verify_pairing_bundle, verify_vouch_for, A2aAgentCard, CapabilityClaims,
    };

    fn test_mail_cap(
        key: &DaemonEd25519Key,
        issuer: &str,
        recipient: &str,
        subject: &str,
        ttl_hours: i64,
    ) -> SignedCapabilityToken {
        mint_mail_capability(
            key,
            CapabilityClaims {
                token_id: format!("tok_{}", uuid::Uuid::new_v4().simple()),
                issuer: issuer.into(),
                recipient_mailbox: recipient.into(),
                subject: subject.into(),
                on_behalf_of: None,
                allowed_cards: vec!["mls_ciphertext".into()],
                max_amount_usd: None,
                expires_at: chrono::Utc::now() + ChronoDuration::hours(ttl_hours),
                renewable: false,
                max_renew_until: None,
                parent_mcp_token_id: None,
            },
        )
        .unwrap()
    }
    use axum::{
        extract::State,
        http::{HeaderMap as AxumHeaderMap, HeaderValue, StatusCode},
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use chrono::Duration as ChronoDuration;
    use reqwest::header::{HeaderMap, HeaderValue as ReqHeaderValue};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    // K7-CAP-001 (MUD-RATCHET-CAPMAIL-EPOCH-002): strict canonical `x-capmail-epoch` parsing.
    #[test]
    fn k7_cap_001_strict_epoch_parser_rejects_noncanonical_and_duplicates() {
        let empty = HeaderMap::new();
        assert_eq!(parse_optional_strict_epoch_typed(&empty), Ok(None));

        let mut ok = HeaderMap::new();
        ok.insert(HEADER_CAPMAIL_EPOCH, ReqHeaderValue::from_static("1"));
        assert_eq!(parse_optional_strict_epoch_typed(&ok), Ok(Some(1)));

        let mut max_u32 = HeaderMap::new();
        max_u32.insert(
            HEADER_CAPMAIL_EPOCH,
            ReqHeaderValue::from_static("4294967295"),
        );
        assert_eq!(
            parse_optional_strict_epoch_typed(&max_u32),
            Ok(Some(u32::MAX))
        );

        for bad in [
            "",
            "0",
            "01",
            "00",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1.0",
            "1a",
            "4294967296",
            "12345678901",
        ] {
            let mut h = HeaderMap::new();
            h.insert(HEADER_CAPMAIL_EPOCH, ReqHeaderValue::from_str(bad).unwrap());
            let err = parse_optional_strict_epoch_typed(&h).unwrap_err();
            assert_eq!(err.0, reqwest::StatusCode::BAD_REQUEST, "input={bad:?}");
        }

        let mut dup = HeaderMap::new();
        dup.append(HEADER_CAPMAIL_EPOCH, ReqHeaderValue::from_static("1"));
        dup.append(HEADER_CAPMAIL_EPOCH, ReqHeaderValue::from_static("1"));
        let err = parse_optional_strict_epoch_typed(&dup).unwrap_err();
        assert_eq!(err.0, reqwest::StatusCode::BAD_REQUEST);
        assert!(err.1.contains("Duplicate"));
    }

    #[derive(Clone)]
    struct MockPeerState {
        key: DaemonEd25519Key,
        base_url: String,
        epoch_header: String,
        doc_epoch: u32,
        deliver_status: StatusCode,
        deliver_err_code: &'static str,
    }

    async fn mock_discovery(State(st): State<Arc<MockPeerState>>) -> impl IntoResponse {
        let doc = DiscoveryDocument {
            protocol: "capmail".into(),
            version: "0.1".into(),
            domain: "peer.example".into(),
            deliver_endpoint: format!("{}/capmail/deliver", st.base_url),
            keypackages_endpoint: String::new(),
            identity_public_key: st.key.public_key_b64(),
            muddle_version: DEFAULT_MUDDLE_VERSION.into(),
            protocol_epoch: st.doc_epoch,
            min_supported_muddle_version: MIN_SUPPORTED_MUDDLE_VERSION.into(),
            renew_endpoint: String::new(),
            key_rotation: None,
            mls_ciphersuite: "MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519".into(),
            zero_knowledge_mode: true,
            cold_knock_pow_bits: 0,
            a2a_agent_card: A2aAgentCard {
                supported_cards: vec!["mls_ciphertext".into()],
                async_store_and_forward: true,
                capability_required: true,
            },
        };
        let mut hdrs = AxumHeaderMap::new();
        hdrs.insert(
            HEADER_MUDDLE_VERSION,
            HeaderValue::from_static(DEFAULT_MUDDLE_VERSION),
        );
        if let Ok(v) = HeaderValue::from_str(&st.epoch_header) {
            hdrs.insert(HEADER_CAPMAIL_EPOCH, v);
        }
        (StatusCode::OK, hdrs, Json(doc))
    }

    async fn mock_deliver(
        State(st): State<Arc<MockPeerState>>,
        Json(req): Json<DeliveryRequest>,
    ) -> impl IntoResponse {
        // K7-CAP-005 contract note: auth/capability checks happen BEFORE any MLS TLS payload
        // deserialization so unauthenticated callers cannot trigger parser work or distinguish
        // 400 parse errors from 403 auth rejections.
        if st.deliver_status != StatusCode::OK {
            // MUD-003 anti-oracle: generic error response without leaking mailbox existence or
            // internal stack/key material.
            let body = serde_json::json!({
                "error": st.deliver_err_code,
                "message": "request denied"
            });
            let mut hdrs = AxumHeaderMap::new();
            hdrs.insert(
                HEADER_MUDDLE_VERSION,
                HeaderValue::from_static(DEFAULT_MUDDLE_VERSION),
            );
            if let Ok(v) = HeaderValue::from_str(&st.epoch_header) {
                hdrs.insert(HEADER_CAPMAIL_EPOCH, v);
            }
            return (st.deliver_status, hdrs, Json(body)).into_response();
        }
        let payload = B64URL
            .decode(req.payload_b64.as_bytes())
            .unwrap_or_default();
        let hash = payload_blake3_hex(&payload);
        let receipt = sign_receipt(
            &st.key,
            "peer.example",
            &req.recipient,
            "delivered",
            &hash,
            DEFAULT_MUDDLE_VERSION,
        );
        let mut hdrs = AxumHeaderMap::new();
        hdrs.insert(
            HEADER_MUDDLE_VERSION,
            HeaderValue::from_static(DEFAULT_MUDDLE_VERSION),
        );
        if let Ok(v) = HeaderValue::from_str(&st.epoch_header) {
            hdrs.insert(HEADER_CAPMAIL_EPOCH, v);
        }
        (StatusCode::OK, hdrs, Json(receipt)).into_response()
    }

    async fn spawn_mock_peer(
        key: DaemonEd25519Key,
        epoch_header: &str,
        doc_epoch: u32,
        deliver_status: StatusCode,
        deliver_err_code: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let st = Arc::new(MockPeerState {
            key,
            base_url: base_url.clone(),
            epoch_header: epoch_header.to_string(),
            doc_epoch,
            deliver_status,
            deliver_err_code,
        });
        let app = Router::new()
            .route("/.well-known/capmail.json", get(mock_discovery))
            .route("/capmail/deliver", post(mock_deliver))
            .with_state(st);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base_url, handle)
    }

    #[test]
    fn mailbox_and_capability_are_on_the_wire_but_not_in_diagnostics() {
        let key = DaemonEd25519Key::generate().unwrap();
        let sender = "sender@example.test";
        let recipient = "recipient@example.test";
        let cap = test_mail_cap(&key, sender, recipient, sender, 24);
        let req = DeliveryRequest {
            recipient: recipient.into(),
            sender: sender.into(),
            card_type: "markdown".into(),
            payload_b64: "private-body".into(),
            capability: Some(cap.clone()),
            knock: None,
            sender_muddle_version: None,
        };
        let wire = serde_json::to_value(&req).unwrap();
        assert_eq!(wire["recipient"], recipient);
        assert_eq!(wire["capability"]["claims"]["recipient_mailbox"], recipient);
        let mut receipt = sign_receipt(
            &key,
            "example.test",
            recipient,
            "delivered",
            "digest",
            DEFAULT_MUDDLE_VERSION,
        );
        let check = |r: &DeliveryReceipt, to: &str| {
            verify_receipt_for(
                &key.public_key_bytes(),
                r,
                "example.test",
                to,
                "delivered",
                "digest",
            )
        };
        check(&receipt, recipient).unwrap();
        let mismatch = check(&receipt, sender).unwrap_err();
        assert_eq!(mismatch.to_string(), "delivery receipt recipient mismatch");
        receipt.status = "private-body".into();
        let failure = check(&receipt, recipient).unwrap_err();
        let diagnostics = format!(
            "{req:?} {cap:?} {:?} {receipt:?} {mismatch:?} {failure:?}",
            cap.claims
        );
        for secret in [sender, recipient, "private-body", &cap.signature_b64] {
            assert!(!diagnostics.contains(secret));
        }
    }

    #[tokio::test]
    async fn peer_errors_cannot_echo_mailboxes_or_response_bodies() {
        let client = CapMailBridgeClient::new(CapMailBridgeConfig {
            allow_private_endpoints: true,
            ..Default::default()
        })
        .unwrap();
        let key = DaemonEd25519Key::generate().unwrap();
        let sender = "sender@example.test";
        let recipient = "recipient@example.test";
        let card = SemanticCard::Markdown {
            subject: None,
            text: "private-body".into(),
        };
        for (status, code) in [
            (StatusCode::FORBIDDEN, "capability_revoked"),
            (StatusCode::FORBIDDEN, "capability_expired"),
            (StatusCode::BAD_REQUEST, "bad_input"),
            (StatusCode::UPGRADE_REQUIRED, "upgrade"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let peer = PinnedCapMailPeer {
                domain: "example.test".into(),
                deliver_endpoint: format!("{base_url}/deliver?key=private-url"),
                base_url,
                identity_pubkey_b64: key.public_key_b64(),
                cold_knock_pow_bits: 0,
                blocked: false,
            };
            let app = Router::new().route("/deliver", post(move |Json(req): Json<DeliveryRequest>| async move {
                (status, Json(serde_json::json!({
                    "error": code, "message": format!("private-body {} {}", req.sender, req.recipient),
                    "server_muddle_version": "1.0.0+private-body", "peer_muddle_version": "0.1.0",
                    "upgrade_required_by": "server"
                })))
            }));
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let cap = test_mail_cap(&key, sender, recipient, sender, 24);
            let error = client
                .deliver_card(&peer, sender, recipient, &card, Some(cap), None, None)
                .await
                .unwrap_err();
            handle.abort();
            let diagnostics = format!("{peer:?} {card:?} {error} {error:?}");
            for secret in [sender, recipient, "private-body", "private-url"] {
                assert!(!diagnostics.contains(secret));
            }
            assert!(error.to_string().contains(&status.as_u16().to_string()));
            match (code, error) {
                (
                    "capability_revoked",
                    CapMailClientError::CapabilityRevoked { recipient: to, .. },
                )
                | (
                    "capability_expired",
                    CapMailClientError::CapabilityExpired { recipient: to, .. },
                ) => {
                    assert_eq!(to, recipient);
                }
                ("bad_input", CapMailClientError::Protocol(_))
                | (
                    "upgrade",
                    CapMailClientError::VersionMismatch {
                        local_is_behind: true,
                        ..
                    },
                ) => {}
                _ => panic!("unexpected CAPMail error class"),
            }
        }
    }

    // K7-CAP-001 live client test: malformed `x-capmail-epoch: 01` or `+1` fails closed on both
    // `probe_peer` and `deliver_card_with_rollover`.
    #[tokio::test]
    async fn k7_cap_001_live_probe_and_deliver_reject_malformed_epoch_headers() {
        let peer_key = DaemonEd25519Key::generate().unwrap();
        let sender_key = DaemonEd25519Key::generate().unwrap();
        let client = CapMailBridgeClient::new(CapMailBridgeConfig {
            allow_private_endpoints: true,
            ..Default::default()
        })
        .unwrap();

        for bad_hdr in ["01", "+1", "1.0", "4294967296"] {
            let (base_url, handle) =
                spawn_mock_peer(peer_key.clone(), bad_hdr, 1, StatusCode::OK, "").await;
            let err = client
                .probe_peer("peer.example", Some(&base_url), None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, CapMailClientError::Protocol(_)),
                "bad_hdr={bad_hdr} got {err:?}"
            );

            let cap = test_mail_cap(
                &sender_key,
                "alice@sender.example",
                "bob@peer.example",
                "alice@sender.example",
                24,
            );
            let pinned = PinnedCapMailPeer {
                domain: "peer.example".into(),
                base_url: base_url.clone(),
                deliver_endpoint: format!("{base_url}/capmail/deliver"),
                identity_pubkey_b64: peer_key.public_key_b64(),
                cold_knock_pow_bits: 0,
                blocked: false,
            };
            let card = SemanticCard::MlsCiphertext {
                group_id: "Z3JvdXA".into(),
                epoch: 1,
                ciphertext_b64: "Y2lwaGVydGV4dA".into(),
            };
            let derr = client
                .deliver_card_with_rollover(
                    &pinned,
                    "alice@sender.example",
                    "bob@peer.example",
                    &card,
                    Some(cap),
                    None,
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(derr, CapMailClientError::Protocol(_)),
                "deliver bad_hdr={bad_hdr} got {derr:?}"
            );
            handle.abort();
        }

        // Header/document epoch disagreement also fails closed.
        let (base_url, handle) =
            spawn_mock_peer(peer_key.clone(), "2", 1, StatusCode::OK, "").await;
        let err = client
            .probe_peer("peer.example", Some(&base_url), None)
            .await
            .unwrap_err();
        assert!(matches!(err, CapMailClientError::Protocol(_)));
        handle.abort();
    }

    // K7-CAP-005 & MUD-003 note: verifies pre-auth capability denial wins over malformed MLS
    // payload bytes without leaking oracle details.
    #[tokio::test]
    async fn k7_cap_005_and_mud_003_auth_error_precedes_mls_payload_and_is_generic() {
        let peer_key = DaemonEd25519Key::generate().unwrap();
        let rogue_key = DaemonEd25519Key::generate().unwrap();
        let (base_url, handle) = spawn_mock_peer(
            peer_key.clone(),
            "1",
            1,
            StatusCode::FORBIDDEN,
            "capability_scope_denied",
        )
        .await;
        let client = CapMailBridgeClient::new(CapMailBridgeConfig {
            allow_private_endpoints: true,
            ..Default::default()
        })
        .unwrap();
        let pinned = PinnedCapMailPeer {
            domain: "peer.example".into(),
            base_url: base_url.clone(),
            deliver_endpoint: format!("{base_url}/capmail/deliver"),
            identity_pubkey_b64: peer_key.public_key_b64(),
            cold_knock_pow_bits: 0,
            blocked: false,
        };
        let forged_cap = test_mail_cap(
            &rogue_key,
            "alice@evil.example",
            "unknown-target@peer.example",
            "alice@evil.example",
            24,
        );
        let bad_mls = SemanticCard::MlsCiphertext {
            group_id: "!!bad!!".into(),
            epoch: 1,
            ciphertext_b64: "!!not-base64url-tls!!".into(),
        };
        let err = client
            .deliver_card(
                &pinned,
                "alice@evil.example",
                "unknown-target@peer.example",
                &bad_mls,
                Some(forged_cap),
                None,
                None,
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("403"), "expected 403 rejection, got: {msg}");
        assert!(!msg.contains("not found") && !msg.contains("unknown-target"));
        handle.abort();
    }

    // K7-CAP-004: VouchAttestation signature, expiry, and `(sender, recipient)` binding.
    #[test]
    fn k7_cap_004_vouch_attestation_and_pairing_bundle_pin_v1() {
        let voucher_key = DaemonEd25519Key::generate().unwrap();
        let rogue_key = DaemonEd25519Key::generate().unwrap();

        let vouch = sign_vouch(
            &voucher_key,
            "vip@home.example",
            "alice@sender.example",
            "bob@peer.example",
            "trusted peer",
            24,
        )
        .unwrap();
        assert!(verify_vouch_for(
            &voucher_key.public_key_bytes(),
            &vouch,
            "alice@sender.example",
            "bob@peer.example",
        )
        .is_ok());
        assert!(verify_vouch_for(
            &rogue_key.public_key_bytes(),
            &vouch,
            "alice@sender.example",
            "bob@peer.example",
        )
        .is_err());
        assert!(verify_vouch_for(
            &voucher_key.public_key_bytes(),
            &vouch,
            "mallory@sender.example",
            "bob@peer.example",
        )
        .is_err());
        let mut tampered = vouch.clone();
        tampered.note.push('!');
        assert!(verify_vouch_for(
            &voucher_key.public_key_bytes(),
            &tampered,
            "alice@sender.example",
            "bob@peer.example",
        )
        .is_err());
        let mut expired = vouch;
        expired.expires_at = (chrono::Utc::now() - ChronoDuration::minutes(1)).to_rfc3339();
        assert!(verify_vouch_for(
            &voucher_key.public_key_bytes(),
            &expired,
            "alice@sender.example",
            "bob@peer.example",
        )
        .is_err());

        // PairingBundle ("capmail.pairing.pin.v1")
        let vip = test_mail_cap(
            &voucher_key,
            "bob@peer.example",
            "bob@peer.example",
            "alice@sender.example",
            48,
        );
        let bundle = create_pairing_bundle(
            &voucher_key,
            "peer.example",
            "https://peer.example",
            "bob@peer.example",
            vip,
            24,
            Some("build-test-1".into()),
        )
        .unwrap();
        let pk = verify_pairing_bundle(&bundle).unwrap();
        assert_eq!(pk, voucher_key.public_key_bytes());
        assert_eq!(pairing_pin_fingerprint(&bundle).unwrap().len(), 64);

        let mut bad_bundle = bundle.clone();
        bad_bundle.mailbox = "eve@peer.example".into();
        assert!(verify_pairing_bundle(&bad_bundle).is_err());

        let mut bad_key = bundle;
        bad_key.identity_public_key = B64URL.encode([0u8; 32]);
        assert!(verify_pairing_bundle(&bad_key).is_err());
    }

    // Strict canonical Ed25519 key rejection.
    #[test]
    fn canonical_ed25519_key_validation_rejects_degenerate_and_noncanonical_points() {
        let valid = DaemonEd25519Key::generate().unwrap();
        assert!(validate_ed25519_pubkey_bytes(&valid.public_key_bytes()).is_ok());

        let mut zero_sign = [0u8; 32];
        zero_sign[31] = 0x80;
        let mut id = [0u8; 32];
        id[0] = 1;
        let mut id_sign = id;
        id_sign[31] = 0x80;
        let mut p_minus_1 = [0xffu8; 32];
        p_minus_1[0] = 0xec;
        p_minus_1[31] = 0x7f;
        let mut eq_p = [0xffu8; 32];
        eq_p[0] = 0xed;
        eq_p[31] = 0x7f;

        for bad in [[0u8; 32], zero_sign, id, id_sign, p_minus_1, eq_p] {
            assert!(
                validate_ed25519_pubkey_bytes(&bad).is_err(),
                "expected rejection for {bad:?}"
            );
            assert!(decode_ed25519_pubkey_b64(&B64URL.encode(bad)).is_err());
        }
        assert!(decode_ed25519_pubkey_b64(&B64URL.encode([2u8; 31])).is_err());
        assert!(decode_ed25519_pubkey_b64(&B64URL.encode([2u8; 33])).is_err());
    }

    // SSRF guard: metadata, Teredo, and NAT64 local/metadata blocked in ALL modes.
    #[tokio::test]
    async fn ssrf_blocks_metadata_teredo_and_nat64_even_when_private_allowed() {
        let prod = CapMailBridgeClient::production(20).unwrap();
        let priv_ok = CapMailBridgeClient::new(CapMailBridgeConfig {
            allow_private_endpoints: true,
            ..Default::default()
        })
        .unwrap();

        for blocked in [
            "https://169.254.169.254/latest/meta-data/",
            "https://169.254.170.2/v2/credentials",
            "https://[fe80::1]/capmail",
            "https://[2001:0000:4136:e378:8000:63bf:3fff:fdd2]/capmail",
            "https://[64:ff9b:1::1]/capmail",
            "https://[64:ff9b::169.254.169.254]/capmail",
            "https://metadata.google.internal/computeMetadata/v1/",
        ] {
            assert!(
                matches!(
                    prod.validate_endpoint_url(blocked).await,
                    Err(CapMailClientError::SsrfBlocked(_))
                ),
                "prod should block {blocked}"
            );
            assert!(
                matches!(
                    priv_ok.validate_endpoint_url(blocked).await,
                    Err(CapMailClientError::SsrfBlocked(_))
                ),
                "allow_private should still block {blocked}"
            );
        }

        for prod_blocked in [
            "https://127.0.0.1/capmail",
            "https://10.0.0.1/capmail",
            "https://192.168.1.1/capmail",
            "https://[64:ff9b::10.0.0.1]/capmail",
        ] {
            assert!(
                matches!(
                    prod.validate_endpoint_url(prod_blocked).await,
                    Err(CapMailClientError::SsrfBlocked(_))
                ),
                "prod should block private {prod_blocked}"
            );
        }
    }

    // DB-error fail-closed revocation check.
    #[test]
    fn revocation_checker_db_error_fails_closed_for_token_and_parent() {
        struct ErrorRevocation;
        impl RevocationChecker for ErrorRevocation {
            fn is_token_revoked(&self, _token_id: &str) -> std::result::Result<bool, String> {
                Err("sqlite busy: database locked".into())
            }
        }
        struct ParentErrorRevocation {
            child_id: String,
        }
        impl RevocationChecker for ParentErrorRevocation {
            fn is_token_revoked(&self, token_id: &str) -> std::result::Result<bool, String> {
                if token_id == self.child_id {
                    Ok(false)
                } else {
                    Err("sqlite io error".into())
                }
            }
        }

        let issuer = DaemonEd25519Key::generate().unwrap();
        let now = chrono::Utc::now();
        let tok = mint_capability(
            &issuer,
            ControlCapabilityClaims {
                token_id: "tok-child".into(),
                parent_token_id: Some("tok-parent".into()),
                issuer_domain: "monarr.local".into(),
                subject: "agent@example.org".into(),
                preset: None,
                allowed_tools: vec!["monarr_status".into()],
                allowed_http_scopes: vec!["read".into()],
                allowed_download_roots: vec![PathBuf::from("/downloads")],
                allow_destructive: false,
                require_remote_hitl: false,
                issued_at: now - ChronoDuration::minutes(1),
                expires_at: now + ChronoDuration::hours(1),
            },
        )
        .unwrap();

        let err = verify_control_capability(&issuer.public_key_bytes(), &tok, &ErrorRevocation)
            .unwrap_err();
        assert!(matches!(err, CapabilityError::Revoked(_)));

        let perr = verify_control_capability(
            &issuer.public_key_bytes(),
            &tok,
            &ParentErrorRevocation {
                child_id: "tok-child".into(),
            },
        )
        .unwrap_err();
        assert!(matches!(perr, CapabilityError::ParentRevoked(_)));
    }
}
