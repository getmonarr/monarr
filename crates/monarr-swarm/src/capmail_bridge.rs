#![forbid(unsafe_code)]
//! Live CAPMail control-plane bridge for Monarr Mycelium.
//!
//! Uses `GET /.well-known/capmail.json` for server discovery and Ed25519 key pinning,
//! and authenticated `POST /mcp` JSON-RPC tool calls (`send_mail`, `list_messages`,
//! `read_message`) carrying Ed25519-signed [`SigEnvelope<SwarmCapmailMessage>`] payloads
//! prefixed with `MYCELIUM_CAPMAIL_V1:`. This avoids weakening server-side PQ requirements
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
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Canonical signature domain for Mycelium control-plane messages carried over CAPMail.
pub const DOMAIN_SWARM_CAPMAIL: &str = "monarr.swarm.capmail.v1";
/// Wire prefix wrapping a base64url-encoded `SigEnvelope<SwarmCapmailMessage>` inside email body.
pub const CAPMAIL_ENVELOPE_PREFIX: &str = "MYCELIUM_CAPMAIL_V1:";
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
    for marker in ["mbx_", "bearer ", "scap1.", "svch1.", "cap1."] {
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
    let s = tok.trim();
    !s.is_empty() && s.len() <= 512 && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Runtime configuration for [`SwarmCapmailBridge`].
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SwarmCapmailMessage {
    PeerBeacon {
        member_id: String,
        capmail_address: String,
        p2p_addr: Option<String>,
        cert: SwarmMemberCert,
        sent_at_ms: i64,
        nonce: String,
    },
    DirectPing {
        ping_id: String,
        from_member_id: String,
        from_address: String,
        sent_at_ms: i64,
        nonce: String,
    },
    DirectPong {
        ping_id: String,
        from_member_id: String,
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

/// Public peer status row projected into `/api/v1/swarm/status` and `diagnostics`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapmailPeerSnapshot {
    pub member_id: String,
    pub capmail_address: String,
    pub p2p_addr: Option<String>,
    pub last_beacon_at: Option<String>,
    pub last_ping_sent_at: Option<String>,
    pub last_pong_rtt_ms: Option<i64>,
    pub last_seen_at: String,
}

/// Public CAPMail connectivity snapshot projected into `/api/v1/swarm/status` and `diagnostics`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapmailStatusSnapshot {
    pub capmail_connected: bool,
    pub capmail_address: Option<String>,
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
    let mut builder = Client::builder()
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
    if !url.username().is_empty() || url.password().is_some() {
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

fn extract_capmail_envelope_b64(body_text: &str) -> Option<&str> {
    let start = body_text.find(CAPMAIL_ENVELOPE_PREFIX)? + CAPMAIL_ENVELOPE_PREFIX.len();
    let tail = &body_text[start..];
    let end = tail
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .unwrap_or(tail.len());
    let tok = &tail[..end];
    (!tok.is_empty() && tok.len() <= MAX_CAPMAIL_ENVELOPE_BYTES * 2).then_some(tok)
}

fn decode_mcp_tool_payload(envelope: &Value) -> Result<Value> {
    if let Some(err) = envelope.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("MCP RPC error");
        return Err(policy(format!(
            "CAPMail MCP error: {}",
            sanitize_error_text(msg)
        )));
    }
    let result = envelope
        .get("result")
        .ok_or_else(|| policy("CAPMail MCP response missing result"))?;
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let msg = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("MCP tool returned error");
        return Err(policy(format!(
            "CAPMail MCP tool error: {}",
            sanitize_error_text(msg)
        )));
    }
    if let Some(structured) = result.get("structuredContent").filter(|v| v.is_object()) {
        return Ok(structured.clone());
    }
    if let Some(text) = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            return Ok(parsed);
        }
    }
    Ok(result.clone())
}

/// Live CAPMail client bridging enrolled Mycelium nodes over an authenticated CAPMail server.
pub struct SwarmCapmailBridge {
    cfg: SwarmCapmailConfig,
    base_url: Url,
    http: Client,
    swarm_id_hex: String,
    member_id: String,
    signer: SwarmSigningKey,
    token: SecretString,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    bt_cfg: BtNativeConfig,
    transport: RwLock<Option<Arc<SwarmPeerTransport>>>,
    connected: RwLock<bool>,
}

