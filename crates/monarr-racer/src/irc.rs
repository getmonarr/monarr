use crate::definitions::{
    shared_definitions, strip_irc_formatting, CompiledDefinition, MultiLineAssembler,
    ParsedAnnounce,
};
use crate::store::{
    is_blocked_btn_support_channel, is_forbidden_irc_invite_tokens, RacerNetworkRow,
};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use monarr_core::config::IrcNetworkConfig;
use monarr_core::SecretString;
use monarr_kernel::TokenBucket;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify, RwLock};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

pub const IRC_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const IRC_PING_INTERVAL: Duration = Duration::from_secs(60);
pub const IRC_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(180);
pub const MAX_IRC_LINE_BYTES: usize = 16 * 1024;
pub const MAX_CHANNEL_HISTORY_KEYS: usize = 256;
pub const MAX_CHANNEL_HISTORY_LINES: usize = 50;
const IRC_POST_AUTH_JOIN_DELAY: Duration = Duration::from_secs(1);
const IRC_NICKSERV_PRE_VHOST_JOIN_DELAY: Duration = Duration::from_secs(2);
const IRC_PENDING_AUTH_FALLBACK_DELAY: Duration = Duration::from_secs(4);
const IRC_TRANSIENT_473_SETTLE_WINDOW: Duration = Duration::from_secs(5);
const IRC_TRANSIENT_473_WARN_GRACE: Duration = Duration::from_secs(6);

/// Proof that an outbound IRC `PRIVMSG` originated from an authenticated inbound email reply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailBridgeReplyProof {
    pub email_uid: u64,
    pub thread_id: String,
    pub sender_email: String,
}

#[derive(Debug, Clone)]
pub struct AuthorizedIrcOutbound {
    pub target: String,
    pub line: String,
    pub proof: EmailBridgeReplyProof,
}

/// Audit entry recorded whenever an email-authorized reply is written to IRC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundAuditEntry {
    pub at: DateTime<Utc>,
    pub network: String,
    pub target: String,
    pub email_uid: u64,
    pub thread_id: String,
    pub sender_email: String,
    pub preview: String,
}

/// Live ring-buffered IRC channel transcript line for status inspection and screen grabs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelTranscriptLine {
    pub at: DateTime<Utc>,
    pub kind: String,
    pub sender: String,
    pub text: String,
    pub is_self: bool,
    pub authorized_email_uid: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkTelemetry {
    pub connected: bool,
    pub tracker_preset: String,
    pub server: String,
    pub port: u16,
    pub nick: String,
    pub join_on_invite_only: bool,
    pub configured_channels: Vec<String>,
    pub joined_channels: BTreeSet<String>,
    pub reconnect_count: u64,
    pub announces_seen: u64,
    pub invites_sent_last_hour: usize,
    pub last_connected_at: Option<DateTime<Utc>>,
    pub last_announce_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaslMechanism {
    None,
    Plain,
    External,
}

/// Runtime network specification combining DB/TOML network settings with optional Vault secrets.
#[derive(Debug, Clone)]
pub struct SupervisedNetworkSpec {
    pub network_id: String,
    pub config: IrcNetworkConfig,
    pub definition_id: String,
    pub announce_bots: Vec<String>,
    pub sasl_mechanism: SaslMechanism,
    pub server_password: Option<SecretString>,
    pub enabled: bool,
}

impl SupervisedNetworkSpec {
    pub fn from_config(cfg: IrcNetworkConfig) -> Self {
        let definition_id = cfg
            .tracker_preset
            .clone()
            .unwrap_or_else(|| "generic".to_string())
            .to_ascii_lowercase();
        let sasl_mechanism = if cfg.sasl_username.is_some() && cfg.sasl_password.is_some() {
            SaslMechanism::Plain
        } else {
            SaslMechanism::None
        };
        let announce_bots = cfg.announce_bot.clone().into_iter().collect();
        Self {
            network_id: cfg.name.clone(),
            config: cfg,
            definition_id,
            announce_bots,
            sasl_mechanism,
            server_password: None,
            enabled: true,
        }
    }

    pub fn from_row(
        row: &RacerNetworkRow,
        vault_secret: Option<SecretString>,
        invite_cmd: Option<SecretString>,
    ) -> Self {
        let mut cfg = IrcNetworkConfig {
            name: row.name.clone(),
            tracker_preset: Some(row.definition_id.clone()),
            server: row.server.clone(),
            port: row.port,
            use_tls: row.use_tls,
            nick: row.nick.clone(),
            channels: row.channels.clone(),
            announce_bot: row.announce_bots.first().cloned(),
            reconnect_delay_secs: row.reconnect_delay_secs,
            max_reconnect_delay_secs: row.max_reconnect_delay_secs,
            invite_command: invite_cmd,
            ..Default::default()
        };
        let mut sasl_mechanism = SaslMechanism::None;
        let mut server_password = None;
        match row.auth_method.to_ascii_lowercase().as_str() {
            "nickserv" => cfg.nickserv_password = vault_secret,
            "sasl_plain" => {
                cfg.sasl_username = Some(row.nick.clone());
                cfg.sasl_password = vault_secret;
                sasl_mechanism = SaslMechanism::Plain;
            }
            "sasl_external" => {
                sasl_mechanism = SaslMechanism::External;
            }
            "server_pass" => {
                server_password = vault_secret;
            }
            _ => {}
        }
        Self {
            network_id: row.id.clone(),
            config: cfg,
            definition_id: row.definition_id.clone(),
            announce_bots: row.announce_bots.clone(),
            sasl_mechanism,
            server_password,
            enabled: row.enabled,
        }
    }

    pub fn spec_hash(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.network_id.as_bytes());
        h.update(self.config.name.as_bytes());
        h.update(self.config.server.as_bytes());
        h.update(self.config.port.to_le_bytes());
        h.update([u8::from(self.config.use_tls), u8::from(self.enabled)]);
        h.update(self.config.nick.as_bytes());
        h.update(self.definition_id.as_bytes());
        for c in &self.config.channels {
            h.update(c.as_bytes());
            h.update([0]);
        }
        for b in &self.announce_bots {
            h.update(b.as_bytes());
            h.update([0]);
        }
        let d = h.finalize();
        let mut out = String::with_capacity(16);
        for byte in &d[..8] {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }
}

/// Host callbacks connecting `irc.rs` session loops to `RacerEngine`.
pub trait IrcHost: Send + Sync + 'static {
    fn is_kill_switched(&self) -> bool;
    fn is_network_kill_switched(&self, network: &str) -> bool;
    fn network_kill_switch_reason(&self, network: &str) -> Option<String>;
    fn disconnect_notify(&self) -> &Arc<Notify>;
    fn register_outbound_tx(&self, network: &str, tx: mpsc::UnboundedSender<AuthorizedIrcOutbound>);
    fn unregister_outbound_tx(&self, network: &str);
    fn was_recently_authorized(&self, network: &str, target: &str, text: &str) -> bool;
    fn record_authorized_send(&self, network: &str, out: &AuthorizedIrcOutbound);
    fn trigger_network_disconnect(&self, network: &str, reason: String);
    fn trigger_emergency_disconnect(&self, network: &str, reason: String);
    fn record_channel_line(&self, network: &str, channel: &str, line: ChannelTranscriptLine);
    fn allow_invite(&self, network: &str, max_per_hour: u32) -> bool;
    fn set_connected(&self, network: &str, connected: bool, error: Option<String>);
    fn set_channel_joined(&self, network: &str, channel: &str, joined: bool);
    fn record_reconnect(&self, network: &str, error: Option<String>);
    fn on_announce(&self, network: &str, channel: &str, sender: &str, parsed: ParsedAnnounce);
    fn publish_mention(
        &self,
        network: &str,
        channel: &str,
        sender: &str,
        is_dm: bool,
        message: String,
        context_lines: Vec<String>,
    );
    fn emit_connection_changed(
        &self,
        network_id: &str,
        network_name: &str,
        connected: bool,
        reason: Option<String>,
    );
    fn clear_network_kill_switch(&self, network: &str);
}

