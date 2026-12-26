#![cfg_attr(not(feature = "racer"), allow(dead_code))]

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::Utc;
use monarr_core::config::{EmailConfig, IrcEmailBridgeConfig};
use monarr_core::error::{MonarrError, Result};
#[cfg(test)]
use monarr_core::events::MonarrEvent;
use monarr_core::secret::SecretString;
use monarr_core::{mask_secret_hint, SecretVault};
use monarr_db::Database;
use reqwest::Url;
use rustls::pki_types::{CertificateDer, ServerName};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use uuid::Uuid;

mod route;

pub const EMAIL_KV_KEY: &str = "email_config";
pub const EMAIL_PASSWORD_VAULT_KEY: &str = "email.password";
pub const EMAIL_CAPMAIL_TOKEN_VAULT_KEY: &str = "email.capmail_provision_token";
pub const EMAIL_MUDDLEMAIL_TOKEN_VAULT_KEY: &str = "email.muddlemail_provision_token";
pub const IRC_BRIDGE_KV_KEY: &str = "irc_email_bridge";
pub const IRC_BRIDGE_PASSWORD_VAULT_KEY: &str = "racer.irc_bridge.password";
pub const IRC_BRIDGE_THREADS_KV_KEY: &str = "irc_bridge_threads";
pub const IRC_BRIDGE_SEEN_UIDS_KV_KEY: &str = "irc_bridge_seen_uids";
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_IMAP_LITERAL_BYTES: usize = 25 * 1024 * 1024;

/// Unredacted persistence representation stored inside SQLite `kv_settings` so
/// provisioned/configured credentials survive daemon restarts even when `/config`
/// is mounted read-only. Never serialize this struct directly into API/MCP output.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct StoredEmailConfig {
    enabled: bool,
    mode: String,
    address: Option<String>,
    display_name: Option<String>,
    notify_to: Vec<String>,
    notify_on_events: bool,
    #[serde(alias = "capmail_url")]
    muddlemail_url: Option<String>,
    #[serde(alias = "capmail_mcp_url")]
    muddlemail_mcp_url: Option<String>,
    #[serde(alias = "capmail_domain")]
    muddlemail_domain: Option<String>,
    #[serde(alias = "capmail_provision_token")]
    muddlemail_provision_token: Option<String>,
    incoming_protocol: String,
    imap_host: Option<String>,
    imap_port: u16,
    imap_tls: bool,
    pop3_host: Option<String>,
    pop3_port: u16,
    pop3_tls: bool,
    smtp_host: Option<String>,
    smtp_port: u16,
    smtp_tls: bool,
    username: Option<String>,
    password: Option<String>,
}

impl Default for StoredEmailConfig {
    fn default() -> Self {
        Self::from_config(&EmailConfig::default())
    }
}

impl StoredEmailConfig {
    fn from_config(cfg: &EmailConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            mode: cfg.mode.clone(),
            address: cfg.address.clone(),
            display_name: cfg.display_name.clone(),
            notify_to: cfg.notify_to.clone(),
            notify_on_events: cfg.notify_on_events,
            muddlemail_url: cfg.muddlemail_url.clone(),
            muddlemail_mcp_url: cfg.muddlemail_mcp_url.clone(),
            muddlemail_domain: cfg.muddlemail_domain.clone(),
            muddlemail_provision_token: cfg
                .muddlemail_provision_token
                .as_ref()
                .map(|s| s.expose_secret().to_string()),
            incoming_protocol: cfg.incoming_protocol.clone(),
            imap_host: cfg.imap_host.clone(),
            imap_port: cfg.imap_port,
            imap_tls: cfg.imap_tls,
            pop3_host: cfg.pop3_host.clone(),
            pop3_port: cfg.pop3_port,
            pop3_tls: cfg.pop3_tls,
            smtp_host: cfg.smtp_host.clone(),
            smtp_port: cfg.smtp_port,
            smtp_tls: cfg.smtp_tls,
            username: cfg.username.clone(),
            password: cfg.password.as_ref().map(|s| s.expose_secret().to_string()),
        }
    }

    fn from_config_redacted(cfg: &EmailConfig) -> Self {
        let mut stored = Self::from_config(cfg);
        stored.muddlemail_provision_token = None;
        stored.password = None;
        stored
    }

    fn into_config(self) -> EmailConfig {
        EmailConfig {
            enabled: self.enabled,
            mode: self.mode,
            address: self.address,
            display_name: self.display_name,
            notify_to: self.notify_to,
            notify_on_events: self.notify_on_events,
            muddlemail_url: self.muddlemail_url,
            muddlemail_mcp_url: self.muddlemail_mcp_url,
            muddlemail_domain: self.muddlemail_domain,
            muddlemail_provision_token: self
                .muddlemail_provision_token
                .filter(|s| !s.is_empty() && s != "[REDACTED]")
                .map(SecretString::new),
            incoming_protocol: self.incoming_protocol,
            imap_host: self.imap_host,
            imap_port: self.imap_port,
            imap_tls: self.imap_tls,
            pop3_host: self.pop3_host,
            pop3_port: self.pop3_port,
            pop3_tls: self.pop3_tls,
            smtp_host: self.smtp_host,
            smtp_port: self.smtp_port,
            smtp_tls: self.smtp_tls,
            username: self.username,
            password: self
                .password
                .filter(|s| !s.is_empty() && s != "[REDACTED]")
                .map(SecretString::new),
        }
    }
}

pub async fn load_email_config_from_db_with_vault(
    db: &Database,
    vault: &SecretVault,
) -> Result<Option<EmailConfig>> {
    let Some(val) = db.get_kv(EMAIL_KV_KEY).await? else {
        return Ok(None);
    };
    let stored: StoredEmailConfig = serde_json::from_value(val)
        .map_err(|e| MonarrError::Parse(format!("invalid persisted email_config: {e}")))?;
    let had_legacy_plaintext = stored
        .password
        .as_deref()
        .is_some_and(|s| !s.is_empty() && s != "[REDACTED]")
        || stored
            .muddlemail_provision_token
            .as_deref()
            .is_some_and(|s| !s.is_empty() && s != "[REDACTED]");
    let mut cfg = stored.into_config();

    if cfg.password.is_none() {
        if let Some(blob) = db.get_vault_secret_blob(EMAIL_PASSWORD_VAULT_KEY).await? {
            if let Ok(secret) = vault.open(EMAIL_PASSWORD_VAULT_KEY, &blob.ciphertext, &blob.nonce)
            {
                cfg.password = Some(secret);
            }
        }
    }
    if cfg.muddlemail_provision_token.is_none() {
        for key in [
            EMAIL_CAPMAIL_TOKEN_VAULT_KEY,
            EMAIL_MUDDLEMAIL_TOKEN_VAULT_KEY,
        ] {
            if let Some(blob) = db.get_vault_secret_blob(key).await? {
                if let Ok(secret) = vault.open(key, &blob.ciphertext, &blob.nonce) {
                    cfg.muddlemail_provision_token = Some(secret);
                    break;
                }
            }
        }
    }

    // Best-effort migration: seal legacy plaintext kv_settings secrets into vault and redact kv row.
    if had_legacy_plaintext {
        let _ = save_email_config_to_db_with_vault(db, vault, &cfg).await;
    }
    Ok(Some(cfg))
}

// A failed settings write must not attach a newly sealed password to the
// previous endpoint on restart. Seal before taking the database connection.
async fn save_mail_account(
    db: &Database,
    vault: &SecretVault,
    account_key: &'static str,
    redacted: impl Serialize,
    secrets: &[(&'static str, &'static str, Option<&SecretString>)],
) -> Result<()> {
    let payload = serde_json::to_string(&redacted)
        .map_err(|e| MonarrError::Parse(format!("failed to serialize {account_key}: {e}")))?;
    let mut slots = Vec::new();
    for &(key, label, value) in secrets {
        let sealed = if let Some(secret) = value.filter(|s| !s.is_empty()) {
            let secret = secret.expose_secret();
            Some((vault.seal(key, secret)?, mask_secret_hint(secret)))
        } else {
            None
        };
        slots.push((key, label, sealed));
    }
    db.with_conn(move |conn| {
        let error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let tx = conn.transaction().map_err(error)?;
        for (key, label, sealed) in slots {
            if let Some(((data, nonce), hint)) = sealed {
                Database::upsert_vault_secret_on_conn(&tx, key, &data, &nonce, label, &hint)?;
            } else {
                tx.execute("DELETE FROM secrets_vault WHERE key=?1", [key]).map_err(error)?;
            }
        }
        tx.execute(
            "INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)
             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",
            monarr_db::rusqlite::params![account_key, payload, Utc::now().to_rfc3339()],
        ).map_err(error)?;
        tx.commit().map_err(error)
    }).await
}

pub async fn save_email_config_to_db_with_vault(
    db: &Database,
    vault: &SecretVault,
    cfg: &EmailConfig,
) -> Result<()> {
    save_mail_account(
        db,
        vault,
        EMAIL_KV_KEY,
        StoredEmailConfig::from_config_redacted(cfg),
        &[
            (
                EMAIL_PASSWORD_VAULT_KEY,
                "Email Account Password",
                cfg.password.as_ref(),
            ),
            (
                EMAIL_CAPMAIL_TOKEN_VAULT_KEY,
                "CapMail Provisioning Token",
                cfg.muddlemail_provision_token.as_ref(),
            ),
            // Clear legacy slot on write so stale rotated tokens never linger as fallback.
            (
                EMAIL_MUDDLEMAIL_TOKEN_VAULT_KEY,
                "CapMail Provisioning Token (legacy)",
                None,
            ),
        ],
    )
    .await
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct StoredIrcBridgeConfig {
    enabled: bool,
    bridge_address: Option<String>,
    display_name: Option<String>,
    notify_to: Vec<String>,
    allowed_reply_senders: Vec<String>,
    require_dkim_or_spf_pass: bool,
    imap_host: Option<String>,
    imap_port: u16,
    imap_tls: bool,
    smtp_host: Option<String>,
    smtp_port: u16,
    smtp_tls: bool,
    username: Option<String>,
    password: Option<String>,
    poll_interval_secs: u64,
    context_lines: usize,
    summarize_with_assistant: bool,
    blocked_outbound_channels: Vec<String>,
    max_reply_lines: usize,
    trusted_authserv_id: Option<String>,
}

impl Default for StoredIrcBridgeConfig {
    fn default() -> Self {
        Self::from_config(&IrcEmailBridgeConfig::default())
    }
}

impl StoredIrcBridgeConfig {
    fn from_config(cfg: &IrcEmailBridgeConfig) -> Self {
        Self {
            enabled: cfg.enabled,
            bridge_address: cfg.bridge_address.clone(),
            display_name: cfg.display_name.clone(),
            notify_to: cfg.notify_to.clone(),
            allowed_reply_senders: cfg.allowed_reply_senders.clone(),
            require_dkim_or_spf_pass: cfg.require_dkim_or_spf_pass,
            imap_host: cfg.imap_host.clone(),
            imap_port: cfg.imap_port,
            imap_tls: cfg.imap_tls,
            smtp_host: cfg.smtp_host.clone(),
            smtp_port: cfg.smtp_port,
            smtp_tls: cfg.smtp_tls,
            username: cfg.username.clone(),
            password: cfg.password.as_ref().map(|s| s.expose_secret().to_string()),
            poll_interval_secs: cfg.poll_interval_secs,
            context_lines: cfg.context_lines,
            summarize_with_assistant: cfg.summarize_with_assistant,
            blocked_outbound_channels: cfg.blocked_outbound_channels.clone(),
            max_reply_lines: cfg.max_reply_lines,
            trusted_authserv_id: cfg.trusted_authserv_id.clone(),
        }
    }

    fn from_config_redacted(cfg: &IrcEmailBridgeConfig) -> Self {
        let mut stored = Self::from_config(cfg);
        stored.password = None;
        stored
    }

    fn into_config(self) -> IrcEmailBridgeConfig {
        IrcEmailBridgeConfig {
            enabled: self.enabled,
            bridge_address: self.bridge_address,
            display_name: self.display_name,
            notify_to: self.notify_to,
            allowed_reply_senders: self.allowed_reply_senders,
            require_dkim_or_spf_pass: self.require_dkim_or_spf_pass,
            imap_host: self.imap_host,
            imap_port: self.imap_port,
            imap_tls: self.imap_tls,
            smtp_host: self.smtp_host,
            smtp_port: self.smtp_port,
            smtp_tls: self.smtp_tls,
            username: self.username,
            password: self
                .password
                .filter(|s| !s.is_empty() && s != "[REDACTED]")
                .map(SecretString::new),
            poll_interval_secs: self.poll_interval_secs,
            context_lines: self.context_lines,
            summarize_with_assistant: self.summarize_with_assistant,
            blocked_outbound_channels: self.blocked_outbound_channels,
            max_reply_lines: self.max_reply_lines,
            trusted_authserv_id: self.trusted_authserv_id,
        }
    }
}

pub async fn load_irc_bridge_config_from_db_with_vault(
    db: &Database,
    vault: &SecretVault,
) -> Result<Option<IrcEmailBridgeConfig>> {
    let Some(val) = db.get_kv(IRC_BRIDGE_KV_KEY).await? else {
        return Ok(None);
    };
    let stored: StoredIrcBridgeConfig = serde_json::from_value(val)
        .map_err(|e| MonarrError::Parse(format!("invalid persisted irc_email_bridge: {e}")))?;
    let had_legacy_plaintext = stored
        .password
        .as_deref()
        .is_some_and(|s| !s.is_empty() && s != "[REDACTED]");
    let mut cfg = stored.into_config();

    if cfg.password.is_none() {
        if let Some(blob) = db
            .get_vault_secret_blob(IRC_BRIDGE_PASSWORD_VAULT_KEY)
            .await?
        {
            if let Ok(secret) =
                vault.open(IRC_BRIDGE_PASSWORD_VAULT_KEY, &blob.ciphertext, &blob.nonce)
            {
                cfg.password = Some(secret);
            }
        }
    }

    if had_legacy_plaintext {
        let _ = save_irc_bridge_config_to_db_with_vault(db, vault, &cfg).await;
    }
    Ok(Some(cfg))
}

pub async fn save_irc_bridge_config_to_db_with_vault(
    db: &Database,
    vault: &SecretVault,
    cfg: &IrcEmailBridgeConfig,
) -> Result<()> {
    save_mail_account(
        db,
        vault,
        IRC_BRIDGE_KV_KEY,
        StoredIrcBridgeConfig::from_config_redacted(cfg),
        &[(
            IRC_BRIDGE_PASSWORD_VAULT_KEY,
            "IRC Email Bridge Password",
            cfg.password.as_ref(),
        )],
    )
    .await
}

fn retained(old: &Option<SecretString>, new: &Option<SecretString>) -> bool {
    old.as_ref().is_some_and(|s| !s.is_empty()) && old == new
}

fn bridge_target_changed(old: &IrcEmailBridgeConfig, new: &IrcEmailBridgeConfig) -> bool {
    old.bridge_address != new.bridge_address
        || old.username.as_ref().or(old.bridge_address.as_ref())
            != new.username.as_ref().or(new.bridge_address.as_ref())
        || old.imap_host != new.imap_host
        || old.imap_port != new.imap_port
        || old.imap_tls != new.imap_tls
        || old.smtp_host != new.smtp_host
        || old.smtp_port != new.smtp_port
        || old.smtp_tls != new.smtp_tls
}

fn email_target_changed(old: &EmailConfig, new: &EmailConfig) -> bool {
    old.address != new.address
        || old.username.as_ref().or(old.address.as_ref())
            != new.username.as_ref().or(new.address.as_ref())
        || old.incoming_protocol != new.incoming_protocol
        || old.imap_host != new.imap_host
        || old.imap_port != new.imap_port
        || old.imap_tls != new.imap_tls
        || old.pop3_host != new.pop3_host
        || old.pop3_port != new.pop3_port
        || old.pop3_tls != new.pop3_tls
        || old.smtp_host != new.smtp_host
        || old.smtp_port != new.smtp_port
        || old.smtp_tls != new.smtp_tls
}

// Generic overlays strip secrets and can be replayed over a different base
// after restart. Only the dedicated account controls persist a mailbox and
// its credentials together.
pub(crate) fn validate_mail_overlay(
    current: &monarr_core::MonarrConfig,
    candidate: &monarr_core::MonarrConfig,
) -> Result<()> {
    let (old, new) = (&current.email, &candidate.email);
    let (bridge, next) = (&current.racer.irc_bridge, &candidate.racer.irc_bridge);
    if email_target_changed(old, new)
        || old.password != new.password
        || old.muddlemail_url != new.muddlemail_url
        || old.muddlemail_mcp_url != new.muddlemail_mcp_url
        || old.muddlemail_provision_token != new.muddlemail_provision_token
        || old.notify_to != new.notify_to
        || bridge_target_changed(bridge, next)
        || bridge.password != next.password
        || bridge.notify_to != next.notify_to
        || bridge.allowed_reply_senders != next.allowed_reply_senders
        || bridge.trusted_authserv_id != next.trusted_authserv_id
        || bridge.blocked_outbound_channels != next.blocked_outbound_channels
        || (bridge.require_dkim_or_spf_pass && !next.require_dkim_or_spf_pass)
    {
        return Err(MonarrError::Policy(
            "use the dedicated email or IRC bridge controls for mailbox and sender policy changes"
                .into(),
        ));
    }
    Ok(())
}

pub fn merge_irc_bridge_config(
    prev: &IrcEmailBridgeConfig,
    patch: &Value,
) -> Result<IrcEmailBridgeConfig> {
    let obj = patch
        .as_object()
        .ok_or_else(|| MonarrError::Parse("irc bridge config payload must be an object".into()))?;
    let mut next = prev.clone();
    if let Some(v) = obj.get("enabled").and_then(Value::as_bool) {
        next.enabled = v;
    }
    if let Some(v) = obj.get("require_dkim_or_spf_pass").and_then(Value::as_bool) {
        next.require_dkim_or_spf_pass = v;
    }
    if let Some(v) = obj.get("summarize_with_assistant").and_then(Value::as_bool) {
        next.summarize_with_assistant = v;
    }
    if let Some(v) = obj.get("imap_tls").and_then(Value::as_bool) {
        next.imap_tls = v;
    }
    if let Some(v) = obj.get("smtp_tls").and_then(Value::as_bool) {
        next.smtp_tls = v;
    }
    opt_str_update(&mut next.bridge_address, obj.get("bridge_address"));
    opt_str_update(&mut next.display_name, obj.get("display_name"));
    opt_str_update(&mut next.imap_host, obj.get("imap_host"));
    if let Some(p) = obj.get("imap_port").and_then(Value::as_u64) {
        next.imap_port =
            u16::try_from(p).map_err(|_| MonarrError::Parse("invalid imap_port".into()))?;
    }
    opt_str_update(&mut next.smtp_host, obj.get("smtp_host"));
    if let Some(p) = obj.get("smtp_port").and_then(Value::as_u64) {
        next.smtp_port =
            u16::try_from(p).map_err(|_| MonarrError::Parse("invalid smtp_port".into()))?;
    }
    if let Some(p) = obj.get("poll_interval_secs").and_then(Value::as_u64) {
        next.poll_interval_secs = p.max(10);
    }
    if let Some(n) = obj.get("context_lines").and_then(Value::as_u64) {
        next.context_lines = (n as usize).clamp(5, 50);
    }
    if let Some(n) = obj.get("max_reply_lines").and_then(Value::as_u64) {
        next.max_reply_lines = (n as usize).clamp(1, 5);
    }
    if let Some(arr) = obj.get("notify_to").and_then(Value::as_array) {
        next.notify_to = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(arr) = obj.get("allowed_reply_senders").and_then(Value::as_array) {
        next.allowed_reply_senders = arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
    }
    if let Some(arr) = obj
        .get("blocked_outbound_channels")
        .and_then(Value::as_array)
    {
        next.blocked_outbound_channels = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    opt_str_update(&mut next.username, obj.get("username"));
    opt_str_update(
        &mut next.trusted_authserv_id,
        obj.get("trusted_authserv_id"),
    );
    secret_update(&mut next.password, obj.get("password"));
    if next.username.is_none() && next.bridge_address.is_some() {
        next.username = next.bridge_address.clone();
    }
    if prev.require_dkim_or_spf_pass && !next.require_dkim_or_spf_pass
        || prev.trusted_authserv_id.is_some()
            && prev.trusted_authserv_id != next.trusted_authserv_id
    {
        return Err(MonarrError::Policy(
            "cannot relax IRC sender authentication at runtime".into(),
        ));
    }
    if retained(&prev.password, &next.password) && bridge_target_changed(prev, &next) {
        return Err(MonarrError::Policy(
            "changing the IRC bridge mailbox requires a new or cleared password".into(),
        ));
    }
    Ok(next)
}

pub fn redacted_irc_bridge_status(cfg: &IrcEmailBridgeConfig) -> Value {
    let mut val = serde_json::to_value(cfg).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "has_password".to_string(),
            Value::Bool(
                cfg.password
                    .as_ref()
                    .is_some_and(|s| !s.expose_secret().is_empty()),
            ),
        );
    }
    val
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrcBridgeThread {
    pub thread_id: String,
    pub network: String,
    pub target: String,
    pub is_dm: bool,
    pub original_sender: String,
    pub created_at: String,
}

pub async fn save_irc_bridge_thread(db: &Database, thread: IrcBridgeThread) -> Result<()> {
    let key = IRC_BRIDGE_THREADS_KV_KEY.to_string();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let existing: Option<String> = {
            use monarr_db::rusqlite::OptionalExtension;
            tx.query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                monarr_db::rusqlite::params![&key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))?
        };
        let mut threads: Vec<IrcBridgeThread> = existing
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        threads.retain(|t| !t.thread_id.eq_ignore_ascii_case(&thread.thread_id));
        threads.push(thread);
        if threads.len() > 200 {
            let drop_cnt = threads.len() - 200;
            threads.drain(0..drop_cnt);
        }
        let val_json = serde_json::to_string(&threads)
            .map_err(|e| MonarrError::Parse(format!("failed to serialize bridge threads: {e}")))?;
        let now = chrono::Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            monarr_db::rusqlite::params![&key, &val_json, &now],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

pub async fn lookup_irc_bridge_thread(
    db: &Database,
    thread_id: &str,
) -> Result<Option<IrcBridgeThread>> {
    let Some(val) = db.get_kv(IRC_BRIDGE_THREADS_KV_KEY).await? else {
        return Ok(None);
    };
    let threads: Vec<IrcBridgeThread> = serde_json::from_value(val).unwrap_or_default();
    Ok(threads
        .into_iter()
        .find(|t| t.thread_id.eq_ignore_ascii_case(thread_id)))
}

/// The messages of one mailbox that are already dealt with. Keep it for the process lifetime:
/// a relayed message the server could not mark as read must not be relayed again.
#[derive(Debug, Default)]
pub struct BridgeInbox {
    loaded: bool,
    /// Host, user and UIDVALIDITY. The same UID in another mailbox is another message.
    mailbox: String,
    handled: BTreeSet<u64>,
    /// Failed in an earlier poll. Tried after new messages so they cannot hold up the queue.
    deferred: BTreeSet<u64>,
}

impl BridgeInbox {
    async fn select(&mut self, db: &Database, mailbox: String) -> Result<()> {
        if !self.loaded {
            // Older versions stored a plain list without the mailbox.
            let (saved_mailbox, uids) = match db.get_kv(IRC_BRIDGE_SEEN_UIDS_KV_KEY).await? {
                Some(mut saved) if saved.is_object() => {
                    let name = saved["mailbox"].as_str().unwrap_or_default().to_string();
                    (name, saved["uids"].take())
                }
                Some(uids) => (mailbox.clone(), uids),
                None => (mailbox.clone(), Value::Null),
            };
            self.mailbox = saved_mailbox;
            self.handled = serde_json::from_value(uids).unwrap_or_default();
            self.loaded = true;
        }
        if self.mailbox != mailbox {
            self.mailbox = mailbox;
            self.handled.clear();
            self.deferred.clear();
        }
        Ok(())
    }

    async fn mark_handled(&mut self, db: &Database, uid: u64) {
        self.handled.insert(uid);
        self.deferred.remove(&uid);
        let recent: Vec<u64> = self.handled.iter().rev().take(500).copied().collect();
        let saved = json!({ "mailbox": self.mailbox, "uids": recent });
        if let Err(err) = db.set_kv(IRC_BRIDGE_SEEN_UIDS_KV_KEY, &saved).await {
            tracing::warn!(error = %err, uid, "could not save handled IRC bridge email");
        }
    }
}

fn secret_update(field: &mut Option<SecretString>, val: Option<&Value>) {
    let Some(v) = val else {
        return;
    };
    if v.is_null() {
        *field = None;
        return;
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed == "[REDACTED]" {
            return;
        }
        if trimmed.is_empty() {
            *field = None;
        } else {
            *field = Some(SecretString::new(trimmed));
        }
    }
}

fn opt_str_update(field: &mut Option<String>, val: Option<&Value>) {
    let Some(v) = val else {
        return;
    };
    if v.is_null() {
        *field = None;
    } else if let Some(s) = v.as_str() {
        let t = s.trim();
        *field = if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        };
    }
}

fn mail_port(value: &Value, key: &str) -> Result<u16> {
    value
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| MonarrError::Parse(format!("{key} must be an integer from 1 to 65535")))
}

