#![forbid(unsafe_code)]
//! Live CAPMail control-plane bridge for Monarr Mycelium.
//!
//! Uses `GET /.well-known/capmail.json` for server discovery and Ed25519 key pinning,
//! and authenticated `POST /mcp` JSON-RPC tool calls (`send_mail`, `list_messages`,
//! `read_message`) carrying Ed25519-signed [`SigEnvelope<SwarmCapmailMessage>`] payloads
//! prefixed with `MYCELIUM_CAPMAIL_V2:`. This avoids weakening server-side PQ requirements
//! on federated `/capmail/deliver` while exchanging authentic, replay-protected beacons,
//! liveness pings, and catalog announcements between enrolled Mycelium mailboxes.

use crate::backend::SwarmPaths;
use crate::catalog::ReleaseManifest;
use crate::db::{SwarmCatalogDb, SwarmDb};
use crate::peer_transport::SwarmPeerTransport;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use chrono::{Duration as ChronoDuration, Utc};
use monarr_bt::config::BtNativeConfig;
use monarr_capmail::{
    decode_ed25519_pubkey_b64, parse_optional_strict_epoch_typed, PublicOnlyDnsResolver,
    CAPMAIL_PROTOCOL_EPOCH,
};
use monarr_core::{MonarrError, Result, SecretString};
use monarr_swarm_crypto::certs::{SwarmMemberCert, SwarmSupernodeCert};
use monarr_swarm_crypto::{
    validate_ed25519_pubkey, verify_ed25519_b64, SigEnvelope, SwarmSigningKey,
};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

#[path = "capmail_privacy.rs"]
mod privacy;
use privacy::{ping_guard, LEGACY_DOMAIN, LEGACY_PREFIX};

#[path = "capmail_access.rs"]
mod access;
pub use access::{verify_mailbox_access, verify_mailbox_access_with_builder};

/// Canonical signature domain for Mycelium control-plane messages carried over CAPMail.
pub const DOMAIN_SWARM_CAPMAIL: &str = "monarr.swarm.capmail.v2";
/// Wire prefix wrapping a base64url-encoded `SigEnvelope<SwarmCapmailMessage>` inside email body.
pub const CAPMAIL_ENVELOPE_PREFIX: &str = "MYCELIUM_CAPMAIL_V2:";
/// Hard ceiling on encoded signed envelope bytes (`64 KiB`).
pub const MAX_CAPMAIL_ENVELOPE_BYTES: usize = 64 * 1024;
/// Hard ceiling on HTTP response body bytes from discovery or `/mcp` (`512 KiB`).
pub const MAX_CAPMAIL_RESPONSE_BYTES: usize = 512 * 1024;
/// Default inbox polling cadence in seconds.
pub const DEFAULT_CAPMAIL_POLL_SECS: u64 = 15;
/// Default periodic beacon broadcast cadence in seconds (30 min to stay well inside quota).
pub const DEFAULT_CAPMAIL_BEACON_SECS: u64 = 1800;

/// Returns `true` when `last_beacon_at` is recent enough (`< beacon_interval_secs / 2`)
/// to skip an immediate startup broadcast after a restart/redeploy.
pub fn should_skip_startup_beacon(
    last_beacon_at: Option<&str>,
    beacon_interval_secs: u64,
    now: chrono::DateTime<Utc>,
) -> bool {
    let Some(raw) = last_beacon_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) else {
        return false;
    };
    let half_interval = i64::try_from(beacon_interval_secs.max(60) / 2).unwrap_or(900);
    let age_secs = now
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds();
    age_secs >= 0 && age_secs < half_interval
}
/// Replay-guard retention window for incoming CAPMail nonces and UIDs.
const REPLAY_TTL_DAYS: i64 = 30;
/// Maximum allowed clock skew for incoming signed envelopes (5 min).
const MAX_CLOCK_SKEW_MS: i64 = 5 * 60 * 1000;
/// Maximum encoded `.torrent` attachment carried inside a `CatalogAnnounce`.
const MAX_ANNOUNCED_TORRENT_BYTES: usize = 6 * 1024;

fn db_err(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(format!("swarm capmail db: {e}"))
}

fn remember_rx(tx: &rusqlite::Connection, key: &str, exp: &str) -> Result<()> {
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO swarm_replay_guards(scope, nonce_id, expires_at) VALUES ('capmail_rx', ?1, ?2)",
        params![key,exp],
    ).map_err(db_err)?;
    if inserted != 1 {
        return Err(policy("replayed CAPMail message"));
    }
    Ok(())
}

fn policy(msg: impl Into<String>) -> MonarrError {
    MonarrError::Policy(msg.into())
}

fn sanitize_error_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                )
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    for marker in ["@", "%40", "mbx_", "bearer ", "scap1.", "svch1.", "cap1."] {
        if lower.contains(marker) {
            return "CAPMail operation failed (details redacted)".to_string();
        }
    }
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

fn valid_email_address(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 254 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

fn valid_p2p_addr(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 253 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if s.contains("://") || s.contains('/') || s.contains('@') {
        return None;
    }
    if let Ok(sock) = s.parse::<SocketAddr>() {
        return (sock.port() > 0).then(|| sock.to_string());
    }
    let (host, port_str) = s.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    if port == 0 || host.is_empty() {
        return None;
    }
    let host_ok = host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    if !host_ok || host.starts_with('-') || host.ends_with('-') {
        return None;
    }
    Some(format!("{}:{port}", host.to_ascii_lowercase()))
}

fn is_valid_mbx_or_bearer(tok: &str) -> bool {
    !tok.is_empty() && tok.len() <= 512 && !tok.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Runtime configuration for [`SwarmCapmailBridge`].
#[derive(Clone)]
pub struct SwarmCapmailConfig {
    pub server_url: String,
    pub address: String,
    pub peers: Vec<String>,
    pub p2p_advertise: Option<String>,
    pub poll_secs: u64,
    pub beacon_interval_secs: u64,
    /// Must remain `false` outside loopback unit tests.
    pub allow_private_endpoints: bool,
}

impl SwarmCapmailConfig {
    /// Load configuration from environment variables.
    ///
    /// Returns `None` unless both `MONARR_SWARM_CAPMAIL_URL` and
    /// `MONARR_SWARM_CAPMAIL_ADDRESS` are set and non-empty.
    pub fn from_env() -> Option<Self> {
        let server_url = std::env::var("MONARR_SWARM_CAPMAIL_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())?;
        let address = std::env::var("MONARR_SWARM_CAPMAIL_ADDRESS")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| valid_email_address(s))?;
        let peers = std::env::var("MONARR_SWARM_CAPMAIL_PEERS")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(|p| p.trim().to_ascii_lowercase())
                    .filter(|p| valid_email_address(p) && *p != address)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let p2p_advertise = std::env::var("MONARR_SWARM_P2P_ADVERTISE")
            .ok()
            .and_then(|s| valid_p2p_addr(&s));
        let poll_secs = std::env::var("MONARR_SWARM_CAPMAIL_POLL_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_CAPMAIL_POLL_SECS)
            .clamp(5, 3600);
        let beacon_interval_secs = std::env::var("MONARR_SWARM_CAPMAIL_BEACON_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_CAPMAIL_BEACON_SECS)
            .clamp(30, 86_400);
        Some(Self {
            server_url,
            address,
            peers,
            p2p_advertise,
            poll_secs,
            beacon_interval_secs,
            allow_private_endpoints: false,
        })
    }
}

/// Signed control-plane messages exchanged over CAPMail mailboxes.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SwarmCapmailMessage {
    PeerBeacon {
        member_id: String,
        // Receive-only V1 field. V2 omits it and resolves an approved route locally.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        capmail_address: String,
        p2p_addr: Option<String>,
        cert: SwarmMemberCert,
        sent_at_ms: i64,
        nonce: String,
    },
    DirectPing {
        ping_id: String,
        from_member_id: String,
        // Receive-only V1 field. V2 omits it and resolves an approved route locally.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        from_address: String,
        sent_at_ms: i64,
        nonce: String,
    },
    DirectPong {
        ping_id: String,
        from_member_id: String,
        // Receive-only V1 field. V2 omits it and resolves an approved route locally.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        from_address: String,
        echoed_sent_at_ms: i64,
        responded_at_ms: i64,
        nonce: String,
    },
    CatalogAnnounce {
        manifest_json: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        torrent_bytes_b64: Option<String>,
        sent_at_ms: i64,
        nonce: String,
    },
}

impl SwarmCapmailMessage {
    fn kind_label(&self) -> &'static str {
        match self {
            Self::PeerBeacon { .. } => "beacon",
            Self::DirectPing { .. } => "ping",
            Self::DirectPong { .. } => "pong",
            Self::CatalogAnnounce { .. } => "catalog",
        }
    }

    fn nonce(&self) -> &str {
        match self {
            Self::PeerBeacon { nonce, .. }
            | Self::DirectPing { nonce, .. }
            | Self::DirectPong { nonce, .. }
            | Self::CatalogAnnounce { nonce, .. } => nonce,
        }
    }

    fn sent_at_ms(&self) -> i64 {
        match self {
            Self::PeerBeacon { sent_at_ms, .. }
            | Self::DirectPing { sent_at_ms, .. }
            | Self::CatalogAnnounce { sent_at_ms, .. } => *sent_at_ms,
            Self::DirectPong {
                responded_at_ms, ..
            } => *responded_at_ms,
        }
    }
}

/// Private routing state for in-process callers. Never export peer rows.
#[derive(Clone, PartialEq, Eq)]
pub struct CapmailPeerSnapshot {
    pub member_id: String,
    pub p2p_addr: Option<String>,
    pub last_beacon_at: Option<String>,
    pub last_ping_sent_at: Option<String>,
    pub last_pong_rtt_ms: Option<i64>,
    pub last_seen_at: String,
}

/// In-process diagnostics. Debug and serialization expose only aggregate health.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CapmailStatusSnapshot {
    pub capmail_connected: bool,
    pub capmail_server_domain: Option<String>,
    pub capmail_server_pubkey: Option<String>,
    pub capmail_last_poll_at: Option<String>,
    pub capmail_last_beacon_at: Option<String>,
    pub capmail_last_error: Option<String>,
    pub capmail_peer_count: usize,
    pub capmail_peers: Vec<CapmailPeerSnapshot>,
}

#[derive(Debug, Deserialize)]
struct CapmailDiscoverySubset {
    protocol: String,
    #[serde(default)]
    domain: String,
    #[serde(default)]
    protocol_epoch: u32,
    identity_public_key: String,
}

fn build_http_client(allow_private: bool) -> Result<Client> {
    configure_http_client(Client::builder(), allow_private)
}

fn configure_http_client(builder: reqwest::ClientBuilder, allow_private: bool) -> Result<Client> {
    let mut builder = builder
        .no_proxy()
        .redirect(Policy::none())
        .https_only(!allow_private)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .user_agent("monarr-mycelium-capmail/1");
    if !allow_private {
        builder = builder.dns_resolver(Arc::new(PublicOnlyDnsResolver));
    }
    builder
        .build()
        .map_err(|_| policy("failed building CAPMail HTTP client"))
}

fn validate_server_url(raw: &str, allow_private: bool) -> Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|_| policy("invalid CAPMail server URL"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || raw.contains('@')
        || raw.contains("%40")
    {
        return Err(policy("CAPMail server URL must not embed credentials"));
    }
    if allow_private {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(policy("unsupported CAPMail test URL scheme"));
        }
        return Ok(url);
    }
    if url.scheme() != "https" || url.domain().is_none() {
        return Err(policy(
            "CAPMail server URL requires https:// with a DNS hostname",
        ));
    }
    if monarr_capmail::is_restricted_hostname(url.host_str().unwrap_or_default()) {
        return Err(policy("CAPMail server hostname rejected by SSRF guard"));
    }
    Ok(url)
}