struct SupervisedTask {
    cancel: CancellationToken,
    spec_hash: String,
    spec: SupervisedNetworkSpec,
    handle: JoinHandle<()>,
}

/// Dynamic multi-network IRC supervisor supporting zero-restart reconciliation and reconnects.
pub struct RacerNetworkSupervisor {
    tasks: RwLock<HashMap<String, SupervisedTask>>,
    host: Arc<dyn IrcHost>,
    run_cancel: std::sync::RwLock<Option<CancellationToken>>,
}

impl RacerNetworkSupervisor {
    pub fn new(host: Arc<dyn IrcHost>, root_cancel: CancellationToken) -> Self {
        Self {
            tasks: RwLock::new(HashMap::new()),
            host,
            run_cancel: std::sync::RwLock::new(Some(root_cancel)),
        }
    }

    pub fn new_inactive(host: Arc<dyn IrcHost>) -> Self {
        Self {
            tasks: RwLock::new(HashMap::new()),
            host,
            run_cancel: std::sync::RwLock::new(None),
        }
    }

    pub fn activate(&self, cancel: CancellationToken) {
        let mut guard = self.run_cancel.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(cancel);
    }

    pub async fn deactivate_and_stop_all(&self) {
        {
            let mut guard = self.run_cancel.write().unwrap_or_else(|e| e.into_inner());
            if let Some(tok) = guard.take() {
                tok.cancel();
            }
        }
        self.stop_all().await;
    }

    pub fn is_active(&self) -> bool {
        self.active_run_cancel().is_some()
    }

    fn active_run_cancel(&self) -> Option<CancellationToken> {
        let guard = self.run_cancel.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().filter(|tok| !tok.is_cancelled()).cloned()
    }

    pub async fn reconcile(&self, specs: Vec<SupervisedNetworkSpec>) {
        let Some(active_cancel) = self.active_run_cancel() else {
            self.stop_all().await;
            return;
        };

        let mut wanted: HashMap<String, SupervisedNetworkSpec> = HashMap::new();
        for s in specs {
            if s.enabled {
                wanted.insert(s.network_id.clone(), s);
            }
        }

        let mut to_await = Vec::new();
        {
            let mut guard = self.tasks.write().await;
            let existing_ids: Vec<String> = guard.keys().cloned().collect();
            for id in existing_ids {
                let needs_stop = match wanted.get(&id) {
                    None => true,
                    Some(new_spec) => guard.get(&id).is_some_and(|t| {
                        t.spec_hash != new_spec.spec_hash() || t.handle.is_finished()
                    }),
                };
                if needs_stop {
                    if let Some(old) = guard.remove(&id) {
                        old.cancel.cancel();
                        to_await.push(old.handle);
                    }
                }
            }
            for (id, spec) in wanted {
                if active_cancel.is_cancelled() {
                    break;
                }
                if let std::collections::hash_map::Entry::Vacant(e) = guard.entry(id) {
                    let cancel = active_cancel.child_token();
                    let spec_hash = spec.spec_hash();
                    let host = Arc::clone(&self.host);
                    let run_spec = spec.clone();
                    let run_cancel = cancel.clone();
                    let handle = tokio::spawn(async move {
                        run_irc_network(run_spec, host, run_cancel).await;
                    });
                    e.insert(SupervisedTask {
                        cancel,
                        spec_hash,
                        spec,
                        handle,
                    });
                }
            }
        }

        for h in to_await {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
    }

    pub async fn reconnect_network(
        &self,
        id_or_name: &str,
        ack_kill_switch: bool,
    ) -> std::result::Result<(), String> {
        let Some(active_cancel) = self.active_run_cancel() else {
            return Err("racer network supervisor is inactive".into());
        };

        let mut guard = self.tasks.write().await;
        let found_key = guard
            .iter()
            .find(|(id, t)| {
                id.eq_ignore_ascii_case(id_or_name)
                    || t.spec.config.name.eq_ignore_ascii_case(id_or_name)
            })
            .map(|(id, _)| id.clone())
            .ok_or_else(|| format!("IRC network '{id_or_name}' is not active in supervisor"))?;

        let old = guard.remove(&found_key).unwrap();
        let net_name = old.spec.config.name.clone();
        if self.host.is_network_kill_switched(&net_name) {
            if !ack_kill_switch {
                guard.insert(found_key, old);
                return Err(format!(
                    "network '{net_name}' is kill-switched; pass ack_kill_switch=true to reconnect"
                ));
            }
            self.host.clear_network_kill_switch(&net_name);
        }

        old.cancel.cancel();
        let spec = old.spec;
        let spec_hash = old.spec_hash;
        drop(guard);
        let _ = tokio::time::timeout(Duration::from_secs(3), old.handle).await;

        let Some(active_cancel) = self
            .active_run_cancel()
            .or(Some(active_cancel).filter(|c| !c.is_cancelled()))
        else {
            return Err("racer network supervisor deactivated during reconnect".into());
        };

        let cancel = active_cancel.child_token();
        let host = Arc::clone(&self.host);
        let run_spec = spec.clone();
        let run_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_irc_network(run_spec, host, run_cancel).await;
        });
        let mut guard = self.tasks.write().await;
        guard.insert(
            found_key,
            SupervisedTask {
                cancel,
                spec_hash,
                spec,
                handle,
            },
        );
        Ok(())
    }

    pub async fn stop_all(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self.tasks.write().await;
            guard
                .drain()
                .map(|(_, t)| {
                    t.cancel.cancel();
                    t.handle
                })
                .collect()
        };
        for h in handles {
            let _ = tokio::time::timeout(Duration::from_secs(3), h).await;
        }
    }
}

/// Reject sending any IRC `PRIVMSG` to `CableGuy` or containing `IRCKey` (e.g. `ENTER #chan user irckey`).
pub fn is_forbidden_irc_invite(bot: &str, cmd: &str) -> bool {
    is_forbidden_irc_invite_tokens(bot, cmd)
}

/// Never auto-join `#BTN-Support` (BTN rules forbid automated bots/idle lurking in support).
pub fn is_blocked_btn_autojoin_channel(chan: &str) -> bool {
    is_blocked_btn_support_channel(chan)
}

/// Block outbound IRC messages to `#BTN-Announce` and `#BTN-Support`.
pub fn is_blocked_btn_reply_target(target: &str) -> bool {
    let t = target.trim();
    t.eq_ignore_ascii_case("#BTN-Announce") || t.eq_ignore_ascii_case("#BTN-Support")
}

fn active_irc_nicks() -> &'static Mutex<std::collections::HashSet<(String, String)>> {
    static ACTIVE: OnceLock<Mutex<std::collections::HashSet<(String, String)>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

pub struct IrcNickGuard {
    key: (String, String),
}

impl IrcNickGuard {
    pub fn acquire(server: &str, port: u16, nick: &str) -> std::result::Result<Self, String> {
        let key = (
            format!("{}:{}", server.trim().to_ascii_lowercase(), port),
            nick.trim().to_ascii_lowercase(),
        );
        let mut guard = active_irc_nicks().lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(key.clone()) {
            return Err(format!(
                "single-instance IRC nick lock already held for '{nick}' on {server}:{port} (refusing clone connection)"
            ));
        }
        Ok(Self { key })
    }
}

impl Drop for IrcNickGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = active_irc_nicks().lock() {
            guard.remove(&self.key);
        }
    }
}