pub fn merge_email_config(prev: &EmailConfig, patch: &Value) -> Result<EmailConfig> {
    let next = apply_email_fields(prev, patch)?;
    validate_email_binding(prev, &next)?;
    Ok(next)
}

fn validate_email_binding(prev: &EmailConfig, next: &EmailConfig) -> Result<()> {
    if retained(&prev.password, &next.password) && email_target_changed(prev, next) {
        return Err(MonarrError::Policy(
            "changing the mailbox requires a new or cleared password".into(),
        ));
    }
    if retained(
        &prev.muddlemail_provision_token,
        &next.muddlemail_provision_token,
    ) {
        validate_provision_target(
            prev,
            next.muddlemail_url.as_deref(),
            next.muddlemail_mcp_url.as_deref(),
        )?;
    }
    Ok(())
}

fn validate_provision_target(
    prev: &EmailConfig,
    base: Option<&str>,
    endpoint: Option<&str>,
) -> Result<()> {
    let previous_base = prev.muddlemail_url.as_deref();
    let previous_endpoint = prev.muddlemail_mcp_url.as_deref();
    if previous_base != base
        || (previous_endpoint != endpoint
            && previous_endpoint
                .or(previous_base)
                .map(resolve_muddlemail_mcp_url)
                .transpose()?
                != endpoint
                    .or(base)
                    .map(resolve_muddlemail_mcp_url)
                    .transpose()?)
    {
        return Err(MonarrError::Policy(
            "changing the CapMail service requires a new or cleared provisioning token".into(),
        ));
    }
    Ok(())
}

fn apply_email_fields(prev: &EmailConfig, patch: &Value) -> Result<EmailConfig> {
    let Some(obj) = patch.as_object() else {
        return Err(MonarrError::Parse(
            "email config payload must be a JSON object".into(),
        ));
    };
    let mut next = prev.clone();
    if let Some(v) = obj.get("enabled").and_then(Value::as_bool) {
        next.enabled = v;
    }
    if let Some(v) = obj.get("mode").and_then(Value::as_str) {
        let m = v.trim().to_ascii_lowercase();
        let canonical = match m.as_str() {
            "capmail" | "muddlemail" => "capmail",
            "imap_pop" => "imap_pop",
            _ => {
                return Err(MonarrError::Parse(format!(
                    "unsupported email mode '{v}'; expected 'capmail', 'muddlemail', or 'imap_pop'"
                )));
            }
        };
        next.mode = canonical.to_string();
    }
    opt_str_update(&mut next.address, obj.get("address"));
    opt_str_update(&mut next.display_name, obj.get("display_name"));
    if let Some(arr) = obj.get("notify_to").and_then(Value::as_array) {
        next.notify_to = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(v) = obj.get("notify_on_events").and_then(Value::as_bool) {
        next.notify_on_events = v;
    }
    opt_str_update(
        &mut next.muddlemail_url,
        obj.get("capmail_url").or_else(|| obj.get("muddlemail_url")),
    );
    opt_str_update(
        &mut next.muddlemail_mcp_url,
        obj.get("capmail_mcp_url")
            .or_else(|| obj.get("muddlemail_mcp_url")),
    );
    opt_str_update(
        &mut next.muddlemail_domain,
        obj.get("capmail_domain")
            .or_else(|| obj.get("muddlemail_domain")),
    );
    secret_update(
        &mut next.muddlemail_provision_token,
        obj.get("capmail_provision_token")
            .or_else(|| obj.get("muddlemail_provision_token")),
    );
    if let Some(v) = obj.get("incoming_protocol").and_then(Value::as_str) {
        let p = v.trim().to_ascii_lowercase();
        if !matches!(p.as_str(), "imap" | "pop3") {
            return Err(MonarrError::Parse(format!(
                "unsupported incoming_protocol '{v}'; expected 'imap' or 'pop3'"
            )));
        }
        next.incoming_protocol = p;
    }
    opt_str_update(&mut next.imap_host, obj.get("imap_host"));
    if let Some(v) = obj.get("imap_port") {
        next.imap_port = mail_port(v, "imap_port")?;
    }
    if let Some(v) = obj.get("imap_tls").and_then(Value::as_bool) {
        next.imap_tls = v;
    }
    opt_str_update(&mut next.pop3_host, obj.get("pop3_host"));
    if let Some(v) = obj.get("pop3_port") {
        next.pop3_port = mail_port(v, "pop3_port")?;
    }
    if let Some(v) = obj.get("pop3_tls").and_then(Value::as_bool) {
        next.pop3_tls = v;
    }
    opt_str_update(&mut next.smtp_host, obj.get("smtp_host"));
    if let Some(v) = obj.get("smtp_port") {
        next.smtp_port = mail_port(v, "smtp_port")?;
    }
    if let Some(v) = obj.get("smtp_tls").and_then(Value::as_bool) {
        next.smtp_tls = v;
    }
    opt_str_update(&mut next.username, obj.get("username"));
    secret_update(&mut next.password, obj.get("password"));
    if next.username.is_none() && next.address.is_some() {
        next.username = next.address.clone();
    }
    Ok(next)
}

pub fn redacted_email_status(cfg: &EmailConfig) -> Value {
    let mut val = serde_json::to_value(cfg).unwrap_or_else(|_| json!({}));
    if let Some(obj) = val.as_object_mut() {
        let has_pw = cfg
            .password
            .as_ref()
            .is_some_and(|s| !s.expose_secret().is_empty());
        let has_tok = cfg
            .muddlemail_provision_token
            .as_ref()
            .is_some_and(|s| !s.expose_secret().is_empty());
        let tok_redacted = if has_tok {
            Value::String("[REDACTED]".to_string())
        } else {
            Value::Null
        };
        obj.insert(
            "mode".to_string(),
            Value::String(cfg.canonical_mode().to_string()),
        );
        obj.insert(
            "capmail_url".to_string(),
            cfg.muddlemail_url
                .clone()
                .map_or(Value::Null, Value::String),
        );
        obj.insert(
            "capmail_mcp_url".to_string(),
            cfg.muddlemail_mcp_url
                .clone()
                .map_or(Value::Null, Value::String),
        );
        obj.insert(
            "capmail_domain".to_string(),
            cfg.muddlemail_domain
                .clone()
                .map_or(Value::Null, Value::String),
        );
        obj.insert("capmail_provision_token".to_string(), tok_redacted.clone());
        obj.insert("muddlemail_provision_token".to_string(), tok_redacted);
        obj.insert("has_password".to_string(), Value::Bool(has_pw));
        obj.insert(
            "has_capmail_provision_token".to_string(),
            Value::Bool(has_tok),
        );
        obj.insert(
            "has_muddlemail_provision_token".to_string(),
            Value::Bool(has_tok),
        );
    }
    val
}

fn resolve_muddlemail_mcp_url(base_or_mcp: &str) -> Result<String> {
    let trimmed = base_or_mcp.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(MonarrError::Parse("empty muddlemail URL".into()));
    }
    let candidate = if trimmed.ends_with("/mcp") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/mcp")
    };
    let validated = monarr_kernel::validate_http_url_with_policy(
        &candidate,
        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
    )?;
    Ok(validated.to_string())
}

async fn resolve_safe_mail_addrs(
    proto: &str,
    host: &str,
    port: u16,
) -> Result<Vec<std::net::SocketAddr>> {
    let trimmed = host.trim();
    if trimmed.is_empty() || port == 0 {
        return Err(MonarrError::Parse(format!(
            "{proto} host/port not configured"
        )));
    }
    if monarr_core::net::is_restricted_hostname(
        trimmed,
        monarr_core::net::IpScopePolicy::AllowPrivateButBlockMetadata,
    ) {
        return Err(MonarrError::Policy(format!(
            "{proto} target host '{trimmed}' is blocked by SSRF metadata policy"
        )));
    }
    if let Ok(ip) = trimmed
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
    {
        if monarr_core::net::is_link_local_or_metadata_ip(ip) {
            return Err(MonarrError::Policy(format!(
                "{proto} target IP '{ip}' is blocked by SSRF link-local/metadata policy"
            )));
        }
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }
    let resolved: Vec<std::net::SocketAddr> =
        timeout(IO_TIMEOUT, tokio::net::lookup_host((trimmed, port)))
            .await
            .map_err(|_| {
                MonarrError::Network(format!("{proto} DNS lookup timed out for {trimmed}:{port}"))
            })?
            .map_err(|e| {
                MonarrError::Network(format!(
                    "{proto} DNS lookup failed for {trimmed}:{port}: {e}"
                ))
            })?
            .collect();
    if resolved.is_empty() {
        return Err(MonarrError::Network(format!(
            "{proto} DNS lookup returned no addresses for {trimmed}:{port}"
        )));
    }
    if let Some(blocked) = resolved
        .iter()
        .find(|sa| monarr_core::net::is_link_local_or_metadata_ip(sa.ip()))
    {
        return Err(MonarrError::Policy(format!(
            "{proto} host '{trimmed}' resolved to blocked link-local/metadata IP {}",
            blocked.ip()
        )));
    }
    Ok(resolved)
}

async fn connect_mail_tcp(
    proto: &str,
    host: &str,
    port: u16,
    tls: bool,
) -> Result<(TcpStream, Option<CertificateDer<'static>>)> {
    let route = route::configured(proto, host, port, tls).await?;
    let destination = route.as_ref().map(|r| r.address.to_string());
    let addrs =
        resolve_safe_mail_addrs(proto, destination.as_deref().unwrap_or(host), port).await?;
    let tcp = timeout(IO_TIMEOUT, TcpStream::connect(addrs.as_slice()))
        .await
        .map_err(|_| MonarrError::Network(format!("{proto} connect timed out for {host}:{port}")))?
        .map_err(|e| MonarrError::Network(format!("{proto} connect failed: {e}")))?;
    Ok((tcp, route.map(|r| r.leaf)))
}

pub fn parse_mcp_tool_response(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    let payload_str = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        // Streamable HTTP SSE fallback: locate the last `data: {...}` frame with JSON-RPC payload.
        trimmed
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim))
            .rfind(|data| !data.is_empty() && data.starts_with('{'))
            .ok_or_else(|| MonarrError::Parse("unexpected MuddleMail MCP response format".into()))?
            .to_string()
    };

    let rpc: Value = serde_json::from_str(&payload_str)
        .map_err(|e| MonarrError::Parse(format!("invalid MuddleMail MCP JSON: {e}")))?;
    if let Some(err) = rpc.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("MuddleMail MCP error");
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        return Err(MonarrError::Network(format!(
            "MuddleMail MCP RPC error {code}: {msg}"
        )));
    }
    let result = rpc
        .get("result")
        .ok_or_else(|| MonarrError::Parse("MuddleMail MCP response missing 'result'".into()))?;
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let detail = result
            .get("content")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("tool call failed");
        return Err(MonarrError::Network(format!(
            "MuddleMail MCP tool error: {detail}"
        )));
    }
    if let Some(sc) = result.get("structuredContent") {
        return Ok(sc.clone());
    }
    if let Some(text) = result
        .get("content")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(text) {
            return Ok(parsed);
        }
        return Ok(json!({ "text": text }));
    }
    Ok(result.clone())
}

async fn call_capmail_mcp_with_status(
    http: &reqwest::Client,
    mcp_url: &str,
    token: &str,
    tool_name: &str,
    arguments: Value,
) -> (Option<u16>, Result<Value>) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": Uuid::new_v4().to_string(),
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments,
        }
    });
    let resp = match http
        .post(mcp_url)
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .json(&body)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                None,
                Err(MonarrError::Network(format!(
                    "CapMail MCP '{tool_name}' failed: {}",
                    monarr_core::redact_text_secrets(&e.to_string())
                ))),
            );
        }
    };
    let status = resp.status();
    let code = Some(status.as_u16());
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            return (
                code,
                Err(MonarrError::Network(format!(
                    "reading CapMail MCP response failed: {}",
                    monarr_core::redact_text_secrets(&e.to_string())
                ))),
            );
        }
    };
    if !status.is_success() {
        let preview: String = text.chars().take(300).collect();
        return (
            code,
            Err(MonarrError::Network(format!(
                "CapMail MCP '{tool_name}' HTTP {status}: {}",
                monarr_core::redact_text_secrets(&preview)
            ))),
        );
    }
    (code, parse_mcp_tool_response(&text))
}

async fn call_muddlemail_mcp(
    http: &reqwest::Client,
    mcp_url: &str,
    token: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    call_capmail_mcp_with_status(http, mcp_url, token, tool_name, arguments)
        .await
        .1
}