async fn read_bounded_bytes(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| policy("incomplete CAPMail HTTP response"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(policy("oversized CAPMail HTTP response"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn extract_capmail_envelope_b64(body_text: &str) -> Option<(&'static str, &str)> {
    // One signed message per body. Never treat a bad V2 message as V1.
    let mut prefixes = [
        (CAPMAIL_ENVELOPE_PREFIX, DOMAIN_SWARM_CAPMAIL),
        (LEGACY_PREFIX, LEGACY_DOMAIN),
    ]
    .into_iter()
    .filter_map(|(prefix, domain)| {
        body_text
            .find(prefix)
            .map(|pos| (pos + prefix.len(), domain))
    });
    let (start, domain) = prefixes.next()?;
    if prefixes.next().is_some() {
        return None;
    }
    let tail = &body_text[start..];
    let end = tail
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .unwrap_or(tail.len());
    let tok = &tail[..end];
    (!tok.is_empty() && tok.len() <= MAX_CAPMAIL_ENVELOPE_BYTES * 2).then_some((domain, tok))
}

fn decode_mcp_tool_payload(envelope: &Value) -> Result<Value> {
    // Error content is supplied by the mailbox server and may echo credentials
    // or untrusted message text. Never persist it in status or logs.
    if !envelope["error"].is_null() {
        return Err(policy("CAPMail MCP request denied"));
    }
    let result = envelope
        .get("result")
        .ok_or_else(|| policy("CAPMail MCP response missing result"))?;
    if !result.is_object() || result.get("isError").is_some_and(|v| v != false) {
        return Err(policy("CAPMail MCP tool failed"));
    }
    let invalid = || policy("CAPMail MCP tool returned invalid data");
    let payload = if let Some(structured) = result.get("structuredContent") {
        structured.clone()
    } else {
        let item = &result["content"][0];
        if item["type"] != "text" {
            return Err(invalid());
        }
        serde_json::from_str(item["text"].as_str().ok_or_else(invalid)?).map_err(|_| invalid())?
    };
    if !payload.is_object()
        || !payload["error"].is_null()
        || payload.get("ok").is_some_and(|ok| ok != true)
    {
        return Err(invalid());
    }
    Ok(payload)
}

// One poll (including its page and message reads) or one send. Keep the
// original receiver so even a revoke-and-restore of the same bearer invalidates
// the provider's selection. Do not retain another copy of the bearer.
struct SelectedMailbox {
    url: Url,
    credential: watch::Receiver<Option<SecretString>>,
}

/// Live CAPMail client bridging enrolled Mycelium nodes over an authenticated CAPMail server.
pub struct SwarmCapmailBridge {
    cfg: SwarmCapmailConfig,
    base_url: Url,
    operator_key: Option<[u8; 32]>,
    http: Client,
    swarm_id_hex: String,
    member_id: String,
    signer: SwarmSigningKey,
    token: watch::Sender<Option<SecretString>>,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    bt_cfg: BtNativeConfig,
    transport: RwLock<Option<Arc<SwarmPeerTransport>>>,
    discovered: Mutex<Option<Instant>>,
    // Serialize manual and background polls. Failed dispatches can be retried
    // without racing a second consumer. Holds the historical page cursor.
    poll_guard: Mutex<Option<u32>>,
    authenticated_poll: RwLock<Option<Instant>>,
}

impl SwarmCapmailBridge {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mut cfg: SwarmCapmailConfig,
        swarm_id_hex: String,
        member_id: String,
        signer: SwarmSigningKey,
        token: SecretString,
        swarm_db: SwarmDb,
        catalog_db: SwarmCatalogDb,
        paths: &SwarmPaths,
        swarm_cfg: &crate::SwarmConfig,
    ) -> Result<Self> {
        let base_url = validate_server_url(&cfg.server_url, cfg.allow_private_endpoints)?;
        if base_url.query().is_some() || base_url.fragment().is_some() {
            return Err(policy("CAPMail server URL contains a query or fragment"));
        }
        if !valid_email_address(&cfg.address)
            || cfg.address != cfg.address.trim().to_ascii_lowercase()
        {
            return Err(policy("invalid CAPMail mailbox address"));
        }
        if !is_valid_mbx_or_bearer(token.expose_secret()) {
            return Err(policy("invalid CAPMail mailbox credential format"));
        }
        cfg.peers = cfg
            .peers
            .into_iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| valid_email_address(p) && p != &cfg.address)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let http = build_http_client(cfg.allow_private_endpoints)?;
        let bt_cfg = crate::backend::strict_swarm_bt_config(paths, swarm_cfg);
        Ok(Self {
            cfg,
            base_url,
            operator_key: None,
            http,
            swarm_id_hex: swarm_id_hex.trim().to_ascii_lowercase(),
            member_id: member_id.trim().to_ascii_lowercase(),
            signer,
            token: watch::Sender::new(Some(token)),
            swarm_db,
            catalog_db,
            bt_cfg,
            transport: RwLock::new(None),
            discovered: Mutex::new(None),
            poll_guard: Mutex::new(None),
            authenticated_poll: RwLock::new(None),
        })
    }

    /// Apply a separately obtained discovery key before the first request.
    /// This is an additional constraint. It cannot replace a stored pin.
    pub(crate) fn with_operator_key(mut self, key: Option<std::ffi::OsString>) -> Result<Self> {
        if let Some(key) = key {
            let invalid = || policy("invalid CAPMail server key pin");
            self.operator_key = Some(
                decode_ed25519_pubkey_b64(key.to_str().ok_or_else(invalid)?.trim())
                    .map_err(|_| invalid())?,
            );
            *self.discovered.get_mut() = None;
            *self.authenticated_poll.get_mut().map_err(|_| invalid())? = None;
        }
        Ok(self)
    }

    pub fn config(&self) -> &SwarmCapmailConfig {
        &self.cfg
    }

    pub(crate) fn matches_identity(&self, swarm: &str, member: &str, key: &str) -> bool {
        self.swarm_id_hex == swarm
            && self.member_id == member
            && self.signer.public_key_b64() == key
    }

    #[cfg(test)]
    pub(crate) fn has_token(&self) -> bool {
        self.token.borrow().is_some()
    }

    /// Vault refreshes are common. Only replace a changed secret. Wake all
    /// active readers even on a withdrawal followed immediately by reissue.
    pub(crate) async fn refresh_token(&self, token: Option<&SecretString>) {
        let token = token.filter(|t| is_valid_mbx_or_bearer(t.expose_secret()));
        self.token.send_if_modified(|old| {
            if old.as_ref() == token {
                return false;
            }
            *old = token.cloned();
            if let Ok(mut g) = self.authenticated_poll.write() {
                *g = None;
            }
            true
        });
    }

    pub fn attach_transport(&self, transport: Arc<SwarmPeerTransport>) {
        if let Ok(mut guard) = self.transport.write() {
            *guard = Some(transport);
        }
    }

    fn current_transport(&self) -> Option<Arc<SwarmPeerTransport>> {
        self.transport.read().ok().and_then(|g| g.clone())
    }

    async fn record_error(&self, msg: &str) {
        let cleaned = sanitize_error_text(msg);
        if let Ok(mut g) = self.authenticated_poll.write() {
            *g = None;
        }
        let _ = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_capmail_state SET last_error=?1 WHERE singleton=1",
                    [cleaned],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await;
    }

    /// Fetch and pin `/.well-known/capmail.json`, verifying `protocol == "capmail"`,
    /// epoch parity, and a valid Ed25519 server public key.
    pub async fn discover_server(&self) -> Result<(String, String)> {
        let mut stamp = self.discovered.lock().await;
        *stamp = None;
        let result = self.discover_and_pin().await;
        if let Err(e) = &result {
            self.record_error(&e.to_string()).await;
        } else {
            *stamp = Some(Instant::now());
        }
        result
    }

    async fn discover_and_pin(&self) -> Result<(String, String)> {
        let mut url = self.base_url.clone();
        let base_path = url.path().trim_end_matches('/');
        url.set_path(&format!("{base_path}/.well-known/capmail.json"));
        let resp = self
            .http
            .get(url)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|_| policy("CAPMail discovery request failed"))?;
        if resp.status() != reqwest::StatusCode::OK {
            let err = format!("CAPMail discovery returned HTTP {}", resp.status().as_u16());
            return Err(policy(err));
        }
        let header_epoch = parse_optional_strict_epoch_typed(resp.headers())
            .map_err(|(_, msg)| policy(msg.to_string()))?;
        let bytes = read_bounded_bytes(resp, MAX_CAPMAIL_RESPONSE_BYTES).await?;
        let doc: CapmailDiscoverySubset = serde_json::from_slice(&bytes)
            .map_err(|_| policy("invalid CAPMail discovery document"))?;
        if doc.protocol != "capmail" {
            return Err(policy("unexpected CAPMail discovery protocol"));
        }
        let epoch = if doc.protocol_epoch > 0 {
            doc.protocol_epoch
        } else {
            header_epoch.unwrap_or(0)
        };
        if epoch != CAPMAIL_PROTOCOL_EPOCH {
            return Err(policy(format!(
                "CAPMail protocol epoch mismatch: got {epoch}, expected {CAPMAIL_PROTOCOL_EPOCH}"
            )));
        }
        if let Some(he) = header_epoch {
            if doc.protocol_epoch > 0 && doc.protocol_epoch != he {
                return Err(policy("CAPMail discovery epoch header mismatch"));
            }
        }
        let pk = decode_ed25519_pubkey_b64(&doc.identity_public_key)
            .map_err(|_| policy("CAPMail discovery returned invalid Ed25519 key"))?;
        if self.operator_key.is_some_and(|expected| expected != pk) {
            return Err(policy("CAPMail discovery key differs from operator pin"));
        }
        let domain = doc.domain.trim().to_ascii_lowercase();
        if !self
            .cfg
            .address
            .split_once('@')
            .is_some_and(|(_, d)| d.eq_ignore_ascii_case(&domain))
        {
            return Err(policy("CAPMail discovery mailbox domain mismatch"));
        }
        let pubkey_b64 = doc.identity_public_key.clone();
        let server_url = self.base_url.as_str().trim_end_matches('/').to_owned();
        let domain_db = domain.clone();
        let pk_db = pubkey_b64.clone();
        self
            .swarm_db
            .call_conn(move |conn| {
                // Discovery is public. Replaying a known document at a
                // different endpoint must never redirect an existing bearer.
                let existing: (Option<String>, Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT server_url, server_domain, server_pubkey_b64 FROM swarm_capmail_state WHERE singleton=1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(db_err)?;
                match existing {
                    (None, None, None) => {}
                    (Some(url), Some(domain), Some(key)) if domain == domain_db
                        && key == pk_db && Url::parse(&url).is_ok_and(|old| {
                            old.as_str().trim_end_matches('/') == server_url
                        }) => return Ok(()),
                    _ => return Err(policy("CAPMail server endpoint or identity changed without rotation")),
                }
                conn.execute(
                    "UPDATE swarm_capmail_state \
                     SET server_url=?1, server_domain=?2, server_pubkey_b64=?3 \
                     WHERE singleton=1",
                    params![server_url, domain_db, pk_db],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await?;
        Ok((domain, pubkey_b64))
    }

    /// The witnessed certificate binds this node to one mailbox. A standing
    /// lease may lapse while the mailbox remains available for control traffic.
    async fn verify_local_binding(&self) -> Result<()> {
        let invalid = || policy("CAPMail mailbox does not match enrolled identity");
        let (swarm, member, key, raw, witnesses): (String, String, String, String, String) = self.swarm_db
            .call_conn(|conn| {
                conn.query_row(
                    "SELECT i.swarm_id, i.member_id, i.node_pubkey_b64, c.member_cert_json,
                            (SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1)
                     FROM swarm_identity i JOIN swarm_controls c USING(singleton)
                     WHERE i.singleton=1 AND c.member_cert_json IS NOT NULL AND NOT EXISTS(
                       SELECT 1 FROM swarm_revocation_deltas
                       WHERE target_id IN (i.member_id, i.node_pubkey_b64, i.cluster_supernode_id, i.sponsor_cert_id))",
                    [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                ).optional().map_err(db_err)?.ok_or_else(|| policy("CAPMail enrollment missing or revoked"))
            }).await?;
        let cert: SwarmMemberCert = serde_json::from_str(&raw).map_err(|_| invalid())?;
        let now = Utc::now();
        // Same address encoding as PeerBeacon and the standalone issuer.
        if !self.matches_identity(&swarm, &member, &key)
            || cert.cert_id.to_string() != member
            || cert.member_ed25519_pubkey_b64 != key
            || cert.capmail_commitment
                != blake3::hash(self.cfg.address.as_bytes()).to_hex().as_str()
        {
            return Err(invalid());
        }
        let roster: Vec<SwarmSupernodeCert> =
            serde_json::from_str(&witnesses).map_err(|_| invalid())?;
        self.verify_witnesses(&cert, &roster, now)
    }

    fn verify_witnesses(
        &self,
        cert: &SwarmMemberCert,
        roster: &[SwarmSupernodeCert],
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        if cert.issued_at > now
            || cert.expires_at <= now
            || cert
                .expires_at
                .checked_add_signed(ChronoDuration::seconds(
                    monarr_swarm_crypto::CLOCK_SKEW_SECS,
                ))
                .is_none()
            || !roster
                .iter()
                .any(|sn| sn.cert_id == cert.cluster_anchor_cert_id)
            || roster
                .iter()
                .any(|sn| sn.issued_at > now || sn.expires_at <= now)
            || cert.verify(&self.swarm_id_hex, roster, now).is_err()
        {
            return Err(policy("CAPMail certificate outside current trust"));
        }
        Ok(())
    }

    async fn select_mailbox(
        &self,
        mut credential: watch::Receiver<Option<SecretString>>,
    ) -> Result<SelectedMailbox> {
        self.verify_local_binding().await?;
        // Includes startup, periodic beacons and manual API callers. A failed
        // pin check must never be followed by a request bearing the token.
        let fresh =
            self.discovered.lock().await.is_some_and(|t| {
                t.elapsed() < Duration::from_secs(self.cfg.poll_secs.clamp(5, 60))
            });
        if !fresh {
            self.discover_server().await?;
        }
        let mut url = self.base_url.clone();
        let base_path = url.path().trim_end_matches('/');
        url.set_path(&format!("{base_path}/mcp"));
        let bearer = credential
            .borrow()
            .clone()
            .ok_or_else(|| policy("CAPMail mailbox token unavailable"))?;
        tokio::select! {
            biased;
            _ = credential.changed() => return Err(policy("CAPMail credential changed")),
            result = access::verify_selection(&self.http, &url, &bearer, &self.cfg.address) => result?,
        }
        Ok(SelectedMailbox { url, credential })
    }

    async fn mcp_call(
        &self,
        selection: &SelectedMailbox,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value> {
        // Identity can change while the provider processes the folder probes.
        self.verify_local_binding().await?;
        let rpc_body = json!({
            "jsonrpc": "2.0",
            "id": Uuid::new_v4().to_string(),
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        let mut credential = selection.credential.clone();
        let request = {
            let current = credential.borrow();
            if current.has_changed() {
                return Err(policy("CAPMail credential changed"));
            }
            let token = current
                .as_ref()
                .ok_or_else(|| policy("CAPMail mailbox token unavailable"))?;
            self.http
                .post(selection.url.clone())
                .header("accept", "application/json")
                .bearer_auth(token.expose_secret())
                .json(&rpc_body)
        };
        let bytes = tokio::select! {
            biased;
            _ = credential.changed() => return Err(policy("CAPMail credential changed")),
            result = async {
                let resp = request.send().await.map_err(|_| policy("CAPMail MCP request failed"))?;
                if resp.status() != reqwest::StatusCode::OK {
                    return Err(policy(format!("CAPMail MCP {tool_name} returned HTTP {}",resp.status().as_u16())));
                }
                read_bounded_bytes(resp, MAX_CAPMAIL_RESPONSE_BYTES).await
            } => result?,
        };
        if credential.borrow().has_changed() {
            return Err(policy("CAPMail credential changed"));
        }
        let env: Value =
            serde_json::from_slice(&bytes).map_err(|_| policy("invalid CAPMail MCP JSON"))?;
        if env["jsonrpc"] != "2.0" || env["id"] != rpc_body["id"] {
            return Err(policy("CAPMail MCP reply does not match request"));
        }
        let payload = decode_mcp_tool_payload(&env)?;
        if payload
            .get("mailbox")
            .is_some_and(|mb| mb != &self.cfg.address)
        {
            return Err(policy("CAPMail MCP mailbox mismatch"));
        }
        if tool_name == "send_mail" {
            // A provider can return an approval or quarantine record with
            // HTTP 200. Neither completes the outbound action.
            let accepted = match payload.get("disposition") {
                Some(d) => matches!(
                    d.as_str(),
                    Some(
                        "delivered_local"
                            | "delivered_capmail_verified"
                            | "queued_outbound"
                            | "delivered_and_queued"
                    )
                ),
                None => payload["uid"].as_u64().is_some_and(|uid| uid > 0),
            };
            if !accepted {
                return Err(policy("CAPMail MCP send was not accepted"));
            }
        }
        Ok(payload)
    }

    /// Sign `msg` inside `SigEnvelope` (`DOMAIN_SWARM_CAPMAIL`) and deliver via `send_mail`.
    pub async fn send_signed_message(&self, to: &str, msg: SwarmCapmailMessage) -> Result<()> {
        self.ping_targets(Some(to)).await?;
        self.send_to_approved(to, msg).await
    }

    async fn send_to_approved(&self, to: &str, msg: SwarmCapmailMessage) -> Result<()> {
        let dest = to.trim().to_ascii_lowercase();
        if !self.cfg.peers.contains(&dest) {
            return Err(policy("invalid CAPMail recipient address"));
        }
        msg.check_wire_fields(DOMAIN_SWARM_CAPMAIL)?;
        let kind = msg.kind_label();
        let nonce = msg.nonce().to_string();
        let envelope =
            SigEnvelope::sign(&self.signer, DOMAIN_SWARM_CAPMAIL, &self.swarm_id_hex, msg)
                .map_err(|_| policy("failed signing CAPMail envelope"))?;
        let raw = envelope
            .to_bounded_json()
            .map_err(|_| policy("CAPMail envelope exceeded bounded size"))?;
        let encoded = B64URL.encode(&raw);
        let body = format!("{CAPMAIL_ENVELOPE_PREFIX}{encoded}");
        if body.len() > MAX_CAPMAIL_ENVELOPE_BYTES {
            return Err(policy("encoded CAPMail envelope exceeds 64 KiB cap"));
        }
        let subject = format!(
            "[mycelium-v2:{kind}] {}",
            nonce.chars().take(12).collect::<String>()
        );
        let args = json!({
            "from": self.cfg.address,
            "to": dest,
            "subject": subject,
            "body": body,
            "idempotency_key": format!("myc-{kind}-{nonce}"),
        });
        let send = async {
            let selection = self.select_mailbox(self.token.subscribe()).await?;
            self.mcp_call(&selection, "send_mail", args).await
        }
        .await;
        if let Err(err) = send {
            self.record_error(&err.to_string()).await;
            return Err(err);
        }
        Ok(())
    }

    /// Broadcast a signed `PeerBeacon` (embedding local `SwarmMemberCert`) to configured peers.
    pub async fn broadcast_beacon(&self) -> Result<usize> {
        let cert_json: Option<String> = self
            .swarm_db
            .call_conn(|conn| {
                conn.query_row(
                    "SELECT member_cert_json FROM swarm_controls WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        let Some(raw_cert) = cert_json else {
            return Err(policy("local membership certificate missing for beacon"));
        };
        let cert: SwarmMemberCert = serde_json::from_str(&raw_cert)
            .map_err(|_| policy("invalid local membership certificate"))?;
        let peers = self.known_peer_addresses().await?;
        let now = Utc::now();
        let mut sent = 0usize;
        for peer in &peers {
            let msg = SwarmCapmailMessage::PeerBeacon {
                member_id: self.member_id.clone(),
                capmail_address: String::new(),
                p2p_addr: self.cfg.p2p_advertise.clone(),
                cert: cert.clone(),
                sent_at_ms: now.timestamp_millis(),
                nonce: Uuid::new_v4().to_string(),
            };
            self.send_to_approved(peer, msg).await?;
            sent += 1;
        }
        let stamp = now.to_rfc3339();
        let _ = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_capmail_state SET last_beacon_at=?1 WHERE singleton=1",
                    [stamp],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await;
        Ok(sent)
    }

    /// Send a signed `DirectPing` to `target_address` and record the outbound `ping_id`.
    pub async fn ping_peer(&self, target_address: &str) -> Result<String> {
        let dest = target_address.trim().to_ascii_lowercase();
        self.ping_targets(Some(&dest)).await?;
        let now = Utc::now();
        let ping_id = Uuid::new_v4().to_string();
        let exp = (now + ChronoDuration::milliseconds(MAX_CLOCK_SKEW_MS)).to_rfc3339();
        let guard = ping_guard(&dest, &ping_id, now.timestamp_millis());
        if !self
            .swarm_db
            .record_replay_guard("capmail_ping_out".into(), guard, exp)
            .await?
        {
            return Err(policy("duplicate CAPMail ping"));
        }
        let msg = SwarmCapmailMessage::DirectPing {
            ping_id: ping_id.clone(),
            from_member_id: self.member_id.clone(),
            from_address: String::new(),
            sent_at_ms: now.timestamp_millis(),
            nonce: Uuid::new_v4().to_string(),
        };
        self.send_to_approved(&dest, msg).await?;
        let sent_rfc = now.to_rfc3339();
        let commitment = blake3::hash(dest.as_bytes()).to_hex().to_string();
        let _ = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_capmail_peers SET last_ping_sent_at=?1
                    WHERE member_id IN (SELECT member_id FROM swarm_member_keys
                    WHERE lower(json_extract(cert_json, '$.capmail_commitment'))=?2)",
                    params![sent_rfc, commitment],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await;
        Ok(ping_id)
    }

    /// Announce an active local catalog release (`info_hash_v1`) to all known peers.
    pub async fn announce_release(&self, info_hash_v1: &str) -> Result<usize> {
        let ih = info_hash_v1.trim().to_ascii_lowercase();
        if ih.len() != 40 || !ih.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(policy("invalid info_hash_v1"));
        }
        let lookup = ih.clone();
        let row: Option<(String, String)> = self
            .catalog_db
            .call_conn(move |conn| {
                conn.query_row(
                    "SELECT manifest_json, raw_info_sha256 FROM catalog_releases \
                     WHERE info_hash_v1=?1 AND quarantined_state='active'",
                    [lookup],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        let Some((manifest_json, raw_info_sha256)) = row else {
            return Err(MonarrError::NotFound(
                "active catalog release not found".into(),
            ));
        };
        let torrent_bytes_b64 = match self
            .catalog_db
            .get_cached_torrent(raw_info_sha256, None)
            .await?
        {
            Some(bytes)
                if bytes.len() <= MAX_ANNOUNCED_TORRENT_BYTES && !privacy::mailbox_in(&bytes) =>
            {
                let b64 = B64URL.encode(&bytes);
                (manifest_json.len().saturating_add(b64.len()) <= 11 * 1024).then_some(b64)
            }
            _ => None,
        };
        let peers = self.known_peer_addresses().await?;
        let now = Utc::now().timestamp_millis();
        let mut sent = 0usize;
        for peer in &peers {
            let msg = SwarmCapmailMessage::CatalogAnnounce {
                manifest_json: manifest_json.clone(),
                torrent_bytes_b64: torrent_bytes_b64.clone(),
                sent_at_ms: now,
                nonce: Uuid::new_v4().to_string(),
            };
            self.send_to_approved(peer, msg).await?;
            sent += 1;
        }
        Ok(sent)
    }

    async fn load_active_roster(&self) -> Result<Vec<SwarmSupernodeCert>> {
        let raw: Option<String> = self
            .swarm_db
            .call_conn(|conn| {
                conn.query_row(
                    "SELECT supernode_roster_json FROM swarm_governance_epochs \
                     ORDER BY epoch_num DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        let json_str = raw.ok_or_else(|| policy("governance roster missing"))?;
        serde_json::from_str(&json_str).map_err(|_| policy("invalid governance roster JSON"))
    }

    async fn check_peer_revocations(
        &self,
        member_id: &str,
        key: &str,
        cert: Option<&SwarmMemberCert>,
    ) -> Result<()> {
        let member = member_id.to_owned();
        let key = key.to_owned();
        let cluster = cert.map(|c| c.cluster_anchor_cert_id.to_string());
        let sponsor = cert.map(|c| c.parent_id.to_string());
        let revoked: bool = self
            .swarm_db
            .call_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas
                 WHERE target_id=?1 OR lower(target_id) IN (?2,?3,?4))",
                    params![key, member, cluster, sponsor],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await?;
        if revoked {
            return Err(policy("CAPMail sender revoked"));
        }
        Ok(())
    }

    // A previous beacon identifies a candidate, not an indefinite grant.
    // Re-evaluate the exact signed certificate at the time of each message.
    async fn trusted_sender(
        &self,
        member: &str,
        address: Option<&str>,
        now: chrono::DateTime<Utc>,
    ) -> Result<([u8; 32], String)> {
        let id = member.to_owned();
        let stored: Option<(String, String)> =
            self.swarm_db
                .call_conn(move |conn| {
                    conn.query_row(
                "SELECT node_pubkey_b64,cert_json FROM swarm_member_keys WHERE member_id=?1",
                [id], |r| Ok((r.get(0)?,r.get(1)?))
            ).optional().map_err(db_err)
                })
                .await?;
        let roster = self.load_active_roster().await?;
        let invalid = || policy("untrusted CAPMail sender");
        let (key, commitment) = if let Some((pk, raw)) = stored {
            let cert: SwarmMemberCert = serde_json::from_str(&raw).map_err(|_| invalid())?;
            if cert.cert_id.to_string() != member || cert.member_ed25519_pubkey_b64 != pk {
                return Err(invalid());
            }
            self.verify_witnesses(&cert, &roster, now)?;
            self.check_peer_revocations(member, &pk, Some(&cert))
                .await?;
            (pk, cert.capmail_commitment)
        } else {
            let sn = roster
                .iter()
                .find(|sn| sn.cert_id.to_string() == member)
                .ok_or_else(|| MonarrError::NotFound("CAPMail sender has no beacon".into()))?;
            if sn.issued_at > now || sn.expires_at <= now {
                return Err(invalid());
            }
            self.check_peer_revocations(member, &sn.ed25519_pubkey_b64, None)
                .await?;
            (sn.ed25519_pubkey_b64.clone(), sn.capmail_commitment.clone())
        };
        let route = self.resolve_route(&commitment, address)?;
        Ok((
            decode_ed25519_pubkey_b64(&key).map_err(|_| invalid())?,
            route,
        ))
    }

    async fn register_peer_in_transport(&self, member_id: &str, pk: [u8; 32], p2p: Option<&str>) {
        let Some(transport) = self.current_transport() else {
            return;
        };
        let _ = transport.register_peer_pubkey(member_id, pk).await;
        if let Some(addr_str) = p2p.and_then(valid_p2p_addr) {
            transport.register_peer_endpoint(&addr_str).await;
        }
    }

    async fn replay_seen(&self, scope: &'static str, key: &str) -> Result<bool> {
        let key = key.to_owned();
        self.swarm_db
            .call_conn(move |c| {
                c.query_row(
                "SELECT EXISTS(SELECT 1 FROM swarm_replay_guards WHERE scope=?1 AND nonce_id=?2)",
                params![scope,key],
                |r| r.get(0),
            ).map_err(db_err)
            })
            .await
    }

    // Muddle Box returns newest-first pages with an exclusive before_uid cursor.
    // Always visit the tip. Bound historical work to one additional page per
    // cycle, including on a mailbox that predates this installation.
    async fn inbox_page(
        &self,
        selection: &SelectedMailbox,
        before: Option<u32>,
    ) -> Result<(BTreeSet<u32>, Option<u32>)> {
        let mut args = json!({"mailbox":self.cfg.address,"folder":"INBOX","limit":50});
        if let Some(uid) = before {
            args["before_uid"] = json!(uid);
        }
        let page = self.mcp_call(selection, "list_messages", args).await?;
        let invalid = || policy("invalid CAPMail inbox page");
        let items = page["messages"].as_array().ok_or_else(invalid)?;
        if items.len() > 50
            || page
                .get("count")
                .is_some_and(|n| n.as_u64() != Some(items.len() as u64))
            || page.get("folder").is_some_and(|name| name != "INBOX")
        {
            return Err(invalid());
        }
        let mut uids = BTreeSet::new();
        for row in items {
            let uid =
                u32::try_from(row["uid"].as_u64().ok_or_else(invalid)?).map_err(|_| invalid())?;
            if uid == 0 || before.is_some_and(|limit| uid >= limit) || !uids.insert(uid) {
                return Err(invalid());
            }
        }
        let next = match &page["next_before_uid"] {
            Value::Null => None,
            v => {
                let uid = u32::try_from(v.as_u64().ok_or_else(invalid)?).map_err(|_| invalid())?;
                if uids.first() != Some(&uid) {
                    return Err(invalid());
                }
                Some(uid)
            }
        };
        Ok((uids, next))
    }

    /// Only a complete, authenticated inbox poll establishes connectivity.
    /// Discovery and sends establish neither receipt nor swarm membership.
    pub async fn poll_inbox_once(&self) -> Result<usize> {
        let mut cursor = self.poll_guard.lock().await;
        let mut credential = self.token.subscribe();
        let attempt = credential.clone();
        let result = tokio::select! {
            biased;
            _ = credential.changed() => return Err(policy("CAPMail credential changed")),
            result = self.poll_inbox(&mut cursor, attempt) => result,
        };
        if let Err(e) = &result {
            self.record_error(&e.to_string()).await;
        } else {
            let current = credential.borrow();
            if current.has_changed() || current.is_none() {
                return Err(policy("CAPMail credential changed"));
            }
            if let Ok(mut g) = self.authenticated_poll.write() {
                *g = Some(Instant::now());
            }
        }
        result
    }

    async fn poll_inbox(
        &self,
        cursor: &mut Option<u32>,
        credential: watch::Receiver<Option<SecretString>>,
    ) -> Result<usize> {
        if let Some(transport) = self.current_transport() {
            let _ = transport.refresh_peer_addrs().await;
        }
        let selection = self.select_mailbox(credential.clone()).await?;
        let (mut uids, next) = self.inbox_page(&selection, None).await?;
        let mut pending = false;
        if let Some(limit) = next {
            let before = cursor.unwrap_or(limit).min(limit);
            match self.inbox_page(&selection, Some(before)).await {
                Ok((older, next)) => {
                    uids.extend(older);
                    *cursor = next;
                }
                Err(_) => {
                    *cursor = None;
                    pending = true;
                }
            }
        } else {
            *cursor = None;
        }
        let mut processed = 0usize;
        // A bad read or transient handler failure must not block later UIDs,
        // including a beacon that supplies a previously missing sender key.
        for uid in uids {
            match self.poll_message(&selection, uid).await {
                Ok(accepted) => processed += usize::from(accepted),
                Err(_) => {
                    debug!(uid, "CAPMail message pending retry");
                    pending = true;
                }
            }
        }
        if pending {
            return Err(policy("CAPMail inbox incomplete, pending retry"));
        }
        self.verify_local_binding().await?;
        let poll_rfc = Utc::now().to_rfc3339();
        self.swarm_db
            .call_conn(move |conn| {
                let current = credential.borrow();
                if current.has_changed() || current.is_none() {
                    return Err(policy("CAPMail credential changed"));
                }
                conn.execute(
                    "UPDATE swarm_capmail_state SET last_poll_at=?1, last_error=NULL WHERE singleton=1",
                    [poll_rfc],
                ).map_err(db_err)?;
                Ok(())
            })
            .await?;
        Ok(processed)
    }

    async fn poll_message(&self, selection: &SelectedMailbox, uid: u32) -> Result<bool> {
        let uid_key = format!("inbox:{uid}");
        if self.replay_seen("capmail_uid", &uid_key).await? {
            return Ok(false);
        }
        let read = self
            .mcp_call(
                selection,
                "read_message",
                json!({
                    "mailbox":self.cfg.address, "folder":"INBOX", "uid":uid
                }),
            )
            .await?;
        if read["metadata"]["uid"].as_u64() != Some(u64::from(uid)) {
            return Err(policy("CAPMail read response UID mismatch"));
        }
        let now = Utc::now();
        let body = if read["is_ciphertext"] == true
            || read["body_quarantined"] == true
            || read["body_truncated"] == true
        {
            // These are not available signed control messages. Never request
            // raw data or an override of the provider's quarantine decision.
            ""
        } else {
            read["body_text"]
                .as_str()
                .ok_or_else(|| policy("CAPMail read response missing body"))?
        };
        let env = extract_capmail_envelope_b64(body)
            .and_then(|(domain, b64)| {
                let bytes = B64URL.decode(b64.as_bytes()).ok()?;
                SigEnvelope::<SwarmCapmailMessage>::from_bounded_json(&bytes)
                    .ok()
                    .filter(|env| env.domain_tag == domain)
            })
            .filter(|env| {
                env.swarm_id_hex == self.swarm_id_hex
                    && now.timestamp_millis().abs_diff(env.payload.sent_at_ms())
                        <= MAX_CLOCK_SKEW_MS as u64
            });
        let accepted = if let Some(env) = env {
            match self.handle_verified_message(env, now).await {
                Ok(()) => true,
                // A sender's beacon can arrive later. Defer only while the
                // original timestamp remains eligible, without treating an
                // untrusted sender as an outage or granting them any rights.
                Err(MonarrError::NotFound(_)) => return Ok(false),
                // Invalid signatures, revoked peers, stale and replayed mail
                // are terminal. Transport and storage failures are retryable.
                Err(MonarrError::Policy(_)) => false,
                Err(e) => return Err(e),
            }
        } else {
            false
        };
        let exp = (now + ChronoDuration::days(REPLAY_TTL_DAYS)).to_rfc3339();
        self.swarm_db
            .record_replay_guard("capmail_uid".into(), uid_key, exp)
            .await?;
        Ok(accepted)
    }

    async fn handle_verified_message(
        &self,
        env: SigEnvelope<SwarmCapmailMessage>,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let domain = env.domain_tag.as_str();
        env.payload.check_wire_fields(domain)?;
        let nonce = env.payload.nonce().to_string();
        let exp = (now + ChronoDuration::days(REPLAY_TTL_DAYS)).to_rfc3339();
        let now_rfc = now.to_rfc3339();

        match env.payload.clone() {
            SwarmCapmailMessage::PeerBeacon {
                member_id,
                capmail_address,
                p2p_addr,
                cert,
                ..
            } => {
                let norm_id = member_id.trim().to_ascii_lowercase();
                if norm_id == self.member_id
                    || cert.cert_id.to_string().to_ascii_lowercase() != norm_id
                {
                    return Err(policy("invalid or self PeerBeacon"));
                }
                self.resolve_route(&cert.capmail_commitment, Some(&capmail_address))?;
                let roster = self.load_active_roster().await?;
                self.verify_witnesses(&cert, &roster, now)?;
                self.check_peer_revocations(&norm_id, &cert.member_ed25519_pubkey_b64, Some(&cert))
                    .await?;
                let pk = decode_ed25519_pubkey_b64(&cert.member_ed25519_pubkey_b64)
                    .map_err(|_| policy("invalid PeerBeacon pubkey"))?;
                validate_ed25519_pubkey(&pk).map_err(|_| policy("degenerate PeerBeacon pubkey"))?;
                env.verify(&pk, domain, &self.swarm_id_hex)
                    .map_err(|_| policy("PeerBeacon signature rejected"))?;
                let replay_key = format!("{norm_id}:{nonce}");

                let clean_p2p = p2p_addr.as_deref().and_then(valid_p2p_addr);
                let cert_json =
                    serde_json::to_string(&cert).map_err(|_| policy("cert serialization"))?;
                let pk_b64 = cert.member_ed25519_pubkey_b64.clone();
                let id_db = norm_id.clone();
                let p2p_db = clean_p2p.clone();
                let ts_db = now_rfc.clone();
                self.swarm_db
                    .call_conn(move |conn| {
                        let conn = conn.transaction().map_err(db_err)?;
                        remember_rx(&conn, &replay_key, &exp)?;
                        conn.execute(
                            "INSERT INTO swarm_member_keys(member_id, node_pubkey_b64, cert_json, updated_at) \
                             VALUES(?1, ?2, ?3, ?4) \
                             ON CONFLICT(member_id) DO UPDATE SET \
                                node_pubkey_b64=excluded.node_pubkey_b64, \
                                cert_json=excluded.cert_json, \
                                updated_at=excluded.updated_at",
                            params![id_db, pk_b64, cert_json, ts_db],
                        )
                        .map_err(db_err)?;
                        conn.execute(
                            "INSERT INTO swarm_capmail_peers(member_id, node_pubkey_b64, p2p_addr, last_beacon_at, last_seen_at) \
                             VALUES(?1, ?2, ?3, ?4, ?4) \
                             ON CONFLICT(member_id) DO UPDATE SET \
                                node_pubkey_b64=excluded.node_pubkey_b64, \
                                p2p_addr=COALESCE(excluded.p2p_addr, swarm_capmail_peers.p2p_addr), \
                                last_beacon_at=excluded.last_beacon_at, \
                                last_seen_at=excluded.last_seen_at",
                            params![id_db, pk_b64, p2p_db, ts_db],
                        )
                        .map_err(db_err)?;
                        conn.commit().map_err(db_err)
                    })
                    .await?;
                self.register_peer_in_transport(&norm_id, pk, clean_p2p.as_deref())
                    .await;
                info!("verified CAPMail PeerBeacon");
                Ok(())
            }
            SwarmCapmailMessage::DirectPing {
                ping_id,
                from_member_id,
                from_address,
                sent_at_ms,
                ..
            } => {
                let norm_id = from_member_id.trim().to_ascii_lowercase();
                if norm_id == self.member_id {
                    return Err(policy("invalid DirectPing sender"));
                }
                let (pk, reply_to) = self
                    .trusted_sender(&norm_id, Some(&from_address), now)
                    .await?;
                env.verify(&pk, domain, &self.swarm_id_hex)
                    .map_err(|_| policy("DirectPing signature rejected"))?;
                self.ping_targets(Some(&reply_to)).await?;
                let replay_key = format!("{norm_id}:{nonce}");
                if self.replay_seen("capmail_rx", &replay_key).await? {
                    return Err(policy("replayed CAPMail message"));
                }
                // Preserve both the idempotency key and the signed response
                // bytes across timeouts and crashes, even if the server accepted
                // the first send. This pending entry never counts as delivery.
                let pending = blake3::hash(replay_key.as_bytes()).to_hex().to_string();
                let pending_db = pending.clone();
                let responded_at_ms = self
                    .swarm_db
                    .call_conn(move |c| {
                        let until =
                            (now + ChronoDuration::milliseconds(MAX_CLOCK_SKEW_MS)).to_rfc3339();
                        c.execute(
                            "INSERT OR IGNORE INTO swarm_replay_guards(scope,nonce_id,expires_at)
                        VALUES ('capmail_pong_pending', ?1, ?2)",
                            params![pending_db, until],
                        )
                        .map_err(db_err)?;
                        let deadline: String = c
                            .query_row(
                                "SELECT expires_at FROM swarm_replay_guards
                        WHERE scope='capmail_pong_pending' AND nonce_id=?1",
                                [pending_db],
                                |r| r.get(0),
                            )
                            .map_err(db_err)?;
                        chrono::DateTime::parse_from_rfc3339(&deadline)
                            .map(|t| t.timestamp_millis().saturating_sub(MAX_CLOCK_SKEW_MS))
                            .map_err(|_| {
                                MonarrError::Database(
                                    "invalid CAPMail pending pong deadline".into(),
                                )
                            })
                    })
                    .await?;
                let pong = SwarmCapmailMessage::DirectPong {
                    ping_id,
                    from_member_id: self.member_id.clone(),
                    from_address: String::new(),
                    echoed_sent_at_ms: sent_at_ms,
                    responded_at_ms,
                    nonce: pending.clone(),
                };
                self.send_to_approved(&reply_to, pong)
                    .await
                    .map_err(|_| MonarrError::Network("CAPMail response pending".into()))?;
                self.swarm_db
                    .call_conn(move |c| {
                        let tx = c.transaction().map_err(db_err)?;
                        remember_rx(&tx, &replay_key, &exp)?;
                        tx.execute(
                            "DELETE FROM swarm_replay_guards WHERE scope='capmail_pong_pending'
                        AND nonce_id=?1",
                            [pending],
                        )
                        .map_err(db_err)?;
                        tx.execute(
                            "UPDATE swarm_capmail_peers SET last_seen_at=?1 WHERE member_id=?2",
                            params![now_rfc, norm_id],
                        )
                        .map_err(db_err)?;
                        tx.commit().map_err(db_err)
                    })
                    .await
            }
            SwarmCapmailMessage::DirectPong {
                ping_id,
                from_member_id,
                from_address,
                echoed_sent_at_ms,
                ..
            } => {
                let norm_id = from_member_id.trim().to_ascii_lowercase();
                if norm_id == self.member_id {
                    return Err(policy("self DirectPong rejected"));
                }
                let (pk, route) = self
                    .trusted_sender(&norm_id, Some(&from_address), now)
                    .await?;
                env.verify(&pk, domain, &self.swarm_id_hex)
                    .map_err(|_| policy("DirectPong signature rejected"))?;
                let replay_key = format!("{norm_id}:{nonce}");

                let guard = ping_guard(&route, &ping_id, echoed_sent_at_ms);
                let rtt_ms = now
                    .timestamp_millis()
                    .saturating_sub(echoed_sent_at_ms)
                    .max(0);
                self.swarm_db
                    .call_conn(move |conn| {
                        let tx = conn.transaction().map_err(db_err)?;
                        remember_rx(&tx, &replay_key, &exp)?;
                        let deleted = tx.execute(
                            "DELETE FROM swarm_replay_guards WHERE scope='capmail_ping_out' AND nonce_id=?1 AND expires_at>?2",
                            params![guard,now_rfc],
                        ).map_err(db_err)?;
                        if deleted != 1 {
                            return Err(policy("unsolicited DirectPong rejected"));
                        }
                        tx.execute(
                            "UPDATE swarm_capmail_peers SET last_pong_rtt_ms=?1, last_seen_at=?2 WHERE member_id=?3",
                            params![rtt_ms, now_rfc, norm_id],
                        )
                        .map_err(db_err)?;
                        tx.commit().map_err(db_err)
                    })
                    .await?;
                info!(rtt_ms, "verified CAPMail DirectPong");
                Ok(())
            }
            SwarmCapmailMessage::CatalogAnnounce {
                manifest_json,
                torrent_bytes_b64,
                ..
            } => {
                let pk = decode_ed25519_pubkey_b64(&env.signer_pubkey_b64)
                    .map_err(|_| policy("invalid CatalogAnnounce signer pubkey"))?;
                env.verify(&pk, domain, &self.swarm_id_hex)
                    .map_err(|_| policy("CatalogAnnounce signature rejected"))?;
                let manifest = ReleaseManifest::from_bounded_json(manifest_json.as_bytes())?;
                manifest.verify(&pk, &self.swarm_id_hex)?;
                let payload = manifest.payload();
                let sender_id = payload.uploader_id.to_ascii_lowercase();
                if sender_id == self.member_id
                    || self.trusted_sender(&sender_id, None, now).await?.0 != pk
                {
                    return Err(policy(
                        "CatalogAnnounce uploader_id does not match an active peer",
                    ));
                }
                let replay_key = format!("{sender_id}:{nonce}");
                if self.replay_seen("capmail_rx", &replay_key).await? {
                    return Err(policy("replayed CAPMail message"));
                }
                let expected_raw_sha = payload.raw_info_sha256.clone();
                let info_hash_v1 = payload.info_hash_v1.clone();
                let mut rel_input = payload.to_catalog_release_input(
                    manifest_json,
                    manifest.publisher_sig_b64().to_string(),
                )?;
                let resolved_seq: i64 = self
                    .catalog_db
                    .call_conn({
                        let ih = info_hash_v1.clone();
                        let desired = rel_input.log_seq;
                        move |conn| {
                            let conflict: bool = conn
                                .query_row(
                                    "SELECT EXISTS(SELECT 1 FROM catalog_releases WHERE log_seq=?1 AND info_hash_v1<>?2)",
                                    params![desired, ih],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            if !conflict {
                                return Ok(desired);
                            }
                            let max_seq: i64 = conn
                                .query_row(
                                    "SELECT COALESCE(MAX(log_seq), 0) + 1 FROM catalog_releases",
                                    [],
                                    |r| r.get(0),
                                )
                                .map_err(db_err)?;
                            Ok(max_seq)
                        }
                    })
                    .await?;
                rel_input.log_seq = resolved_seq;
                self.catalog_db.upsert_release(rel_input).await?;
                self.catalog_db
                    .call_conn({
                        let ts = now_rfc.clone();
                        let peer = sender_id.clone();
                        let head = expected_raw_sha.clone();
                        move |conn| {
                            conn.execute(
                                "INSERT INTO catalog_sync_state(singleton, merkle_head_hex, log_seq, last_synced_at, last_peer_id) \
                                 VALUES(1, ?1, ?2, ?3, ?4) \
                                 ON CONFLICT(singleton) DO UPDATE SET \
                                    merkle_head_hex=excluded.merkle_head_hex, \
                                    log_seq=MAX(catalog_sync_state.log_seq, excluded.log_seq), \
                                    last_synced_at=excluded.last_synced_at, \
                                    last_peer_id=excluded.last_peer_id",
                                params![head, resolved_seq, ts, peer],
                            )
                            .map_err(db_err)?;
                            Ok(())
                        }
                    })
                    .await?;
                if let Some(t_b64) = torrent_bytes_b64 {
                    if let Ok(t_bytes) = B64URL.decode(t_b64.as_bytes()) {
                        let bt_cfg = self.bt_cfg.clone();
                        let verified = tokio::task::spawn_blocking(move || {
                            let meta = crate::backend::validate_swarm_metainfo(&t_bytes, &bt_cfg)?;
                            let (_, raw_info_opt) =
                                monarr_metainfo::bencode::decode_with_raw_info(&t_bytes)
                                    .map_err(|_| policy("invalid announced torrent bencode"))?;
                            let raw_info = raw_info_opt
                                .ok_or_else(|| policy("announced torrent missing info dict"))?;
                            let raw_sha =
                                hex::encode(<sha2::Sha256 as sha2::Digest>::digest(raw_info));
                            Ok::<_, MonarrError>((meta, raw_sha, t_bytes))
                        })
                        .await;
                        if let Ok(Ok((meta, raw_sha, t_bytes))) = verified {
                            if meta.info_hash_v1_hex == info_hash_v1 && raw_sha == expected_raw_sha
                            {
                                let _ = self
                                    .catalog_db
                                    .put_cached_torrent(expected_raw_sha, t_bytes, None)
                                    .await;
                            }
                        }
                    }
                }
                self.swarm_db
                    .call_conn(move |conn| {
                        let tx = conn.transaction().map_err(db_err)?;
                        remember_rx(&tx, &replay_key, &exp)?;
                        tx.execute(
                            "UPDATE swarm_capmail_peers SET last_seen_at=?1 WHERE member_id=?2",
                            params![now_rfc, sender_id],
                        )
                        .map_err(db_err)?;
                        tx.commit().map_err(db_err)
                    })
                    .await?;
                info!("verified CAPMail CatalogAnnounce");
                Ok(())
            }
        }
    }

    /// In-process discovery state. Public callers receive aggregate health only.
    pub async fn status_snapshot(&self) -> Result<CapmailStatusSnapshot> {
        let observed = self.token.subscribe();
        let freshness = Duration::from_secs(self.cfg.poll_secs.clamp(5, 3600) * 3);
        let connected = self
            .authenticated_poll
            .read()
            .ok()
            .is_some_and(|g| g.is_some_and(|stamp| stamp.elapsed() <= freshness));
        let mut snapshot = load_capmail_status_from_db(&self.swarm_db, connected).await?;
        // A withdrawal or local revocation supersedes a recent poll even
        // before the next background attempt or during the database read.
        snapshot.capmail_connected = snapshot.capmail_connected
            && self.verify_local_binding().await.is_ok()
            && !observed.borrow().has_changed();
        Ok(snapshot)
    }

    /// Background `CancellationToken`-bounded discovery, beacon, and inbox poll loop.
    pub async fn run_loop(self: Arc<Self>, cancel: CancellationToken) {
        // Cover HTTP calls and page processing too. A cancelled bridge must
        // stop using its old credentials before the next scheduled tick.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => (),
            _ = self.run_mailbox() => (),
        }
        if let Ok(mut g) = self.authenticated_poll.write() {
            *g = None;
        }
    }

    async fn run_mailbox(&self) {
        let last_beacon_at: Option<String> = self
            .swarm_db
            .call_conn(|conn| {
                conn.query_row(
                    "SELECT last_beacon_at FROM swarm_capmail_state WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)
                .map(Option::flatten)
            })
            .await
            .ok()
            .flatten();
        let mut startup_beacon = !should_skip_startup_beacon(
            last_beacon_at.as_deref(),
            self.cfg.beacon_interval_secs,
            Utc::now(),
        );
        let mut poll_tick = tokio::time::interval(Duration::from_secs(self.cfg.poll_secs.max(5)));
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut beacon_tick =
            tokio::time::interval(Duration::from_secs(self.cfg.beacon_interval_secs.max(30)));
        beacon_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Poll immediately on startup. A failed discovery delays the initial
        // beacon until the first successful pin check.
        beacon_tick.tick().await;
        let mut token = self.token.subscribe();

        loop {
            tokio::select! {
                _ = token.changed() => {
                    poll_tick.reset_immediately();
                }
                _ = poll_tick.tick() => {
                    if let Err(e) = self.discover_server().await {
                        debug!(error = %sanitize_error_text(&e.to_string()), "CAPMail discovery retry deferred");
                        continue;
                    }
                    if let Err(e) = self.poll_inbox_once().await {
                        warn!(error = %sanitize_error_text(&e.to_string()), "CAPMail poll failed");
                        continue;
                    }
                    if std::mem::take(&mut startup_beacon) {
                        beacon_tick.reset();
                        if let Err(e) = self.broadcast_beacon().await {
                            warn!(error = %sanitize_error_text(&e.to_string()), "initial CAPMail beacon failed");
                        }
                    }
                }
                _ = beacon_tick.tick(), if !startup_beacon => {
                    if let Err(e) = self.broadcast_beacon().await {
                        warn!(error = %sanitize_error_text(&e.to_string()), "CAPMail periodic beacon failed");
                    }
                }
            }
        }
    }
}

type CapmailStateRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Read persisted CAPMail status directly from `swarm.db` even when the bridge
/// loop is not currently attached.
pub async fn load_capmail_status_from_db(
    swarm_db: &SwarmDb,
    connected: bool,
) -> Result<CapmailStatusSnapshot> {
    swarm_db
        .call_conn(move |conn| {
            let state: Option<CapmailStateRow> = conn
                .query_row(
                    "SELECT server_domain, server_pubkey_b64, last_poll_at, last_beacon_at, last_error \
                     FROM swarm_capmail_state WHERE singleton=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .map_err(db_err)?;
            let mut stmt = conn
                .prepare(
                    "SELECT member_id, p2p_addr, last_beacon_at, \
                            last_ping_sent_at, last_pong_rtt_ms, last_seen_at \
                     FROM swarm_capmail_peers ORDER BY member_id ASC LIMIT 256",
                )
                .map_err(db_err)?;
            let peers = stmt
                .query_map([], |r| {
                    Ok(CapmailPeerSnapshot {
                        member_id: r.get(0)?,
                        p2p_addr: r.get(1)?,
                        last_beacon_at: r.get(2)?,
                        last_ping_sent_at: r.get(3)?,
                        last_pong_rtt_ms: r.get(4)?,
                        last_seen_at: r.get(5)?,
                    })
                })
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let (domain, pubkey, last_poll, last_beacon, last_err) =
                state.unwrap_or((None, None, None, None, None));
            Ok(CapmailStatusSnapshot {
                capmail_connected: connected && last_err.is_none() && pubkey.is_some() && last_poll.is_some(),
                capmail_server_domain: domain,
                capmail_server_pubkey: pubkey,
                capmail_last_poll_at: last_poll,
                capmail_last_beacon_at: last_beacon,
                capmail_last_error: last_err,
                capmail_peer_count: conn
                    .query_row("SELECT COUNT(*) FROM swarm_capmail_peers", [], |r| r.get(0))
                    .map_err(db_err)?,
                capmail_peers: peers,
            })
        })
        .await
}

/// Suppress unused import warnings in non-test builds when `verify_ed25519_b64` is exercised via `SigEnvelope`.
#[allow(dead_code)]
fn _keep_verify_ref(pk: &[u8; 32], msg: &[u8], sig: &str) -> bool {
    verify_ed25519_b64(pk, msg, sig).is_ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::catalog::{ManifestMediaInfo, ReleaseManifestPayload};
    use crate::SwarmConfig;
    use monarr_swarm_crypto::generate_x25519_pubkey_b64;
    use monarr_swarm_crypto::genesis::{GenesisSupernode, SwarmGenesis};
    use tempfile::TempDir;

    mod mail {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/mail.rs"
        ));
    }
    use mail::spawn_mock_hub;

    mod privacy_checks {
        include!("capmail_privacy_tests.rs");
    }

    struct NodeFixture {
        _tmp: TempDir,
        bridge: SwarmCapmailBridge,
        signer: SwarmSigningKey,
        member_id: String,
        swarm_id: String,
        catalog_db: SwarmCatalogDb,
    }

    pub(crate) async fn control_fixture(url: &str) -> (tempfile::TempDir, SwarmCapmailBridge) {
        let (node, _, _) = setup_pair(url).await;
        (node._tmp, node.bridge)
    }

    type NodePair = (
        NodeFixture,
        NodeFixture,
        Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
    );

    async fn setup_pair(server_url: &str) -> NodePair {
        setup_pair_version(server_url, crate::db::SWARM_DB_SCHEMA_VERSION).await
    }

    async fn setup_pair_version(server_url: &str, version: i64) -> NodePair {
        let now = Utc::now() - ChronoDuration::seconds(5);
        let start = chrono::DateTime::from_timestamp(now.timestamp() / 3600 * 3600, 0).unwrap();
        let root = SwarmSigningKey::generate().unwrap();
        let mut sn_seeds = Vec::new();
        let mut witnesses = Vec::new();
        for _ in 0..4 {
            let k = SwarmSigningKey::generate().unwrap();
            let sn = GenesisSupernode {
                cert_id: Uuid::new_v4(),
                ed25519_pubkey_b64: k.public_key_b64(),
                x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
                capmail_commitment: "ab".repeat(32),
                invite_quota: 5,
            };
            witnesses.push((
                k,
                SwarmSupernodeCert::new_uniform(
                    sn.cert_id,
                    sn.ed25519_pubkey_b64.clone(),
                    sn.x25519_pubkey_b64.clone(),
                    sn.capmail_commitment.clone(),
                    5,
                    start,
                ),
            ));
            sn_seeds.push(sn);
        }
        let anchor = sn_seeds[0].cert_id;
        let genesis = SwarmGenesis::new(
            root.public_key_b64(),
            "ab".repeat(32),
            start,
            sn_seeds,
            vec![],
        )
        .unwrap();
        let swarm_id = genesis.swarm_id_hex().unwrap();
        let roster: Vec<SwarmSupernodeCert> = witnesses.iter().map(|(_, c)| c.clone()).collect();
        let roster_json = serde_json::to_string(&roster).unwrap();

        let make_node = |addr: &str, peer: &str, p2p: &str| {
            let tmp = TempDir::new().unwrap();
            let paths = SwarmPaths::new(tmp.path().join("swarm-data"));
            paths.ensure_dirs_0700().unwrap();
            let sdb = SwarmDb::open_with_migration(
                &paths.swarm_db_path(),
                version,
                crate::db::migrate_swarm_db,
            )
            .unwrap();
            let cdb = SwarmCatalogDb::open(&paths.catalog_db_path()).unwrap();
            let sk = SwarmSigningKey::generate().unwrap();
            let id = Uuid::new_v4();
            let mut cert = SwarmMemberCert {
                cert_id: id,
                tree_depth: 1,
                cluster_anchor_cert_id: anchor,
                parent_id: anchor,
                lineage_path: vec![anchor],
                member_ed25519_pubkey_b64: sk.public_key_b64(),
                capmail_commitment: blake3::hash(addr.to_ascii_lowercase().as_bytes())
                    .to_hex()
                    .to_string(),
                can_invite: true,
                invite_quota: 2,
                issued_at: now,
                expires_at: now + ChronoDuration::days(30),
                witness_sigs: vec![],
            };
            cert.sign_witnesses(&swarm_id, &witnesses[1..3]).unwrap();
            let scfg = SwarmConfig {
                enabled: true,
                data_dir: paths.root().to_path_buf(),
                ..SwarmConfig::default()
            };
            let cfg = SwarmCapmailConfig {
                server_url: server_url.to_string(),
                address: addr.to_string(),
                peers: vec![peer.to_string()],
                p2p_advertise: Some(p2p.to_string()),
                poll_secs: 5,
                beacon_interval_secs: 60,
                allow_private_endpoints: true,
            };
            let bridge = SwarmCapmailBridge::new(
                cfg,
                swarm_id.clone(),
                id.to_string(),
                sk.clone(),
                SecretString::new(if addr.starts_with("node-a@") {
                    "mbx_node_a"
                } else {
                    "mbx_node_b"
                }),
                sdb.clone(),
                cdb.clone(),
                &paths,
                &scfg,
            )
            .unwrap();
            (tmp, sdb, cdb, bridge, sk, id, cert)
        };

        let a = make_node(
            "node-a@mail.example.test",
            "node-b@mail.example.test",
            "127.0.0.1:51821",
        );
        let b = make_node(
            "node-b@mail.example.test",
            "node-a@mail.example.test",
            "127.0.0.1:51822",
        );
        for (_, sdb, _, _, sk, id, cert) in [&a, &b] {
            let sid = swarm_id.clone();
            let mid = id.to_string();
            let pk = sk.public_key_b64();
            let anc = anchor.to_string();
            let rj = roster_json.clone();
            let cj = serde_json::to_string(cert).unwrap();
            let ts = now.to_rfc3339();
            sdb.call_conn(move |conn| {
                conn.execute(
                    "INSERT INTO swarm_governance_epochs(epoch_num,checkpoint_sha256,root_pubkey_b64,min_protocol_version,supernode_roster_json,signed_blob,verified_at) \
                     VALUES(0,'00','root','1.0.0',?1,X'00',?2)",
                    params![rj, ts],
                ).unwrap();
                conn.execute(
                    "INSERT INTO swarm_identity(singleton,swarm_id,member_id,node_pubkey_b64,role,sponsor_cert_id,tree_depth,cluster_supernode_id,min_protocol_version,updated_at) \
                     VALUES(1,?1,?2,?3,'member',?4,1,?4,'1.0.0',?5)",
                    params![sid, mid, pk, anc, ts],
                ).unwrap();
                conn.execute(
                    "UPDATE swarm_controls SET member_cert_json=?1 WHERE singleton=1",
                    [cj],
                ).unwrap();
                Ok(())
            })
            .await
            .unwrap();
        }
        (
            NodeFixture {
                _tmp: a.0,
                bridge: a.3,
                signer: a.4,
                member_id: a.5.to_string(),
                swarm_id: swarm_id.clone(),
                catalog_db: a.2,
            },
            NodeFixture {
                _tmp: b.0,
                bridge: b.3,
                signer: b.4,
                member_id: b.5.to_string(),
                swarm_id,
                catalog_db: b.2,
            },
            witnesses,
        )
    }

    #[derive(Default)]
    struct Responses {
        replies: std::collections::VecDeque<(&'static str, Value)>,
        requests: Vec<Value>,
    }

    fn folders(req: &Value) -> axum::Json<Value> {
        axum::Json(json!({"jsonrpc":"2.0","id":req["id"],
          "result":{"structuredContent":{"folders":[{"name":"INBOX"}]}}}))
    }

    async fn scripted_hub() -> (String, Arc<std::sync::Mutex<Responses>>) {
        use axum::{
            routing::{get, post},
            Json, Router,
        };
        let key = SwarmSigningKey::generate().unwrap().public_key_b64();
        let state = Arc::new(std::sync::Mutex::new(Responses::default()));
        let requests = state.clone();
        let app = Router::new()
            .route(
                "/.well-known/capmail.json",
                get(move || async move {
                    Json(json!({"protocol":"capmail","protocol_epoch":1,
                    "identity_public_key":key,"domain":"mail.example.test"}))
                }),
            )
            .route(
                "/mcp",
                post(move |Json(req): Json<Value>| async move {
                    if req["params"]["name"] == "list_folders" {
                        return folders(&req);
                    }
                    let mut script = requests.lock().unwrap();
                    script.requests.push(req.clone());
                    let (name, payload) = script.replies.pop_front().expect("unplanned MCP call");
                    assert_eq!(req["params"]["name"], name);
                    let mut rpc = json!({"jsonrpc":"2.0","id":req["id"],
                    "result":{"structuredContent":payload}});
                    if payload == "wrong_id" {
                        rpc["id"] = json!("stale");
                    }
                    if payload == "denied" {
                        rpc["error"] = json!({"code":-32003,"message":"DO_NOT_ECHO_MAIL"});
                    }
                    Json(rpc)
                }),
            );
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", sock.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        (url, state)
    }

    #[tokio::test]
    async fn cancellation_and_token_withdrawal_stop_inflight_mailbox_calls() {
        use axum::{
            routing::{get, post},
            Json, Router,
        };
        let key = SwarmSigningKey::generate().unwrap().public_key_b64();
        let notified = Arc::new(tokio::sync::Notify::new());
        let waiter = notified.clone();
        let app = Router::new()
            .route(
                "/.well-known/capmail.json",
                get(move || async move {
                    Json(json!({"protocol":"capmail","protocol_epoch":1,
                    "identity_public_key":key,"domain":"mail.example.test"}))
                }),
            )
            .route(
                "/mcp",
                post(
                    move |headers: axum::http::HeaderMap, Json(req): Json<Value>| async move {
                        if req["params"]["name"] == "list_folders" {
                            if headers["authorization"] == "Bearer mbx_probe"
                                && req["params"]["arguments"].get("mailbox").is_some()
                            {
                                notified.notify_one();
                                return std::future::pending::<Json<Value>>().await;
                            }
                            return folders(&req);
                        }
                        assert_eq!(req["params"]["name"], "list_messages");
                        if headers["authorization"] == "Bearer mbx_rotated" {
                            return Json(json!({"jsonrpc":"2.0","id":req["id"],
                            "result":{"structuredContent":{"messages":[]}}}));
                        }
                        notified.notify_one();
                        std::future::pending::<Json<Value>>().await
                    },
                ),
            );
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", sock.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        let (node, _, _) = setup_pair(&url).await;
        let b = Arc::new(node.bridge);
        let stop = CancellationToken::new();
        let task = tokio::spawn(b.clone().run_loop(stop.clone()));
        tokio::time::timeout(Duration::from_secs(5), waiter.notified())
            .await
            .unwrap();
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        let snap = b.status_snapshot().await.unwrap();
        assert!(!snap.capmail_connected);
        assert!(snap.capmail_last_poll_at.is_none());
        assert!(snap.capmail_last_beacon_at.is_none());

        let reader = b.clone();
        let pending = tokio::spawn(async move { reader.poll_inbox_once().await });
        tokio::time::timeout(Duration::from_secs(5), waiter.notified())
            .await
            .unwrap();
        let observed = b.token.subscribe();
        b.refresh_token(Some(&SecretString::new("mbx_node_a")))
            .await;
        assert!(!observed.has_changed().unwrap());
        b.refresh_token(None).await;
        assert!(observed.has_changed().unwrap());
        tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        b.poll_inbox_once().await.unwrap_err();
        assert!(b
            .status_snapshot()
            .await
            .unwrap()
            .capmail_last_poll_at
            .is_none());
        // A send started independently of the poll loop cannot finish with
        // authority from the previous token, even after restoring its value.
        let probe = SecretString::new("mbx_probe");
        b.refresh_token(Some(&probe)).await;
        let sender = b.clone();
        let pending = tokio::spawn(async move { sender.broadcast_beacon().await });
        tokio::time::timeout(Duration::from_secs(5), waiter.notified())
            .await
            .unwrap();
        b.refresh_token(None).await;
        b.refresh_token(Some(&probe)).await;
        tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(b
            .status_snapshot()
            .await
            .unwrap()
            .capmail_last_beacon_at
            .is_none());
        b.refresh_token(Some(&SecretString::new("mbx_rotated")))
            .await;
        assert!(!b.status_snapshot().await.unwrap().capmail_connected);
        assert_eq!(b.poll_inbox_once().await.unwrap(), 0);
        assert!(b.status_snapshot().await.unwrap().capmail_connected);
        b.refresh_token(Some(&SecretString::new("bad whitespace")))
            .await;
        assert!(!b.status_snapshot().await.unwrap().capmail_connected);
    }

    #[tokio::test]
    async fn mailbox_binding_is_required_for_empty_polls_and_manual_sends() {
        let key = SwarmSigningKey::generate().unwrap().public_key_b64();
        let (url, hub) = spawn_mock_hub(key).await;
        let (node, _, _) = setup_pair(&url).await;
        let b = &node.bridge;
        assert_eq!(b.poll_inbox_once().await.unwrap(), 0);
        assert!(b.status_snapshot().await.unwrap().capmail_connected);
        assert_eq!(
            *hub.calls.lock().unwrap(),
            ["list_folders", "list_folders", "list_messages"]
        );
        for (token, probes) in [("mbx_domain", 1), ("mbx_node_b", 2)] {
            hub.calls.lock().unwrap().clear();
            b.refresh_token(Some(&SecretString::new(token))).await;
            b.broadcast_beacon().await.unwrap_err();
            b.poll_inbox_once().await.unwrap_err();
            let snap = b.status_snapshot().await.unwrap();
            assert!(!snap.capmail_connected);
            assert!(snap.capmail_last_beacon_at.is_none());
            assert_eq!(*hub.calls.lock().unwrap(), vec!["list_folders"; 2 * probes]);
        }
        assert!(hub.inboxes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn operator_pin_constrains_first_discovery_and_never_replaces_trust() {
        let key = SwarmSigningKey::generate().unwrap().public_key_b64();
        let other = SwarmSigningKey::generate().unwrap().public_key_b64();
        let (url, hub) = spawn_mock_hub(key.clone()).await;
        let (a, b, _) = setup_pair(&url).await;
        assert!(b.bridge.with_operator_key(Some("".into())).is_err());
        let bridge = a
            .bridge
            .with_operator_key(Some(other.clone().into()))
            .unwrap();
        bridge.poll_inbox_once().await.unwrap_err();
        assert!(bridge
            .status_snapshot()
            .await
            .unwrap()
            .capmail_server_pubkey
            .is_none());
        assert!(hub.calls.lock().unwrap().is_empty());
        let bridge = bridge.with_operator_key(Some(key.clone().into())).unwrap();
        bridge.poll_inbox_once().await.unwrap();
        assert!(bridge.status_snapshot().await.unwrap().capmail_connected);
        hub.calls.lock().unwrap().clear();
        // Reconfiguration cannot reuse the successful discovery or poll.
        let bridge = bridge.with_operator_key(Some(other.into())).unwrap();
        bridge.poll_inbox_once().await.unwrap_err();
        let snapshot = bridge.status_snapshot().await.unwrap();
        assert_eq!(snapshot.capmail_server_pubkey, Some(key));
        assert!(!snapshot.capmail_connected);
        assert!(hub.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn copied_discovery_and_mismatched_local_mailbox_never_receive_bearers() {
        let key = SwarmSigningKey::generate().unwrap().public_key_b64();
        let (url, first) = spawn_mock_hub(key.clone()).await;
        let (new_url, second) = spawn_mock_hub(key).await;
        let (mut node, _, _) = setup_pair(&url).await;
        let b = &mut node.bridge;
        b.discover_server().await.unwrap();
        // Same domain and a valid token for node B, but node A's signed cert.
        b.cfg.address = "node-b@mail.example.test".to_owned();
        b.refresh_token(Some(&SecretString::new("mbx_node_b")))
            .await;
        b.poll_inbox_once().await.unwrap_err();
        assert!(first.calls.lock().unwrap().is_empty());
        b.cfg.address = "node-a@mail.example.test".to_owned();
        b.refresh_token(Some(&SecretString::new("mbx_node_a")))
            .await;
        b.base_url = Url::parse(&new_url).unwrap();
        b.cfg.server_url = new_url;
        b.discover_server().await.unwrap_err();
        b.poll_inbox_once().await.unwrap_err();
        b.broadcast_beacon().await.unwrap_err();
        assert!(second.calls.lock().unwrap().is_empty());
        assert!(!b.status_snapshot().await.unwrap().capmail_connected);
    }

    #[tokio::test]
    async fn a_cached_beacon_does_not_outlive_its_authority() {
        let (url, hub) =
            spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
        let (a, b, _) = setup_pair(&url).await;
        a.bridge.broadcast_beacon().await.unwrap();
        assert_eq!(b.bridge.poll_inbox_once().await.unwrap(), 1);
        let now = Utc::now();
        let addr = &a.bridge.cfg.address;
        let key = b
            .bridge
            .trusted_sender(&a.member_id, None, now)
            .await
            .unwrap();
        assert_eq!(
            key,
            b.bridge
                .trusted_sender(&a.member_id, Some(addr), now)
                .await
                .unwrap()
        );
        let expiry = now + ChronoDuration::days(30);
        assert!(b
            .bridge
            .trusted_sender(&a.member_id, None, expiry)
            .await
            .is_err());
        hub.calls.lock().unwrap().clear();
        let ping = SigEnvelope::sign(
            &a.signer,
            LEGACY_DOMAIN,
            &a.swarm_id,
            SwarmCapmailMessage::DirectPing {
                ping_id: Uuid::new_v4().to_string(),
                from_member_id: a.member_id.clone(),
                from_address: "different@mail.example.test".into(),
                sent_at_ms: now.timestamp_millis(),
                nonce: Uuid::new_v4().to_string(),
            },
        )
        .unwrap();
        assert!(matches!(
            b.bridge.handle_verified_message(ping, now).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(hub.calls.lock().unwrap().is_empty());
        // The member UUID and its certificate remain intact. A revocation
        // targeting only the signing key must stop both uses of the cache.
        let public = a.signer.public_key_b64();
        b.bridge.swarm_db.call_conn(move |c| {
            c.execute("INSERT INTO swarm_revocation_deltas(seq,target_kind,target_id,action,reason_code,evidence_hash,quorum_sigs_json,created_at)
                VALUES(1,'member',?1,'revoke','test','ev','[]',?2)",params![public,now.to_rfc3339()]).map_err(db_err)?;
            Ok(())
        }).await.unwrap();
        for address in [None, Some(addr.as_str())] {
            assert!(b
                .bridge
                .trusted_sender(&a.member_id, address, now)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn revoked_local_identity_invalidates_a_recent_poll_and_blocks_sends() {
        let key = SwarmSigningKey::generate().unwrap().public_key_b64();
        let (url, hub) = spawn_mock_hub(key).await;
        let (node, _, _) = setup_pair(&url).await;
        let b = &node.bridge;
        b.poll_inbox_once().await.unwrap();
        assert!(b.status_snapshot().await.unwrap().capmail_connected);
        hub.calls.lock().unwrap().clear();
        b.swarm_db.call_conn(|conn| {
            conn.execute(
                "INSERT INTO swarm_revocation_deltas(seq,target_kind,target_id,action,reason_code,evidence_hash,quorum_sigs_json,created_at)
                 SELECT 1,'member',member_id,'revoke','test','ev','[]',?1 FROM swarm_identity WHERE singleton=1",
                [Utc::now().to_rfc3339()],
            ).map_err(db_err)?;
            Ok(())
        }).await.unwrap();
        assert!(!b.status_snapshot().await.unwrap().capmail_connected);
        b.broadcast_beacon().await.unwrap_err();
        b.poll_inbox_once().await.unwrap_err();
        assert!(hub.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_a_recent_authenticated_poll_can_clear_mailbox_errors() {
        let (url, hub) = scripted_hub().await;
        let (node, _, _) = setup_pair(&url).await;
        let b = &node.bridge;
        b.discover_server().await.unwrap();
        assert!(!b.status_snapshot().await.unwrap().capmail_connected);
        for bad in [
            json!("denied"),
            json!("wrong_id"),
            json!({}),
            json!({"messages":[],"error":"DO_NOT_ECHO_MAIL"}),
            json!({"messages":[],"count":1}),
            json!({"messages":"??"}),
            json!({"messages":[{"uid":1}],"next_before_uid":2}),
        ] {
            hub.lock()
                .unwrap()
                .replies
                .push_back(("list_messages", bad));
            b.poll_inbox_once().await.unwrap_err();
            let snap = b.status_snapshot().await.unwrap();
            assert!(!snap.capmail_connected);
            assert!(snap.capmail_last_poll_at.is_none());
            assert!(!snap
                .capmail_last_error
                .unwrap()
                .contains("DO_NOT_ECHO_MAIL"));
        }
        b.discover_server().await.unwrap();
        hub.lock().unwrap().replies.extend([
            (
                "send_mail",
                json!({"disposition":"quarantined_front_porch","uid":3}),
            ),
            (
                "send_mail",
                json!({"disposition":"delivered_local","uid":4}),
            ),
            ("list_messages", json!({"messages":[]})),
        ]);
        b.broadcast_beacon().await.unwrap_err();
        b.broadcast_beacon().await.unwrap();
        let snap = b.status_snapshot().await.unwrap();
        assert!(!snap.capmail_connected && snap.capmail_last_error.is_some());
        assert_eq!(b.poll_inbox_once().await.unwrap(), 0);
        let snap = b.status_snapshot().await.unwrap();
        assert!(snap.capmail_connected && snap.capmail_last_error.is_none());
        assert!(snap.capmail_last_poll_at.is_some());
        *b.authenticated_poll.write().unwrap() = Some(Instant::now() - Duration::from_secs(60));
        assert!(!b.status_snapshot().await.unwrap().capmail_connected);

        // A changed identity must also block manual and periodic sends.
        b.swarm_db
            .call_conn(|c| {
                c.execute(
                    "UPDATE swarm_capmail_state SET server_pubkey_b64='other'",
                    [],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await
            .unwrap();
        let n = hub.lock().unwrap().requests.len();
        b.discover_server().await.unwrap_err();
        b.broadcast_beacon().await.unwrap_err();
        assert_eq!(n, hub.lock().unwrap().requests.len());
    }

    #[tokio::test]
    async fn retry_bad_read_without_blocking_newer_mail_or_reprocessing_seen_uids() {
        let (url, hub) = scripted_hub().await;
        let (node, _, _) = setup_pair(&url).await;
        let b = &node.bridge;
        let head = (
            "list_messages",
            json!({"messages":[{"uid":4}],"next_before_uid":4}),
        );
        let tail = (
            "list_messages",
            json!({"messages":[{"uid":3}],"next_before_uid":null}),
        );
        let read = |uid: u32| {
            (
                "read_message",
                json!({"metadata":{"uid":uid},"body_text":"unrelated"}),
            )
        };
        hub.lock().unwrap().replies.extend([
            head.clone(),
            tail.clone(),
            read(1),
            read(4),
            head.clone(),
            tail.clone(),
            read(3),
            head,
            tail,
        ]);
        b.poll_inbox_once().await.unwrap_err();
        assert!(!b.status_snapshot().await.unwrap().capmail_connected);
        assert!(b.replay_seen("capmail_uid", "inbox:4").await.unwrap());
        assert!(!b.replay_seen("capmail_uid", "inbox:3").await.unwrap());
        let (a, c) = tokio::join!(b.poll_inbox_once(), b.poll_inbox_once());
        assert_eq!((a.unwrap(), c.unwrap()), (0, 0));
        assert!(b.status_snapshot().await.unwrap().capmail_connected);
        let script = hub.lock().unwrap();
        assert!(script.replies.is_empty());
        assert_eq!(script.requests[1]["params"]["arguments"]["before_uid"], 4);
        assert_eq!(script.requests[2]["params"]["arguments"]["uid"], 3);
        assert_eq!(script.requests[6]["params"]["arguments"]["uid"], 3);
    }

    #[tokio::test]
    async fn failed_beacon_transaction_leaves_both_uid_and_nonce_retryable() {
        let (url, _) = spawn_mock_hub(SwarmSigningKey::generate().unwrap().public_key_b64()).await;
        let (a, b, _) = setup_pair(&url).await;
        b.bridge.broadcast_beacon().await.unwrap();
        a.bridge
            .swarm_db
            .call_conn(|c| {
                c.execute_batch(
                    "CREATE TEMP TRIGGER fail_save BEFORE INSERT ON swarm_capmail_peers
                BEGIN SELECT RAISE(ABORT,'simulated failure'); END;",
                )
                .map_err(db_err)
            })
            .await
            .unwrap();
        a.bridge.poll_inbox_once().await.unwrap_err();
        a.bridge
            .swarm_db
            .call_conn(|c| {
                let n: i64 = c
                    .query_row("SELECT COUNT(*) FROM swarm_member_keys", [], |r| r.get(0))
                    .map_err(db_err)?;
                assert_eq!(n, 0);
                c.execute_batch("DROP TRIGGER fail_save").map_err(db_err)
            })
            .await
            .unwrap();
        assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 1);
        assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 0);
        assert_eq!(
            a.bridge.status_snapshot().await.unwrap().capmail_peer_count,
            1
        );
    }

    #[tokio::test]
    async fn retry_pong_after_missing_beacon_and_lost_send_receipt() {
        let (url, hub) = scripted_hub().await;
        let (a, b, _) = setup_pair(&url).await;
        let env = SigEnvelope::sign(
            &b.signer,
            LEGACY_DOMAIN,
            &a.swarm_id,
            SwarmCapmailMessage::DirectPing {
                ping_id: Uuid::new_v4().to_string(),
                from_member_id: b.member_id.clone(),
                from_address: b.bridge.cfg.address.clone(),
                sent_at_ms: Utc::now().timestamp_millis(),
                nonce: "retry-ping".into(),
            },
        )
        .unwrap();
        let body = format!(
            "{LEGACY_PREFIX}{}",
            B64URL.encode(env.to_bounded_json().unwrap())
        );
        let head = ("list_messages", json!({"messages":[{"uid":1}]}));
        let read = (
            "read_message",
            json!({"metadata":{"uid":1},"body_text":body}),
        );
        hub.lock().unwrap().replies.extend([
            head.clone(),
            read.clone(),
            head.clone(),
            read.clone(),
            ("send_mail", json!("denied")),
            head.clone(),
            read,
            (
                "send_mail",
                json!({"disposition":"delivered_local","uid":1}),
            ),
            head,
        ]);
        assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 0);
        let cert: String = b
            .bridge
            .swarm_db
            .call_conn(|c| {
                c.query_row(
                    "SELECT member_cert_json FROM swarm_controls WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await
            .unwrap();
        let pk = b.signer.public_key_b64();
        let sender = b.member_id;
        a.bridge
            .swarm_db
            .call_conn(move |c| {
                c.execute(
                    "INSERT INTO swarm_member_keys(member_id,node_pubkey_b64,cert_json,updated_at)
                VALUES(?1,?2,?3,'ts')",
                    params![sender, pk, cert],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await
            .unwrap();
        a.bridge.poll_inbox_once().await.unwrap_err();
        assert!(!a.bridge.status_snapshot().await.unwrap().capmail_connected);
        assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 1);
        assert_eq!(a.bridge.poll_inbox_once().await.unwrap(), 0);
        let script = hub.lock().unwrap();
        assert!(script.replies.is_empty());
        assert_eq!(
            script.requests[4]["params"]["arguments"],
            script.requests[7]["params"]["arguments"]
        );
    }

    #[tokio::test]
    async fn capmail_discovery_beacon_ping_pong_catalog_and_tamper_guards() {
        let server_key = SwarmSigningKey::generate().unwrap();
        let (url, hub) = spawn_mock_hub(server_key.public_key_b64()).await;
        let (node_a, node_b, _w) = setup_pair(&url).await;

        // 1. Discovery pins domain + Ed25519 pubkey.
        let (dom, pk) = node_a.bridge.discover_server().await.unwrap();
        assert_eq!(dom, "mail.example.test");
        assert_eq!(pk, server_key.public_key_b64());
        node_b.bridge.discover_server().await.unwrap();

        // 2. PeerBeacon exchange populates swarm_capmail_peers + swarm_member_keys.
        assert_eq!(node_a.bridge.broadcast_beacon().await.unwrap(), 1);
        assert_eq!(node_b.bridge.broadcast_beacon().await.unwrap(), 1);
        assert_eq!(node_b.bridge.poll_inbox_once().await.unwrap(), 1);
        assert_eq!(node_a.bridge.poll_inbox_once().await.unwrap(), 1);
        let snap_a = node_a.bridge.status_snapshot().await.unwrap();
        assert!(snap_a.capmail_connected);
        assert_eq!(snap_a.capmail_peer_count, 1);
        assert_eq!(snap_a.capmail_peers[0].member_id, node_b.member_id);
        assert_eq!(
            snap_a.capmail_peers[0].p2p_addr.as_deref(),
            Some("127.0.0.1:51822")
        );

        // 3. Forged envelope injected directly into inbox is rejected fail-closed.
        let rogue = SwarmSigningKey::generate().unwrap();
        let forged = SigEnvelope::sign(
            &rogue,
            LEGACY_DOMAIN,
            &node_a.swarm_id,
            SwarmCapmailMessage::DirectPing {
                ping_id: Uuid::new_v4().to_string(),
                from_member_id: node_b.member_id.clone(),
                from_address: "node-b@mail.example.test".into(),
                sent_at_ms: Utc::now().timestamp_millis(),
                nonce: Uuid::new_v4().to_string(),
            },
        )
        .unwrap();
        let forged_body = format!(
            "{LEGACY_PREFIX}{}",
            B64URL.encode(forged.to_bounded_json().unwrap())
        );
        hub.inboxes
            .lock()
            .unwrap()
            .entry("node-a@mail.example.test".into())
            .or_default()
            .push((999, "eve@evil.test".into(), "forged".into(), forged_body));
        assert_eq!(node_a.bridge.poll_inbox_once().await.unwrap(), 0);

        // 4. DirectPing -> DirectPong records non-null RTT.
        let _pid = node_a
            .bridge
            .ping_peer("node-b@mail.example.test")
            .await
            .unwrap();
        assert_eq!(node_b.bridge.poll_inbox_once().await.unwrap(), 1);
        assert_eq!(node_a.bridge.poll_inbox_once().await.unwrap(), 1);
        let snap_after = node_a.bridge.status_snapshot().await.unwrap();
        assert!(snap_after.capmail_peers[0].last_pong_rtt_ms.is_some());

        // 5. CatalogAnnounce propagates a signed ReleaseManifest and becomes FTS5-searchable.
        let payload = ReleaseManifestPayload {
            log_seq: 1,
            info_hash_v1: "11".repeat(20),
            info_hash_v2: "22".repeat(32),
            raw_info_sha256: "33".repeat(32),
            title: "Mycelium Lab Signal 2026 2160p".into(),
            clean_title: "mycelium lab signal 2026 2160p".into(),
            category: 2040,
            media_kind: "movie".into(),
            imdb_id: Some("tt1234567".into()),
            tmdb_id: Some(777),
            tvdb_id: None,
            season: None,
            episode: None,
            year: Some(2026),
            mediainfo: ManifestMediaInfo::default(),
            tags: vec!["lab".into()],
            total_bytes: 16_384,
            piece_length: 16_384,
            private: 1,
            info_source: "MONARR-SWARM:labtest".into(),
            files: vec![crate::catalog::ManifestFileEntry {
                rel_path: "signal.mkv".into(),
                length: 16_384,
                pieces_root: "44".repeat(32),
            }],
            uploader_id: node_a.member_id.clone(),
            published_at: Utc::now(),
            is_freeleech: true,
            bounty_milli: 1000,
            fulfills_request_id: None,
            supersedes: None,
        };
        let manifest = ReleaseManifest::sign(&node_a.signer, &node_a.swarm_id, payload).unwrap();
        let manifest_json = String::from_utf8(manifest.to_bounded_json().unwrap()).unwrap();
        node_a
            .catalog_db
            .upsert_release(
                manifest
                    .payload()
                    .to_catalog_release_input(manifest_json, manifest.publisher_sig_b64().into())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            node_a
                .bridge
                .announce_release(&"11".repeat(20))
                .await
                .unwrap(),
            1
        );
        assert_eq!(node_b.bridge.poll_inbox_once().await.unwrap(), 1);
        let hits = node_b
            .catalog_db
            .search_fts("Mycelium Lab Signal".into(), 5)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].info_hash_v1, "11".repeat(20));
        let mut kinds = BTreeSet::new();
        for messages in hub.inboxes.lock().unwrap().values() {
            for (_, _, subject, body) in messages {
                if subject.starts_with("[mycelium-v2:") {
                    kinds.insert(privacy_checks::assert_private_body(body));
                }
            }
        }
        assert_eq!(kinds, BTreeSet::from(["beacon", "catalog", "ping", "pong"]));

        // 6. Replay of same beacon envelope fails closed.
        let dup_beacon = SigEnvelope::sign(
            &node_b.signer,
            LEGACY_DOMAIN,
            &node_a.swarm_id,
            SwarmCapmailMessage::DirectPing {
                ping_id: Uuid::new_v4().to_string(),
                from_member_id: node_b.member_id.clone(),
                from_address: "node-b@mail.example.test".into(),
                sent_at_ms: Utc::now().timestamp_millis(),
                nonce: "fixed-replay-nonce".into(),
            },
        )
        .unwrap();
        let dup_body = format!(
            "{LEGACY_PREFIX}{}",
            B64URL.encode(dup_beacon.to_bounded_json().unwrap())
        );
        hub.inboxes
            .lock()
            .unwrap()
            .entry("node-a@mail.example.test".into())
            .or_default()
            .push((
                1000,
                "node-b@mail.example.test".into(),
                "p".into(),
                dup_body.clone(),
            ));
        hub.inboxes
            .lock()
            .unwrap()
            .entry("node-a@mail.example.test".into())
            .or_default()
            .push((
                1001,
                "node-b@mail.example.test".into(),
                "p".into(),
                dup_body,
            ));
        assert_eq!(node_a.bridge.poll_inbox_once().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn capmail_sorts_uids_ascending_and_rejects_bad_commitment_and_revoked_senders() {
        let server_key = SwarmSigningKey::generate().unwrap();
        let (url, hub) = spawn_mock_hub(server_key.public_key_b64()).await;
        let (node_a, node_b, witnesses) = setup_pair(&url).await;
        let anchor = witnesses[0].1.cert_id;
        let now = Utc::now() - ChronoDuration::seconds(2);

        // 1. Out-of-order inbox [ping_uid=20, beacon_uid=10] sorts ascending so beacon registers first.
        let b_cert_json: String = node_b
            .bridge
            .swarm_db
            .call_conn(|conn| {
                conn.query_row(
                    "SELECT member_cert_json FROM swarm_controls WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_err)
            })
            .await
            .unwrap();
        let b_cert: SwarmMemberCert = serde_json::from_str(&b_cert_json).unwrap();
        let beacon_env = SigEnvelope::sign(
            &node_b.signer,
            LEGACY_DOMAIN,
            &node_a.swarm_id,
            SwarmCapmailMessage::PeerBeacon {
                member_id: node_b.member_id.clone(),
                capmail_address: "node-b@mail.example.test".into(),
                p2p_addr: Some("127.0.0.1:51822".into()),
                cert: b_cert.clone(),
                sent_at_ms: Utc::now().timestamp_millis(),
                nonce: "ordered-beacon".into(),
            },
        )
        .unwrap();
        let ping_env = SigEnvelope::sign(
            &node_b.signer,
            LEGACY_DOMAIN,
            &node_a.swarm_id,
            SwarmCapmailMessage::DirectPing {
                ping_id: Uuid::new_v4().to_string(),
                from_member_id: node_b.member_id.clone(),
                from_address: "node-b@mail.example.test".into(),
                sent_at_ms: Utc::now().timestamp_millis(),
                nonce: "ordered-ping".into(),
            },
        )
        .unwrap();
        {
            let mut inboxes = hub.inboxes.lock().unwrap();
            let box_a = inboxes
                .entry("node-a@mail.example.test".into())
                .or_default();
            box_a.push((
                20,
                "node-b@mail.example.test".into(),
                "ping".into(),
                format!(
                    "{LEGACY_PREFIX}{}",
                    B64URL.encode(ping_env.to_bounded_json().unwrap())
                ),
            ));
            box_a.push((
                10,
                "node-b@mail.example.test".into(),
                "beacon".into(),
                format!(
                    "{LEGACY_PREFIX}{}",
                    B64URL.encode(beacon_env.to_bounded_json().unwrap())
                ),
            ));
        }
        assert_eq!(node_a.bridge.poll_inbox_once().await.unwrap(), 2);

        // 2. PeerBeacon with mismatched capmail_commitment is rejected.
        let spoof_sk = SwarmSigningKey::generate().unwrap();
        let spoof_id = Uuid::new_v4();
        let mut spoof_cert = SwarmMemberCert {
            cert_id: spoof_id,
            tree_depth: 1,
            cluster_anchor_cert_id: anchor,
            parent_id: anchor,
            lineage_path: vec![anchor],
            member_ed25519_pubkey_b64: spoof_sk.public_key_b64(),
            capmail_commitment: blake3::hash(b"real-owner@mail.example.test")
                .to_hex()
                .to_string(),
            can_invite: false,
            invite_quota: 0,
            issued_at: now,
            expires_at: now + ChronoDuration::days(30),
            witness_sigs: vec![],
        };
        spoof_cert
            .sign_witnesses(&node_a.swarm_id, &witnesses[1..3])
            .unwrap();
        let bad_beacon = SigEnvelope::sign(
            &spoof_sk,
            LEGACY_DOMAIN,
            &node_a.swarm_id,
            SwarmCapmailMessage::PeerBeacon {
                member_id: spoof_id.to_string(),
                capmail_address: "impostor@mail.example.test".into(),
                p2p_addr: None,
                cert: spoof_cert,
                sent_at_ms: Utc::now().timestamp_millis(),
                nonce: "bad-commit".into(),
            },
        )
        .unwrap();
        hub.inboxes
            .lock()
            .unwrap()
            .entry("node-a@mail.example.test".into())
            .or_default()
            .push((
                30,
                "impostor@mail.example.test".into(),
                "beacon".into(),
                format!(
                    "{LEGACY_PREFIX}{}",
                    B64URL.encode(bad_beacon.to_bounded_json().unwrap())
                ),
            ));
        assert_eq!(node_a.bridge.poll_inbox_once().await.unwrap(), 0);

        // 3. Revoked sender's subsequent DirectPing is rejected fail-closed.
        let rev_target = node_b.member_id.clone();
        let rev_ts = Utc::now().to_rfc3339();
        node_a
            .bridge
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "INSERT INTO swarm_revocation_deltas(seq,target_kind,target_id,action,reason_code,evidence_hash,quorum_sigs_json,created_at) \
                     VALUES(1,'member',?1,'revoke','test','ev','[]',?2)",
                    params![rev_target, rev_ts],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await
            .unwrap();
        let rev_ping = SigEnvelope::sign(
            &node_b.signer,
            LEGACY_DOMAIN,
            &node_a.swarm_id,
            SwarmCapmailMessage::DirectPing {
                ping_id: Uuid::new_v4().to_string(),
                from_member_id: node_b.member_id.clone(),
                from_address: "node-b@mail.example.test".into(),
                sent_at_ms: Utc::now().timestamp_millis(),
                nonce: "revoked-ping".into(),
            },
        )
        .unwrap();
        hub.inboxes
            .lock()
            .unwrap()
            .entry("node-a@mail.example.test".into())
            .or_default()
            .push((
                40,
                "node-b@mail.example.test".into(),
                "ping".into(),
                format!(
                    "{LEGACY_PREFIX}{}",
                    B64URL.encode(rev_ping.to_bounded_json().unwrap())
                ),
            ));
        assert_eq!(node_a.bridge.poll_inbox_once().await.unwrap(), 0);
    }

    #[test]
    fn startup_beacon_skip_respects_recent_timestamp_and_30m_default() {
        assert_eq!(DEFAULT_CAPMAIL_BEACON_SECS, 1800);
        let now = Utc::now();
        assert!(!should_skip_startup_beacon(None, 1800, now));
        assert!(!should_skip_startup_beacon(Some("not-rfc3339"), 1800, now));
        let recent = (now - chrono::Duration::seconds(300)).to_rfc3339();
        assert!(should_skip_startup_beacon(Some(&recent), 1800, now));
        let stale = (now - chrono::Duration::seconds(1000)).to_rfc3339();
        assert!(!should_skip_startup_beacon(Some(&stale), 1800, now));
        let future = (now + chrono::Duration::seconds(60)).to_rfc3339();
        assert!(!should_skip_startup_beacon(Some(&future), 1800, now));
    }
}