/// Parse standard IRC `PRIVMSG` lines (`:nick!user@host PRIVMSG #chan :message`)
/// into `(sender_nick, channel, body)`.
pub fn parse_irc_privmsg(line: &str) -> Option<(String, String, String)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(':')?;
    let (prefix, after_prefix) = rest.split_once(' ')?;
    let nick = prefix.split('!').next()?.to_string();
    let after_cmd = after_prefix.strip_prefix("PRIVMSG ")?;
    let (chan, msg) = after_cmd.split_once(" :")?;
    Some((nick, chan.to_string(), msg.to_string()))
}

/// Parse IRC `INVITE` lines (`:bot!user@host INVITE target :#channel` or `INVITE target #channel`)
/// into `(sender_nick, channel)`.
pub fn parse_irc_invite(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(':')?;
    let (prefix, after_prefix) = rest.split_once(' ')?;
    let sender = prefix.split('!').next()?.to_string();
    let after_cmd = after_prefix.strip_prefix("INVITE ")?;
    let (_target, chan_part) = after_cmd.split_once(' ')?;
    let channel = chan_part.trim().trim_start_matches(':').trim().to_string();
    if channel.is_empty() {
        return None;
    }
    Some((sender, channel))
}

/// Case-insensitive ASCII word-boundary nick mention match (`testusr`, `@testusr`, `testusr:`).
pub fn message_mentions_nick(clean_msg: &str, nick: &str) -> bool {
    let needle = nick.trim();
    if needle.is_empty() || clean_msg.is_empty() {
        return false;
    }
    let hay_lower = clean_msg.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let bytes = hay_lower.as_bytes();
    let nlen = needle_lower.len();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';

    let mut offset = 0;
    while let Some(pos) = hay_lower[offset..].find(&needle_lower) {
        let start = offset + pos;
        let end = start + nlen;
        let left_ok = start == 0 || !is_ident(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
        while offset < bytes.len() && !hay_lower.is_char_boundary(offset) {
            offset += 1;
        }
        if offset >= bytes.len() {
            break;
        }
    }
    false
}

/// Parse a channel entry which may be `"#channel"` or `"#channel channel_key"`.
pub fn parse_channel_and_key(raw: &str) -> Option<(String, Option<String>)> {
    let mut parts = raw.split_whitespace();
    let chan = parts.next()?.trim();
    if chan.is_empty() {
        return None;
    }
    let key = parts
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((chan.to_string(), key))
}

/// Extract CTCP payload (`\x01CMD args\x01`). Returns `(is_action, unwrapped_text, ctcp_command)`.
pub fn parse_ctcp(msg: &str) -> (bool, &str, Option<&str>) {
    if let Some(rest) = msg.strip_prefix("\x01ACTION ") {
        return (true, rest.trim_end_matches('\x01'), Some("ACTION"));
    }
    if let Some(inner) = msg
        .strip_prefix('\x01')
        .and_then(|s| s.strip_suffix('\x01'))
    {
        let cmd = inner.split_whitespace().next().unwrap_or("");
        return (false, "", Some(cmd));
    }
    if msg.starts_with('\x01') {
        return (false, "", Some("UNKNOWN"));
    }
    (false, msg, None)
}

pub fn is_announce_sender_allowed(
    net: &IrcNetworkConfig,
    def: Option<&CompiledDefinition>,
    extra_bots: &[String],
    nick: &str,
) -> bool {
    if nick.eq_ignore_ascii_case(&net.nick) {
        return false;
    }
    if !extra_bots.is_empty() {
        return extra_bots.iter().any(|b| b.eq_ignore_ascii_case(nick));
    }
    if let Some(bot) = net
        .announce_bot
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
    {
        return bot.eq_ignore_ascii_case(nick);
    }
    if net.announce_regex.is_some() {
        return true;
    }
    if let Some(d) = def {
        return d.allows_bot(nick);
    }
    true
}

fn is_ignored_mention_sender(sender: &str, net: &IrcNetworkConfig, extra_bots: &[String]) -> bool {
    if sender.eq_ignore_ascii_case(&net.nick) {
        return true;
    }
    if extra_bots.iter().any(|b| b.eq_ignore_ascii_case(sender)) {
        return true;
    }
    if net
        .announce_bot
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case(sender))
    {
        return true;
    }
    if net
        .invite_bot
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case(sender))
    {
        return true;
    }
    [
        "nickserv", "chanserv", "hostserv", "operserv", "memoserv", "global", "cableguy",
    ]
    .iter()
    .any(|svc| sender.eq_ignore_ascii_case(svc))
}

fn parse_irc_prefix_nick(line: &str) -> Option<&str> {
    let rest = line.strip_prefix(':')?;
    let prefix = rest.split_whitespace().next()?;
    Some(prefix.split('!').next().unwrap_or(prefix))
}

fn parse_irc_notice(line: &str) -> Option<(String, String, String)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(':')?;
    let (prefix, after_prefix) = rest.split_once(' ')?;
    let nick = prefix.split('!').next()?.to_string();
    let after_cmd = after_prefix.strip_prefix("NOTICE ")?;
    let (target, msg) = after_cmd.split_once(" :")?;
    Some((nick, target.to_string(), msg.to_string()))
}

pub(crate) fn redact_irc_line(line: &str, spec: &SupervisedNetworkSpec) -> String {
    let mut out = line.to_string();
    for secret in [
        spec.config
            .nickserv_password
            .as_ref()
            .map(|s| s.expose_secret()),
        spec.config
            .sasl_password
            .as_ref()
            .map(|s| s.expose_secret()),
        spec.config
            .invite_command
            .as_ref()
            .map(|s| s.expose_secret()),
        spec.server_password.as_ref().map(|s| s.expose_secret()),
    ]
    .into_iter()
    .flatten()
    {
        let s = secret.trim();
        if !s.is_empty() {
            out = out.replace(s, "[REDACTED]");
        }
    }
    crate::actions::redact_racer_preview_text(&out)
}

pub fn jittered_backoff(secs: u64) -> Duration {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base_ms = secs.saturating_mul(1000).max(100);
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let permille = (n % 501) as i64 - 250;
    let jittered_ms = ((base_ms as i128 * (1000 + permille as i128)) / 1000).max(100) as u64;
    Duration::from_millis(jittered_ms)
}

#[derive(Debug, Default)]
pub struct ChannelHistoryRing {
    pub entries: HashMap<String, VecDeque<String>>,
    pub order: VecDeque<String>,
}