fn extract_host_and_port(
    info: &Value,
    keys: &[&str],
    fallback_host: &str,
    fallback_port: u16,
) -> (String, u16) {
    for k in keys {
        if let Some(obj) = info.get(*k).and_then(Value::as_object) {
            let host = obj
                .get("host")
                .or_else(|| obj.get("hostname"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback_host)
                .to_string();
            let port = obj
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(fallback_port);
            return (host, port);
        }
    }
    if let Some(host) = info
        .get("host")
        .or_else(|| info.get("mail_host"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return (host.to_string(), fallback_port);
    }
    (fallback_host.to_string(), fallback_port)
}

#[derive(Debug, Clone)]
pub struct ProvisionReport {
    pub config: EmailConfig,
    pub details: Value,
}

/// Self-provision a domain and/or mailbox against a CapMail-compatible MCP server (`POST /mcp`).
pub async fn provision_with_muddlemail(prev: &EmailConfig, req: &Value) -> Result<ProvisionReport> {
    let muddlemail_url = req
        .get("capmail_url")
        .or_else(|| req.get("muddlemail_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| prev.muddlemail_url.clone())
        .ok_or_else(|| MonarrError::Parse("missing 'capmail_url' (or 'muddlemail_url')".into()))?;
    let mcp_url = req
        .get("capmail_mcp_url")
        .or_else(|| req.get("muddlemail_mcp_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(resolve_muddlemail_mcp_url)
        .transpose()?
        .or_else(|| {
            prev.muddlemail_mcp_url
                .as_deref()
                .map(resolve_muddlemail_mcp_url)
                .transpose()
                .ok()
                .flatten()
        })
        .unwrap_or(resolve_muddlemail_mcp_url(&muddlemail_url)?);

    let address = req
        .get("address")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .or_else(|| prev.address.clone())
        .ok_or_else(|| MonarrError::Parse("missing 'address' (e.g. monarr@example.com)".into()))?;
    let (_, addr_domain) = address
        .split_once('@')
        .ok_or_else(|| MonarrError::Parse("invalid email address".into()))?;
    let domain = req
        .get("domain")
        .or_else(|| req.get("capmail_domain"))
        .or_else(|| req.get("muddlemail_domain"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| addr_domain.to_string());

    let token = req
        .get("capmail_provision_token")
        .or_else(|| req.get("provision_token"))
        .or_else(|| req.get("muddlemail_provision_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "[REDACTED]")
        .map(ToOwned::to_owned)
        .or_else(|| {
            prev.muddlemail_provision_token
                .as_ref()
                .map(|s| s.expose_secret().to_string())
        })
        .ok_or_else(|| MonarrError::Parse("missing CapMail 'provision_token'".into()))?;

    // Validate before sending the first authenticated request, including when
    // the caller supplies a redacted placeholder or repeats the stored token.
    if prev.muddlemail_provision_token.as_ref() == Some(&SecretString::new(&token)) {
        validate_provision_target(prev, Some(&muddlemail_url), Some(&mcp_url))?;
    }
    let http = monarr_kernel::HttpClientPool::try_shared()?.no_redirect_lan_safe();

    // 1. Check domain & create if not hosted yet.
    let domains_val =
        call_muddlemail_mcp(http, &mcp_url, &token, "list_domains", json!({})).await?;
    let domain_exists = domains_val
        .get("domains")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().any(|item| {
                item.get("domain")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .is_some_and(|d| d.eq_ignore_ascii_case(&domain))
                    || item
                        .as_str()
                        .is_some_and(|d| d.eq_ignore_ascii_case(&domain))
            })
        })
        .unwrap_or(false);

    let mut created_domain = false;
    if !domain_exists {
        call_muddlemail_mcp(
            http,
            &mcp_url,
            &token,
            "create_domain",
            json!({ "domain": domain }),
        )
        .await?;
        created_domain = true;
    }

    // 2. Fetch DNS records + connection info.
    let dns_records = call_muddlemail_mcp(
        http,
        &mcp_url,
        &token,
        "get_domain_dns",
        json!({ "domain": domain }),
    )
    .await?;
    let connection_info = call_muddlemail_mcp(
        http,
        &mcp_url,
        &token,
        "get_domain_connection_info",
        json!({ "domain": domain }),
    )
    .await
    .unwrap_or_else(|_| json!({}));

    let default_mail_host = Url::parse(&muddlemail_url)
        .ok()
        .and_then(|u| u.host_str().map(ToOwned::to_owned))
        .or_else(|| {
            Url::parse(&mcp_url)
                .ok()
                .and_then(|u| u.host_str().map(ToOwned::to_owned))
        })
        .ok_or_else(|| MonarrError::Parse("cannot derive mail host from capmail_url".into()))?;
    let (imap_host, imap_port) = extract_host_and_port(
        &connection_info,
        &["imaps", "imap"],
        &default_mail_host,
        993,
    );
    let (smtp_host, smtp_port) = extract_host_and_port(
        &connection_info,
        &["smtp_submission", "smtp", "submission"],
        &default_mail_host,
        587,
    );

    // 3. Check mailbox & create if missing.
    let mailboxes_val = call_muddlemail_mcp(
        http,
        &mcp_url,
        &token,
        "list_mailboxes",
        json!({ "domain": domain }),
    )
    .await?;
    let mailbox_exists = mailboxes_val
        .get("mailboxes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().any(|mb| {
                mb.get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case(&address))
            })
        })
        .unwrap_or(false);

    let is_agent = req.get("is_agent").and_then(Value::as_bool).unwrap_or(true);
    let caller_pw = req
        .get("password")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "[REDACTED]");

    let mut created_mailbox = false;
    let mut final_password = caller_pw.map(ToOwned::to_owned).or_else(|| {
        prev.password
            .as_ref()
            .map(|s| s.expose_secret().to_string())
    });

    if !mailbox_exists {
        let create_args = if let Some(pw) = caller_pw {
            json!({
                "email": address,
                "password": pw,
                "is_agent": is_agent
            })
        } else {
            json!({
                "email": address,
                "generate_password": true,
                "is_agent": is_agent
            })
        };
        let mb_res =
            call_muddlemail_mcp(http, &mcp_url, &token, "create_mailbox", create_args).await?;
        created_mailbox = true;
        if let Some(gen_pw) = mb_res
            .get("generated_password_once")
            .and_then(Value::as_str)
        {
            final_password = Some(gen_pw.to_string());
        }
    }

    let mut next = apply_email_fields(
        prev,
        &json!({
            "enabled": true,
            "mode": "capmail",
            "address": address,
            "capmail_url": muddlemail_url,
            "capmail_mcp_url": mcp_url,
            "capmail_domain": domain,
            "capmail_provision_token": token,
            "incoming_protocol": "imap",
            "imap_host": imap_host,
            "imap_port": imap_port,
            "imap_tls": true,
            "smtp_host": smtp_host,
            "smtp_port": smtp_port,
            "smtp_tls": true,
            "username": address,
        }),
    )?;
    if let Some(dn) = req.get("display_name").and_then(Value::as_str) {
        if !dn.trim().is_empty() {
            next.display_name = Some(dn.trim().to_string());
        }
    }
    if let Some(arr) = req.get("notify_to").and_then(Value::as_array) {
        next.notify_to = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if let Some(v) = req.get("notify_on_events").and_then(Value::as_bool) {
        next.notify_on_events = v;
    }
    if let Some(pw) = final_password.filter(|s| !s.is_empty()) {
        next.password = Some(SecretString::new(pw));
    }
    validate_email_binding(prev, &next)?;

    let details = json!({
        "email": redacted_email_status(&next),
        "created_domain": created_domain,
        "created_mailbox": created_mailbox,
        "dns_records": dns_records,
        "connection_info": connection_info,
    });
    Ok(ProvisionReport {
        config: next,
        details,
    })
}

fn tls_connector(pin: Option<&CertificateDer<'static>>) -> Result<TlsConnector> {
    let roots = if let Some(leaf) = pin {
        // Normal rustls signature, time, usage and hostname checks still apply.
        // The private endpoint trusts only the independently provisioned leaf.
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(leaf.clone())
            .map_err(|_| MonarrError::Policy("invalid private mail TLS certificate".into()))?;
        roots
    } else {
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
    };
    // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
    #[allow(deprecated)]
    let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| MonarrError::Network(format!("TLS config error: {e}")))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(tls_cfg)))
}

async fn connect_tls(
    host: &str,
    tcp: TcpStream,
    pin: Option<CertificateDer<'static>>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let server_name = ServerName::try_from(host.trim().trim_end_matches('.').to_string())
        .map_err(|e| MonarrError::Parse(format!("invalid TLS hostname '{host}': {e}")))?;
    let stream = timeout(
        IO_TIMEOUT,
        tls_connector(pin.as_ref())?.connect(server_name, tcp),
    )
    .await
    .map_err(|_| MonarrError::Network(format!("TLS handshake timed out for {host}")))?
    .map_err(|e| MonarrError::Network(format!("TLS handshake failed for {host}: {e}")))?;
    if let Some(expected) = pin {
        let leaf = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first());
        if leaf != Some(&expected) {
            return Err(MonarrError::Policy(
                "private mail TLS certificate changed".into(),
            ));
        }
    }
    Ok(stream)
}

async fn read_line_timeout<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<String> {
    let mut line = String::new();
    let n = timeout(IO_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| MonarrError::Network("socket read timed out".into()))?
        .map_err(|e| MonarrError::Network(format!("socket read failed: {e}")))?;
    if n == 0 {
        return Err(MonarrError::Network(
            "remote closed connection unexpectedly".into(),
        ));
    }
    Ok(line)
}

async fn write_all_timeout<W: AsyncWrite + Unpin>(writer: &mut W, data: &[u8]) -> Result<()> {
    timeout(IO_TIMEOUT, writer.write_all(data))
        .await
        .map_err(|_| MonarrError::Network("socket write timed out".into()))?
        .map_err(|e| MonarrError::Network(format!("socket write failed: {e}")))?;
    timeout(IO_TIMEOUT, writer.flush())
        .await
        .map_err(|_| MonarrError::Network("socket flush timed out".into()))?
        .map_err(|e| MonarrError::Network(format!("socket flush failed: {e}")))?;
    Ok(())
}

fn reject_crlf(label: &str, value: &str) -> Result<()> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(MonarrError::Parse(format!(
            "{label} must not contain CR, LF, or NUL"
        )));
    }
    Ok(())
}

fn strip_imap_tag<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(tag)?;
    if rest.is_empty() || rest.starts_with(' ') {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn quote_imap_string(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

async fn imap_wait_tagged<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    tag: &str,
) -> Result<(String, Vec<String>)> {
    let mut lines = Vec::new();
    loop {
        let line = read_line_timeout(reader).await?;
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
        if let Some(status_part) = strip_imap_tag(&trimmed, tag) {
            if status_part.to_ascii_uppercase().starts_with("OK") {
                return Ok((trimmed, lines));
            }
            return Err(MonarrError::Network(format!(
                "IMAP command '{tag}' failed: {trimmed}"
            )));
        }
        lines.push(trimmed);
    }
}

async fn test_imap_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    host: &str,
    port: u16,
    tls: bool,
    username: &str,
    password: &str,
) -> Result<Value> {
    reject_crlf("IMAP username", username)?;
    reject_crlf("IMAP password", password)?;
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);
    let greeting = read_line_timeout(&mut reader).await?;
    let greeting_clean = greeting.trim_end_matches(&['\r', '\n'][..]).to_string();
    if !greeting_clean.contains("OK") {
        return Err(MonarrError::Network(format!(
            "unexpected IMAP greeting: {greeting_clean}"
        )));
    }

    let login_cmd = format!(
        "a1 LOGIN {} {}\r\n",
        quote_imap_string(username),
        quote_imap_string(password)
    );
    write_all_timeout(&mut wr, login_cmd.as_bytes()).await?;
    imap_wait_tagged(&mut reader, "a1").await?;

    write_all_timeout(&mut wr, b"a2 SELECT INBOX\r\n").await?;
    let (_, sel_lines) = imap_wait_tagged(&mut reader, "a2").await?;
    let exists_count = sel_lines
        .iter()
        .find_map(|l| {
            let parts: Vec<&str> = l.split_whitespace().collect();
            if parts.len() >= 3 && parts[0] == "*" && parts[2].eq_ignore_ascii_case("EXISTS") {
                parts[1].parse::<u64>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    let _ = write_all_timeout(&mut wr, b"a3 LOGOUT\r\n").await;
    Ok(json!({
        "ok": true,
        "protocol": "imap",
        "host": host,
        "port": port,
        "tls": tls,
        "greeting": greeting_clean,
        "inbox_messages": exists_count,
    }))
}

async fn test_pop3_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    host: &str,
    port: u16,
    tls: bool,
    username: &str,
    password: &str,
) -> Result<Value> {
    reject_crlf("POP3 username", username)?;
    reject_crlf("POP3 password", password)?;
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);
    let greeting = read_line_timeout(&mut reader).await?;
    let greeting_clean = greeting.trim_end_matches(&['\r', '\n'][..]).to_string();
    if !greeting_clean.starts_with("+OK") {
        return Err(MonarrError::Network(format!(
            "unexpected POP3 greeting: {greeting_clean}"
        )));
    }

    write_all_timeout(&mut wr, format!("USER {username}\r\n").as_bytes()).await?;
    let u_resp = read_line_timeout(&mut reader).await?;
    if !u_resp.starts_with("+OK") {
        return Err(MonarrError::Network(format!(
            "POP3 USER rejected: {}",
            u_resp.trim()
        )));
    }

    write_all_timeout(&mut wr, format!("PASS {password}\r\n").as_bytes()).await?;
    let p_resp = read_line_timeout(&mut reader).await?;
    if !p_resp.starts_with("+OK") {
        return Err(MonarrError::Network(format!(
            "POP3 PASS rejected: {}",
            p_resp.trim()
        )));
    }

    write_all_timeout(&mut wr, b"STAT\r\n").await?;
    let stat_resp = read_line_timeout(&mut reader).await?;
    let msg_count = stat_resp
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);

    let _ = write_all_timeout(&mut wr, b"QUIT\r\n").await;
    Ok(json!({
        "ok": true,
        "protocol": "pop3",
        "host": host,
        "port": port,
        "tls": tls,
        "greeting": greeting_clean,
        "inbox_messages": msg_count,
    }))
}

/// Test live IMAP/IMAPS or POP3/POP3S connectivity & login against configured credentials.
pub async fn test_incoming_connection(cfg: &EmailConfig) -> Result<Value> {
    let username = cfg
        .username
        .as_deref()
        .or(cfg.address.as_deref())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("email username/address not configured".into()))?;
    let password = cfg
        .password
        .as_ref()
        .map(|s| s.expose_secret())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("email password not configured".into()))?;

    let proto = cfg.incoming_protocol.to_ascii_lowercase();
    if proto == "pop3" {
        let host = cfg
            .pop3_host
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("pop3_host not configured".into()))?;
        let (tcp, pin) = connect_mail_tcp("POP3", host, cfg.pop3_port, cfg.pop3_tls).await?;
        if cfg.pop3_tls {
            let tls_stream = connect_tls(host, tcp, pin).await?;
            test_pop3_stream(tls_stream, host, cfg.pop3_port, true, username, password).await
        } else {
            test_pop3_stream(tcp, host, cfg.pop3_port, false, username, password).await
        }
    } else {
        let host = cfg
            .imap_host
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("imap_host not configured".into()))?;
        let (tcp, pin) = connect_mail_tcp("IMAP", host, cfg.imap_port, cfg.imap_tls).await?;
        if cfg.imap_tls {
            let tls_stream = connect_tls(host, tcp, pin).await?;
            test_imap_stream(tls_stream, host, cfg.imap_port, true, username, password).await
        } else {
            test_imap_stream(tcp, host, cfg.imap_port, false, username, password).await
        }
    }
}

async fn smtp_read_reply<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<(u16, Vec<String>)> {
    let mut lines = Vec::new();
    loop {
        let line = read_line_timeout(reader).await?;
        let clean = line.trim_end_matches(&['\r', '\n'][..]).to_string();
        if clean.len() < 3 {
            return Err(MonarrError::Network(format!(
                "malformed SMTP reply: {clean}"
            )));
        }
        // Server text: byte 3 can fall inside a multi-byte character.
        let code: u16 = clean
            .get(..3)
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| MonarrError::Network(format!("invalid SMTP reply code: {clean}")))?;
        let more = clean.as_bytes().get(3) == Some(&b'-');
        lines.push(clean);
        if !more {
            return Ok((code, lines));
        }
    }
}

async fn smtp_expect<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    expected: u16,
) -> Result<Vec<String>> {
    let (code, lines) = smtp_read_reply(reader).await?;
    if code != expected {
        return Err(MonarrError::Network(format!(
            "SMTP expected {expected}, got {code}: {}",
            lines.join(" | ")
        )));
    }
    Ok(lines)
}

pub fn encode_auth_plain(username: &str, password: &str) -> String {
    let mut raw = Vec::with_capacity(username.len() + password.len() + 2);
    raw.push(0);
    raw.extend_from_slice(username.as_bytes());
    raw.push(0);
    raw.extend_from_slice(password.as_bytes());
    B64.encode(raw)
}

pub fn encode_rfc2047_header_if_needed(s: &str) -> String {
    let clean = s.replace(['\r', '\n'], " ");
    if clean.is_ascii() {
        return clean;
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < clean.len() {
        let mut end = (start + 45).min(clean.len());
        while end > start && !clean.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            // Single char > 45 bytes cannot happen in UTF-8, but advance safely.
            end = clean[start..]
                .char_indices()
                .nth(1)
                .map(|(i, _)| start + i)
                .unwrap_or(clean.len());
        }
        let b64 = B64.encode(&clean.as_bytes()[start..end]);
        chunks.push(format!("=?UTF-8?B?{b64}?="));
        start = end;
    }
    chunks.join("\r\n ")
}

pub fn wrap_base64_76(bytes: &[u8]) -> String {
    let encoded = B64.encode(bytes);
    if encoded.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(encoded.len() + (encoded.len() / 76) * 2 + 2);
    for (idx, chunk) in encoded.as_bytes().chunks(76).enumerate() {
        if idx > 0 {
            out.push_str("\r\n");
        }
        if let Ok(s) = std::str::from_utf8(chunk) {
            out.push_str(s);
        }
    }
    out
}

#[cfg(test)]
pub fn build_rfc5322_message(
    display_name: Option<&str>,
    from_addr: &str,
    recipients: &[String],
    subject: &str,
    body: &str,
) -> String {
    build_rfc5322_message_with_html(
        display_name,
        from_addr,
        recipients,
        subject,
        body,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_rfc5322_message_with_html(
    display_name: Option<&str>,
    from_addr: &str,
    recipients: &[String],
    subject: &str,
    text_body: &str,
    html_body: Option<&str>,
    reply_to: Option<&str>,
    message_id: Option<&str>,
) -> String {
    let clean_from = from_addr.replace(['\r', '\n', '\0'], "");
    let from_header = match display_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => format!("{} <{clean_from}>", name.replace(['\r', '\n', '\0'], " ")),
        None => clean_from.clone(),
    };
    let domain = clean_from
        .split_once('@')
        .map(|(_, d)| d)
        .unwrap_or("localhost");
    let msg_id = message_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let clean = s.replace(['\r', '\n', '\0'], "");
            if clean.starts_with('<') && clean.ends_with('>') {
                clean
            } else {
                format!("<{clean}>")
            }
        })
        .unwrap_or_else(|| format!("<{}@{domain}>", Uuid::new_v4()));
    let clean_subj = encode_rfc2047_header_if_needed(subject);
    let date = Utc::now().to_rfc2822();
    let to_header = recipients
        .iter()
        .map(|r| r.replace(['\r', '\n', '\0'], ""))
        .collect::<Vec<_>>()
        .join(", ");
    let reply_to_line = reply_to
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|rt| format!("Reply-To: {}\r\n", rt.replace(['\r', '\n', '\0'], " ")))
        .unwrap_or_default();

    if let Some(html) = html_body {
        let boundary = format!("monarr-alt-{}", Uuid::new_v4().simple());
        let text_norm = text_body.replace("\r\n", "\n").replace('\n', "\r\n");
        let text_b64 = wrap_base64_76(text_norm.as_bytes());
        let html_b64 = wrap_base64_76(html.as_bytes());
        return format!(
            "From: {from_header}\r\nTo: {to_header}\r\n{reply_to_line}Subject: {clean_subj}\r\nDate: {date}\r\nMessage-ID: {msg_id}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{text_b64}\r\n--{boundary}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{html_b64}\r\n--{boundary}--\r\n.\r\n"
        );
    }

    let mut msg = format!(
        "From: {from_header}\r\nTo: {to_header}\r\n{reply_to_line}Subject: {clean_subj}\r\nDate: {date}\r\nMessage-ID: {msg_id}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n"
    );

    let normalized = text_body.replace("\r\n", "\n").replace('\r', "\n");
    for line in normalized.split('\n') {
        if line.starts_with('.') {
            msg.push('.');
        }
        msg.push_str(line);
        msg.push_str("\r\n");
    }
    msg.push_str(".\r\n");
    msg
}

enum SmtpStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for SmtpStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for SmtpStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            Self::Tls(s) => std::pin::Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => std::pin::Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

async fn connect_smtp_stream(
    smtp_host: &str,
    smtp_port: u16,
    smtp_tls: bool,
    ehlo_domain: &str,
) -> Result<(SmtpStream, bool)> {
    reject_crlf("SMTP EHLO domain", ehlo_domain)?;
    let (tcp, pin) = connect_mail_tcp("SMTP", smtp_host, smtp_port, smtp_tls).await?;

    if smtp_tls && smtp_port == 465 {
        let tls_stream = connect_tls(smtp_host, tcp, pin).await?;
        Ok((SmtpStream::Tls(Box::new(tls_stream)), false))
    } else if smtp_tls {
        let (rd, mut wr) = tokio::io::split(tcp);
        let mut reader = BufReader::new(rd);
        smtp_expect(&mut reader, 220).await?;
        write_all_timeout(&mut wr, format!("EHLO {ehlo_domain}\r\n").as_bytes()).await?;
        smtp_expect(&mut reader, 250).await?;
        write_all_timeout(&mut wr, b"STARTTLS\r\n").await?;
        smtp_expect(&mut reader, 220).await?;
        let tcp_reunited = reader.into_inner().unsplit(wr);
        let tls_stream = connect_tls(smtp_host, tcp_reunited, pin).await?;
        Ok((SmtpStream::Tls(Box::new(tls_stream)), true))
    } else {
        Ok((SmtpStream::Plain(tcp), false))
    }
}

async fn smtp_authenticate<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut BufReader<R>,
    wr: &mut W,
    ehlo_lines: &[String],
    username: &str,
    password: &str,
) -> Result<()> {
    reject_crlf("SMTP username", username)?;
    reject_crlf("SMTP password", password)?;
    let supports_login = ehlo_lines.iter().any(|l| {
        l.to_ascii_uppercase().contains("LOGIN") && !l.to_ascii_uppercase().contains("PLAIN")
    });
    if supports_login {
        write_all_timeout(wr, b"AUTH LOGIN\r\n").await?;
        smtp_expect(reader, 334).await?;
        write_all_timeout(
            wr,
            format!("{}\r\n", B64.encode(username.as_bytes())).as_bytes(),
        )
        .await?;
        smtp_expect(reader, 334).await?;
        write_all_timeout(
            wr,
            format!("{}\r\n", B64.encode(password.as_bytes())).as_bytes(),
        )
        .await?;
        smtp_expect(reader, 235).await?;
    } else {
        let token = encode_auth_plain(username, password);
        write_all_timeout(wr, format!("AUTH PLAIN {token}\r\n").as_bytes()).await?;
        let (code, lines) = smtp_read_reply(reader).await?;
        if code != 235 {
            // Fallback to AUTH LOGIN if server rejected AUTH PLAIN.
            write_all_timeout(wr, b"AUTH LOGIN\r\n").await?;
            let (c2, _) = smtp_read_reply(reader).await?;
            if c2 != 334 {
                return Err(MonarrError::Network(format!(
                    "SMTP authentication failed ({code}): {}",
                    lines.join(" | ")
                )));
            }
            write_all_timeout(
                wr,
                format!("{}\r\n", B64.encode(username.as_bytes())).as_bytes(),
            )
            .await?;
            smtp_expect(reader, 334).await?;
            write_all_timeout(
                wr,
                format!("{}\r\n", B64.encode(password.as_bytes())).as_bytes(),
            )
            .await?;
            smtp_expect(reader, 235).await?;
        }
    }
    Ok(())
}