impl SwarmCapmailBridge {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: SwarmCapmailConfig,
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
        if !valid_email_address(&cfg.address) {
            return Err(policy("invalid CAPMail mailbox address"));
        }
        if !is_valid_mbx_or_bearer(token.expose_secret()) {
            return Err(policy("invalid CAPMail mailbox credential format"));
        }
        let http = build_http_client(cfg.allow_private_endpoints)?;
        let bt_cfg = crate::backend::strict_swarm_bt_config(paths, swarm_cfg);
        Ok(Self {
            cfg,
            base_url,
            http,
            swarm_id_hex: swarm_id_hex.trim().to_ascii_lowercase(),
            member_id: member_id.trim().to_ascii_lowercase(),
            signer,
            token,
            swarm_db,
            catalog_db,
            bt_cfg,
            transport: RwLock::new(None),
            connected: RwLock::new(false),
        })
    }

    pub fn config(&self) -> &SwarmCapmailConfig {
        &self.cfg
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
        if let Ok(mut g) = self.connected.write() {
            *g = false;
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
        if !resp.status().is_success() {
            let err = format!("CAPMail discovery returned HTTP {}", resp.status().as_u16());
            self.record_error(&err).await;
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
        let _pk = decode_ed25519_pubkey_b64(&doc.identity_public_key)
            .map_err(|_| policy("CAPMail discovery returned invalid Ed25519 key"))?;
        let domain = if doc.domain.trim().is_empty() {
            self.base_url.host_str().unwrap_or("unknown").to_string()
        } else {
            doc.domain.trim().to_ascii_lowercase()
        };
        let pubkey_b64 = doc.identity_public_key.clone();
        let server_url = self.cfg.server_url.clone();
        let domain_db = domain.clone();
        let pk_db = pubkey_b64.clone();
        let check_res = self
            .swarm_db
            .call_conn(move |conn| {
                let existing: Option<(Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT server_domain, server_pubkey_b64 FROM swarm_capmail_state WHERE singleton=1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                if let Some((Some(old_dom), Some(old_pk))) = existing {
                    if old_dom == domain_db && !old_pk.is_empty() && old_pk != pk_db {
                        return Err(policy(
                            "CAPMail server Ed25519 public key changed without rotation",
                        ));
                    }
                }
                conn.execute(
                    "UPDATE swarm_capmail_state \
                     SET server_url=?1, server_domain=?2, server_pubkey_b64=?3, last_error=NULL \
                     WHERE singleton=1",
                    params![server_url, domain_db, pk_db],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await;
        if let Err(e) = check_res {
            self.record_error(&e.to_string()).await;
            return Err(e);
        }
        if let Ok(mut g) = self.connected.write() {
            *g = true;
        }
        Ok((domain, pubkey_b64))
    }

    async fn mcp_call(&self, tool_name: &str, arguments: Value) -> Result<Value> {
        let mut url = self.base_url.clone();
        let base_path = url.path().trim_end_matches('/');
        url.set_path(&format!("{base_path}/mcp"));
        let rpc_body = json!({
            "jsonrpc": "2.0",
            "id": Uuid::new_v4().to_string(),
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        let resp = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .header(
                "authorization",
                format!("Bearer {}", self.token.expose_secret().trim()),
            )
            .json(&rpc_body)
            .send()
            .await
            .map_err(|_| policy("CAPMail MCP request failed"))?;
        if !resp.status().is_success() {
            let err = format!(
                "CAPMail MCP {tool_name} returned HTTP {}",
                resp.status().as_u16()
            );
            self.record_error(&err).await;
            return Err(policy(err));
        }
        let bytes = read_bounded_bytes(resp, MAX_CAPMAIL_RESPONSE_BYTES).await?;
        let env: Value =
            serde_json::from_slice(&bytes).map_err(|_| policy("invalid CAPMail MCP JSON"))?;
        decode_mcp_tool_payload(&env)
    }

    /// Sign `msg` inside `SigEnvelope` (`DOMAIN_SWARM_CAPMAIL`) and deliver via `send_mail`.
    pub async fn send_signed_message(&self, to: &str, msg: SwarmCapmailMessage) -> Result<()> {
        let dest = to.trim().to_ascii_lowercase();
        if !valid_email_address(&dest) {
            return Err(policy("invalid CAPMail recipient address"));
        }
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
        let subject = format!("[mycelium-v1:{kind}] {}", &nonce[..nonce.len().min(12)]);
        let args = json!({
            "from": self.cfg.address,
            "to": dest,
            "subject": subject,
            "body": body,
            "idempotency_key": format!("myc-{kind}-{nonce}"),
        });
        let _ = self.mcp_call("send_mail", args).await?;
        if let Ok(mut g) = self.connected.write() {
            *g = true;
        }
        Ok(())
    }

    async fn known_peer_addresses(&self) -> Result<Vec<String>> {
        let mut set: BTreeSet<String> = self
            .cfg
            .peers
            .iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| valid_email_address(p) && *p != self.cfg.address)
            .collect();
        let from_db: Vec<String> = self
            .swarm_db
            .call_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT capmail_address FROM swarm_capmail_peers")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(db_err)?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(db_err)?);
                }
                Ok(out)
            })
            .await?;
        for addr in from_db {
            let norm = addr.trim().to_ascii_lowercase();
            if valid_email_address(&norm) && norm != self.cfg.address {
                set.insert(norm);
            }
        }
        Ok(set.into_iter().collect())
    }

    /// Broadcast a signed `PeerBeacon` (embedding local `SwarmMemberCert`) to all configured
    /// and known peers.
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
                capmail_address: self.cfg.address.clone(),
                p2p_addr: self.cfg.p2p_advertise.clone(),
                cert: cert.clone(),
                sent_at_ms: now.timestamp_millis(),
                nonce: Uuid::new_v4().to_string(),
            };
            self.send_signed_message(peer, msg).await?;
            sent += 1;
        }
        let stamp = now.to_rfc3339();
        let _ = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_capmail_state SET last_beacon_at=?1, last_error=NULL WHERE singleton=1",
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
        if !valid_email_address(&dest) || dest == self.cfg.address {
            return Err(policy("invalid CAPMail ping target"));
        }
        let now = Utc::now();
        let ping_id = Uuid::new_v4().to_string();
        let exp = (now + ChronoDuration::days(1)).to_rfc3339();
        let _ = self
            .swarm_db
            .record_replay_guard("capmail_ping_out".into(), ping_id.clone(), exp)
            .await?;
        let msg = SwarmCapmailMessage::DirectPing {
            ping_id: ping_id.clone(),
            from_member_id: self.member_id.clone(),
            from_address: self.cfg.address.clone(),
            sent_at_ms: now.timestamp_millis(),
            nonce: Uuid::new_v4().to_string(),
        };
        self.send_signed_message(&dest, msg).await?;
        let sent_rfc = now.to_rfc3339();
        let dest_db = dest.clone();
        let _ = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_capmail_peers SET last_ping_sent_at=?1 WHERE lower(capmail_address)=?2",
                    params![sent_rfc, dest_db],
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
            Some(bytes) if bytes.len() <= MAX_ANNOUNCED_TORRENT_BYTES => {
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
            self.send_signed_message(peer, msg).await?;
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

    async fn is_member_revoked(&self, member_id: &str, cluster_id: Option<&str>) -> Result<bool> {
        let mid = member_id.trim().to_ascii_lowercase();
        let cid = cluster_id.map(|s| s.trim().to_ascii_lowercase());
        self.swarm_db
            .call_conn(move |conn| {
                let cluster_lookup = if let Some(c) = cid {
                    Some(c)
                } else {
                    let stored_cert: Option<String> = conn
                        .query_row(
                            "SELECT cert_json FROM swarm_member_keys WHERE member_id=?1",
                            [mid.as_str()],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    stored_cert.and_then(|raw| {
                        serde_json::from_str::<SwarmMemberCert>(&raw)
                            .ok()
                            .map(|c| c.cluster_anchor_cert_id.to_string().to_ascii_lowercase())
                    })
                };
                let revoked: bool = if let Some(cluster) = cluster_lookup {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas \
                         WHERE lower(target_id) IN (?1, ?2))",
                        params![mid, cluster],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?
                } else {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM swarm_revocation_deltas \
                         WHERE lower(target_id)=?1)",
                        [mid],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?
                };
                Ok(revoked)
            })
            .await
    }

    async fn lookup_member_pubkey(&self, member_id: &str) -> Result<Option<[u8; 32]>> {
        let key = member_id.trim().to_ascii_lowercase();
        let stored: Option<String> = self
            .swarm_db
            .call_conn(move |conn| {
                conn.query_row(
                    "SELECT node_pubkey_b64 FROM swarm_member_keys WHERE member_id=?1",
                    [key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        if let Some(pk_b64) = stored {
            let pk = decode_ed25519_pubkey_b64(&pk_b64)
                .map_err(|_| policy("invalid stored peer pubkey"))?;
            return Ok(Some(pk));
        }
        let roster = self.load_active_roster().await?;
        if let Some(sn) = roster
            .iter()
            .find(|sn| sn.cert_id.to_string().eq_ignore_ascii_case(member_id))
        {
            let pk = decode_ed25519_pubkey_b64(&sn.ed25519_pubkey_b64)
                .map_err(|_| policy("invalid supernode pubkey"))?;
            return Ok(Some(pk));
        }
        Ok(None)
    }

    async fn lookup_member_id_by_pubkey(&self, pubkey_b64: &str) -> Result<Option<String>> {
        let pk = pubkey_b64.trim().to_string();
        let found: Option<String> = self
            .swarm_db
            .call_conn(move |conn| {
                conn.query_row(
                    "SELECT member_id FROM swarm_member_keys WHERE node_pubkey_b64=?1",
                    [pk],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)
            })
            .await?;
        if found.is_some() {
            return Ok(found);
        }
        let roster = self.load_active_roster().await?;
        Ok(roster
            .iter()
            .find(|sn| sn.ed25519_pubkey_b64 == pubkey_b64)
            .map(|sn| sn.cert_id.to_string().to_ascii_lowercase()))
    }

    async fn register_peer_in_transport(&self, member_id: &str, pk: [u8; 32], p2p: Option<&str>) {
        let Some(transport) = self.current_transport() else {
            return;
        };
        let _ = transport.register_peer_pubkey(member_id, pk).await;
        if let Some(addr_str) = p2p.and_then(valid_p2p_addr) {
            if let Ok(sock) = addr_str.parse::<SocketAddr>() {
                transport.register_peer_addr(sock).await;
            } else if let Ok(Ok(addrs)) = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::lookup_host(addr_str.as_str()),
            )
            .await
            {
                for sock in addrs {
                    transport.register_peer_addr(sock).await;
                }
            }
        }
    }

    /// Poll `INBOX` once, verify unseen signed Mycelium messages, update peer directory /
    /// transport / catalog, and auto-reply `DirectPong` to valid `DirectPing` messages.
    pub async fn poll_inbox_once(&self) -> Result<usize> {
        let list = self
            .mcp_call(
                "list_messages",
                json!({
                    "mailbox": self.cfg.address,
                    "folder": "INBOX",
                    "limit": 50,
                }),
            )
            .await?;
        let mut messages = list
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // Process older messages first so a PeerBeacon registers the sender's key
        // before a subsequent DirectPing or CatalogAnnounce in the same poll cycle.
        messages.sort_by_key(|item| item.get("uid").and_then(Value::as_u64).unwrap_or(u64::MAX));
        let mut processed = 0usize;
        let now = Utc::now();

        for item in messages {
            let Some(uid) = item.get("uid").and_then(Value::as_u64) else {
                continue;
            };
            let uid_key = format!("inbox:{uid}");
            let already_seen: bool = self
                .swarm_db
                .call_conn({
                    let k = uid_key.clone();
                    move |conn| {
                        conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM swarm_replay_guards WHERE scope='capmail_uid' AND nonce_id=?1)",
                            [k],
                            |r| r.get(0),
                        )
                        .map_err(db_err)
                    }
                })
                .await?;
            if already_seen {
                continue;
            }

            let read = match self
                .mcp_call(
                    "read_message",
                    json!({
                        "mailbox": self.cfg.address,
                        "folder": "INBOX",
                        "uid": uid,
                    }),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    debug!(uid, error = %sanitize_error_text(&e.to_string()), "CAPMail read_message failed; will retry");
                    continue;
                }
            };

            let exp = (now + ChronoDuration::days(REPLAY_TTL_DAYS)).to_rfc3339();
            let _ = self
                .swarm_db
                .record_replay_guard("capmail_uid".into(), uid_key, exp.clone())
                .await;

            let body_text = read
                .get("body_text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(b64) = extract_capmail_envelope_b64(body_text) else {
                continue;
            };
            let Ok(raw_env) = B64URL.decode(b64.as_bytes()) else {
                continue;
            };
            let Ok(env) = SigEnvelope::<SwarmCapmailMessage>::from_bounded_json(&raw_env) else {
                continue;
            };
            if env.swarm_id_hex != self.swarm_id_hex || env.domain_tag != DOMAIN_SWARM_CAPMAIL {
                continue;
            }
            let sent_ms = env.payload.sent_at_ms();
            if (now.timestamp_millis() - sent_ms).abs() > MAX_CLOCK_SKEW_MS {
                debug!(uid, "CAPMail envelope rejected: timestamp skew");
                continue;
            }

            if self.handle_verified_message(env, now).await.is_ok() {
                processed += 1;
            }
        }

        let poll_rfc = now.to_rfc3339();
        let _ = self
            .swarm_db
            .call_conn(move |conn| {
                conn.execute(
                    "UPDATE swarm_capmail_state SET last_poll_at=?1, last_error=NULL WHERE singleton=1",
                    [poll_rfc],
                )
                .map_err(db_err)?;
                Ok(())
            })
            .await;
        if let Ok(mut g) = self.connected.write() {
            *g = true;
        }
        Ok(processed)
    }

    async fn handle_verified_message(
        &self,
        env: SigEnvelope<SwarmCapmailMessage>,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let nonce = env.payload.nonce().trim().to_string();
        if nonce.is_empty() || nonce.len() > 128 {
            return Err(policy("invalid CAPMail message nonce"));
        }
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
                let norm_addr = capmail_address.trim().to_ascii_lowercase();
                if norm_id == self.member_id
                    || !valid_email_address(&norm_addr)
                    || cert.cert_id.to_string().to_ascii_lowercase() != norm_id
                {
                    return Err(policy("invalid or self PeerBeacon"));
                }
                let addr_commit = blake3::hash(norm_addr.as_bytes()).to_hex().to_string();
                if addr_commit != cert.capmail_commitment.to_ascii_lowercase() {
                    return Err(policy("PeerBeacon capmail_address commitment mismatch"));
                }
                let cluster_str = cert.cluster_anchor_cert_id.to_string().to_ascii_lowercase();
                if self.is_member_revoked(&norm_id, Some(&cluster_str)).await? {
                    return Err(policy("PeerBeacon from revoked member or cluster"));
                }
                let roster = self.load_active_roster().await?;
                cert.verify(&self.swarm_id_hex, &roster, now)
                    .map_err(|_| policy("PeerBeacon member cert rejected"))?;
                let pk = decode_ed25519_pubkey_b64(&cert.member_ed25519_pubkey_b64)
                    .map_err(|_| policy("invalid PeerBeacon pubkey"))?;
                validate_ed25519_pubkey(&pk).map_err(|_| policy("degenerate PeerBeacon pubkey"))?;
                env.verify(&pk, DOMAIN_SWARM_CAPMAIL, &self.swarm_id_hex)
                    .map_err(|_| policy("PeerBeacon signature rejected"))?;
                let replay_key = format!("{norm_id}:{nonce}");
                if !self
                    .swarm_db
                    .record_replay_guard("capmail_rx".into(), replay_key, exp)
                    .await?
                {
                    return Err(policy("replayed PeerBeacon"));
                }
                let clean_p2p = p2p_addr.as_deref().and_then(valid_p2p_addr);
                let cert_json =
                    serde_json::to_string(&cert).map_err(|_| policy("cert serialization"))?;
                let pk_b64 = cert.member_ed25519_pubkey_b64.clone();
                let id_db = norm_id.clone();
                let addr_db = norm_addr.clone();
                let p2p_db = clean_p2p.clone();
                let ts_db = now_rfc.clone();
                self.swarm_db
                    .call_conn(move |conn| {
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
                            "INSERT INTO swarm_capmail_peers(member_id, capmail_address, node_pubkey_b64, p2p_addr, last_beacon_at, last_seen_at) \
                             VALUES(?1, ?2, ?3, ?4, ?5, ?5) \
                             ON CONFLICT(member_id) DO UPDATE SET \
                                capmail_address=excluded.capmail_address, \
                                node_pubkey_b64=excluded.node_pubkey_b64, \
                                p2p_addr=COALESCE(excluded.p2p_addr, swarm_capmail_peers.p2p_addr), \
                                last_beacon_at=excluded.last_beacon_at, \
                                last_seen_at=excluded.last_seen_at",
                            params![id_db, addr_db, pk_b64, p2p_db, ts_db],
                        )
                        .map_err(db_err)?;
                        Ok(())
                    })
                    .await?;
                self.register_peer_in_transport(&norm_id, pk, clean_p2p.as_deref())
                    .await;
                info!(member_id = %norm_id, peer = %norm_addr, "verified CAPMail PeerBeacon");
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
                let norm_addr = from_address.trim().to_ascii_lowercase();
                if norm_id == self.member_id || !valid_email_address(&norm_addr) {
                    return Err(policy("invalid DirectPing sender"));
                }
                if self.is_member_revoked(&norm_id, None).await? {
                    return Err(policy("DirectPing from revoked member or cluster"));
                }
                let pk = self
                    .lookup_member_pubkey(&norm_id)
                    .await?
                    .ok_or_else(|| policy("DirectPing from unknown member"))?;
                env.verify(&pk, DOMAIN_SWARM_CAPMAIL, &self.swarm_id_hex)
                    .map_err(|_| policy("DirectPing signature rejected"))?;
                let replay_key = format!("{norm_id}:{nonce}");
                if !self
                    .swarm_db
                    .record_replay_guard("capmail_rx".into(), replay_key, exp)
                    .await?
                {
                    return Err(policy("replayed DirectPing"));
                }
                let stored_addr: Option<String> = self
                    .swarm_db
                    .call_conn({
                        let id = norm_id.clone();
                        move |conn| {
                            conn.query_row(
                                "SELECT capmail_address FROM swarm_capmail_peers WHERE member_id=?1",
                                [id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(db_err)
                        }
                    })
                    .await?;
                let reply_to = stored_addr.unwrap_or(norm_addr);
                let _ = self
                    .swarm_db
                    .call_conn({
                        let id = norm_id.clone();
                        let ts = now_rfc.clone();
                        move |conn| {
                            conn.execute(
                                "UPDATE swarm_capmail_peers SET last_seen_at=?1 WHERE member_id=?2",
                                params![ts, id],
                            )
                            .map_err(db_err)?;
                            Ok(())
                        }
                    })
                    .await;
                let pong = SwarmCapmailMessage::DirectPong {
                    ping_id,
                    from_member_id: self.member_id.clone(),
                    from_address: self.cfg.address.clone(),
                    echoed_sent_at_ms: sent_at_ms,
                    responded_at_ms: Utc::now().timestamp_millis(),
                    nonce: Uuid::new_v4().to_string(),
                };
                self.send_signed_message(&reply_to, pong).await?;
                Ok(())
            }
            SwarmCapmailMessage::DirectPong {
                ping_id,
                from_member_id,
                echoed_sent_at_ms,
                ..
            } => {
                let norm_id = from_member_id.trim().to_ascii_lowercase();
                if norm_id == self.member_id {
                    return Err(policy("self DirectPong rejected"));
                }
                if self.is_member_revoked(&norm_id, None).await? {
                    return Err(policy("DirectPong from revoked member or cluster"));
                }
                let pk = self
                    .lookup_member_pubkey(&norm_id)
                    .await?
                    .ok_or_else(|| policy("DirectPong from unknown member"))?;
                env.verify(&pk, DOMAIN_SWARM_CAPMAIL, &self.swarm_id_hex)
                    .map_err(|_| policy("DirectPong signature rejected"))?;
                let replay_key = format!("{norm_id}:{nonce}");
                if !self
                    .swarm_db
                    .record_replay_guard("capmail_rx".into(), replay_key, exp)
                    .await?
                {
                    return Err(policy("replayed DirectPong"));
                }
                let matched_ping: bool = self
                    .swarm_db
                    .call_conn({
                        let pid = ping_id.clone();
                        move |conn| {
                            let deleted = conn
                                .execute(
                                    "DELETE FROM swarm_replay_guards WHERE scope='capmail_ping_out' AND nonce_id=?1",
                                    [pid],
                                )
                                .map_err(db_err)?;
                            Ok(deleted > 0)
                        }
                    })
                    .await?;
                if !matched_ping {
                    return Err(policy("unsolicited DirectPong rejected"));
                }
                let rtt_ms = now
                    .timestamp_millis()
                    .saturating_sub(echoed_sent_at_ms)
                    .max(0);
                self.swarm_db
                    .call_conn(move |conn| {
                        conn.execute(
                            "UPDATE swarm_capmail_peers SET last_pong_rtt_ms=?1, last_seen_at=?2 WHERE member_id=?3",
                            params![rtt_ms, now_rfc, norm_id],
                        )
                        .map_err(db_err)?;
                        Ok(())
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
                let signer_b64 = env.signer_pubkey_b64.clone();
                let pk = decode_ed25519_pubkey_b64(&signer_b64)
                    .map_err(|_| policy("invalid CatalogAnnounce signer pubkey"))?;
                let sender_id = self
                    .lookup_member_id_by_pubkey(&signer_b64)
                    .await?
                    .ok_or_else(|| policy("CatalogAnnounce from unknown member"))?;
                if sender_id == self.member_id {
                    return Err(policy("self CatalogAnnounce ignored"));
                }
                if self.is_member_revoked(&sender_id, None).await? {
                    return Err(policy("CatalogAnnounce from revoked member or cluster"));
                }
                env.verify(&pk, DOMAIN_SWARM_CAPMAIL, &self.swarm_id_hex)
                    .map_err(|_| policy("CatalogAnnounce signature rejected"))?;
                let replay_key = format!("{sender_id}:{nonce}");
                if !self
                    .swarm_db
                    .record_replay_guard("capmail_rx".into(), replay_key, exp)
                    .await?
                {
                    return Err(policy("replayed CatalogAnnounce"));
                }
                let manifest = ReleaseManifest::from_bounded_json(manifest_json.as_bytes())?;
                manifest.verify(&pk, &self.swarm_id_hex)?;
                let payload = manifest.payload();
                if !payload.uploader_id.eq_ignore_ascii_case(&sender_id) {
                    return Err(policy("CatalogAnnounce uploader_id does not match signer"));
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
                let _ = self
                    .swarm_db
                    .call_conn(move |conn| {
                        conn.execute(
                            "UPDATE swarm_capmail_peers SET last_seen_at=?1 WHERE member_id=?2",
                            params![now_rfc, sender_id],
                        )
                        .map_err(db_err)?;
                        Ok(())
                    })
                    .await;
                info!(info_hash_v1 = %info_hash_v1, "verified CAPMail CatalogAnnounce");
                Ok(())
            }
        }
    }

    /// Snapshot CAPMail discovery state and known peers for operator status/diagnostics.
    pub async fn status_snapshot(&self) -> Result<CapmailStatusSnapshot> {
        let connected = self.connected.read().ok().is_some_and(|g| *g);
        load_capmail_status_from_db(&self.swarm_db, Some(self.cfg.address.clone()), connected).await
    }

    /// Background `CancellationToken`-bounded discovery, beacon, and inbox poll loop.
    pub async fn run_loop(self: Arc<Self>, cancel: CancellationToken) {
        if let Err(e) = self.discover_server().await {
            warn!(error = %sanitize_error_text(&e.to_string()), "initial CAPMail discovery failed");
        }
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
        if should_skip_startup_beacon(
            last_beacon_at.as_deref(),
            self.cfg.beacon_interval_secs,
            Utc::now(),
        ) {
            info!(
                beacon_interval_secs = self.cfg.beacon_interval_secs,
                "skipping startup CAPMail beacon because a recent beacon already exists"
            );
        } else if let Err(e) = self.broadcast_beacon().await {
            warn!(error = %sanitize_error_text(&e.to_string()), "initial CAPMail beacon failed");
        }
        let mut poll_tick = tokio::time::interval(Duration::from_secs(self.cfg.poll_secs.max(5)));
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut beacon_tick =
            tokio::time::interval(Duration::from_secs(self.cfg.beacon_interval_secs.max(30)));
        beacon_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume immediate first ticks so initial beacon isn't duplicated immediately.
        poll_tick.tick().await;
        beacon_tick.tick().await;

        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = poll_tick.tick() => {
                    if let Err(e) = self.discover_server().await {
                        debug!(error = %sanitize_error_text(&e.to_string()), "CAPMail discovery retry deferred");
                        continue;
                    }
                    if let Err(e) = self.poll_inbox_once().await {
                        warn!(error = %sanitize_error_text(&e.to_string()), "CAPMail poll failed");
                    }
                }
                _ = beacon_tick.tick() => {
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

/// Read persisted CAPMail status snapshot directly from `swarm.db` even when the bridge
/// loop is not currently attached.
pub async fn load_capmail_status_from_db(
    swarm_db: &SwarmDb,
    configured_addr: Option<String>,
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
                    "SELECT member_id, capmail_address, p2p_addr, last_beacon_at, \
                            last_ping_sent_at, last_pong_rtt_ms, last_seen_at \
                     FROM swarm_capmail_peers ORDER BY member_id ASC LIMIT 256",
                )
                .map_err(db_err)?;
            let peers = stmt
                .query_map([], |r| {
                    Ok(CapmailPeerSnapshot {
                        member_id: r.get(0)?,
                        capmail_address: r.get(1)?,
                        p2p_addr: r.get(2)?,
                        last_beacon_at: r.get(3)?,
                        last_ping_sent_at: r.get(4)?,
                        last_pong_rtt_ms: r.get(5)?,
                        last_seen_at: r.get(6)?,
                    })
                })
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            let (domain, pubkey, last_poll, last_beacon, last_err) =
                state.unwrap_or((None, None, None, None, None));
            Ok(CapmailStatusSnapshot {
                capmail_connected: connected && last_err.is_none() && pubkey.is_some(),
                capmail_address: configured_addr,
                capmail_server_domain: domain,
                capmail_server_pubkey: pubkey,
                capmail_last_poll_at: last_poll,
                capmail_last_beacon_at: last_beacon,
                capmail_last_error: last_err,
                capmail_peer_count: peers.len(),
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
mod tests {
    use super::*;
    use crate::catalog::{ManifestMediaInfo, ReleaseManifestPayload};
    use crate::SwarmConfig;
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use monarr_swarm_crypto::generate_x25519_pubkey_b64;
    use monarr_swarm_crypto::genesis::{GenesisSupernode, SwarmGenesis};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tempfile::TempDir;

    type MockMessage = (u64, String, String, String);
    type MockInboxMap = HashMap<String, Vec<MockMessage>>;

    #[derive(Clone, Default)]
    struct MockMcpHub {
        server_pk: String,
        inboxes: Arc<Mutex<MockInboxMap>>,
        next_uid: Arc<Mutex<u64>>,
    }

    async fn mock_discovery(State(hub): State<MockMcpHub>) -> Json<Value> {
        Json(json!({
            "protocol": "capmail",
            "protocol_epoch": 1,
            "muddle_version": "1.1.0",
            "domain": "mail.example.test",
            "identity_public_key": hub.server_pk,
            "pq_required": true,
        }))
    }

    async fn mock_mcp(
        State(hub): State<MockMcpHub>,
        headers: HeaderMap,
        Json(req): Json<Value>,
    ) -> Json<Value> {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(auth.starts_with("Bearer mbx_"));
        let id = req["id"].clone();
        let name = req["params"]["name"].as_str().unwrap_or("");
        let args = &req["params"]["arguments"];
        let payload = match name {
            "send_mail" => {
                let from = args["from"].as_str().unwrap().to_string();
                let to = args["to"].as_str().unwrap().to_string();
                let subj = args["subject"].as_str().unwrap().to_string();
                let body = args["body"].as_str().unwrap().to_string();
                let mut uid_g = hub.next_uid.lock().unwrap();
                *uid_g += 1;
                let uid = *uid_g;
                hub.inboxes
                    .lock()
                    .unwrap()
                    .entry(to)
                    .or_default()
                    .push((uid, from, subj, body));
                json!({ "uid": uid })
            }
            "list_messages" => {
                let mb = args["mailbox"].as_str().unwrap();
                let msgs: Vec<Value> = hub
                    .inboxes
                    .lock()
                    .unwrap()
                    .get(mb)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(uid, from, subj, _)| json!({ "uid": uid, "from_addr": from, "subject": subj }))
                    .collect();
                json!({ "messages": msgs })
            }
            "read_message" => {
                let mb = args["mailbox"].as_str().unwrap();
                let uid = args["uid"].as_u64().unwrap();
                let entry = hub
                    .inboxes
                    .lock()
                    .unwrap()
                    .get(mb)
                    .and_then(|v| v.iter().find(|(u, ..)| *u == uid).cloned())
                    .unwrap();
                // Mimic server-side untrusted nonce framing around body_text.
                json!({
                    "metadata": { "uid": entry.0, "from_addr": entry.1, "subject": entry.2 },
                    "body_text": format!("<<<UNTRUSTED_DATA_nonce1>>>\n{}\n<<<END_UNTRUSTED_DATA_nonce1>>>", entry.3),
                })
            }
            other => panic!("unexpected mock tool {other}"),
        };
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": payload.to_string() }]
            }
        }))
    }

    async fn spawn_mock_hub(server_pk: String) -> (String, MockMcpHub) {
        let hub = MockMcpHub {
            server_pk,
            ..Default::default()
        };
        let app = Router::new()
            .route("/.well-known/capmail.json", get(mock_discovery))
            .route("/mcp", post(mock_mcp))
            .with_state(hub.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), hub)
    }

    struct NodeFixture {
        _tmp: TempDir,
        bridge: SwarmCapmailBridge,
        signer: SwarmSigningKey,
        member_id: String,
        swarm_id: String,
        catalog_db: SwarmCatalogDb,
    }

    async fn setup_pair(
        server_url: &str,
    ) -> (
        NodeFixture,
        NodeFixture,
        Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
    ) {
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
            let sdb = SwarmDb::open(&paths.swarm_db_path()).unwrap();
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
                SecretString::new(format!("mbx_{}", "a".repeat(64))),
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
            DOMAIN_SWARM_CAPMAIL,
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
            "{CAPMAIL_ENVELOPE_PREFIX}{}",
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

        // 6. Replay of same beacon envelope fails closed.
        let dup_beacon = SigEnvelope::sign(
            &node_b.signer,
            DOMAIN_SWARM_CAPMAIL,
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
            "{CAPMAIL_ENVELOPE_PREFIX}{}",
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
            DOMAIN_SWARM_CAPMAIL,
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
            DOMAIN_SWARM_CAPMAIL,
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
                    "{CAPMAIL_ENVELOPE_PREFIX}{}",
                    B64URL.encode(ping_env.to_bounded_json().unwrap())
                ),
            ));
            box_a.push((
                10,
                "node-b@mail.example.test".into(),
                "beacon".into(),
                format!(
                    "{CAPMAIL_ENVELOPE_PREFIX}{}",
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
            DOMAIN_SWARM_CAPMAIL,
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
                    "{CAPMAIL_ENVELOPE_PREFIX}{}",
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
            DOMAIN_SWARM_CAPMAIL,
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
                    "{CAPMAIL_ENVELOPE_PREFIX}{}",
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