impl ChannelHistoryRing {
    pub fn push(&mut self, key: String, line: String) {
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= MAX_CHANNEL_HISTORY_KEYS {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(key.clone());
        }
        let buf = self.entries.entry(key).or_default();
        while buf.len() >= MAX_CHANNEL_HISTORY_LINES {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    pub fn snapshot(&self, key: &str) -> Vec<String> {
        self.entries
            .get(key)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn has_irc_control_chars(val: &str) -> bool {
    val.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
}

fn sanitize_irc_field(val: &str) -> String {
    val.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect()
}

async fn write_irc_line<W: AsyncWrite + Unpin>(
    write_half: &mut W,
    raw_cmd: &str,
) -> std::result::Result<(), String> {
    let clean = sanitize_irc_field(raw_cmd);
    if clean.is_empty() {
        return Ok(());
    }
    let wire = format!("{clean}\r\n");
    write_half
        .write_all(wire.as_bytes())
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaslState {
    NotUsed,
    Requested,
    AwaitingPlus,
    AwaitingOutcome,
    Completed,
}

struct DeferredJoinWarning {
    code: String,
    channel: String,
    line: String,
    deadline: tokio::time::Instant,
}

/// Tracks per-connection channel join, auth/vHost settle, and deferred 473/477 warning state.
#[derive(Default)]
struct ChannelJoinState {
    welcomed: bool,
    welcomed_at: Option<tokio::time::Instant>,
    has_nickserv_auth: bool,
    nickserv_identified: bool,
    has_pending_auth: bool,
    post_auth_vhost_applied: bool,
    join_sent: BTreeSet<String>,
    joined_channels: BTreeSet<String>,
    retry_after_473: BTreeSet<String>,
    retried_473_channels: BTreeSet<String>,
    deferred_join_warnings: HashMap<String, DeferredJoinWarning>,
    pending_join_at: Option<tokio::time::Instant>,
}

impl ChannelJoinState {
    fn schedule_after_sasl_end(&mut self, join_on_invite_only: bool) {
        if self.welcomed
            && !join_on_invite_only
            && self.join_sent.is_empty()
            && self.pending_join_at.is_none()
        {
            let delay = if self.has_pending_auth {
                IRC_PENDING_AUTH_FALLBACK_DELAY
            } else {
                Duration::ZERO
            };
            self.pending_join_at = Some(tokio::time::Instant::now() + delay);
        }
    }

    fn schedule_post_settle_join(&mut self, delay: Duration, allow_extend_within_cap: bool) {
        let now = tokio::time::Instant::now();
        let mut target = now + delay;
        if allow_extend_within_cap {
            if let Some(w) = self.welcomed_at {
                target = target.min(w + IRC_PENDING_AUTH_FALLBACK_DELAY);
            }
            if self.pending_join_at.is_some() || !self.retry_after_473.is_empty() {
                self.pending_join_at = Some(target);
            }
        } else if let Some(existing) = self.pending_join_at {
            self.pending_join_at = Some(existing.min(target));
        } else if !self.retry_after_473.is_empty() {
            self.pending_join_at = Some(target);
        }
    }

    fn on_vhost_applied(&mut self, join_on_invite_only: bool) {
        // Only treat 396 as post-auth vHost once NickServ (if configured) has identified,
        // so an initial connect cloak does not shortcut pending NickServ/services setup.
        let auth_settled = !self.has_nickserv_auth || self.nickserv_identified;
        if auth_settled && !self.post_auth_vhost_applied {
            self.post_auth_vhost_applied = true;
            if !join_on_invite_only {
                self.schedule_post_settle_join(IRC_POST_AUTH_JOIN_DELAY, true);
            }
        }
    }

    fn on_nickserv_identified(&mut self, join_on_invite_only: bool) {
        self.nickserv_identified = true;
        if !join_on_invite_only {
            let delay = if self.post_auth_vhost_applied {
                IRC_POST_AUTH_JOIN_DELAY
            } else {
                IRC_NICKSERV_PRE_VHOST_JOIN_DELAY
            };
            self.schedule_post_settle_join(delay, false);
        }
    }

    fn on_join_blocked(
        &mut self,
        network_name: &str,
        code: &str,
        chan: &str,
        clean_line: String,
        join_on_invite_only: bool,
    ) -> bool {
        let key = chan.to_ascii_lowercase();
        // Clear in-flight state so a subsequent INVITE or post-396 retry can still JOIN.
        self.join_sent.remove(&key);
        if !matches!(code, "473" | "477") {
            return false;
        }
        debug!(
            network = %network_name,
            code = %code,
            channel = %chan,
            line = %clean_line,
            "transient IRC channel join blocked; waiting for vHost/NickServ/INVITE settle"
        );
        let now = tokio::time::Instant::now();
        self.deferred_join_warnings
            .entry(key.clone())
            .or_insert_with(|| DeferredJoinWarning {
                code: code.to_string(),
                channel: chan.to_string(),
                line: clean_line,
                deadline: now + IRC_TRANSIENT_473_WARN_GRACE,
            });
        let in_settle_window = (self.has_nickserv_auth && !self.nickserv_identified)
            || !self.post_auth_vhost_applied
            || self
                .welcomed_at
                .is_some_and(|w| now.duration_since(w) < IRC_TRANSIENT_473_SETTLE_WINDOW);
        if !join_on_invite_only
            && !self.joined_channels.contains(&key)
            && !self.retried_473_channels.contains(&key)
            && in_settle_window
        {
            self.retry_after_473.insert(key);
        }
        true
    }

    fn on_self_joined(&mut self, chan: &str) {
        let key = chan.to_ascii_lowercase();
        self.joined_channels.insert(key.clone());
        self.deferred_join_warnings.remove(&key);
        self.retry_after_473.remove(&key);
        self.retried_473_channels.remove(&key);
    }

    fn on_self_removed(&mut self, chan: &str) {
        let key = chan.to_ascii_lowercase();
        self.join_sent.remove(&key);
        self.joined_channels.remove(&key);
        self.deferred_join_warnings.remove(&key);
        self.retry_after_473.remove(&key);
        self.retried_473_channels.remove(&key);
    }

    fn next_deferred_warn_at(&self) -> Option<tokio::time::Instant> {
        self.deferred_join_warnings
            .values()
            .map(|entry| entry.deadline)
            .min()
    }

    fn emit_expired_warnings(&mut self, network_name: &str) {
        let now = tokio::time::Instant::now();
        let expired: Vec<String> = self
            .deferred_join_warnings
            .iter()
            .filter(|(_, entry)| entry.deadline <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(entry) = self.deferred_join_warnings.remove(&key) {
                if !self.joined_channels.contains(&key) {
                    warn!(
                        network = %network_name,
                        code = %entry.code,
                        channel = %entry.channel,
                        line = %entry.line,
                        "IRC server notice/error"
                    );
                }
            }
        }
    }

    async fn send_pending_joins<W: AsyncWrite + Unpin>(
        &mut self,
        write_half: &mut W,
        net: &IrcNetworkConfig,
        delayed_log: bool,
    ) -> std::result::Result<(), String> {
        let mut wrote_any = false;
        for chan in &net.channels {
            if has_irc_control_chars(chan) || chan.trim().is_empty() {
                warn!(network = %net.name, "refusing to JOIN invalid IRC channel containing control chars");
                continue;
            }
            if is_blocked_btn_autojoin_channel(chan) {
                warn!(network = %net.name, channel = %chan, "refusing to auto-join #BTN-Support (BTN policy forbids idle/bot presence)");
                continue;
            }
            if let Some((base_chan, _)) = parse_channel_and_key(chan) {
                let key = base_chan.to_ascii_lowercase();
                if !self.joined_channels.contains(&key)
                    && !self.retried_473_channels.contains(&key)
                    && self.join_sent.insert(key.clone())
                {
                    if self.retry_after_473.remove(&key) {
                        self.retried_473_channels.insert(key);
                    }
                    let safe_chan = send_channel_join(write_half, chan).await?;
                    wrote_any = true;
                    if delayed_log {
                        info!(network = %net.name, channel = %safe_chan, "sent single delayed IRC JOIN");
                    }
                }
            }
        }
        if wrote_any {
            write_half.flush().await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

fn parse_cap_subcommand<'a>(tokens: &'a [&'a str]) -> Option<(&'a str, Vec<&'a str>)> {
    let cap_idx = if tokens.first().copied() == Some("CAP") {
        0
    } else if tokens.get(1).copied() == Some("CAP") {
        1
    } else {
        return None;
    };
    let subcmd = tokens.get(cap_idx + 2).copied()?;
    let caps: Vec<&str> = tokens
        .iter()
        .skip(cap_idx + 3)
        .map(|s| s.trim_start_matches(':'))
        .collect();
    Some((subcmd, caps))
}

pub async fn run_irc_network(
    spec: SupervisedNetworkSpec,
    host: Arc<dyn IrcHost>,
    cancel: CancellationToken,
) {
    let base_delay = spec.config.reconnect_delay_secs.max(1);
    let max_delay = spec.config.max_reconnect_delay_secs.max(base_delay);
    let mut current_delay = base_delay;

    loop {
        if cancel.is_cancelled()
            || host.is_kill_switched()
            || host.is_network_kill_switched(&spec.config.name)
        {
            break;
        }
        let started = Instant::now();
        let outcome = connect_and_run_irc(&spec, &host, &cancel).await;
        let err_opt = outcome.as_ref().err().cloned();
        host.record_reconnect(&spec.config.name, err_opt.clone());
        host.emit_connection_changed(&spec.network_id, &spec.config.name, false, err_opt.clone());
        if cancel.is_cancelled()
            || host.is_kill_switched()
            || host.is_network_kill_switched(&spec.config.name)
        {
            break;
        }
        if started.elapsed() >= Duration::from_secs(300) {
            current_delay = base_delay;
        } else {
            current_delay = (current_delay.saturating_mul(2)).min(max_delay);
        }
        let wait = jittered_backoff(current_delay);
        if let Err(e) = outcome {
            warn!(
                network = %spec.config.name,
                server = %spec.config.server,
                backoff_secs = wait.as_secs_f64(),
                error = %e,
                "IRC connection closed; waiting before reconnect"
            );
        } else {
            debug!(
                network = %spec.config.name,
                backoff_secs = wait.as_secs_f64(),
                "IRC stream ended; waiting before reconnect"
            );
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn connect_and_run_irc(
    spec: &SupervisedNetworkSpec,
    host: &Arc<dyn IrcHost>,
    cancel: &CancellationToken,
) -> std::result::Result<(), String> {
    let net = &spec.config;
    let _nick_guard = IrcNickGuard::acquire(&net.server, net.port, &net.nick)?;
    let tcp = tokio::time::timeout(
        IRC_CONNECT_TIMEOUT,
        TcpStream::connect((net.server.as_str(), net.port)),
    )
    .await
    .map_err(|_| {
        format!(
            "tcp connect timed out after {}s",
            IRC_CONNECT_TIMEOUT.as_secs()
        )
    })?
    .map_err(|e| format!("tcp connect failed: {e}"))?;
    if net.use_tls {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol config failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(net.server.clone())
            .map_err(|e| format!("invalid TLS server name '{}': {e}", net.server))?;
        let tls_stream =
            tokio::time::timeout(IRC_CONNECT_TIMEOUT, connector.connect(server_name, tcp))
                .await
                .map_err(|_| {
                    format!(
                        "tls handshake timed out after {}s",
                        IRC_CONNECT_TIMEOUT.as_secs()
                    )
                })?
                .map_err(|e| format!("tls handshake failed: {e}"))?;
        handle_irc_io(tls_stream, spec, host, cancel).await
    } else {
        handle_irc_io(tcp, spec, host, cancel).await
    }
}

pub async fn handle_irc_io<S>(
    stream: S,
    spec: &SupervisedNetworkSpec,
    host: &Arc<dyn IrcHost>,
    cancel: &CancellationToken,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (tx_out, mut rx_out) = mpsc::unbounded_channel::<AuthorizedIrcOutbound>();
    host.register_outbound_tx(&spec.config.name, tx_out);
    let result = handle_irc_io_inner(stream, spec, host, cancel, &mut rx_out).await;
    host.unregister_outbound_tx(&spec.config.name);
    result
}

struct BoundedIrcLineReader<R> {
    reader: BufReader<R>,
    buf: Vec<u8>,
    max_bytes: usize,
    discarding_oversized: bool,
}

impl<R: AsyncRead + Unpin> BoundedIrcLineReader<R> {
    fn new(read_half: R, max_bytes: usize) -> Self {
        let cap = max_bytes.max(1);
        Self {
            reader: BufReader::new(read_half),
            buf: Vec::with_capacity(cap.min(1024)),
            max_bytes: cap,
            discarding_oversized: false,
        }
    }

    /// Cancel-safe bounded IRC line reader: enforces `max_bytes` per line (draining any
    /// oversized line through the next `\n` without unbounded buffering) and decodes with
    /// `String::from_utf8_lossy` so Latin-1/CP1252 bytes never disconnect the IRC session.
    async fn next_line(&mut self) -> std::io::Result<Option<String>> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if self.discarding_oversized {
                    self.discarding_oversized = false;
                    self.buf.clear();
                    return Ok(None);
                }
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(decode_irc_line_lossy(&mut self.buf)));
            }

            if let Some(nl_idx) = available.iter().position(|&b| b == b'\n') {
                let to_consume = nl_idx + 1;
                if self.discarding_oversized {
                    self.reader.consume(to_consume);
                    self.discarding_oversized = false;
                    self.buf.clear();
                    continue;
                }
                let line_chunk = &available[..nl_idx];
                let effective_chunk = line_chunk.strip_suffix(b"\r").unwrap_or(line_chunk);
                if self.buf.len().saturating_add(effective_chunk.len()) > self.max_bytes {
                    self.reader.consume(to_consume);
                    self.buf.clear();
                    warn!(
                        max_bytes = self.max_bytes,
                        "discarded oversized IRC line exceeding byte cap"
                    );
                    continue;
                }
                self.buf.extend_from_slice(effective_chunk);
                self.reader.consume(to_consume);
                return Ok(Some(decode_irc_line_lossy(&mut self.buf)));
            }

            let chunk_len = available.len();
            if self.discarding_oversized {
                self.reader.consume(chunk_len);
                continue;
            }
            if self.buf.len().saturating_add(chunk_len) > self.max_bytes {
                self.reader.consume(chunk_len);
                self.buf.clear();
                self.discarding_oversized = true;
                warn!(
                    max_bytes = self.max_bytes,
                    "IRC line exceeded byte cap; draining bytes until newline"
                );
                continue;
            }
            self.buf.extend_from_slice(available);
            self.reader.consume(chunk_len);
        }
    }
}

fn decode_irc_line_lossy(buf: &mut Vec<u8>) -> String {
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let decoded = String::from_utf8_lossy(buf).into_owned();
    buf.clear();
    decoded
}

async fn send_channel_join<W: AsyncWrite + Unpin>(
    write_half: &mut W,
    raw_chan: &str,
) -> std::result::Result<String, String> {
    let Some((chan, key)) = parse_channel_and_key(raw_chan) else {
        return Err("empty channel".to_string());
    };
    let safe_chan = sanitize_irc_field(&chan);
    match key {
        Some(k) => {
            let safe_key = sanitize_irc_field(&k);
            write_irc_line(write_half, &format!("JOIN {safe_chan} {safe_key}")).await?;
        }
        None => {
            write_irc_line(write_half, &format!("JOIN {safe_chan}")).await?;
        }
    }
    Ok(safe_chan)
}

async fn handle_irc_io_inner<S>(
    stream: S,
    spec: &SupervisedNetworkSpec,
    host: &Arc<dyn IrcHost>,
    cancel: &CancellationToken,
    rx_out: &mut mpsc::UnboundedReceiver<AuthorizedIrcOutbound>,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let net = &spec.config;
    if has_irc_control_chars(&net.nick) || net.nick.trim().is_empty() {
        return Err("invalid IRC nick (empty or contains control characters)".to_string());
    }
    let safe_nick = sanitize_irc_field(net.nick.trim());

    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut lines = BoundedIrcLineReader::new(read_half, MAX_IRC_LINE_BYTES);

    let effective_sasl = match spec.sasl_mechanism {
        SaslMechanism::Plain if net.sasl_username.is_some() && net.sasl_password.is_some() => {
            SaslMechanism::Plain
        }
        SaslMechanism::External => SaslMechanism::External,
        _ if net.sasl_username.is_some() && net.sasl_password.is_some() => SaslMechanism::Plain,
        _ => SaslMechanism::None,
    };

    if let Some(ref srv_pw) = spec.server_password {
        let s = sanitize_irc_field(srv_pw.expose_secret().trim());
        if !s.is_empty() {
            write_irc_line(&mut write_half, &format!("PASS {s}")).await?;
        }
    }

    let mut sasl_state = if effective_sasl != SaslMechanism::None {
        write_irc_line(&mut write_half, "CAP REQ :sasl").await?;
        SaslState::Requested
    } else {
        SaslState::NotUsed
    };
    write_irc_line(&mut write_half, &format!("NICK {safe_nick}")).await?;
    write_irc_line(
        &mut write_half,
        &format!("USER {safe_nick} 0 * :{safe_nick}"),
    )
    .await?;
    write_half.flush().await.map_err(|e| e.to_string())?;

    let def = shared_definitions()
        .get(&spec.definition_id)
        .or_else(|| shared_definitions().find_by_tracker_key(&net.name));
    let outbound_flood_bucket = TokenBucket::new(60, 4);

    let mut join_state = ChannelJoinState::default();
    let mut next_outbound_at: Option<tokio::time::Instant> = None;
    let mut last_rx = tokio::time::Instant::now();
    let mut ping_sent_at: Option<tokio::time::Instant> = None;
    let mut assembler = MultiLineAssembler::new();
    let mut channel_history = ChannelHistoryRing::default();

    loop {
        if host.is_kill_switched() || host.is_network_kill_switched(&net.name) {
            let _ = write_half.write_all(b"QUIT\r\n").await;
            let _ = write_half.flush().await;
            let reason = host
                .network_kill_switch_reason(&net.name)
                .unwrap_or_else(|| "IRC emergency kill-switch triggered".to_string());
            return Err(reason);
        }
        let keepalive_deadline = if ping_sent_at.is_none() {
            last_rx + IRC_PING_INTERVAL
        } else {
            last_rx + IRC_READ_IDLE_TIMEOUT
        };
        let next_deferred_warn_at = join_state.next_deferred_warn_at();
        let line_opt = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = write_half.write_all(b"QUIT\r\n").await;
                let _ = write_half.flush().await;
                return Ok(());
            }
            _ = host.disconnect_notify().notified() => {
                if !host.is_kill_switched() && !host.is_network_kill_switched(&net.name) {
                    continue;
                }
                let _ = write_half.write_all(b"QUIT\r\n").await;
                let _ = write_half.flush().await;
                let reason = host
                    .network_kill_switch_reason(&net.name)
                    .unwrap_or_else(|| "IRC emergency kill-switch triggered".to_string());
                return Err(reason);
            }
            _ = async {
                match join_state.pending_join_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                join_state.pending_join_at = None;
                if !net.join_on_invite_only
                    && matches!(sasl_state, SaslState::NotUsed | SaslState::Completed)
                {
                    join_state
                        .send_pending_joins(&mut write_half, net, true)
                        .await?;
                }
                continue;
            }
            _ = async {
                match next_deferred_warn_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                join_state.emit_expired_warnings(&net.name);
                continue;
            }
            _ = async {
                match next_outbound_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                next_outbound_at = None;
                continue;
            }
            _ = async {
                if assembler.has_pending() {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(parsed) = assembler.flush_stale(Duration::from_secs(5)) {
                    host.on_announce(&net.name, "#announce", "bot", parsed);
                }
                continue;
            }
            _ = tokio::time::sleep_until(keepalive_deadline) => {
                if ping_sent_at.is_none() {
                    write_irc_line(&mut write_half, "PING :monarr-keepalive").await?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    ping_sent_at = Some(tokio::time::Instant::now());
                    continue;
                } else {
                    return Err(format!(
                        "IRC read idle / PING keepalive timed out after {}s",
                        IRC_READ_IDLE_TIMEOUT.as_secs()
                    ));
                }
            }
            maybe_out = rx_out.recv(), if next_outbound_at.is_none() => {
                if let Some(out) = maybe_out {
                    if host.is_kill_switched()
                        || host.is_network_kill_switched(&net.name)
                        || out.proof.email_uid == 0
                        || out.proof.thread_id.trim().is_empty()
                        || out.proof.sender_email.trim().is_empty()
                        || has_irc_control_chars(&out.target)
                        || out.target.trim().is_empty()
                        || is_blocked_btn_reply_target(&out.target)
                    {
                        let reason = format!(
                            "blocked unverified outbound IRC PRIVMSG to '{}' (email_uid={})",
                            sanitize_irc_field(&out.target),
                            out.proof.email_uid
                        );
                        host.trigger_network_disconnect(&net.name, reason.clone());
                        let _ = write_half.write_all(b"QUIT\r\n").await;
                        let _ = write_half.flush().await;
                        return Err(reason);
                    }
                    outbound_flood_bucket.acquire().await;
                    let safe_target = sanitize_irc_field(out.target.trim());
                    let safe_line = sanitize_irc_field(&out.line);
                    if safe_line.trim().is_empty() {
                        continue;
                    }
                    host.record_authorized_send(&net.name, &out);
                    write_irc_line(
                        &mut write_half,
                        &format!("PRIVMSG {safe_target} :{safe_line}"),
                    )
                    .await?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    let hist_key = safe_target.to_ascii_lowercase();
                    let entry = format!("[{}] <{}> {}", Utc::now().format("%H:%MZ"), safe_nick, safe_line);
                    channel_history.push(hist_key, entry);
                    if out.target.starts_with('#') {
                        host.record_channel_line(
                            &net.name,
                            &out.target,
                            ChannelTranscriptLine {
                                at: Utc::now(),
                                kind: "privmsg".to_string(),
                                sender: net.nick.clone(),
                                text: out.line.clone(),
                                is_self: true,
                                authorized_email_uid: Some(out.proof.email_uid),
                            },
                        );
                    }
                    info!(
                        network = %net.name,
                        target = %out.target,
                        email_uid = out.proof.email_uid,
                        thread_id = %out.proof.thread_id,
                        "sent email-authorized IRC bridge reply"
                    );
                    next_outbound_at =
                        Some(tokio::time::Instant::now() + Duration::from_millis(600));
                }
                continue;
            }
            res = lines.next_line() => res.map_err(|e| e.to_string())?,
        };

        let Some(line) = line_opt else {
            return Ok(());
        };
        last_rx = tokio::time::Instant::now();
        ping_sent_at = None;

        if let Some(ping_rest) = line.strip_prefix("PING ") {
            let safe_ping = sanitize_irc_field(ping_rest);
            write_irc_line(&mut write_half, &format!("PONG {safe_ping}")).await?;
            write_half.flush().await.map_err(|e| e.to_string())?;
            continue;
        }

        if sasl_state == SaslState::AwaitingPlus && line.starts_with("AUTHENTICATE +") {
            match effective_sasl {
                SaslMechanism::External => {
                    write_irc_line(&mut write_half, "AUTHENTICATE +").await?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    sasl_state = SaslState::AwaitingOutcome;
                }
                SaslMechanism::Plain => {
                    if let (Some(user), Some(pass)) = (&net.sasl_username, &net.sasl_password) {
                        let pass_str = pass.expose_secret();
                        if has_irc_control_chars(user) || has_irc_control_chars(pass_str) {
                            let _ = write_half.write_all(b"QUIT\r\n").await;
                            let _ = write_half.flush().await;
                            return Err(
                                "SASL credentials contain invalid control characters".to_string()
                            );
                        }
                        let raw = format!("\0{user}\0{pass_str}");
                        let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
                        let cmd = format!("AUTHENTICATE {b64}\r\n");
                        write_half
                            .write_all(cmd.as_bytes())
                            .await
                            .map_err(|e| e.to_string())?;
                        write_half.flush().await.map_err(|e| e.to_string())?;
                        sasl_state = SaslState::AwaitingOutcome;
                    }
                }
                SaslMechanism::None => {}
            }
            continue;
        }

        let tokens: Vec<&str> = line.split_whitespace().collect();
        let cmd_tok = tokens.get(1).copied();

        if sasl_state == SaslState::Requested {
            if let Some((subcmd, caps)) = parse_cap_subcommand(&tokens) {
                if subcmd.eq_ignore_ascii_case("ACK")
                    && caps.iter().any(|c| c.eq_ignore_ascii_case("sasl"))
                {
                    let mech = match effective_sasl {
                        SaslMechanism::External => "AUTHENTICATE EXTERNAL\r\n",
                        _ => "AUTHENTICATE PLAIN\r\n",
                    };
                    write_half
                        .write_all(mech.as_bytes())
                        .await
                        .map_err(|e| e.to_string())?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    sasl_state = SaslState::AwaitingPlus;
                    continue;
                }
                if subcmd.eq_ignore_ascii_case("NAK") {
                    warn!(network = %net.name, "IRC server returned CAP NAK for sasl; ending capability negotiation");
                    write_half
                        .write_all(b"CAP END\r\n")
                        .await
                        .map_err(|e| e.to_string())?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    sasl_state = SaslState::Completed;
                    join_state.schedule_after_sasl_end(net.join_on_invite_only);
                    continue;
                }
            }
        }

        if matches!(cmd_tok, Some("903" | "904" | "905" | "906")) {
            match cmd_tok {
                Some("903") => {
                    info!(network = %net.name, "SASL authentication succeeded (903); sending CAP END");
                    write_half
                        .write_all(b"CAP END\r\n")
                        .await
                        .map_err(|e| e.to_string())?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    sasl_state = SaslState::Completed;
                    join_state.schedule_after_sasl_end(net.join_on_invite_only);
                }
                Some(fail_code) => {
                    warn!(network = %net.name, code = %fail_code, "SASL authentication failed; disconnecting for backoff");
                    let _ = write_half.write_all(b"QUIT\r\n").await;
                    let _ = write_half.flush().await;
                    return Err(format!(
                        "SASL authentication failed ({fail_code}); backing off"
                    ));
                }
                None => {}
            }
            continue;
        }

        if cmd_tok == Some("PONG") || tokens.first().copied() == Some("PONG") {
            continue;
        }

        if !join_state.welcomed && matches!(cmd_tok, Some("001" | "376" | "422")) {
            join_state.welcomed = true;
            join_state.welcomed_at = Some(tokio::time::Instant::now());
            host.set_connected(&net.name, true, None);
            host.emit_connection_changed(&spec.network_id, &net.name, true, None);
            if let Some(ref pw) = net.nickserv_password {
                let pw_str = sanitize_irc_field(pw.expose_secret().trim());
                if !pw_str.is_empty() {
                    write_irc_line(
                        &mut write_half,
                        &format!("PRIVMSG NickServ :IDENTIFY {pw_str}"),
                    )
                    .await?;
                    join_state.has_nickserv_auth = true;
                    join_state.has_pending_auth = true;
                    info!(network = %net.name, "sent NickServ IDENTIFY");
                }
            }
            if let (Some(bot), Some(cmd)) = (&net.invite_bot, &net.invite_command) {
                let bot_raw = bot.trim();
                let cmd_raw = cmd.expose_secret().trim();
                let safe_bot = sanitize_irc_field(bot_raw);
                let safe_cmd = sanitize_irc_field(cmd_raw);
                if is_forbidden_irc_invite(&safe_bot, &safe_cmd) {
                    error!(
                        network = %net.name,
                        invite_bot = %safe_bot,
                        "blocked forbidden IRC invite to CableGuy or containing IRCKey"
                    );
                } else if has_irc_control_chars(bot_raw) {
                    warn!(network = %net.name, "blocked IRC invite_bot containing control characters");
                } else if !safe_bot.is_empty() && !safe_cmd.is_empty() {
                    join_state.has_pending_auth = true;
                    if host.allow_invite(&net.name, net.max_invites_per_hour) {
                        write_irc_line(&mut write_half, &format!("PRIVMSG {safe_bot} :{safe_cmd}"))
                            .await?;
                        info!(network = %net.name, invite_bot = %safe_bot, "sent single rate-capped IRC invite request");
                    } else {
                        warn!(network = %net.name, max_invites = net.max_invites_per_hour, "IRC invite rate limit reached; suppressing invite command");
                    }
                }
            }
            if !net.join_on_invite_only {
                if !matches!(sasl_state, SaslState::NotUsed | SaslState::Completed) {
                    // Defer channel JOIN until SASL 903 + CAP END completes.
                } else if join_state.has_pending_auth {
                    join_state.pending_join_at =
                        Some(tokio::time::Instant::now() + IRC_PENDING_AUTH_FALLBACK_DELAY);
                } else {
                    join_state
                        .send_pending_joins(&mut write_half, net, false)
                        .await?;
                }
            }
            write_half.flush().await.map_err(|e| e.to_string())?;
            continue;
        }

        if cmd_tok == Some("396") {
            let clean_line = redact_irc_line(&strip_irc_formatting(&line), spec);
            info!(network = %net.name, line = %clean_line, "IRC vHost/cloak applied");
            join_state.on_vhost_applied(net.join_on_invite_only);
            continue;
        }

        if cmd_tok == Some("332") {
            if let Some(chan_raw) = tokens.get(3) {
                let chan = chan_raw.trim_start_matches(':');
                if chan.starts_with('#') {
                    if let Some((_, topic_raw)) = line
                        .strip_prefix(':')
                        .and_then(|rest| rest.split_once(" :"))
                    {
                        let clean_topic = redact_irc_line(&strip_irc_formatting(topic_raw), spec)
                            .trim()
                            .to_string();
                        if !clean_topic.is_empty() {
                            host.record_channel_line(
                                &net.name,
                                chan,
                                ChannelTranscriptLine {
                                    at: Utc::now(),
                                    kind: "topic".to_string(),
                                    sender: "TOPIC".to_string(),
                                    text: clean_topic,
                                    is_self: false,
                                    authorized_email_uid: None,
                                },
                            );
                        }
                    }
                }
            }
            continue;
        }

        if cmd_tok == Some("433") {
            let clean_line = redact_irc_line(&strip_irc_formatting(&line), spec);
            warn!(network = %net.name, line = %clean_line, "IRC 433 nickname in use; closing cleanly for exponential backoff");
            let _ = write_half.write_all(b"QUIT\r\n").await;
            let _ = write_half.flush().await;
            return Err("IRC 433 nickname already in use; backing off".to_string());
        }

        if let Some(code) = cmd_tok.filter(|c| matches!(*c, "471" | "473" | "474" | "475" | "477"))
        {
            let clean_line = redact_irc_line(&strip_irc_formatting(&line), spec);
            let chan_opt = tokens
                .get(3)
                .map(|t| t.trim_start_matches(':'))
                .filter(|c| !c.is_empty() && (c.starts_with('#') || c.starts_with('&')));
            if let Some(chan) = chan_opt {
                if join_state.on_join_blocked(
                    &net.name,
                    code,
                    chan,
                    clean_line.clone(),
                    net.join_on_invite_only,
                ) {
                    continue;
                }
            }
            warn!(network = %net.name, code = %code, line = %clean_line, "IRC server notice/error");
            continue;
        }

        if let Some((sender, target, notice_body)) = parse_irc_notice(&line) {
            if sender.eq_ignore_ascii_case(&net.nick) {
                let clean_body = strip_irc_formatting(&notice_body).trim().to_string();
                if !host.was_recently_authorized(&net.name, &target, &clean_body) {
                    let preview: String = clean_body.chars().take(120).collect();
                    let reason = format!(
                        "unauthorized self-speech NOTICE observed from '{sender}' to '{target}': {preview}"
                    );
                    host.trigger_emergency_disconnect(&net.name, reason.clone());
                    let _ = write_half.write_all(b"QUIT\r\n").await;
                    let _ = write_half.flush().await;
                    return Err(reason);
                }
            }
            if sender.eq_ignore_ascii_case("NickServ") || sender.eq_ignore_ascii_case("CableGuy") {
                let clean_notice = redact_irc_line(&strip_irc_formatting(&notice_body), spec);
                info!(network = %net.name, sender = %sender, notice = %clean_notice, "IRC service notice");
                let low = clean_notice.to_ascii_lowercase();
                if sender.eq_ignore_ascii_case("NickServ")
                    && (low.contains("identified")
                        || low.contains("password accepted")
                        || low.contains("logged in")
                        || low.contains("now recognized"))
                {
                    join_state.on_nickserv_identified(net.join_on_invite_only);
                }
            }
            continue;
        }

        if let Some((sender, invited_chan)) = parse_irc_invite(&line) {
            if has_irc_control_chars(&invited_chan)
                || invited_chan.trim().is_empty()
                || is_blocked_btn_autojoin_channel(&invited_chan)
                || is_forbidden_irc_invite(&sender, &invited_chan)
            {
                warn!(
                    network = %net.name,
                    sender = %sender,
                    channel = %sanitize_irc_field(&invited_chan),
                    "blocked forbidden or invalid IRC INVITE"
                );
                continue;
            }
            let safe_chan = sanitize_irc_field(invited_chan.trim());
            let chan_match = net.channels.is_empty()
                || net.channels.iter().any(|c| {
                    parse_channel_and_key(c)
                        .is_some_and(|(base, _)| base.eq_ignore_ascii_case(&safe_chan))
                });
            if chan_match {
                let key = safe_chan.to_ascii_lowercase();
                if !join_state.joined_channels.contains(&key) && join_state.join_sent.insert(key) {
                    write_irc_line(&mut write_half, &format!("JOIN {safe_chan}")).await?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    info!(network = %net.name, channel = %safe_chan, "joined invited IRC channel");
                }
            }
            continue;
        }

        if cmd_tok == Some("JOIN") {
            let is_self = parse_irc_prefix_nick(&line)
                .map(|n| n.eq_ignore_ascii_case(&net.nick))
                .unwrap_or(false);
            if is_self {
                if let Some(chan_raw) = tokens.get(2) {
                    let chan = chan_raw.trim_start_matches(':').to_string();
                    if !chan.is_empty() {
                        join_state.on_self_joined(&chan);
                        host.set_channel_joined(&net.name, &chan, true);
                        host.record_channel_line(
                            &net.name,
                            &chan,
                            ChannelTranscriptLine {
                                at: Utc::now(),
                                kind: "join".to_string(),
                                sender: net.nick.clone(),
                                text: String::new(),
                                is_self: true,
                                authorized_email_uid: None,
                            },
                        );
                        info!(network = %net.name, channel = %chan, "joined IRC channel");
                    }
                }
            }
            continue;
        }

        if cmd_tok == Some("PART") {
            let is_self = parse_irc_prefix_nick(&line)
                .map(|n| n.eq_ignore_ascii_case(&net.nick))
                .unwrap_or(false);
            if is_self {
                if let Some(chan_raw) = tokens.get(2) {
                    let chan = chan_raw.trim_start_matches(':');
                    join_state.on_self_removed(chan);
                    host.set_channel_joined(&net.name, chan, false);
                }
            }
            continue;
        }

        if cmd_tok == Some("KICK") {
            if let (Some(chan_raw), Some(target)) = (tokens.get(2), tokens.get(3)) {
                if target.eq_ignore_ascii_case(&net.nick) {
                    let chan = chan_raw.trim_start_matches(':');
                    join_state.on_self_removed(chan);
                    host.set_channel_joined(&net.name, chan, false);
                    warn!(network = %net.name, channel = %chan, "kicked from IRC channel");
                }
            }
            continue;
        }

        if let Some((nick, chan, msg)) = parse_irc_privmsg(&line) {
            let (_is_action, unwrapped, ctcp_cmd) = parse_ctcp(&msg);
            if let Some(cmd) = ctcp_cmd {
                if cmd != "ACTION" {
                    debug!(network = %net.name, sender = %nick, ctcp = %cmd, "ignored inbound CTCP passively");
                    continue;
                }
            }
            let clean_unredacted = strip_irc_formatting(unwrapped).trim().to_string();
            let clean = redact_irc_line(&strip_irc_formatting(unwrapped), spec)
                .trim()
                .to_string();

            if nick.eq_ignore_ascii_case(&net.nick)
                && !host.was_recently_authorized(&net.name, &chan, &clean_unredacted)
            {
                let preview: String = clean.chars().take(120).collect();
                let reason = format!(
                    "unauthorized self-speech PRIVMSG observed from '{nick}' in '{chan}': {preview}"
                );
                host.trigger_emergency_disconnect(&net.name, reason.clone());
                let _ = write_half.write_all(b"QUIT\r\n").await;
                let _ = write_half.flush().await;
                return Err(reason);
            }

            if chan.starts_with('#') && !clean.is_empty() {
                host.record_channel_line(
                    &net.name,
                    &chan,
                    ChannelTranscriptLine {
                        at: Utc::now(),
                        kind: "privmsg".to_string(),
                        sender: nick.clone(),
                        text: clean.clone(),
                        is_self: nick.eq_ignore_ascii_case(&net.nick),
                        authorized_email_uid: None,
                    },
                );
            }

            let bot_ok = is_announce_sender_allowed(net, def, &spec.announce_bots, &nick);
            let chan_ok = chan.starts_with('#')
                && (net.channels.is_empty()
                    || net.channels.iter().any(|c| {
                        parse_channel_and_key(c)
                            .is_some_and(|(base, _)| base.eq_ignore_ascii_case(&chan))
                    }));
            if bot_ok && chan_ok {
                for parsed in assembler.feed_with_definition(net, def, &msg) {
                    host.on_announce(&net.name, &chan, &nick, parsed);
                }
            }

            if !is_ignored_mention_sender(&nick, net, &spec.announce_bots) && !clean.is_empty() {
                let is_dm = chan.eq_ignore_ascii_case(&net.nick);
                let is_mention = chan.starts_with('#') && message_mentions_nick(&clean, &net.nick);
                let hist_key = if is_dm {
                    nick.to_ascii_lowercase()
                } else {
                    chan.to_ascii_lowercase()
                };

                if is_dm || is_mention {
                    let ctx_snapshot = channel_history.snapshot(&hist_key);
                    host.publish_mention(
                        &net.name,
                        if is_dm { "DM" } else { &chan },
                        &nick,
                        is_dm,
                        clean.clone(),
                        ctx_snapshot,
                    );
                }

                let hist_entry = format!("[{}] <{}> {}", Utc::now().format("%H:%MZ"), nick, clean);
                channel_history.push(hist_key, hist_entry);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_irc_line_reader_handles_latin1_and_discards_oversized_lines() {
        let mut wire = Vec::new();
        // Line 1: valid Latin-1 / CP1252 non-UTF-8 bytes (0xE9 = 'é', 0xA9 = '©') with CRLF.
        wire.extend_from_slice(b":bot!b@h PRIVMSG #ann :Caf\xe9 \xa9 2026\r\n");
        // Line 2: oversized line (> 64 bytes cap) must be discarded cleanly without OOM.
        wire.extend(std::iter::repeat_n(b'A', 128));
        wire.extend_from_slice(b"\r\n");
        // Line 3: normal line immediately following oversized line must be preserved.
        wire.extend_from_slice(b"PING :keepalive-ok\r\n");
        // Line 4: trailing line without final LF at EOF.
        wire.extend_from_slice(b"NOTICE * :eof-line");

        let mut reader = BoundedIrcLineReader::new(wire.as_slice(), 64);

        let l1 = reader.next_line().await.unwrap().unwrap();
        assert!(
            l1.contains("Caf\u{FFFD}") && l1.contains("2026"),
            "got {l1}"
        );

        let l2 = reader.next_line().await.unwrap().unwrap();
        assert_eq!(l2, "PING :keepalive-ok");

        let l3 = reader.next_line().await.unwrap().unwrap();
        assert_eq!(l3, "NOTICE * :eof-line");

        assert!(reader.next_line().await.unwrap().is_none());
    }
}