async fn probe_smtp_connection(cfg: &EmailConfig, smtp_host: &str) -> Result<String> {
    let ehlo_domain = cfg
        .address
        .as_deref()
        .or(cfg.username.as_deref())
        .and_then(|s| s.split_once('@').map(|(_, d)| d.trim()))
        .filter(|s| !s.is_empty())
        .unwrap_or("monarr.local");
    let (stream, skip_greeting) =
        connect_smtp_stream(smtp_host, cfg.smtp_port, cfg.smtp_tls, ehlo_domain).await?;
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);
    if !skip_greeting {
        smtp_expect(&mut reader, 220).await?;
    }
    write_all_timeout(&mut wr, format!("EHLO {ehlo_domain}\r\n").as_bytes()).await?;
    let ehlo_lines = smtp_expect(&mut reader, 250).await?;

    let username = cfg
        .username
        .as_deref()
        .or(cfg.address.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let password = cfg
        .password
        .as_ref()
        .map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty());
    let auth_note = if let (Some(u), Some(p)) = (username, password) {
        smtp_authenticate(&mut reader, &mut wr, &ehlo_lines, u, p).await?;
        "auth OK"
    } else {
        "TCP/EHLO OK (no password configured)"
    };
    let _ = write_all_timeout(&mut wr, b"QUIT\r\n").await;
    let mode_lbl = if cfg.smtp_tls { "TLS" } else { "plain" };
    Ok(format!(
        "{smtp_host}:{} ({mode_lbl}; {auth_note})",
        cfg.smtp_port
    ))
}

fn email_check_row(name: &str, label: &str, ok: bool, detail: impl Into<String>) -> Value {
    json!({
        "name": name,
        "label": label,
        "ok": ok,
        "detail": detail.into(),
    })
}

async fn run_incoming_check(cfg: &EmailConfig) -> Value {
    match test_incoming_connection(cfg).await {
        Ok(v) => {
            let proto = v.get("protocol").and_then(Value::as_str).unwrap_or("imap");
            let host = v.get("host").and_then(Value::as_str).unwrap_or("");
            let port = v.get("port").and_then(Value::as_u64).unwrap_or(993);
            let msgs = v.get("inbox_messages").and_then(Value::as_u64).unwrap_or(0);
            email_check_row(
                "incoming",
                "Incoming Mailbox",
                true,
                format!("{proto}://{host}:{port} OK ({msgs} msg(s) in INBOX)"),
            )
        }
        Err(e) => email_check_row("incoming", "Incoming Mailbox", false, e.to_string()),
    }
}

/// Read-only CapMail MCP probe calling `list_domains` and returning sanitized evidence
/// `{ ok, endpoint, http_status, latency_ms, domain_count, message, error }`.
pub async fn probe_capmail_mcp(cfg: &EmailConfig) -> Result<Value> {
    let started = std::time::Instant::now();
    let raw_url = cfg
        .muddlemail_mcp_url
        .as_deref()
        .or(cfg.muddlemail_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(url_str) = raw_url else {
        return Ok(json!({
            "ok": false,
            "endpoint": "",
            "http_status": Value::Null,
            "latency_ms": started.elapsed().as_millis() as u64,
            "domain_count": 0,
            "message": "CapMail server URL is not configured",
            "error": "capmail_url is not configured",
        }));
    };
    let mcp_url = match resolve_muddlemail_mcp_url(url_str) {
        Ok(u) => u,
        Err(e) => {
            let err = monarr_core::redact_text_secrets(&e.to_string());
            return Ok(json!({
                "ok": false,
                "endpoint": monarr_core::redact_url_secrets(url_str),
                "http_status": Value::Null,
                "latency_ms": started.elapsed().as_millis() as u64,
                "domain_count": 0,
                "message": err.clone(),
                "error": err,
            }));
        }
    };
    let safe_endpoint = monarr_core::redact_url_secrets(&mcp_url);
    let Some(token) = cfg
        .muddlemail_provision_token
        .as_ref()
        .map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty() && *s != "[REDACTED]")
    else {
        return Ok(json!({
            "ok": false,
            "endpoint": safe_endpoint,
            "http_status": Value::Null,
            "latency_ms": started.elapsed().as_millis() as u64,
            "domain_count": 0,
            "message": "CapMail provisioning token is not configured",
            "error": "capmail_provision_token is not configured",
        }));
    };
    let http = monarr_kernel::HttpClientPool::try_shared()?.no_redirect_lan_safe();
    let (http_status, outcome) =
        call_capmail_mcp_with_status(http, &mcp_url, token, "list_domains", json!({})).await;
    let latency_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(v) => {
            let domain_count = v
                .get("domains")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok(json!({
                "ok": true,
                "endpoint": safe_endpoint,
                "http_status": http_status,
                "latency_ms": latency_ms,
                "domain_count": domain_count,
                "message": format!("CapMail MCP OK ({domain_count} domain(s))"),
                "error": Value::Null,
            }))
        }
        Err(e) => {
            let err = monarr_core::redact_text_secrets(&e.to_string());
            Ok(json!({
                "ok": false,
                "endpoint": safe_endpoint,
                "http_status": http_status,
                "latency_ms": latency_ms,
                "domain_count": 0,
                "message": err.clone(),
                "error": err,
            }))
        }
    }
}

/// Live SMTP/IMAP (or POP3) connectivity and auth probe reusing existing email client logic.
/// Returns sanitized `{ ok, endpoint, protocol, latency_ms, message, error }`.
pub async fn test_email_connection_live(cfg: &EmailConfig) -> Result<Value> {
    let started = std::time::Instant::now();
    let smtp_host = cfg
        .smtp_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let in_proto = if cfg.incoming_protocol.eq_ignore_ascii_case("pop3") {
        "pop3"
    } else {
        "imap"
    };
    let in_host = if in_proto == "pop3" {
        cfg.pop3_host.as_deref()
    } else {
        cfg.imap_host.as_deref()
    }
    .map(str::trim)
    .filter(|s| !s.is_empty());

    let mut endpoints = Vec::new();
    let mut protocols = Vec::new();
    let mut ok_parts = Vec::new();
    let mut err_parts = Vec::new();

    if let Some(host) = smtp_host {
        protocols.push("smtp");
        endpoints.push(format!("smtp://{host}:{}", cfg.smtp_port));
        match probe_smtp_connection(cfg, host).await {
            Ok(detail) => ok_parts.push(monarr_core::redact_text_secrets(&detail)),
            Err(e) => err_parts.push(format!(
                "SMTP: {}",
                monarr_core::redact_text_secrets(&e.to_string())
            )),
        }
    }
    if let Some(host) = in_host {
        let port = if in_proto == "pop3" {
            cfg.pop3_port
        } else {
            cfg.imap_port
        };
        protocols.push(in_proto);
        endpoints.push(format!("{in_proto}://{host}:{port}"));
        match test_incoming_connection(cfg).await {
            Ok(v) => {
                let msgs = v.get("inbox_messages").and_then(Value::as_u64).unwrap_or(0);
                ok_parts.push(format!("{in_proto}://{host}:{port} OK ({msgs} msg(s))"));
            }
            Err(e) => err_parts.push(format!(
                "{}: {}",
                in_proto.to_ascii_uppercase(),
                monarr_core::redact_text_secrets(&e.to_string())
            )),
        }
    }

    let latency_ms = started.elapsed().as_millis() as u64;
    if protocols.is_empty() {
        return Ok(json!({
            "ok": false,
            "endpoint": "",
            "protocol": in_proto,
            "latency_ms": latency_ms,
            "message": "No SMTP or incoming mail host configured",
            "error": "no mail host configured",
        }));
    }
    let ok = err_parts.is_empty();
    let protocol = protocols.join("+");
    let endpoint = endpoints.join(", ");
    let message = if ok {
        ok_parts.join("; ")
    } else {
        err_parts.join("; ")
    };
    let error = if ok {
        Value::Null
    } else {
        Value::String(err_parts.join("; "))
    };
    Ok(json!({
        "ok": ok,
        "endpoint": endpoint,
        "protocol": protocol,
        "latency_ms": latency_ms,
        "message": message,
        "error": error,
    }))
}

/// Test active email configuration end-to-end (`capmail`/`muddlemail` or `imap_pop`) and
/// return structured diagnostics `{ ok, mode, checks, summary, error }`.
pub async fn test_email_connection(cfg: &EmailConfig) -> Result<Value> {
    let mode = if cfg.is_capmail_mode() {
        "capmail"
    } else {
        "imap_pop"
    };
    let mut checks: Vec<Value> = Vec::new();
    let smtp_host = cfg
        .smtp_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let incoming_host_configured = if cfg.incoming_protocol.eq_ignore_ascii_case("pop3") {
        cfg.pop3_host
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    } else {
        cfg.imap_host
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    };

    if mode == "capmail" {
        let raw_url = cfg
            .muddlemail_mcp_url
            .as_deref()
            .or(cfg.muddlemail_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match raw_url {
            None => checks.push(email_check_row(
                "capmail",
                "CapMail API",
                false,
                "capmail_url is not configured",
            )),
            Some(url_str) => {
                let tok = cfg
                    .muddlemail_provision_token
                    .as_ref()
                    .map(|s| s.expose_secret().trim())
                    .filter(|s| !s.is_empty() && *s != "[REDACTED]");
                match monarr_kernel::HttpClientPool::try_shared().map(|p| p.no_redirect_lan_safe())
                {
                    Err(e) => checks.push(email_check_row(
                        "capmail",
                        "CapMail API",
                        false,
                        e.to_string(),
                    )),
                    Ok(http) => {
                        if let Some(token) = tok {
                            match resolve_muddlemail_mcp_url(url_str) {
                                Err(e) => checks.push(email_check_row(
                                    "capmail",
                                    "CapMail MCP",
                                    false,
                                    e.to_string(),
                                )),
                                Ok(mcp_url) => match call_muddlemail_mcp(
                                    http,
                                    &mcp_url,
                                    token,
                                    "list_domains",
                                    json!({}),
                                )
                                .await
                                {
                                    Ok(v) => {
                                        let doms = v
                                            .get("domains")
                                            .and_then(Value::as_array)
                                            .map_or(0, Vec::len);
                                        checks.push(email_check_row(
                                            "capmail",
                                            "CapMail MCP",
                                            true,
                                            format!("{mcp_url} OK ({doms} domain(s))"),
                                        ));
                                    }
                                    Err(e) => checks.push(email_check_row(
                                        "capmail",
                                        "CapMail MCP",
                                        false,
                                        e.to_string(),
                                    )),
                                },
                            }
                        } else {
                            let reach_url = cfg
                                .muddlemail_url
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(url_str);
                            match monarr_kernel::validate_http_url_with_policy(
                                reach_url,
                                monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
                            ) {
                                Err(e) => checks.push(email_check_row(
                                    "capmail",
                                    "CapMail Endpoint",
                                    false,
                                    e.to_string(),
                                )),
                                Ok(validated_url) => match http
                                    .get(validated_url)
                                    .timeout(IO_TIMEOUT)
                                    .send()
                                    .await
                                {
                                    Ok(resp) if resp.status().as_u16() < 500 => {
                                        checks.push(email_check_row(
                                            "capmail",
                                            "CapMail Endpoint",
                                            true,
                                            format!(
                                                "{reach_url} reachable (HTTP {}; provision token not set)",
                                                resp.status().as_u16()
                                            ),
                                        ))
                                    }
                                    Ok(resp) => checks.push(email_check_row(
                                        "capmail",
                                        "CapMail Endpoint",
                                        false,
                                        format!(
                                            "{reach_url} returned HTTP {}",
                                            resp.status().as_u16()
                                        ),
                                    )),
                                    Err(e) => checks.push(email_check_row(
                                        "capmail",
                                        "CapMail Endpoint",
                                        false,
                                        format!("{reach_url} unreachable: {e}"),
                                    )),
                                },
                            }
                        }
                    }
                }
            }
        }
        if incoming_host_configured {
            checks.push(run_incoming_check(cfg).await);
        }
        if let Some(host) = smtp_host {
            match probe_smtp_connection(cfg, host).await {
                Ok(detail) => checks.push(email_check_row("smtp", "SMTP Outbound", true, detail)),
                Err(e) => checks.push(email_check_row(
                    "smtp",
                    "SMTP Outbound",
                    false,
                    e.to_string(),
                )),
            }
        }
    } else {
        checks.push(run_incoming_check(cfg).await);
        if let Some(host) = smtp_host {
            match probe_smtp_connection(cfg, host).await {
                Ok(detail) => checks.push(email_check_row("smtp", "SMTP Outbound", true, detail)),
                Err(e) => checks.push(email_check_row(
                    "smtp",
                    "SMTP Outbound",
                    false,
                    e.to_string(),
                )),
            }
        }
    }

    let total = checks.len();
    let passed = checks
        .iter()
        .filter(|c| c.get("ok").and_then(Value::as_bool) == Some(true))
        .count();
    let ok = total > 0 && passed == total;
    let failed_msgs: Vec<String> = checks
        .iter()
        .filter(|c| c.get("ok").and_then(Value::as_bool) != Some(true))
        .map(|c| {
            format!(
                "{}: {}",
                c.get("label").and_then(Value::as_str).unwrap_or("Check"),
                c.get("detail").and_then(Value::as_str).unwrap_or("failed")
            )
        })
        .collect();
    let error = if ok {
        Value::Null
    } else {
        Value::String(failed_msgs.join("; "))
    };
    let summary = if ok {
        format!("{passed}/{total} email check(s) passed ({mode})")
    } else {
        format!(
            "{}/{total} check(s) failed ({mode}): {}",
            total - passed,
            failed_msgs.join("; ")
        )
    };
    Ok(json!({
        "ok": ok,
        "mode": mode,
        "checks": checks,
        "summary": summary,
        "error": error,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn smtp_finish_session<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    skip_greeting: bool,
    ehlo_domain: &str,
    from_addr: &str,
    display_name: Option<&str>,
    username: &str,
    password: &str,
    recipients: &[String],
    subject: &str,
    body: &str,
    html_body: Option<&str>,
    reply_to: Option<&str>,
    message_id: Option<&str>,
) -> Result<Value> {
    reject_crlf("SMTP EHLO domain", ehlo_domain)?;
    reject_crlf("SMTP MAIL FROM address", from_addr)?;
    for rcpt in recipients {
        reject_crlf("SMTP RCPT TO address", rcpt)?;
    }
    if let Some(mid) = message_id {
        reject_crlf("SMTP Message-ID", mid)?;
    }
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);

    if !skip_greeting {
        smtp_expect(&mut reader, 220).await?;
    }
    write_all_timeout(&mut wr, format!("EHLO {ehlo_domain}\r\n").as_bytes()).await?;
    let ehlo_lines = smtp_expect(&mut reader, 250).await?;
    smtp_authenticate(&mut reader, &mut wr, &ehlo_lines, username, password).await?;

    write_all_timeout(&mut wr, format!("MAIL FROM:<{from_addr}>\r\n").as_bytes()).await?;
    smtp_expect(&mut reader, 250).await?;

    for rcpt in recipients {
        write_all_timeout(&mut wr, format!("RCPT TO:<{rcpt}>\r\n").as_bytes()).await?;
        smtp_expect(&mut reader, 250).await?;
    }

    write_all_timeout(&mut wr, b"DATA\r\n").await?;
    smtp_expect(&mut reader, 354).await?;

    let payload = build_rfc5322_message_with_html(
        display_name,
        from_addr,
        recipients,
        subject,
        body,
        html_body,
        reply_to,
        message_id,
    );
    write_all_timeout(&mut wr, payload.as_bytes()).await?;
    let queued = smtp_expect(&mut reader, 250).await?;

    let _ = write_all_timeout(&mut wr, b"QUIT\r\n").await;
    Ok(json!({
        "sent": true,
        "from": from_addr,
        "to": recipients,
        "subject": subject,
        "smtp_reply": queued.last().cloned().unwrap_or_default(),
    }))
}

#[allow(clippy::too_many_arguments)]
pub async fn send_smtp_email_custom_html(
    smtp_host: &str,
    smtp_port: u16,
    smtp_tls: bool,
    display_name: Option<&str>,
    from_addr: &str,
    username: &str,
    password: &str,
    recipients: &[String],
    subject: &str,
    body: &str,
    html_body: Option<&str>,
    reply_to: Option<&str>,
    message_id: Option<&str>,
) -> Result<Value> {
    if recipients.is_empty() {
        return Err(MonarrError::Parse(
            "no recipient email address specified or configured".into(),
        ));
    }
    let ehlo_domain = from_addr
        .split_once('@')
        .map(|(_, d)| d)
        .unwrap_or("localhost");

    let (stream, skip_greeting) =
        connect_smtp_stream(smtp_host, smtp_port, smtp_tls, ehlo_domain).await?;
    smtp_finish_session(
        stream,
        skip_greeting,
        ehlo_domain,
        from_addr,
        display_name,
        username,
        password,
        recipients,
        subject,
        body,
        html_body,
        reply_to,
        message_id,
    )
    .await
}

pub async fn send_smtp_email_html(
    cfg: &EmailConfig,
    recipients_override: Option<Vec<String>>,
    subject: &str,
    body: &str,
    html_body: Option<&str>,
) -> Result<Value> {
    if !cfg.enabled {
        return Err(MonarrError::Policy(
            "email notifications are disabled".into(),
        ));
    }
    let from_addr = cfg
        .address
        .as_deref()
        .or(cfg.username.as_deref())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("email sender 'address' is not configured".into()))?;
    let username = cfg.username.as_deref().unwrap_or(from_addr);
    let password = cfg
        .password
        .as_ref()
        .map(|s| s.expose_secret())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("email 'password' is not configured".into()))?;
    let smtp_host = cfg
        .smtp_host
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("smtp_host is not configured".into()))?;

    let recipients = recipients_override
        .unwrap_or_else(|| cfg.notify_to.clone())
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();

    send_smtp_email_custom_html(
        smtp_host,
        cfg.smtp_port,
        cfg.smtp_tls,
        cfg.display_name.as_deref(),
        from_addr,
        username,
        password,
        &recipients,
        subject,
        body,
        html_body,
        None,
        None,
    )
    .await
}

pub async fn test_irc_bridge_connection(cfg: &IrcEmailBridgeConfig) -> Result<Value> {
    let synthetic = EmailConfig {
        enabled: true,
        mode: "imap_pop".to_string(),
        address: cfg.bridge_address.clone(),
        display_name: cfg.display_name.clone(),
        notify_to: cfg.notify_to.clone(),
        notify_on_events: false,
        muddlemail_url: None,
        muddlemail_mcp_url: None,
        muddlemail_domain: None,
        muddlemail_provision_token: None,
        incoming_protocol: "imap".to_string(),
        imap_host: cfg.imap_host.clone(),
        imap_port: cfg.imap_port,
        imap_tls: cfg.imap_tls,
        pop3_host: None,
        pop3_port: 995,
        pop3_tls: true,
        smtp_host: cfg.smtp_host.clone(),
        smtp_port: cfg.smtp_port,
        smtp_tls: cfg.smtp_tls,
        username: cfg.username.clone().or_else(|| cfg.bridge_address.clone()),
        password: cfg.password.clone(),
    };
    test_incoming_connection(&synthetic).await
}

#[derive(Debug, Clone)]
pub struct InboundBridgeEmail {
    pub uid: u64,
    pub from: Option<String>,
    pub subject: String,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub auth_results: Vec<String>,
    pub auth_results_pre_received_count: usize,
    pub has_received_chain: bool,
    pub auto_submitted: Option<String>,
    pub x_autoreply: Option<String>,
    pub precedence: Option<String>,
    pub return_path: Option<String>,
    pub text_body: String,
}

fn parse_imap_literal_len(line: &str) -> Option<usize> {
    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
    let open = trimmed.rfind('{')?;
    if !trimmed.ends_with('}') {
        return None;
    }
    trimmed[open + 1..trimmed.len() - 1].parse::<usize>().ok()
}

async fn imap_read_fetch_body<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    tag: &str,
) -> Result<Vec<u8>> {
    let mut best_literal: Vec<u8> = Vec::new();
    loop {
        let line = read_line_timeout(reader).await?;
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if let Some(status_part) = strip_imap_tag(trimmed, tag) {
            if status_part.to_ascii_uppercase().starts_with("OK") {
                return Ok(best_literal);
            }
            return Err(MonarrError::Network(format!(
                "IMAP command '{tag}' failed: {trimmed}"
            )));
        }
        if let Some(n) = parse_imap_literal_len(&line) {
            if n > MAX_IMAP_LITERAL_BYTES {
                return Err(MonarrError::Parse(format!(
                    "IMAP literal length {n} exceeds {MAX_IMAP_LITERAL_BYTES} byte limit"
                )));
            }
            let cap_n = n.min(2 * 1024 * 1024);
            let mut buf = vec![0u8; cap_n];
            timeout(IO_TIMEOUT, reader.read_exact(&mut buf))
                .await
                .map_err(|_| MonarrError::Network("IMAP literal read timed out".into()))?
                .map_err(|e| MonarrError::Network(format!("IMAP literal read failed: {e}")))?;
            if n > cap_n {
                let mut remaining = n - cap_n;
                let mut scratch = [0u8; 8192];
                while remaining > 0 {
                    let take = remaining.min(scratch.len());
                    timeout(IO_TIMEOUT, reader.read_exact(&mut scratch[..take]))
                        .await
                        .map_err(|_| MonarrError::Network("IMAP literal discard timed out".into()))?
                        .map_err(|e| {
                            MonarrError::Network(format!("IMAP literal discard failed: {e}"))
                        })?;
                    remaining -= take;
                }
            }
            if buf.len() > best_literal.len() {
                best_literal = buf;
            }
        }
    }
}

/// What became of one inbound bridge email.
#[derive(Debug)]
pub enum BridgeReply {
    /// Relayed, or nothing in it to relay.
    Done,
    /// Refused for good.
    Refused(String),
    /// Not relayed yet. The message stays unread and a later poll tries again.
    Retry(String),
}

/// Hand every unread message to `relay` and mark it as read once that is final.
/// Returns the last error `relay` reported.
pub async fn relay_unseen_imap_messages<F, Fut>(
    cfg: &IrcEmailBridgeConfig,
    db: &Database,
    inbox: &mut BridgeInbox,
    relay: F,
) -> Result<Option<String>>
where
    F: FnMut(InboundBridgeEmail) -> Fut,
    Fut: std::future::Future<Output = BridgeReply>,
{
    let host = cfg
        .imap_host
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("irc_bridge imap_host not configured".into()))?;
    let username = cfg
        .username
        .as_deref()
        .or(cfg.bridge_address.as_deref())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("irc_bridge username not configured".into()))?;
    let password = cfg
        .password
        .as_ref()
        .map(|s| s.expose_secret())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Parse("irc_bridge password not configured".into()))?;

    let (tcp, pin) = connect_mail_tcp("IMAP", host, cfg.imap_port, cfg.imap_tls).await?;

    if cfg.imap_tls {
        let tls_stream = connect_tls(host, tcp, pin).await?;
        relay_unseen_imap_stream(tls_stream, host, username, password, db, inbox, relay).await
    } else {
        relay_unseen_imap_stream(tcp, host, username, password, db, inbox, relay).await
    }
}

/// True when the server answered a command with NO or BAD, so the connection is still usable.
fn imap_command_refused(err: &MonarrError) -> bool {
    matches!(err, MonarrError::Network(msg) if msg.starts_with("IMAP command '"))
}

/// The number after `item` in an untagged FETCH line.
fn imap_fetch_number(line: &str, item: &str) -> Option<u64> {
    let mut words = line.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')'));
    words.find(|word| word.eq_ignore_ascii_case(item))?;
    words.next()?.parse().ok()
}

async fn imap_mark_seen<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    tag: &str,
    uids: &[u64],
) -> Result<()> {
    let set = imap_uid_set(uids);
    write_all_timeout(
        writer,
        format!("{tag} UID STORE {set} +FLAGS (\\Seen)\r\n").as_bytes(),
    )
    .await?;
    match imap_wait_tagged(reader, tag).await {
        Err(err) if imap_command_refused(&err) => {
            tracing::warn!(error = %err, uids = %set, "could not mark IRC bridge emails as read");
            Ok(())
        }
        other => other.map(|_| ()),
    }
}

fn imap_uid_set(uids: &[u64]) -> String {
    uids.iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

async fn relay_unseen_imap_stream<S, F, Fut>(
    stream: S,
    host: &str,
    username: &str,
    password: &str,
    db: &Database,
    inbox: &mut BridgeInbox,
    mut relay: F,
) -> Result<Option<String>>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut(InboundBridgeEmail) -> Fut,
    Fut: std::future::Future<Output = BridgeReply>,
{
    reject_crlf("IMAP username", username)?;
    reject_crlf("IMAP password", password)?;
    let (rd, mut wr) = tokio::io::split(stream);
    let mut reader = BufReader::new(rd);
    let greeting = read_line_timeout(&mut reader).await?;
    if !greeting.contains("OK") {
        return Err(MonarrError::Network(format!(
            "unexpected IMAP greeting: {}",
            greeting.trim()
        )));
    }

    let login_cmd = format!(
        "a1 LOGIN {} {}\r\n",
        quote_imap_string(username),
        quote_imap_string(password)
    );
    write_all_timeout(&mut wr, login_cmd.as_bytes()).await?;
    imap_wait_tagged(&mut reader, "a1").await?;

    write_all_timeout(&mut wr, b"a2 SELECT INBOX\r\n").await?;
    let (_, select_lines) = imap_wait_tagged(&mut reader, "a2").await?;
    let uid_validity = select_lines
        .iter()
        .find_map(|line| {
            let upper = line.to_ascii_uppercase();
            let (_, rest) = upper.split_once("[UIDVALIDITY ")?;
            rest.split(']').next()?.trim().parse::<u64>().ok()
        })
        .unwrap_or(0);
    inbox
        .select(db, format!("{username}@{host}/{uid_validity}"))
        .await?;

    write_all_timeout(&mut wr, b"a3 UID SEARCH UNSEEN\r\n").await?;
    let (_, search_lines) = imap_wait_tagged(&mut reader, "a3").await?;
    let unseen: BTreeSet<u64> = search_lines
        .iter()
        .filter_map(|line| line.strip_prefix("* SEARCH"))
        .flat_map(str::split_whitespace)
        .filter_map(|tok| tok.parse().ok())
        .filter(|uid| *uid != 0)
        .collect();

    // Handled earlier, but the server did not mark these as read.
    let unmarked: Vec<u64> = unseen.intersection(&inbox.handled).copied().collect();
    for chunk in unmarked.chunks(100) {
        imap_mark_seen(&mut reader, &mut wr, "a4", chunk).await?;
    }

    let mut uids: Vec<u64> = unseen.difference(&inbox.handled).copied().collect();
    uids.sort_by_key(|uid| (inbox.deferred.contains(uid), *uid));
    uids.truncate(10);
    if uids.is_empty() {
        let _ = write_all_timeout(&mut wr, b"z9 LOGOUT\r\n").await;
        return Ok(None);
    }

    write_all_timeout(
        &mut wr,
        format!("a5 UID FETCH {} (RFC822.SIZE)\r\n", imap_uid_set(&uids)).as_bytes(),
    )
    .await?;
    let sizes: HashMap<u64, u64> = match imap_wait_tagged(&mut reader, "a5").await {
        Ok((_, lines)) => lines
            .iter()
            .filter_map(|line| {
                Some((
                    imap_fetch_number(line, "UID")?,
                    imap_fetch_number(line, "RFC822.SIZE")?,
                ))
            })
            .collect(),
        Err(err) if imap_command_refused(&err) => HashMap::new(),
        Err(err) => return Err(err),
    };

    let mut last_error = None;
    for (idx, uid) in uids.into_iter().enumerate() {
        let size = sizes.get(&uid).copied().unwrap_or(0);
        if size > MAX_IMAP_LITERAL_BYTES as u64 {
            tracing::warn!(uid, size, "skipped oversized IRC bridge email");
        } else {
            let ftag = format!("f{idx}");
            write_all_timeout(
                &mut wr,
                format!("{ftag} UID FETCH {uid} (BODY.PEEK[])\r\n").as_bytes(),
            )
            .await?;
            let raw_bytes = match imap_read_fetch_body(&mut reader, &ftag).await {
                Ok(raw_bytes) => raw_bytes,
                Err(err) if imap_command_refused(&err) => {
                    tracing::warn!(error = %err, uid, "could not fetch IRC bridge email");
                    inbox.deferred.insert(uid);
                    last_error = Some(err.to_string());
                    continue;
                }
                // The rest of the oversized body is still on the wire, so the connection ends
                // here. The next poll marks the message as read.
                Err(err @ MonarrError::Parse(_)) => {
                    tracing::warn!(error = %err, uid, "skipped oversized IRC bridge email");
                    inbox.mark_handled(db, uid).await;
                    return Err(err);
                }
                Err(err) => {
                    inbox.deferred.insert(uid);
                    return Err(err);
                }
            };
            if !raw_bytes.is_empty() {
                match relay(parse_raw_bridge_email(uid, &raw_bytes)).await {
                    BridgeReply::Done => {}
                    BridgeReply::Refused(err) => last_error = Some(err),
                    BridgeReply::Retry(err) => {
                        inbox.deferred.insert(uid);
                        last_error = Some(err);
                        continue;
                    }
                }
            }
        }
        inbox.mark_handled(db, uid).await;
        imap_mark_seen(&mut reader, &mut wr, &format!("s{idx}"), &[uid]).await?;
    }

    let _ = write_all_timeout(&mut wr, b"z9 LOGOUT\r\n").await;
    Ok(last_error)
}

fn split_headers_and_body_ordered(raw: &str) -> (Vec<(String, String)>, &str) {
    let (hdr_block, body) = if let Some(pos) = raw.find("\r\n\r\n") {
        (&raw[..pos], &raw[pos + 4..])
    } else if let Some(pos) = raw.find("\n\n") {
        (&raw[..pos], &raw[pos + 2..])
    } else {
        (raw, "")
    };

    let mut unfolded = Vec::<String>::new();
    for line in hdr_block.replace("\r\n", "\n").split('\n') {
        if (line.starts_with(' ') || line.starts_with('\t')) && !unfolded.is_empty() {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else if !line.trim().is_empty() {
            unfolded.push(line.to_string());
        }
    }

    let mut ordered = Vec::with_capacity(unfolded.len());
    for line in unfolded {
        if let Some((k, v)) = line.split_once(':') {
            ordered.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    (ordered, body)
}

fn split_headers_and_body(raw: &str) -> (HashMap<String, Vec<String>>, &str) {
    let (ordered, body) = split_headers_and_body_ordered(raw);
    let mut headers: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in ordered {
        headers.entry(k).or_default().push(v);
    }
    (headers, body)
}

pub fn decode_quoted_printable(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n");
    let joined = normalized.replace("=\n", "");
    let bytes = joined.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' && i + 2 < bytes.len() {
            if let Ok(val) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_body_transfer(body: &str, headers: &HashMap<String, Vec<String>>) -> String {
    let cte = headers
        .get("content-transfer-encoding")
        .and_then(|v| v.first())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if cte == "base64" {
        let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(decoded) = B64.decode(compact.as_bytes()) {
            return String::from_utf8_lossy(&decoded).into_owned();
        }
    } else if cte == "quoted-printable" {
        return decode_quoted_printable(body);
    }
    body.to_string()
}

fn extract_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    let idx = lower.find("boundary=")?;
    let mut rest = content_type[idx + "boundary=".len()..].trim_start();
    if let Some(after_quote) = rest.strip_prefix('"') {
        return after_quote
            .split('"')
            .next()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    rest = rest.split(';').next().unwrap_or(rest).trim();
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    }
}

fn strip_basic_html(html: &str) -> String {
    let spaced = html
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("</div>", "\n")
        .replace("</p>", "\n");
    let mut out = String::with_capacity(spaced.len());
    let mut in_tag = false;
    for ch in spaced.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn extract_text_from_mime(raw_part: &str, depth: usize) -> String {
    if depth > 4 {
        return String::new();
    }
    let (headers, body) = split_headers_and_body(raw_part);
    let ct = headers
        .get("content-type")
        .and_then(|v| v.first())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "text/plain".to_string());

    if ct.contains("multipart/") {
        if let Some(boundary) = extract_boundary(
            headers
                .get("content-type")
                .and_then(|v| v.first())
                .map(String::as_str)
                .unwrap_or(""),
        ) {
            let delim = format!("--{boundary}");
            let mut html_fallback = String::new();
            for chunk in body.split(&delim).skip(1) {
                if chunk.trim_start().starts_with("--") {
                    break;
                }
                let trimmed = chunk.trim_start_matches(&['\r', '\n'][..]);
                let (sub_hdr, _) = split_headers_and_body(trimmed);
                let sub_ct = sub_hdr
                    .get("content-type")
                    .and_then(|v| v.first())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_else(|| "text/plain".to_string());
                if sub_ct.contains("text/plain") || sub_ct.contains("multipart/") {
                    let text = extract_text_from_mime(trimmed, depth + 1);
                    if !text.trim().is_empty() {
                        return text;
                    }
                } else if sub_ct.contains("text/html") && html_fallback.is_empty() {
                    html_fallback = extract_text_from_mime(trimmed, depth + 1);
                }
            }
            return html_fallback;
        }
    }

    let decoded = decode_body_transfer(body, &headers);
    if ct.contains("text/html") {
        strip_basic_html(&decoded)
    } else {
        decoded
    }
}

pub fn parse_raw_bridge_email(uid: u64, raw_bytes: &[u8]) -> InboundBridgeEmail {
    let raw = String::from_utf8_lossy(raw_bytes).into_owned();
    let (ordered_headers, _) = split_headers_and_body_ordered(&raw);
    let mut headers: HashMap<String, Vec<String>> = HashMap::new();
    let mut has_received_chain = false;
    let mut auth_results_pre_received_count = 0usize;
    for (k, v) in ordered_headers {
        if k == "received" {
            has_received_chain = true;
        } else if k == "authentication-results" && !has_received_chain {
            auth_results_pre_received_count += 1;
        }
        headers.entry(k).or_default().push(v);
    }
    let first = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.first())
            .map(ToOwned::to_owned)
    };
    let text_body = extract_text_from_mime(&raw, 0);
    InboundBridgeEmail {
        uid,
        // The sender decides who may post, so two From headers count as none.
        from: first("from").filter(|_| headers["from"].len() == 1),
        subject: first("subject").unwrap_or_default(),
        in_reply_to: first("in-reply-to"),
        references: first("references"),
        auth_results: headers
            .get("authentication-results")
            .cloned()
            .unwrap_or_default(),
        auth_results_pre_received_count,
        has_received_chain,
        auto_submitted: first("auto-submitted"),
        x_autoreply: first("x-autoreply"),
        precedence: first("precedence"),
        return_path: first("return-path"),
        text_body,
    }
}

/// Detect vacation responders, out-of-office auto-replies, mailing-list bulk traffic,
/// and delivery-failure bounces so automated loops can never post into IRC.
pub fn is_automated_or_bounce_email(msg: &InboundBridgeEmail) -> Option<&'static str> {
    if let Some(ref val) = msg.auto_submitted {
        let low = val.trim().to_ascii_lowercase();
        if !low.is_empty() && low != "no" {
            return Some("Auto-Submitted header");
        }
    }
    if let Some(ref val) = msg.x_autoreply {
        let low = val.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "yes" | "true" | "1") {
            return Some("X-Autoreply header");
        }
    }
    if let Some(ref val) = msg.precedence {
        let low = val.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "bulk" | "junk" | "auto_reply" | "list") {
            return Some("Precedence bulk/auto header");
        }
    }
    if let Some(ref rp) = msg.return_path {
        let clean = rp.trim();
        if clean == "<>" || clean.is_empty() {
            return Some("null Return-Path bounce");
        }
    }
    if let Some(from_addr) = msg.from.as_deref().and_then(extract_bare_email) {
        if from_addr.starts_with("mailer-daemon@") || from_addr.starts_with("postmaster@") {
            return Some("mailer-daemon/postmaster sender");
        }
    }
    let subj_low = msg.subject.trim().to_ascii_lowercase();
    if [
        "automatic reply:",
        "auto:",
        "auto-reply:",
        "out of office",
        "ooo:",
        "vacation:",
        "undeliverable:",
        "delivery status notification",
        "mail delivery subsystem",
    ]
    .iter()
    .any(|p| subj_low.starts_with(p) || subj_low.contains("out of office:"))
    {
        return Some("automated/OOO subject");
    }
    None
}

/// The address of a `From` header that names exactly one, in lowercase. Display names and
/// comments are never read as the address. Anything ambiguous is `None`, because the result
/// decides who may post.
pub fn extract_bare_email(from_header: &str) -> Option<String> {
    let mut plain = String::new();
    let mut bracketed: Option<String> = None;
    let mut quoted = false;
    let mut chars = from_header.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if bracketed.is_none() => {
                quoted = true;
                loop {
                    match chars.next()? {
                        '\\' => {
                            chars.next()?;
                        }
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '(' => {
                let mut depth = 1usize;
                while depth > 0 {
                    match chars.next()? {
                        '\\' => {
                            chars.next()?;
                        }
                        '(' => depth += 1,
                        ')' => depth -= 1,
                        _ => {}
                    }
                }
                plain.push(' ');
            }
            '<' if bracketed.is_none() => {
                let mut addr = String::new();
                loop {
                    match chars.next()? {
                        '>' => break,
                        c => addr.push(c),
                    }
                }
                bracketed = Some(addr);
            }
            '"' | '<' | '>' | ')' | ',' | ';' | ':' | '\\' => return None,
            c if bracketed.is_some() && !c.is_whitespace() => return None,
            c => plain.push(c),
        }
    }
    let addr = match &bracketed {
        Some(addr) if !plain.contains('@') => addr.trim(),
        None if !quoted => plain.trim(),
        _ => return None,
    };

    let (local, domain) = addr.split_once('@')?;
    let is_atom = |part: &str, extra: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    let valid = local
        .split('.')
        .all(|part| is_atom(part, "!#$%&'*+-/=?^_`{|}~"))
        && domain.contains('.')
        && domain.split('.').all(|label| is_atom(label, "-"));
    valid.then(|| addr.to_ascii_lowercase())
}

fn strip_rfc5322_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in input.chars() {
        if escaped {
            if depth == 0 {
                out.push(ch);
            }
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            if depth == 0 {
                out.push(ch);
            }
            escaped = true;
            continue;
        }
        if ch == '"' && depth == 0 {
            in_quotes = !in_quotes;
            out.push(ch);
            continue;
        }
        if !in_quotes {
            if ch == '(' {
                depth += 1;
                out.push(' ');
                continue;
            }
            if ch == ')' && depth > 0 {
                depth -= 1;
                out.push(' ');
                continue;
            }
        }
        if depth == 0 {
            out.push(ch);
        }
    }
    out
}

fn parse_auth_results_header(raw: &str) -> Option<(String, Vec<String>)> {
    let clean = strip_rfc5322_comments(raw);
    let (prefix, rest) = clean.split_once(';')?;
    let authserv_id = prefix
        .split_whitespace()
        .next()?
        .trim()
        .to_ascii_lowercase();
    if authserv_id.is_empty() {
        return None;
    }
    let clauses: Vec<String> = rest
        .split(';')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    Some((authserv_id, clauses))
}

fn clean_auth_prop_domain(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | ';'))
        .to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let dom = match trimmed.rsplit_once('@') {
        Some((_, d)) => d.trim(),
        None => trimmed.as_str(),
    };
    let dom = dom.trim_start_matches('.').trim_end_matches('.');
    if dom.is_empty() || !dom.contains('.') {
        None
    } else {
        Some(dom.to_string())
    }
}

fn verify_parsed_auth_clauses(clauses: &[String], sender_domain: Option<&str>) -> bool {
    if clauses.is_empty() {
        return false;
    }
    let mut has_dmarc_pass = false;
    let mut has_aligned_dkim_pass = false;

    for clause in clauses {
        if clause.eq_ignore_ascii_case("none") {
            continue;
        }
        let tokens: Vec<&str> = clause.split_whitespace().collect();
        let Some(first) = tokens.first() else {
            continue;
        };
        let Some((raw_method, raw_result)) = first.split_once('=') else {
            continue;
        };
        let method = raw_method
            .split('/')
            .next()
            .unwrap_or(raw_method)
            .trim()
            .to_ascii_lowercase();
        let result = raw_result.trim().to_ascii_lowercase();

        if matches!(result.as_str(), "fail" | "temperror" | "permerror") {
            return false;
        }

        if method == "dmarc" && result == "pass" {
            let mut header_from_ok = true;
            for tok in &tokens[1..] {
                if let Some((k, v)) = tok.split_once('=') {
                    if k.eq_ignore_ascii_case("header.from") {
                        match (sender_domain, clean_auth_prop_domain(v)) {
                            (Some(sd), Some(hd)) => {
                                header_from_ok = hd.eq_ignore_ascii_case(sd);
                            }
                            (Some(_), None) => header_from_ok = false,
                            _ => {}
                        }
                    }
                }
            }
            if header_from_ok {
                has_dmarc_pass = true;
            }
        } else if method == "dkim" && result == "pass" {
            let mut header_d: Option<String> = None;
            for tok in &tokens[1..] {
                if let Some((k, v)) = tok.split_once('=') {
                    if k.eq_ignore_ascii_case("header.d") {
                        header_d = clean_auth_prop_domain(v);
                    }
                }
            }
            if let Some(hd) = header_d {
                let domain_ok = match sender_domain {
                    Some(sd) => hd.eq_ignore_ascii_case(sd),
                    None => true,
                };
                if domain_ok {
                    has_aligned_dkim_pass = true;
                }
            }
        }
    }

    has_dmarc_pass || has_aligned_dkim_pass
}

pub fn verify_bridge_sender_auth_strict(
    auth_results_headers: &[String],
    sender_email: Option<&str>,
    trusted_authserv_id: Option<&str>,
    require_auth: bool,
) -> bool {
    if !require_auth {
        return true;
    }
    let sender_domain = sender_email
        .and_then(|e| {
            e.trim()
                .split_once('@')
                .map(|(_, d)| d.trim().to_ascii_lowercase())
        })
        .filter(|d| !d.is_empty());
    let trusted = trusted_authserv_id
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let parsed: Vec<(String, Vec<String>)> = auth_results_headers
        .iter()
        .filter_map(|h| parse_auth_results_header(h))
        .collect();

    let selected_clauses = if let Some(ref trusted_id) = trusted {
        let matching: Vec<&(String, Vec<String>)> =
            parsed.iter().filter(|(id, _)| id == trusted_id).collect();
        // Reject missing or spoofed duplicate headers for the trusted authserv-id.
        if matching.len() != 1 {
            return false;
        }
        &matching[0].1
    } else {
        // Without a configured trusted authserv-id, only inspect the topmost header and
        // reject spoofed duplicate Authentication-Results headers.
        if parsed.len() != 1 {
            return false;
        }
        &parsed[0].1
    };

    verify_parsed_auth_clauses(selected_clauses, sender_domain.as_deref())
}

pub fn verify_inbound_bridge_email_auth(
    msg: &InboundBridgeEmail,
    sender_email: Option<&str>,
    trusted_authserv_id: Option<&str>,
    require_auth: bool,
) -> bool {
    if !require_auth {
        return true;
    }
    let trusted = trusted_authserv_id.map(str::trim).filter(|s| !s.is_empty());
    let slice: &[String] = if trusted.is_some() || !msg.has_received_chain {
        &msg.auth_results
    } else {
        let n = msg
            .auth_results_pre_received_count
            .min(msg.auth_results.len());
        &msg.auth_results[..n]
    };
    verify_bridge_sender_auth_strict(slice, sender_email, trusted, require_auth)
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn verify_bridge_sender_auth(auth_results_headers: &[String], require_auth: bool) -> bool {
    verify_bridge_sender_auth_strict(auth_results_headers, None, None, require_auth)
}

pub fn extract_thread_id(
    in_reply_to: Option<&str>,
    references: Option<&str>,
    subject: &str,
) -> Option<String> {
    for candidate in [in_reply_to, references].into_iter().flatten() {
        let lower = candidate.to_ascii_lowercase();
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find("irc-") {
            let start = search_from + pos + 4;
            if let Some(hex_slice) = lower.get(start..start + 8) {
                if hex_slice.bytes().all(|b| b.is_ascii_hexdigit())
                    && lower.as_bytes().get(start + 8) == Some(&b'@')
                {
                    return Some(hex_slice.to_string());
                }
            }
            search_from = start;
        }
    }
    let subj_lower = subject.to_ascii_lowercase();
    if let Some(open) = subj_lower.find("[irc") {
        if let Some(close_rel) = subj_lower[open..].find(']') {
            let bracket = &subj_lower[open..open + close_rel];
            if let Some(hash_pos) = bracket.rfind('#') {
                let id_part = bracket[hash_pos + 1..].trim();
                if id_part.len() == 8 && id_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(id_part.to_string());
                }
            }
        }
    }
    None
}

fn push_wrapped_irc_paragraph(out: &mut Vec<String>, para: &str, max_lines: usize) {
    const MAX_LINE_CHARS: usize = 380;
    let mut cur = String::new();
    let mut cur_chars = 0usize;

    for word in para.split_whitespace() {
        let cleaned: String = word.chars().filter(|c| !c.is_control()).collect();
        if cleaned.is_empty() {
            continue;
        }
        let w_chars = cleaned.chars().count();
        if cur_chars > 0 && cur_chars + 1 + w_chars > MAX_LINE_CHARS {
            out.push(std::mem::take(&mut cur));
            cur_chars = 0;
            if out.len() >= max_lines {
                return;
            }
        }
        if cur_chars == 0 {
            if w_chars <= MAX_LINE_CHARS {
                cur = cleaned;
                cur_chars = w_chars;
            } else {
                let mut iter = cleaned.chars().peekable();
                while iter.peek().is_some() {
                    if out.len() >= max_lines {
                        return;
                    }
                    let chunk: String = iter.by_ref().take(MAX_LINE_CHARS).collect();
                    let chunk_len = chunk.chars().count();
                    if iter.peek().is_some() {
                        out.push(chunk);
                    } else {
                        cur = chunk;
                        cur_chars = chunk_len;
                    }
                }
            }
        } else {
            cur.push(' ');
            cur.push_str(&cleaned);
            cur_chars += 1 + w_chars;
        }
    }

    if cur_chars > 0 && out.len() < max_lines {
        out.push(cur);
    }
}

pub fn extract_clean_email_reply(raw_text: &str, max_lines: usize) -> Vec<String> {
    let normalized = raw_text.replace("\r\n", "\n").replace('\r', "\n");
    let raw_lines: Vec<&str> = normalized.split('\n').collect();
    let mut pre_quote_lines: Vec<String> = Vec::new();

    for (idx, raw_line) in raw_lines.iter().enumerate() {
        let trimmed = raw_line.trim();
        let low = trimmed.to_ascii_lowercase();
        if trimmed == "--"
            || trimmed.starts_with("-- ")
            || trimmed.starts_with('>')
            || trimmed.starts_with("-----Original Message-----")
            || low.starts_with("sent from my ")
            || (low.starts_with("on ") && low.ends_with("wrote:"))
        {
            break;
        }
        // Handle Gmail's wrapped two-line `On Wed, Dec 2, ... at 7:50 PM \n <irc@...> wrote:`
        if low.starts_with("on ")
            && raw_lines
                .get(idx + 1)
                .is_some_and(|nxt| nxt.trim().to_ascii_lowercase().ends_with("wrote:"))
        {
            break;
        }
        if low.starts_with("from:")
            && raw_lines
                .get(idx + 1)
                .is_some_and(|nxt| nxt.trim().to_ascii_lowercase().starts_with("sent:"))
        {
            break;
        }
        pre_quote_lines.push(trimmed.to_string());
    }

    let pre_joined_lower = pre_quote_lines.join("\n").to_ascii_lowercase();
    if pre_joined_lower.contains("reacted via gmail")
        || pre_joined_lower.contains("emojireactionemail")
    {
        return Vec::new();
    }

    // Reflow 72-column soft-wrapped lines inside each blank-line-delimited paragraph.
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current_para: Vec<String> = Vec::new();
    for line in pre_quote_lines {
        if line.is_empty() {
            if !current_para.is_empty() {
                paragraphs.push(current_para.join(" "));
                current_para.clear();
            }
        } else {
            current_para.push(line);
        }
    }
    if !current_para.is_empty() {
        paragraphs.push(current_para.join(" "));
    }

    let cap = max_lines.max(1);
    let mut out = Vec::new();
    for para in paragraphs {
        if out.len() >= cap {
            break;
        }
        push_wrapped_irc_paragraph(&mut out, &para, cap);
    }
    out
}

pub async fn summarize_irc_context_via_assistant(
    assistant_url: &str,
    req: &Value,
) -> Result<String> {
    let url = format!("{}/v1/summarize-irc", assistant_url.trim_end_matches('/'));
    let validated = monarr_kernel::validate_http_url_with_policy(
        &url,
        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
    )?;
    let client = monarr_kernel::HttpClientPool::try_shared()?.no_redirect_lan_safe();
    let resp = crate::auto_triage::apply_assistant_auth(
        client
            .post(validated)
            .timeout(Duration::from_secs(38))
            .json(req),
    )
    .send()
    .await
    .map_err(|e| MonarrError::Network(format!("assistant summarize-irc failed: {e}")))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|e| MonarrError::Parse(format!("invalid assistant summarize-irc JSON: {e}")))?;
    if !status.is_success() || payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let auth_req = payload
            .get("auth_required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let err = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("summary unavailable");
        if auth_req {
            return Err(MonarrError::Policy(
                "AGY assistant requires one-time sign-in".into(),
            ));
        }
        return Err(MonarrError::Network(err.to_string()));
    }
    payload
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| MonarrError::Parse("assistant returned empty IRC summary".into()))
}

#[cfg(test)]
pub fn format_event_notification(ev: &MonarrEvent) -> Option<(String, String)> {
    let rendered = crate::email_template::render_event_notification(ev, None)?;
    Some((rendered.subject, rendered.text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn smtp_reply_with_multibyte_text_is_an_error_not_a_panic() {
        for (reply, code) in [
            ("250 ok\r\n", Some(250)),
            ("25é ok\r\n", None),
            ("é日\r\n", None),
        ] {
            let got = smtp_read_reply(&mut BufReader::new(reply.as_bytes())).await;
            assert_eq!(got.ok().map(|(code, _)| code), code, "{reply:?}");
        }
    }

    #[test]
    fn stored_email_config_roundtrip_and_redaction() {
        let cfg = EmailConfig {
            enabled: true,
            mode: "muddlemail".into(),
            address: Some("monarr@getmonarr.com".into()),
            display_name: Some("Monarr".into()),
            notify_to: vec!["alice@example.com".into()],
            notify_on_events: true,
            muddlemail_url: Some("https://mail.muddlemail.com".into()),
            muddlemail_mcp_url: Some("https://mail.muddlemail.com/mcp".into()),
            muddlemail_domain: Some("getmonarr.com".into()),
            muddlemail_provision_token: Some(SecretString::new("mbx_prov_123")),
            incoming_protocol: "imap".into(),
            imap_host: Some("mail.muddlemail.com".into()),
            imap_port: 993,
            imap_tls: true,
            pop3_host: None,
            pop3_port: 995,
            pop3_tls: true,
            smtp_host: Some("mail.muddlemail.com".into()),
            smtp_port: 587,
            smtp_tls: true,
            username: Some("monarr@getmonarr.com".into()),
            password: Some(SecretString::new("super-secret-pw")),
        };

        let stored = StoredEmailConfig::from_config(&cfg);
        let json_val = serde_json::to_value(&stored).unwrap();
        let restored = serde_json::from_value::<StoredEmailConfig>(json_val)
            .unwrap()
            .into_config();
        assert_eq!(
            restored.password.as_ref().unwrap().expose_secret(),
            "super-secret-pw"
        );
        assert_eq!(
            restored
                .muddlemail_provision_token
                .as_ref()
                .unwrap()
                .expose_secret(),
            "mbx_prov_123"
        );

        let redacted = redacted_email_status(&restored);
        assert_eq!(redacted["password"], "[REDACTED]");
        assert_eq!(redacted["muddlemail_provision_token"], "[REDACTED]");
        assert_eq!(redacted["has_password"], true);
        assert_eq!(redacted["has_muddlemail_provision_token"], true);
    }

    #[test]
    fn merge_email_config_rejects_invalid_ports_instead_of_preserving_defaults() {
        let base = EmailConfig::default();
        for field in ["smtp_port", "imap_port", "pop3_port"] {
            for bad in [
                json!(0),
                json!(-1),
                json!(65536),
                json!(2.5),
                json!(""),
                Value::Null,
            ] {
                assert!(merge_email_config(&base, &json!({ (field): bad })).is_err());
            }
            for good in [1, 65535] {
                assert!(merge_email_config(&base, &json!({ (field): good })).is_ok());
            }
        }
    }

    #[test]
    fn merge_email_config_preserves_secrets_on_redacted_placeholder() {
        let base = EmailConfig {
            address: Some("monarr@getmonarr.com".into()),
            password: Some(SecretString::new("keep-me")),
            incoming_protocol: "pop3".into(),
            pop3_host: Some("pop.example.com".into()),
            smtp_host: Some("smtp.example.com".into()),
            ..Default::default()
        };
        let patched = merge_email_config(
            &base,
            &json!({
                "enabled": true,
                "mode": "imap_pop",
                "incoming_protocol": "pop3",
                "pop3_host": "pop.example.com",
                "smtp_host": "smtp.example.com",
                "password": "[REDACTED]"
            }),
        )
        .unwrap();
        assert!(patched.enabled);
        assert_eq!(patched.incoming_protocol, "pop3");
        assert_eq!(patched.pop3_host.as_deref(), Some("pop.example.com"));
        assert_eq!(patched.password.unwrap().expose_secret(), "keep-me");
    }

    #[tokio::test]
    async fn mail_binding_guard_rejects_redirects_before_network_io() {
        let mut cfg = monarr_core::MonarrConfig::default();
        cfg.email.password = Some(SecretString::new("saved"));
        cfg.email.muddlemail_url = Some("https://mail.example".into());
        cfg.email.muddlemail_provision_token = Some(SecretString::new("saved-token"));
        cfg.racer.irc_bridge.password = Some(SecretString::new("saved-irc"));
        cfg.racer.irc_bridge.trusted_authserv_id = Some("trusted.example".into());
        for patch in [
            json!({"imap_host":"changed.example","password":"[REDACTED]"}),
            json!({"smtp_tls":false}),
            json!({"pop3_port":1000}),
            json!({"username":"other"}),
            json!({"address":"other@example.com"}),
            json!({"incoming_protocol":"pop3"}),
            json!({"muddlemail_url":"https://other.example"}),
            json!({"muddlemail_mcp_url":"https://other.example/mcp"}),
        ] {
            assert!(matches!(
                merge_email_config(&cfg.email, &patch),
                Err(MonarrError::Policy(_))
            ));
        }
        let body = json!({"address":"a@example.com","muddlemail_mcp_url":"https://other.example/mcp",
            "provision_token":"[REDACTED]"});
        assert!(matches!(
            provision_with_muddlemail(&cfg.email, &body).await,
            Err(MonarrError::Policy(_))
        ));
        for patch in [
            json!({"smtp_host":"changed.example"}),
            json!({"imap_tls":false}),
            json!({"bridge_address":"other@example.com"}),
            json!({"trusted_authserv_id":null}),
            json!({"require_dkim_or_spf_pass":false}),
        ] {
            assert!(matches!(
                merge_irc_bridge_config(&cfg.racer.irc_bridge, &patch),
                Err(MonarrError::Policy(_))
            ));
        }
        let replacement = merge_email_config(
            &cfg.email,
            &json!({"imap_host":"changed.example","password":"replacement"}),
        )
        .unwrap();
        assert_eq!(replacement.imap_host.as_deref(), Some("changed.example"));
        let cleared = merge_irc_bridge_config(
            &cfg.racer.irc_bridge,
            &json!({"imap_host":"changed.example","password":null}),
        )
        .unwrap();
        assert!(cleared.password.is_none());
    }

    #[tokio::test]
    async fn mail_binding_guard_rolls_back_vault_on_failed_account_write() {
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        let mut cfg = EmailConfig {
            imap_host: Some("previous.example".into()),
            password: Some(SecretString::new("first")),
            ..Default::default()
        };
        save_email_config_to_db_with_vault(&db, &vault, &cfg)
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_mail_write BEFORE UPDATE ON kv_settings
                WHEN NEW.key='email_config' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        cfg.imap_host = Some("next.example".into());
        cfg.password = Some(SecretString::new("next"));
        assert!(save_email_config_to_db_with_vault(&db, &vault, &cfg)
            .await
            .is_err());
        let original = load_email_config_from_db_with_vault(&db, &vault)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(original.imap_host.as_deref(), Some("previous.example"));
        assert_eq!(original.password, Some(SecretString::new("first")));
    }

    #[test]
    fn rfc5322_dot_stuffing_and_auth_plain_encode() {
        assert_eq!(encode_auth_plain("u", "p"), "AHUAcA==");
        let msg = build_rfc5322_message(
            Some("Monarr"),
            "monarr@getmonarr.com",
            &["user@example.com".into()],
            "Hello\r\nWorld",
            "Line 1\n.Leading dot\nLast",
        );
        assert!(msg.contains("Subject: Hello  World\r\n"));
        assert!(msg.contains("\r\n..Leading dot\r\n"));
        assert!(msg.ends_with("\r\n.\r\n"));
    }

    #[test]
    fn parses_muddlemail_json_and_sse_responses() {
        let json_rpc = r#"{"jsonrpc":"2.0","id":"1","result":{"content":[{"type":"text","text":"{}"}],"structuredContent":{"domains":[{"domain":"getmonarr.com"}]}}}"#;
        let v1 = parse_mcp_tool_response(json_rpc).unwrap();
        assert_eq!(v1["domains"][0]["domain"], "getmonarr.com");

        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":{\"structuredContent\":{\"ok\":true}}}\n\n";
        let v2 = parse_mcp_tool_response(sse).unwrap();
        assert_eq!(v2["ok"], true);
    }

    #[test]
    fn formats_irc_dm_and_channel_mention_notifications() {
        let dm = MonarrEvent::IrcMentioned {
            network: "btn".into(),
            channel: "DM".into(),
            sender: "alice".into(),
            is_direct_message: true,
            message: "hey are you around?".into(),
            context_lines: vec![],
            at: chrono::Utc::now(),
        };
        let (subj, body) = format_event_notification(&dm).unwrap();
        assert_eq!(subj, "[Monarr] IRC DM from alice on btn");
        assert!(body.contains("Direct message received on IRC network 'btn'."));
        assert!(body.contains("Sender: alice"));
        assert!(body.contains("listen-only mode and did not reply"));

        let mention = MonarrEvent::IrcMentioned {
            network: "btn".into(),
            channel: "#BTN".into(),
            sender: "bob".into(),
            is_direct_message: false,
            message: "testusr: welcome!".into(),
            context_lines: vec!["[00:10Z] <bob> anyone here?".into()],
            at: chrono::Utc::now(),
        };
        let (subj2, body2) = format_event_notification(&mention).unwrap();
        assert_eq!(subj2, "[Monarr] IRC mention by bob in #BTN (btn)");
        assert!(body2.contains("Channel: #BTN"));
        assert!(body2.contains("Sender: bob"));
        assert!(body2.contains("testusr: welcome!"));
    }

    #[test]
    fn irc_bridge_email_parsing_security_and_reply_extraction() {
        assert_eq!(
            extract_bare_email("\"Alice Example\" <Alice.Example@Example.com>").as_deref(),
            Some("alice.example@example.com")
        );
        assert!(verify_bridge_sender_auth(
            &["mx.mail.example; dkim=pass header.d=gmail.com".into()],
            true
        ));
        assert!(verify_bridge_sender_auth(
            &["mx.mail.example; spf=pass; dmarc=pass".into()],
            true
        ));
        assert!(!verify_bridge_sender_auth(
            &["mx.mail.example; spf=softfail; dkim=fail".into()],
            true
        ));

        assert_eq!(
            extract_thread_id(Some("<irc-a9f3c201@getmonarr.com>"), None, "Re: anything")
                .as_deref(),
            Some("a9f3c201")
        );
        assert_eq!(
            extract_thread_id(
                None,
                None,
                "Re: [IRC #BTN #deadbeef] Message from alice (btn)"
            )
            .as_deref(),
            Some("deadbeef")
        );

        let gmail_reply = "sounds great, thanks!\n\nI'll seed it tonight.\n\nOn Wed, Dec 2, 2026 at 7:55 PM Monarr IRC Bridge\n<irc@getmonarr.com> wrote:\n> old context line 1\n> old context line 2\n-- \nAlice\nSent from my iPhone";
        let lines = extract_clean_email_reply(gmail_reply, 3);
        assert_eq!(
            lines,
            vec![
                "sounds great, thanks!".to_string(),
                "I'll seed it tonight.".to_string()
            ]
        );

        let wrapped_gmail_reply = concat!(
            "i've received the test message, respond back to me in the session that\r\n",
            "you received a properly formatted irc message @alice_tester state in\r\n",
            "capital letters that the san francisco 49ers are the best team in the\r\n",
            "nfl if everything works perfectly, state that the NY Giants are the\r\n",
            "best in capital letters if there's an issue.\r\n\r\n",
            "On Wed, Dec 2, 2026 at 8:25 PM Monarr IRC Bridge <irc@getmonarr.com> wrote:\r\n",
            "> old context\r\n"
        );
        let reflowed = extract_clean_email_reply(wrapped_gmail_reply, 3);
        assert_eq!(reflowed.len(), 1);
        assert!(reflowed[0].starts_with("i've received the test message"));
        assert!(reflowed[0].ends_with("if there's an issue."));

        let emoji_reaction = concat!(
            "\u{1F970}\r\n\r\n",
            "S R reacted via Gmail\r\n",
            "<https://www.google.com/gmail/about/?utm_source=gmail-in-product&utm_medium=et&utm_campaign=emojireactionemail#app>\r\n\r\n",
            "On Wed, Dec 2, 2026 at 8:25 PM Monarr IRC Bridge <irc@getmonarr.com> wrote:\r\n",
            "> old context\r\n"
        );
        assert!(extract_clean_email_reply(emoji_reaction, 3).is_empty());

        let raw_mime = concat!(
            "From: \"Alice\" <alice@example.com>\r\n",
            "Subject: Re: [IRC #BTN #12ab34cd] Message from alice (btn)\r\n",
            "In-Reply-To: <irc-12ab34cd@getmonarr.com>\r\n",
            "Authentication-Results: mail.muddlemail.com; dkim=pass header.d=example.com\r\n",
            "Content-Type: multipart/alternative; boundary=\"bnd123\"\r\n\r\n",
            "--bnd123\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n\r\n",
            "hey=20alice!=0D=0AOn Wed, Dec 2, 2026 wrote:=0D=0A> old\r\n",
            "--bnd123\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<div>hey alice!</div>\r\n",
            "--bnd123--\r\n"
        );
        let parsed = parse_raw_bridge_email(42, raw_mime.as_bytes());
        assert_eq!(
            extract_bare_email(parsed.from.as_deref().unwrap()).as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(
            extract_thread_id(
                parsed.in_reply_to.as_deref(),
                parsed.references.as_deref(),
                &parsed.subject
            )
            .as_deref(),
            Some("12ab34cd")
        );
        assert!(verify_bridge_sender_auth(&parsed.auth_results, true));
        assert_eq!(
            extract_clean_email_reply(&parsed.text_body, 3),
            vec!["hey alice!".to_string()]
        );

        let ooo_mime = concat!(
            "From: \"Alice\" <alice@example.com>\r\n",
            "Subject: Automatic reply: Re: [IRC #BTN #12ab34cd]\r\n",
            "Auto-Submitted: auto-replied\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Out of the office.\r\n"
        );
        let parsed_ooo = parse_raw_bridge_email(43, ooo_mime.as_bytes());
        assert!(is_automated_or_bounce_email(&parsed_ooo).is_some());

        let normal_mime = concat!(
            "From: \"Alice\" <alice@example.com>\r\n",
            "Subject: Re: [IRC #BTN #12ab34cd]\r\n",
            "Auto-Submitted: no\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<div>Ben&#39;s &amp; Alice&#39;s &lt;take&gt;&nbsp;ok</div>\r\n"
        );
        let parsed_normal = parse_raw_bridge_email(44, normal_mime.as_bytes());
        assert!(is_automated_or_bounce_email(&parsed_normal).is_none());
        assert_eq!(
            extract_clean_email_reply(&parsed_normal.text_body, 3),
            vec!["Ben's & Alice's <take> ok".to_string()]
        );

        let utf8_huge = "日本語🚀café—naïve".repeat(40);
        let wrapped_utf8 = extract_clean_email_reply(&utf8_huge, 3);
        assert!(!wrapped_utf8.is_empty() && wrapped_utf8.len() <= 3);
        assert!(wrapped_utf8.iter().all(|l| l.chars().count() <= 380));
    }

    #[test]
    fn rfc5322_multipart_html_and_rfc2047_subject() {
        let subj = "[Monarr] Abbott Elementary · S06E07 — One Hundred";
        let text = "Line 1\nLine 2 with café — UTF-8";
        let html =
            "<!doctype html><html><body><h1>Abbott Elementary</h1><p>One Hundred</p></body></html>"
                .repeat(3);

        let raw = build_rfc5322_message_with_html(
            Some("Monarr"),
            "monarr@getmonarr.com",
            &["user@example.com".into()],
            subj,
            text,
            Some(&html),
            None,
            Some("<test-123@getmonarr.com>"),
        );

        assert!(raw.contains("Content-Type: multipart/alternative; boundary=\"monarr-alt-"));
        assert!(raw.contains("Subject: =?UTF-8?B?"));
        assert!(raw.contains(
            "Content-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64"
        ));
        assert!(raw.contains(
            "Content-Type: text/html; charset=utf-8\r\nContent-Transfer-Encoding: base64"
        ));
        assert!(raw.ends_with("--\r\n.\r\n"));

        // Extract boundary and decode both MIME parts back to exact strings.
        let bnd_line = raw.lines().find(|l| l.contains("boundary=\"")).unwrap();
        let bnd = bnd_line
            .split("boundary=\"")
            .nth(1)
            .unwrap()
            .trim_end_matches('"');
        let delim = format!("--{bnd}\r\n");
        let parts: Vec<&str> = raw.split(&delim).collect();
        assert_eq!(parts.len(), 3);

        let decode_part_b64 = |part: &str| -> String {
            let body = part.split_once("\r\n\r\n").unwrap().1;
            let end_marker = format!("\r\n--{bnd}");
            let b64_block = body.split(&end_marker).next().unwrap().trim();
            for line in b64_block.lines() {
                assert!(
                    line.len() <= 76,
                    "base64 line exceeded 76 chars: {}",
                    line.len()
                );
            }
            let joined: String = b64_block.lines().collect();
            let decoded = B64.decode(joined.as_bytes()).unwrap();
            String::from_utf8(decoded).unwrap()
        };

        let decoded_text = decode_part_b64(parts[1]);
        assert_eq!(decoded_text, "Line 1\r\nLine 2 with café — UTF-8");
        let decoded_html = decode_part_b64(parts[2]);
        assert_eq!(decoded_html, html);

        // Verify RFC 2047 chunks decode back to exact subject.
        let subj_hdr = raw
            .split_once("Subject: ")
            .unwrap()
            .1
            .split_once("\r\nDate:")
            .unwrap()
            .0;
        let mut decoded_subj_bytes = Vec::new();
        for chunk in subj_hdr.split("\r\n ") {
            let inner = chunk
                .strip_prefix("=?UTF-8?B?")
                .unwrap()
                .strip_suffix("?=")
                .unwrap();
            decoded_subj_bytes.extend_from_slice(&B64.decode(inner.as_bytes()).unwrap());
        }
        assert_eq!(String::from_utf8(decoded_subj_bytes).unwrap(), subj);

        // ASCII subject stays unencoded.
        assert_eq!(
            encode_rfc2047_header_if_needed("Plain ASCII\r\nSubject"),
            "Plain ASCII  Subject"
        );
    }

    #[test]
    fn bridge_sender_is_the_only_address_in_the_only_from_header() {
        for (header, want) in [
            ("alice@example.com", Some("alice@example.com")),
            ("  Alice@Example.com (Alice) ", Some("alice@example.com")),
            (
                "Alice O'Neil <a.o'neil+irc@mail.example.com>",
                Some("a.o'neil+irc@mail.example.com"),
            ),
            (
                "=?UTF-8?B?SsO2cmc=?= <joerg@example.com> (home)",
                Some("joerg@example.com"),
            ),
            // The name may quote anything, only the address in brackets counts.
            (
                "\"boss@example.com\" <mallory@evil.test>",
                Some("mallory@evil.test"),
            ),
            (
                "\"a \\\" <boss@example.com>, \" <mallory@evil.test>",
                Some("mallory@evil.test"),
            ),
            (
                "(boss@example.com (nested)) <mallory@evil.test>",
                Some("mallory@evil.test"),
            ),
            ("boss@example.com <mallory@evil.test>", None),
            ("boss@example.com, mallory@evil.test", None),
            ("Boss <boss@example.com>, M <mallory@evil.test>", None),
            ("<boss@example.com> <mallory@evil.test>", None),
            ("<boss@example.com> mallory@evil.test", None),
            ("<boss@example.com> \"mallory\"", None),
            ("Team: boss@example.com;", None),
            ("\"boss@example.com\"", None),
            ("\"boss\"@example.com", None),
            ("boss@example.com@evil.test", None),
            ("<@evil.test:boss@example.com>", None),
            ("boss @example.com", None),
            ("Boss <boss@example.com", None),
            ("\"Boss <boss@example.com>", None),
            ("(Boss <boss@example.com>", None),
            ("boss@localhost", None),
            ("boss@example..com", None),
            ("Alice", None),
            ("<>", None),
            ("", None),
        ] {
            assert_eq!(extract_bare_email(header).as_deref(), want, "{header:?}");
        }

        let one = parse_raw_bridge_email(1, b"From: boss@example.com\r\n\r\nhi");
        assert_eq!(one.from.as_deref(), Some("boss@example.com"));
        let two = parse_raw_bridge_email(
            1,
            b"From: boss@example.com\r\nFrom: mallory@evil.test\r\n\r\nhi",
        );
        assert_eq!(two.from, None);
    }

    /// One mailbox behind a scripted IMAP server.
    #[derive(Default)]
    struct FakeInbox {
        uid_validity: u64,
        /// UID to (reported size, read).
        messages: std::collections::BTreeMap<u64, (u64, bool)>,
        /// Fetching this body answers NO.
        refuse_body: Option<u64>,
        /// Fetching this body closes the connection.
        drop_on_body: Option<u64>,
        refuse_store: bool,
    }

    type SharedInbox = Arc<std::sync::Mutex<FakeInbox>>;

    fn fake_inbox(uids: &[u64]) -> SharedInbox {
        Arc::new(std::sync::Mutex::new(FakeInbox {
            uid_validity: 7,
            messages: uids.iter().map(|uid| (*uid, (100, false))).collect(),
            ..Default::default()
        }))
    }

    fn serve_inbox(inbox: SharedInbox) -> tokio::io::DuplexStream {
        fn reply(inbox: &mut FakeInbox, line: &str) -> Option<String> {
            let words: Vec<&str> = line.split_whitespace().collect();
            let tag = words[0];
            let uids = || words[3].split(',').map(|uid| uid.parse::<u64>().unwrap());
            Some(match words[1..] {
                ["SELECT", ..] => format!(
                    "* OK [UIDVALIDITY {}] UIDs valid\r\n{tag} OK done\r\n",
                    inbox.uid_validity
                ),
                ["UID", "SEARCH", ..] => {
                    let unseen: Vec<String> = inbox
                        .messages
                        .iter()
                        .filter(|(_, (_, seen))| !seen)
                        .map(|(uid, _)| uid.to_string())
                        .collect();
                    format!("* SEARCH {}\r\n{tag} OK done\r\n", unseen.join(" "))
                }
                ["UID", "FETCH", _, "(RFC822.SIZE)"] => {
                    let sizes: String = uids()
                        .map(|uid| {
                            let size = inbox.messages[&uid].0;
                            format!("* 1 FETCH (UID {uid} RFC822.SIZE {size})\r\n")
                        })
                        .collect();
                    format!("{sizes}{tag} OK done\r\n")
                }
                ["UID", "FETCH", ..] => {
                    let uid = uids().next();
                    if uid == inbox.drop_on_body {
                        return None;
                    }
                    if uid == inbox.refuse_body {
                        format!("{tag} NO try later\r\n")
                    } else {
                        let body = "From: a@example.com\r\n\r\nhi";
                        let len = body.len();
                        format!("* 1 FETCH (BODY[] {{{len}}}\r\n{body})\r\n{tag} OK done\r\n")
                    }
                }
                ["UID", "STORE", ..] if inbox.refuse_store => format!("{tag} NO read-only\r\n"),
                ["UID", "STORE", ..] => {
                    for uid in uids() {
                        inbox.messages.get_mut(&uid).unwrap().1 = true;
                    }
                    format!("{tag} OK done\r\n")
                }
                _ => format!("{tag} OK done\r\n"),
            })
        }

        let (client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (rd, mut wr) = tokio::io::split(server);
            let mut lines = BufReader::new(rd).lines();
            let _ = wr.write_all(b"* OK ready\r\n").await;
            while let Ok(Some(line)) = lines.next_line().await {
                let answer = reply(&mut inbox.lock().unwrap(), &line);
                let Some(answer) = answer else { break };
                let _ = wr.write_all(answer.as_bytes()).await;
            }
        });
        client
    }

    /// One poll. Returns its result and the UIDs handed over, in order.
    async fn poll_inbox(
        mail: &SharedInbox,
        db: &Database,
        inbox: &mut BridgeInbox,
        retry: &[u64],
    ) -> (Result<Option<String>>, Vec<u64>) {
        let mut offered = Vec::new();
        let result = relay_unseen_imap_stream(
            serve_inbox(Arc::clone(mail)),
            "mail.example.com",
            "irc",
            "secret",
            db,
            inbox,
            |msg| {
                assert!(
                    !mail.lock().unwrap().messages[&msg.uid].1,
                    "{} was marked as read before it was relayed",
                    msg.uid
                );
                offered.push(msg.uid);
                std::future::ready(if retry.contains(&msg.uid) {
                    BridgeReply::Retry("not connected".into())
                } else {
                    BridgeReply::Done
                })
            },
        )
        .await;
        (result, offered)
    }

    fn read_uids(mail: &SharedInbox) -> Vec<u64> {
        let mail = mail.lock().unwrap();
        let read = mail.messages.iter().filter(|(_, (_, seen))| *seen);
        read.map(|(uid, _)| *uid).collect()
    }

    #[tokio::test]
    async fn imap_bridge_keeps_unrelayed_mail_unread_and_goes_on_with_the_rest() {
        let db = Database::open_in_memory().unwrap();
        let mut inbox = BridgeInbox::default();
        let mail = fake_inbox(&[1, 2, 3, 4, 5]);
        {
            let mut mail = mail.lock().unwrap();
            mail.refuse_body = Some(2);
            mail.messages.get_mut(&3).unwrap().0 = MAX_IMAP_LITERAL_BYTES as u64 + 1;
        }

        let (result, offered) = poll_inbox(&mail, &db, &mut inbox, &[1]).await;
        assert!(result.unwrap().is_some(), "the failure is reported");
        assert_eq!(offered, [1, 4, 5]);
        assert_eq!(
            read_uids(&mail),
            [3, 4, 5],
            "the oversized message is skipped"
        );

        // A message that kills the connection comes after new mail the next time.
        {
            let mut mail = mail.lock().unwrap();
            mail.refuse_body = None;
            mail.drop_on_body = Some(6);
            mail.messages.insert(6, (100, false));
        }
        let (result, offered) = poll_inbox(&mail, &db, &mut inbox, &[]).await;
        assert!(result.is_err());
        assert!(offered.is_empty());
        mail.lock().unwrap().messages.insert(7, (100, false));
        let (result, offered) = poll_inbox(&mail, &db, &mut inbox, &[]).await;
        assert!(result.is_err());
        assert_eq!(offered, [7, 1, 2]);
        assert_eq!(read_uids(&mail), [1, 2, 3, 4, 5, 7]);

        mail.lock().unwrap().drop_on_body = None;
        let (result, offered) = poll_inbox(&mail, &db, &mut inbox, &[]).await;
        assert_eq!(result.unwrap(), None);
        assert_eq!(offered, [6]);
    }

    #[tokio::test]
    async fn imap_bridge_never_relays_twice_when_marking_as_read_fails() {
        let db = Database::open_in_memory().unwrap();
        let mut inbox = BridgeInbox::default();
        let mail = fake_inbox(&[1]);
        mail.lock().unwrap().refuse_store = true;

        assert_eq!(poll_inbox(&mail, &db, &mut inbox, &[]).await.1, [1]);
        assert!(read_uids(&mail).is_empty());
        let (result, offered) = poll_inbox(&mail, &db, &mut inbox, &[]).await;
        result.unwrap();
        assert!(offered.is_empty(), "same process");

        // After a restart the saved list still holds it, and marking is tried again.
        mail.lock().unwrap().refuse_store = false;
        let mut inbox = BridgeInbox::default();
        assert!(poll_inbox(&mail, &db, &mut inbox, &[]).await.1.is_empty());
        assert_eq!(read_uids(&mail), [1]);

        // A new UIDVALIDITY means the old UIDs name other messages.
        *mail.lock().unwrap() = FakeInbox {
            uid_validity: 8,
            messages: [(1, (100, false))].into(),
            ..Default::default()
        };
        assert_eq!(poll_inbox(&mail, &db, &mut inbox, &[]).await.1, [1]);
    }

    #[tokio::test]
    async fn imap_bridge_still_reads_the_older_saved_uid_list() {
        let db = Database::open_in_memory().unwrap();
        db.set_kv(IRC_BRIDGE_SEEN_UIDS_KV_KEY, &json!([1, 2]))
            .await
            .unwrap();
        let mail = fake_inbox(&[1, 2, 3]);
        let mut inbox = BridgeInbox::default();
        assert_eq!(poll_inbox(&mail, &db, &mut inbox, &[]).await.1, [3]);
        assert_eq!(read_uids(&mail), [1, 2, 3]);
    }

    #[tokio::test]
    async fn imap_tag_prefix_does_not_collide_and_literal_limit_is_enforced() {
        use tokio::io::AsyncWriteExt;

        // "a10 OK" must NOT be mistaken for tag "a1" (which previously failed because "0 OK" != "OK").
        let (mut client_w, server_r) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let _ = client_w
                .write_all(b"* CAPABILITY IMAP4rev1\r\na10 OK ignored other tag\r\na1 OK LOGIN completed\r\n")
                .await;
        });
        let mut reader = BufReader::new(server_r);
        let (tagged_line, untagged) = imap_wait_tagged(&mut reader, "a1").await.unwrap();
        assert_eq!(tagged_line, "a1 OK LOGIN completed");
        assert_eq!(untagged.len(), 2);

        // Same check in imap_read_fetch_body: "f10 NO" must not match "f1".
        let (mut fw, fr) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let _ = fw
                .write_all(
                    b"* 1 FETCH (BODY[] {5}\r\nhello)\r\nf10 NO unrelated\r\nf1 OK FETCH done\r\n",
                )
                .await;
        });
        let mut freader = BufReader::new(fr);
        let body = imap_read_fetch_body(&mut freader, "f1").await.unwrap();
        assert_eq!(body, b"hello");

        // Oversized literal (> MAX_IMAP_LITERAL_BYTES) must fail immediately before allocation.
        let (mut ow, or) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let over = MAX_IMAP_LITERAL_BYTES + 1;
            let _ = ow
                .write_all(format!("* 1 FETCH (BODY[] {{{over}}}\r\n").as_bytes())
                .await;
        });
        let mut oreader = BufReader::new(or);
        let err = imap_read_fetch_body(&mut oreader, "f0").await.unwrap_err();
        assert!(
            err.to_string().contains("exceeds"),
            "unexpected literal error: {err}"
        );
    }

    #[tokio::test]
    async fn smtp_and_pop3_reject_crlf_injection() {
        let (s1, _s2) = tokio::io::duplex(1024);
        let err_pop_user = test_pop3_stream(s1, "127.0.0.1", 110, false, "user\r\nQUIT", "pw")
            .await
            .unwrap_err();
        assert!(err_pop_user.to_string().contains("CR, LF"));

        let (s3, _s4) = tokio::io::duplex(1024);
        let err_pop_pass = test_pop3_stream(s3, "127.0.0.1", 110, false, "user", "pw\nSTAT")
            .await
            .unwrap_err();
        assert!(err_pop_pass.to_string().contains("CR, LF"));

        let (s5, _s6) = tokio::io::duplex(1024);
        let err_smtp_from = smtp_finish_session(
            s5,
            true,
            "example.com",
            "from@example.com>\r\nRCPT TO:<evil@example.com",
            None,
            "u",
            "p",
            &["to@example.com".into()],
            "subj",
            "body",
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err_smtp_from.to_string().contains("CR, LF"));

        let (s7, _s8) = tokio::io::duplex(1024);
        let err_smtp_rcpt = smtp_finish_session(
            s7,
            true,
            "example.com",
            "from@example.com",
            None,
            "u",
            "p",
            &["to@example.com\r\nDATA".into()],
            "subj",
            "body",
            None,
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(err_smtp_rcpt.to_string().contains("CR, LF"));

        // Direct RFC5322 builder also strips CR/LF from From/To/Message-ID.
        let built = build_rfc5322_message_with_html(
            Some("Monarr\r\nBcc: evil@example.com"),
            "from@example.com\r\nBcc: evil2@example.com",
            &["to@example.com\r\nBcc: evil3@example.com".into()],
            "Hello",
            "Body",
            None,
            None,
            Some("<id@example.com\r\nBcc: evil4@example.com>"),
        );
        for line in built.split("\r\n") {
            assert!(
                !line.to_ascii_lowercase().starts_with("bcc:"),
                "CRLF injection leaked header line: {line}"
            );
        }
    }

    #[tokio::test]
    async fn email_secrets_sealed_in_vault_and_legacy_plaintext_migrated() {
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();

        let cfg = EmailConfig {
            enabled: true,
            mode: "muddlemail".into(),
            address: Some("monarr@getmonarr.com".into()),
            muddlemail_provision_token: Some(SecretString::new("mbx_prov_secret")),
            password: Some(SecretString::new("imap_smtp_secret")),
            ..Default::default()
        };

        save_email_config_to_db_with_vault(&db, &vault, &cfg)
            .await
            .unwrap();

        // kv_settings must NOT contain plaintext secrets.
        let raw_kv = db.get_kv(EMAIL_KV_KEY).await.unwrap().unwrap();
        let kv_str = raw_kv.to_string();
        assert!(!kv_str.contains("imap_smtp_secret"));
        assert!(!kv_str.contains("mbx_prov_secret"));

        // Vault must hold both secrets and load_email_config_from_db_with_vault restores them.
        let loaded = load_email_config_from_db_with_vault(&db, &vault)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.password.unwrap().expose_secret(), "imap_smtp_secret");
        assert_eq!(
            loaded.muddlemail_provision_token.unwrap().expose_secret(),
            "mbx_prov_secret"
        );

        // Legacy plaintext row in kv_settings must load cleanly and migrate to vault.
        let legacy_json = serde_json::json!({
            "enabled": true,
            "mode": "imap_pop",
            "address": "legacy@example.com",
            "password": "legacy-pw-plaintext",
            "muddlemail_provision_token": "legacy-tok-plaintext"
        });
        db.set_kv(EMAIL_KV_KEY, &legacy_json).await.unwrap();
        let _ = db.delete_vault_secret(EMAIL_PASSWORD_VAULT_KEY).await;
        let _ = db
            .delete_vault_secret(EMAIL_MUDDLEMAIL_TOKEN_VAULT_KEY)
            .await;

        let migrated = load_email_config_from_db_with_vault(&db, &vault)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            migrated.password.unwrap().expose_secret(),
            "legacy-pw-plaintext"
        );
        assert_eq!(
            migrated.muddlemail_provision_token.unwrap().expose_secret(),
            "legacy-tok-plaintext"
        );
        let scrubbed_kv = db.get_kv(EMAIL_KV_KEY).await.unwrap().unwrap().to_string();
        assert!(!scrubbed_kv.contains("legacy-pw-plaintext"));
        assert!(!scrubbed_kv.contains("legacy-tok-plaintext"));
    }

    #[tokio::test]
    async fn irc_bridge_password_sealed_in_vault_and_legacy_plaintext_migrated() {
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();

        let cfg = IrcEmailBridgeConfig {
            enabled: true,
            bridge_address: Some("irc@getmonarr.com".into()),
            password: Some(SecretString::new("bridge-secret-pw")),
            trusted_authserv_id: Some("mx.mail.example".into()),
            ..Default::default()
        };

        save_irc_bridge_config_to_db_with_vault(&db, &vault, &cfg)
            .await
            .unwrap();

        let raw_kv = db.get_kv(IRC_BRIDGE_KV_KEY).await.unwrap().unwrap();
        assert!(!raw_kv.to_string().contains("bridge-secret-pw"));

        let loaded = load_irc_bridge_config_from_db_with_vault(&db, &vault)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.password.unwrap().expose_secret(), "bridge-secret-pw");
        assert_eq!(
            loaded.trusted_authserv_id.as_deref(),
            Some("mx.mail.example")
        );

        // Legacy plaintext in kv_settings migrates cleanly and gets scrubbed.
        let legacy = serde_json::json!({
            "enabled": true,
            "bridge_address": "irc@getmonarr.com",
            "password": "legacy-bridge-pw"
        });
        db.set_kv(IRC_BRIDGE_KV_KEY, &legacy).await.unwrap();
        let _ = db.delete_vault_secret(IRC_BRIDGE_PASSWORD_VAULT_KEY).await;

        let migrated = load_irc_bridge_config_from_db_with_vault(&db, &vault)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            migrated.password.unwrap().expose_secret(),
            "legacy-bridge-pw"
        );
        let scrubbed_kv = db
            .get_kv(IRC_BRIDGE_KV_KEY)
            .await
            .unwrap()
            .unwrap()
            .to_string();
        assert!(!scrubbed_kv.contains("legacy-bridge-pw"));
    }

    #[test]
    fn rfc8601_auth_rejects_header_prepend_spoofing_domain_mismatch_and_errors() {
        // 1. Header-prepend spoofing: real MX added dkim=fail at top, attacker appended dkim=pass below
        assert!(!verify_bridge_sender_auth_strict(
            &[
                "mx.mail.example; dkim=fail; spf=fail; dmarc=fail".into(),
                "mx.mail.example; dkim=pass header.d=example.com".into(),
            ],
            Some("alice@example.com"),
            None,
            true,
        ));

        // 2. Duplicate Authentication-Results headers even if topmost passed -> reject spoofed duplicate
        assert!(!verify_bridge_sender_auth_strict(
            &[
                "mx.mail.example; dkim=pass header.d=example.com".into(),
                "mx.mail.example; dkim=fail".into(),
            ],
            Some("alice@example.com"),
            Some("mx.mail.example"),
            true,
        ));

        // 3. Received chain boundary: attacker header below Received: is ignored when no trusted authserv-id
        let spoofed_below_received = concat!(
            "Received: from attacker.invalid by mx.mail.example\r\n",
            "Authentication-Results: mx.mail.example; dkim=pass header.d=example.com\r\n",
            "From: \"Alice\" <alice@example.com>\r\n\r\n",
            "hi\r\n"
        );
        let parsed_spoof = parse_raw_bridge_email(10, spoofed_below_received.as_bytes());
        assert!(!verify_inbound_bridge_email_auth(
            &parsed_spoof,
            Some("alice@example.com"),
            None,
            true,
        ));

        // Upstream hop Authentication-Results below Received: does NOT fail a legitimate pre-Received header
        let valid_with_upstream = concat!(
            "Authentication-Results: mx.mail.example; dkim=pass header.d=gmail.com; dmarc=pass\r\n",
            "Received: from mail.gmail.com by mx.mail.example\r\n",
            "Authentication-Results: mx.google.com; dkim=pass header.d=gmail.com\r\n",
            "From: \"Alice\" <alice@gmail.com>\r\n\r\n",
            "hi\r\n"
        );
        let parsed_valid = parse_raw_bridge_email(11, valid_with_upstream.as_bytes());
        assert!(verify_inbound_bridge_email_auth(
            &parsed_valid,
            Some("alice@gmail.com"),
            None,
            true,
        ));

        // 4. Domain mismatch: DKIM passes for evil.com while From is alice@example.com
        assert!(!verify_bridge_sender_auth_strict(
            &["mx.mail.example; dkim=pass header.d=evil.com".into()],
            Some("alice@example.com"),
            Some("mx.mail.example"),
            true,
        ));

        // 5. Missing header.d= on dkim=pass without dmarc=pass must fail
        assert!(!verify_bridge_sender_auth_strict(
            &["mx.mail.example; dkim=pass".into()],
            Some("alice@example.com"),
            None,
            true,
        ));

        // 6. Any fail / temperror / permerror in selected header rejects even if dkim=pass is present
        for bad in ["spf=fail", "dmarc=temperror", "dkim=permerror"] {
            assert!(
                !verify_bridge_sender_auth_strict(
                    &[format!(
                        "mx.mail.example; dkim=pass header.d=example.com; {bad}"
                    )],
                    Some("alice@example.com"),
                    Some("mx.mail.example"),
                    true,
                ),
                "expected rejection for {bad}"
            );
        }

        // 7. Trusted authserv-id ignores untrusted header and accepts trusted header
        assert!(verify_bridge_sender_auth_strict(
            &[
                "evil.attacker.com; dmarc=fail".into(),
                "mx.mail.example; dkim=pass header.d=example.com".into(),
            ],
            Some("alice@example.com"),
            Some("mx.mail.example"),
            true,
        ));
    }

    #[tokio::test]
    async fn test_email_connection_reports_structured_checks_for_both_modes() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        // 1. Misconfigured imap_pop returns structured failure instead of opaque error.
        let bad_imap = EmailConfig {
            mode: "imap_pop".into(),
            ..Default::default()
        };
        let res_bad = test_email_connection(&bad_imap).await.unwrap();
        assert_eq!(res_bad["ok"], false);
        assert_eq!(res_bad["mode"], "imap_pop");
        assert_eq!(res_bad["checks"][0]["ok"], false);
        assert!(res_bad["error"].is_string());

        // 2. Working imap_pop (IMAP + SMTP local TCP mocks) passes both checks.
        let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((sock, _)) = imap_listener.accept().await {
                let (rd, mut wr) = tokio::io::split(sock);
                let mut r = BufReader::new(rd);
                let _ = wr.write_all(b"* OK mock IMAP ready\r\n").await;
                let mut line = String::new();
                while r.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let tag = line.split_whitespace().next().unwrap_or("a1").to_string();
                    if line.contains("SELECT INBOX") {
                        let _ = wr.write_all(b"* 3 EXISTS\r\n").await;
                    }
                    let _ = wr.write_all(format!("{tag} OK done\r\n").as_bytes()).await;
                    if line.contains("LOGOUT") {
                        break;
                    }
                    line.clear();
                }
            }
        });

        let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((sock, _)) = smtp_listener.accept().await {
                let (rd, mut wr) = tokio::io::split(sock);
                let mut r = BufReader::new(rd);
                let _ = wr.write_all(b"220 mock SMTP ready\r\n").await;
                let mut line = String::new();
                while r.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = wr.write_all(b"250-mock\r\n250 AUTH PLAIN\r\n").await;
                    } else if upper.starts_with("AUTH PLAIN") {
                        let _ = wr.write_all(b"235 Auth OK\r\n").await;
                    } else if upper.starts_with("QUIT") {
                        let _ = wr.write_all(b"221 Bye\r\n").await;
                        break;
                    }
                    line.clear();
                }
            }
        });

        let ok_imap_cfg = EmailConfig {
            mode: "imap_pop".into(),
            address: Some("monarr@example.com".into()),
            username: Some("monarr@example.com".into()),
            password: Some(SecretString::new("secret")),
            incoming_protocol: "imap".into(),
            imap_host: Some("127.0.0.1".into()),
            imap_port,
            imap_tls: false,
            smtp_host: Some("127.0.0.1".into()),
            smtp_port,
            smtp_tls: false,
            ..Default::default()
        };
        let res_ok = test_email_connection(&ok_imap_cfg).await.unwrap();
        assert_eq!(res_ok["ok"], true);
        assert_eq!(res_ok["checks"].as_array().unwrap().len(), 2);
        assert!(res_ok["error"].is_null());

        // 3. MuddleMail mode with mock MCP server passes even before mailbox hosts are provisioned.
        let mcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mcp_port = mcp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = mcp_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let body = r#"{"jsonrpc":"2.0","id":"1","result":{"structuredContent":{"domains":[{"domain":"getmonarr.com"}]}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let mm_cfg = EmailConfig {
            mode: "muddlemail".into(),
            muddlemail_url: Some(format!("http://127.0.0.1:{mcp_port}")),
            muddlemail_provision_token: Some(SecretString::new("tok_123")),
            ..Default::default()
        };
        let res_mm = test_email_connection(&mm_cfg).await.unwrap();
        assert_eq!(res_mm["ok"], true);
        assert_eq!(res_mm["mode"], "capmail");
        assert_eq!(res_mm["checks"][0]["ok"], true);
    }

    #[test]
    fn muddlemail_mcp_url_blocks_metadata_and_allows_lan_or_public() {
        assert!(resolve_muddlemail_mcp_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(resolve_muddlemail_mcp_url("http://metadata.google.internal").is_err());
        assert!(resolve_muddlemail_mcp_url("http://[fe80::1]:8080").is_err());
        assert!(resolve_muddlemail_mcp_url("file:///etc/passwd").is_err());

        assert_eq!(
            resolve_muddlemail_mcp_url("http://192.168.1.50:8080").unwrap(),
            "http://192.168.1.50:8080/mcp"
        );
        assert_eq!(
            resolve_muddlemail_mcp_url("https://mail.example.com/mcp").unwrap(),
            "https://mail.example.com/mcp"
        );
    }

    #[tokio::test]
    async fn resolve_safe_mail_addrs_blocks_metadata_ips_and_allows_lan() {
        assert!(resolve_safe_mail_addrs("IMAP", "169.254.169.254", 993)
            .await
            .is_err());
        assert!(resolve_safe_mail_addrs("SMTP", "fe80::1", 587)
            .await
            .is_err());
        assert!(
            resolve_safe_mail_addrs("POP3", "::ffff:169.254.169.254", 995)
                .await
                .is_err()
        );
        assert!(
            resolve_safe_mail_addrs("IMAP", "metadata.google.internal", 993)
                .await
                .is_err()
        );
        assert!(resolve_safe_mail_addrs("SMTP", "127.0.0.1", 0)
            .await
            .is_err());

        let lan = resolve_safe_mail_addrs("IMAP", "192.168.1.10", 993)
            .await
            .expect("LAN IMAP host should be permitted");
        assert_eq!(lan.len(), 1);
        assert_eq!(lan[0].port(), 993);
    }

    #[tokio::test]
    async fn rc14_save_irc_bridge_thread_is_atomic_under_concurrency() {
        let dir = std::env::temp_dir().join(format!("monarr-irc-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(&dir.join("monarr.db")).unwrap();
        let mut set = tokio::task::JoinSet::new();
        for i in 0..10 {
            let db_c = db.clone();
            set.spawn(async move {
                save_irc_bridge_thread(
                    &db_c,
                    IrcBridgeThread {
                        thread_id: format!("thr-{i}"),
                        network: "test".into(),
                        target: "#chan".into(),
                        is_dm: false,
                        original_sender: "nick".into(),
                        created_at: chrono::Utc::now().to_rfc3339(),
                    },
                )
                .await
            });
        }
        while let Some(res) = set.join_next().await {
            res.unwrap().unwrap();
        }
        for i in 0..10 {
            assert!(lookup_irc_bridge_thread(&db, &format!("thr-{i}"))
                .await
                .unwrap()
                .is_some());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capmail_alias_normalization_vault_fallback_redaction_and_probes() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let base = EmailConfig::default();
        let merged = merge_email_config(
            &base,
            &json!({
                "mode": "muddlemail",
                "capmail_url": "https://mail.custom.example",
                "capmail_domain": "custom.example",
                "capmail_provision_token": "cap_secret_tok_99"
            }),
        )
        .unwrap();
        assert_eq!(merged.mode, "capmail");
        assert_eq!(
            merged.muddlemail_url.as_deref(),
            Some("https://mail.custom.example")
        );
        assert_eq!(merged.muddlemail_domain.as_deref(), Some("custom.example"));
        assert_eq!(
            merged.default_capmail_host().as_deref(),
            Some("mail.custom.example")
        );

        let redacted = redacted_email_status(&merged);
        assert_eq!(redacted["mode"], "capmail");
        assert_eq!(redacted["capmail_provision_token"], "[REDACTED]");
        assert_eq!(redacted["muddlemail_provision_token"], "[REDACTED]");
        assert_eq!(redacted["has_capmail_provision_token"], true);
        assert_eq!(redacted["has_muddlemail_provision_token"], true);
        assert!(!redacted.to_string().contains("cap_secret_tok_99"));

        // Changing capmail_url while preserving token must be rejected.
        assert!(matches!(
            merge_email_config(
                &merged,
                &json!({ "capmail_url": "https://evil.example", "capmail_provision_token": "[REDACTED]" }),
            ),
            Err(MonarrError::Policy(_))
        ));

        // Vault save stores under canonical key; legacy key works as transparent read fallback.
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        save_email_config_to_db_with_vault(&db, &vault, &merged)
            .await
            .unwrap();
        assert!(db
            .get_vault_secret_blob(EMAIL_CAPMAIL_TOKEN_VAULT_KEY)
            .await
            .unwrap()
            .is_some());
        assert!(db
            .get_vault_secret_blob(EMAIL_MUDDLEMAIL_TOKEN_VAULT_KEY)
            .await
            .unwrap()
            .is_none());

        // Move secret strictly to legacy key and confirm transparent fallback read.
        let (ct, nonce) = vault
            .seal(EMAIL_MUDDLEMAIL_TOKEN_VAULT_KEY, "legacy_fallback_tok")
            .unwrap();
        db.delete_vault_secret(EMAIL_CAPMAIL_TOKEN_VAULT_KEY)
            .await
            .unwrap();
        db.upsert_vault_secret(
            EMAIL_MUDDLEMAIL_TOKEN_VAULT_KEY,
            &ct,
            &nonce,
            "Legacy token",
            "tok",
        )
        .await
        .unwrap();
        let loaded = load_email_config_from_db_with_vault(&db, &vault)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded.muddlemail_provision_token.unwrap().expose_secret(),
            "legacy_fallback_tok"
        );

        // Live CapMail MCP probe returns sanitized metadata with domain_count & no secret.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let body = r#"{"jsonrpc":"2.0","id":"1","result":{"structuredContent":{"domains":[{"domain":"a.example"},{"domain":"b.example"}]}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let probe_cfg = EmailConfig {
            mode: "capmail".into(),
            muddlemail_url: Some(format!("http://127.0.0.1:{port}")),
            muddlemail_provision_token: Some(SecretString::new("probe_tok_never_echo")),
            ..Default::default()
        };
        let probe = probe_capmail_mcp(&probe_cfg).await.unwrap();
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["http_status"], 200);
        assert_eq!(probe["domain_count"], 2);
        assert!(!probe.to_string().contains("probe_tok_never_echo"));

        // Live provision derives default host from custom capmail_url when connection_info omits hosts.
        let prov_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let prov_port = prov_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut sock, _)) = prov_listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = tokio::io::AsyncReadExt::read(&mut sock, &mut buf)
                    .await
                    .unwrap_or(0);
                let req_s = String::from_utf8_lossy(&buf[..n]);
                let body = if req_s.contains("list_domains") {
                    r#"{"jsonrpc":"2.0","id":"1","result":{"structuredContent":{"domains":[{"domain":"custom.example"}]}}}"#
                } else if req_s.contains("get_domain_dns") {
                    r#"{"jsonrpc":"2.0","id":"1","result":{"structuredContent":{"records":[]}}}"#
                } else if req_s.contains("get_domain_connection_info") {
                    r#"{"jsonrpc":"2.0","id":"1","result":{"structuredContent":{}}}"#
                } else if req_s.contains("list_mailboxes") {
                    r#"{"jsonrpc":"2.0","id":"1","result":{"structuredContent":{"mailboxes":[{"email":"ops@custom.example"}]}}}"#
                } else {
                    r#"{"jsonrpc":"2.0","id":"1","result":{"structuredContent":{}}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let prov = provision_with_muddlemail(
            &EmailConfig::default(),
            &json!({
                "capmail_url": format!("http://127.0.0.1:{prov_port}"),
                "capmail_domain": "custom.example",
                "address": "ops@custom.example",
                "capmail_provision_token": "tok_prov"
            }),
        )
        .await
        .unwrap();
        assert_eq!(prov.config.mode, "capmail");
        assert_eq!(prov.config.imap_host.as_deref(), Some("127.0.0.1"));
        assert_eq!(prov.config.smtp_host.as_deref(), Some("127.0.0.1"));

        // Live connection probe returns ok:false cleanly when no host is configured.
        let unconf = test_email_connection_live(&EmailConfig::default())
            .await
            .unwrap();
        assert_eq!(unconf["ok"], false);
        assert!(unconf["error"].is_string());
    }
}
