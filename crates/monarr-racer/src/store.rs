use crate::definitions::strip_irc_formatting;
use crate::filters::{compile_filters, AutobrrFilterConfig};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::{IrcNetworkConfig, RacerFilterConfig};
use monarr_core::vault::mask_secret_hint;
use monarr_core::{MonarrError, Result, SecretString, SecretVault};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::{Database, RacerFilterRow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const MAX_RACER_ANNOUNCES_ROWS: usize = 2000;
pub const MAX_RACER_ANNOUNCES_QUERY_LIMIT: usize = 200;
pub const KV_RACER_LISTEN_ONLY: &str = "racer.listen_only";
pub const KV_RACER_ACTION_HOURLY_PREFIX: &str = "racer.action.hourly.";
pub const KV_RACER_ACTION_DEDUP_PREFIX: &str = "racer.action.dedup.";
pub const KV_RACER_SHARED_RESERVATIONS: &str = "racer.shared_reservations";
pub const MAX_ACTION_DEDUP_RECEIPTS: usize = 500;
pub const MAX_SHARED_RESERVATIONS: usize = 500;
pub const DEFAULT_ACTION_DEDUP_WINDOW_SECS: i64 = 24 * 3600;
const HOURLY_WINDOW_SECS: i64 = 3600;
const FUTURE_CLOCK_CLAMP_SECS: i64 = 60;

static UUID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generate a unique 19-char announce identifier (`ann-<15 hex>`) that stays under
/// `monarr_core::redact_url_secrets`'s 20-char path-segment threshold so `irc://staged/<id>`
/// passes through `EventBus::publish` uncorrupted.
pub fn generate_announce_id() -> String {
    let seq = UUID_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    format!(
        "ann-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:x}",
        digest[0],
        digest[1],
        digest[2],
        digest[3],
        digest[4],
        digest[5],
        digest[6],
        digest[7] & 0x0f
    )
}

pub fn is_forbidden_irc_invite_tokens(bot: &str, cmd: &str) -> bool {
    let bot_low = bot.trim().to_ascii_lowercase();
    let cmd_low = cmd.trim().to_ascii_lowercase();
    let bot_forbidden = bot_low.split([',', ' ', '\t']).any(|seg| {
        let s = seg.trim();
        s == "cableguy" || s == "irckey" || s == "irc_key"
    }) || bot_low.contains("cableguy")
        || bot_low.contains("irckey")
        || bot_low.contains("irc_key")
        || bot_low.contains("irc key");
    bot_forbidden
        || cmd_low.contains("cableguy")
        || cmd_low.contains("irckey")
        || cmd_low.contains("irc_key")
        || cmd_low.contains("irc key")
}

pub fn is_blocked_btn_support_channel(chan: &str) -> bool {
    chan.split(',').any(|seg| {
        let base = seg.split_whitespace().next().unwrap_or(seg).trim();
        base.eq_ignore_ascii_case("#BTN-Support")
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerNetworkRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub definition_id: String,
    pub indexer_id: Option<String>,
    pub server: String,
    pub port: u16,
    pub use_tls: bool,
    pub nick: String,
    pub auth_method: String,
    pub vault_secret_key: Option<String>,
    pub channels: Vec<String>,
    pub announce_bots: Vec<String>,
    pub reconnect_delay_secs: u64,
    pub max_reconnect_delay_secs: u64,
    pub source: String,
    #[serde(default)]
    pub invite_bot: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RacerNetworkUpsert {
    pub id: Option<String>,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_definition_id")]
    pub definition_id: String,
    pub indexer_id: Option<String>,
    pub server: String,
    #[serde(default = "default_irc_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub use_tls: bool,
    pub nick: String,
    #[serde(default = "default_auth_method")]
    pub auth_method: String,
    pub vault_secret_key: Option<String>,
    #[serde(default)]
    pub channels: Vec<String>,
    #[serde(default)]
    pub announce_bots: Vec<String>,
    #[serde(default = "default_reconnect_delay")]
    pub reconnect_delay_secs: u64,
    #[serde(default = "default_max_reconnect_delay")]
    pub max_reconnect_delay_secs: u64,
    #[serde(default = "default_source_ui")]
    pub source: String,
    /// Write-only secret material sealed into `vault_secrets` (never persisted to `racer_networks`).
    #[serde(default)]
    pub password: Option<SecretString>,
    #[serde(default)]
    pub invite_bot: Option<String>,
    #[serde(default)]
    pub invite_command: Option<SecretString>,
}

fn default_true() -> bool {
    true
}
fn default_definition_id() -> String {
    "generic".to_string()
}
fn default_irc_port() -> u16 {
    6697
}
fn default_auth_method() -> String {
    "nickserv".to_string()
}
fn default_reconnect_delay() -> u64 {
    60
}
fn default_max_reconnect_delay() -> u64 {
    600
}
fn default_source_ui() -> String {
    "ui".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerFilterWithActions {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub priority: i32,
    pub filter_json: Value,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub actions: Vec<RacerActionRow>,
}

impl From<RacerFilterWithActions> for RacerFilterRow {
    fn from(v: RacerFilterWithActions) -> Self {
        Self {
            id: v.id,
            name: v.name,
            enabled: v.enabled,
            priority: v.priority,
            filter_json: v.filter_json,
            updated_at: v.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerActionRow {
    pub id: String,
    pub filter_id: String,
    pub name: String,
    pub action_type: String,
    pub enabled: bool,
    pub priority: i32,
    pub continue_on_error: bool,
    pub delay_secs: u64,
    pub max_grabs_per_hour: Option<u32>,
    pub retry_max: u32,
    pub retry_backoff_secs: u64,
    pub config_json: Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerActionUpsert {
    pub id: Option<String>,
    pub filter_id: String,
    pub name: String,
    pub action_type: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub continue_on_error: bool,
    #[serde(default)]
    pub delay_secs: u64,
    #[serde(default)]
    pub max_grabs_per_hour: Option<u32>,
    #[serde(default = "default_retry_max")]
    pub retry_max: u32,
    #[serde(default = "default_retry_backoff")]
    pub retry_backoff_secs: u64,
    #[serde(default = "default_empty_obj")]
    pub config_json: Value,
    /// Optional write-only API key (for `external_arr`) sealed into Vault `racer.action.<id>.api_key`.
    #[serde(default)]
    pub api_key: Option<SecretString>,
}

fn default_retry_max() -> u32 {
    1
}
fn default_retry_backoff() -> u64 {
    5
}
fn default_empty_obj() -> Value {
    serde_json::json!({})
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionExecutionSummary {
    pub action_id: String,
    pub action_type: String,
    pub status: String,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacerAnnounceRow {
    pub id: String,
    pub network_id: Option<String>,
    pub tracker_key: String,
    pub channel: String,
    pub sender: String,
    pub title: String,
    pub category: Option<String>,
    pub size_bytes: u64,
    pub is_freeleech: bool,
    pub is_fasttorrent: bool,
    pub uploader: Option<String>,
    pub info_hash: Option<String>,
    pub download_locator: String,
    pub matched_filter_id: Option<String>,
    pub matched_filter_name: Option<String>,
    pub decision: String,
    pub rejection_reason: Option<String>,
    pub action_summary: Vec<ActionExecutionSummary>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RacerAnnounceQuery {
    pub tracker_key: Option<String>,
    pub decision: Option<String>,
    pub filter_id: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RacerAnnounceStats {
    pub total_24h: u64,
    pub by_decision: BTreeMap<String, u64>,
    pub by_tracker: BTreeMap<String, u64>,
}

/// Durable sliding-window rate hit persisted under `kv_settings["racer.action.hourly.<action_id>"]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionRateHit {
    pub tracker_key: String,
    pub at_epoch_secs: i64,
}

/// Durable action execution receipt persisted under `kv_settings["racer.action.dedup.<action_id>"]`.
/// Prevents double-grabbing the same announcement or release identity across reconnects and restarts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionDedupReceipt {
    pub action_id: String,
    pub tracker_key: String,
    pub announce_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info_hash: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_hash: Option<String>,
    pub updated_at_epoch_secs: i64,
}

/// Durable cross-path release/hash reservation persisted under `kv_settings["racer.shared_reservations"]`
/// and reconciled against active `torrent_attempts` rows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedReleaseReservation {
    pub reservation_id: String,
    pub tracker_key: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info_hash: Option<String>,
    pub status: String,
    pub updated_at_epoch_secs: i64,
}

pub fn validate_network_upsert(req: &RacerNetworkUpsert) -> Result<()> {
    let has_ctrl = |s: &str| s.chars().any(char::is_control);
    let has_irc_bad_token = |s: &str| {
        s.chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == ',')
    };
    if req.name.trim().is_empty() || has_ctrl(&req.name) {
        return Err(MonarrError::Parse(
            "network 'name' is required and cannot contain control chars".into(),
        ));
    }
    if req.server.trim().is_empty() || has_irc_bad_token(req.server.trim()) {
        return Err(MonarrError::Parse(
            "network 'server' is required and cannot contain control chars, whitespace, or commas"
                .into(),
        ));
    }
    if req.port == 0 {
        return Err(MonarrError::Parse("network 'port' must be > 0".into()));
    }
    if req.nick.trim().is_empty() || has_irc_bad_token(req.nick.trim()) {
        return Err(MonarrError::Parse(
            "network 'nick' is required and cannot contain control chars, whitespace, or commas"
                .into(),
        ));
    }
    match req.auth_method.trim().to_ascii_lowercase().as_str() {
        "none" | "nickserv" | "sasl_plain" | "server_pass" => {}
        "sasl_external" => {
            return Err(MonarrError::Policy(
                "auth_method 'sasl_external' requires TLS client certificates which are not supported; configure 'sasl_plain' or 'nickserv' over TLS".into(),
            ));
        }
        other => {
            return Err(MonarrError::Parse(format!(
                "unsupported auth_method '{other}'; expected none|nickserv|sasl_plain|server_pass"
            )));
        }
    }
    if !req.source.trim().eq_ignore_ascii_case("toml") {
        if !req.use_tls {
            return Err(MonarrError::Policy(
                "IRC networks must enable TLS (use_tls = true); plaintext IRC is rejected for runtime networks"
                    .into(),
            ));
        }
        let raw_host = req
            .server
            .trim()
            .trim_matches(['[', ']'])
            .trim_end_matches('.');
        if monarr_core::net::is_restricted_hostname(
            raw_host,
            monarr_core::net::IpScopePolicy::PublicOnly,
        ) {
            return Err(MonarrError::Policy(format!(
                "IRC network server '{}' is restricted; loopback, local, and internal hostnames are blocked",
                req.server
            )));
        }
        if let Ok(ip) = raw_host.parse::<std::net::IpAddr>() {
            if monarr_core::net::is_ip_blocked(ip, monarr_core::net::IpScopePolicy::PublicOnly) {
                return Err(MonarrError::Policy(format!(
                    "IRC network server IP '{}' is non-public; loopback, private LAN, and link-local/IMDS addresses are blocked",
                    req.server
                )));
            }
        }
    }
    for chan in &req.channels {
        let trimmed = chan.trim();
        if has_ctrl(chan) || trimmed.is_empty() || trimmed.contains(',') {
            return Err(MonarrError::Parse(
                "channel names cannot be empty or contain control chars or commas".into(),
            ));
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.is_empty() || parts.len() > 2 || parts.iter().any(|p| has_irc_bad_token(p)) {
            return Err(MonarrError::Parse(
                "channel entries must be '#channel' or '#channel key' without extra whitespace or commas".into(),
            ));
        }
        if is_blocked_btn_support_channel(trimmed) {
            return Err(MonarrError::Policy(
                "auto-joining #BTN-Support is prohibited by BTN policy".into(),
            ));
        }
    }
    for bot in &req.announce_bots {
        let trimmed = bot.trim();
        if trimmed.is_empty() || has_irc_bad_token(trimmed) {
            return Err(MonarrError::Parse(
                "announce_bots entries cannot be empty or contain control chars, whitespace, or commas"
                    .into(),
            ));
        }
        if is_forbidden_irc_invite_tokens(trimmed, "") {
            return Err(MonarrError::Policy(format!(
                "forbidden IRC bot '{bot}' rejected by policy"
            )));
        }
    }
    let inv_bot = req.invite_bot.as_deref().unwrap_or("").trim();
    if !inv_bot.is_empty() && has_irc_bad_token(inv_bot) {
        return Err(MonarrError::Parse(
            "invite_bot cannot contain control chars, whitespace, or commas".into(),
        ));
    }
    let inv_cmd = req
        .invite_command
        .as_ref()
        .map(|s| s.expose_secret())
        .unwrap_or("");
    if is_forbidden_irc_invite_tokens(inv_bot, inv_cmd) {
        return Err(MonarrError::Policy(
            "CableGuy and IRCKey invite commands are strictly prohibited".into(),
        ));
    }
    Ok(())
}

pub fn validate_action_upsert(req: &RacerActionUpsert) -> Result<()> {
    if req.filter_id.trim().is_empty() {
        return Err(MonarrError::Parse("action 'filter_id' is required".into()));
    }
    if req.name.trim().is_empty() {
        return Err(MonarrError::Parse("action 'name' is required".into()));
    }
    let kind = req.action_type.trim().to_ascii_lowercase();
    match kind.as_str() {
        "internal_catalog" | "transfer_client" | "webhook" | "external_arr" | "cross_seed" => {}
        "external_script" | "exec" | "script" => {
            return Err(MonarrError::Policy(
                "external_script actions are disabled by Monarr security policy".into(),
            ));
        }
        other => {
            return Err(MonarrError::Parse(format!(
                "unsupported racer action_type '{other}'"
            )));
        }
    }
    if let Some(obj) = req.config_json.as_object() {
        for forbidden_key in [
            "api_key",
            "apikey",
            "password",
            "passkey",
            "authkey",
            "torrent_pass",
            "rss_key",
        ] {
            if let Some(v) = obj.get(forbidden_key).and_then(Value::as_str) {
                if !v.trim().is_empty() && !v.starts_with("${secret:") {
                    return Err(MonarrError::Policy(format!(
                        "plaintext secret '{forbidden_key}' forbidden in racer_actions.config_json; seal into Vault"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// SQLite persistence layer for Autobrr parity (`0015` + `0023`) using `db.with_conn`.
#[derive(Clone)]
pub struct RacerStore {
    db: Arc<Database>,
    vault: Option<Arc<SecretVault>>,
}

impl RacerStore {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db, vault: None }
    }

    pub fn with_vault(db: Arc<Database>, vault: Arc<SecretVault>) -> Self {
        Self {
            db,
            vault: Some(vault),
        }
    }

    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    async fn seal_vault_if_present(
        &self,
        key: &str,
        secret: &SecretString,
        label: &str,
    ) -> Result<()> {
        let plain = secret.expose_secret().trim();
        if plain.is_empty() {
            return Ok(());
        }
        let vault = self.vault.as_ref().ok_or_else(|| {
            MonarrError::Config(format!(
                "cannot persist secret '{key}' without an initialized SecretVault"
            ))
        })?;
        let (ct, nonce) = vault.seal(key, plain)?;
        let hint = mask_secret_hint(plain);
        self.db
            .upsert_vault_secret(key, &ct, &nonce, label, &hint)
            .await
    }

    pub async fn open_vault_secret_opt(&self, key: &str) -> Result<Option<SecretString>> {
        let Some(ref vault) = self.vault else {
            return Ok(None);
        };
        let Some(blob) = self.db.get_vault_secret_blob(key).await? else {
            return Ok(None);
        };
        let secret = vault.open(key, &blob.ciphertext, &blob.nonce)?;
        if secret.expose_secret().trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(secret))
    }

    pub async fn load_enabled_network_specs(
        &self,
    ) -> Result<Vec<crate::irc::SupervisedNetworkSpec>> {
        let nets = self.list_networks().await?;
        let mut specs = Vec::new();
        for row in nets {
            if !row.enabled {
                continue;
            }
            let sec = if let Some(ref key) = row.vault_secret_key {
                self.open_vault_secret_opt(key).await.ok().flatten()
            } else {
                None
            };
            let inv_key = format!("irc.{}.invite_command", row.id);
            let inv = self.open_vault_secret_opt(&inv_key).await.ok().flatten();
            specs.push(crate::irc::SupervisedNetworkSpec::from_row(&row, sec, inv));
        }
        Ok(specs)
    }

    pub async fn get_listen_only(&self, default_val: bool) -> Result<bool> {
        Ok(self
            .db
            .get_kv(KV_RACER_LISTEN_ONLY)
            .await?
            .and_then(|v| v.as_bool())
            .unwrap_or(default_val))
    }

    pub async fn set_listen_only(&self, listen_only: bool) -> Result<()> {
        self.db
            .set_kv(KV_RACER_LISTEN_ONLY, &serde_json::json!(listen_only))
            .await
    }

    // ---- racer_networks CRUD ----

    pub async fn list_networks(&self) -> Result<Vec<RacerNetworkRow>> {
        self.db
            .with_conn(|conn| {
                ensure_racer_networks_invite_bot_column(conn)?;
                let mut stmt = conn
                    .prepare(
                        "SELECT id, name, enabled, definition_id, indexer_id, server, port,
                                use_tls, nick, auth_method, vault_secret_key, channels_json,
                                announce_bots_json, reconnect_delay_secs, max_reconnect_delay_secs,
                                source, updated_at, invite_bot
                         FROM racer_networks
                         ORDER BY name ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_network_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_network(&self, id: &str) -> Result<Option<RacerNetworkRow>> {
        let nid = id.to_string();
        self.db
            .with_conn(move |conn| {
                ensure_racer_networks_invite_bot_column(conn)?;
                conn.query_row(
                    "SELECT id, name, enabled, definition_id, indexer_id, server, port,
                            use_tls, nick, auth_method, vault_secret_key, channels_json,
                            announce_bots_json, reconnect_delay_secs, max_reconnect_delay_secs,
                            source, updated_at, invite_bot
                     FROM racer_networks WHERE id = ?1",
                    params![nid],
                    map_network_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn upsert_network(&self, req: RacerNetworkUpsert) -> Result<RacerNetworkRow> {
        let prepared = prepare_network_upsert_with_vault(self.vault.as_deref(), req)?;
        let row = prepared.row.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                exec_network_upsert(&tx, &prepared)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;

        Ok(row)
    }

    pub async fn delete_network(&self, id: &str) -> Result<bool> {
        let nid = id.to_string();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing_key: Option<Option<String>> = tx
                    .query_row(
                        "SELECT vault_secret_key FROM racer_networks WHERE id = ?1",
                        params![nid],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(vault_key_opt) = existing_key else {
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(false);
                };

                let n = tx
                    .execute("DELETE FROM racer_networks WHERE id = ?1", params![nid])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if n == 0 {
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(false);
                }

                let mut owned_keys = vec![format!("irc.{nid}.invite_command")];
                if let Some(key) = vault_key_opt {
                    if is_owned_generated_network_secret_key(&nid, &key)
                        && !owned_keys.iter().any(|existing| existing == &key)
                    {
                        owned_keys.push(key);
                    }
                }

                for key in owned_keys {
                    let still_referenced: bool = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM racer_networks WHERE vault_secret_key = ?1)
                                 OR EXISTS(SELECT 1 FROM notification_channels WHERE vault_secret_key = ?1)",
                            params![key],
                            |row| row.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if !still_referenced {
                        tx.execute("DELETE FROM secrets_vault WHERE key = ?1", params![key])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(true)
            })
            .await
    }

    /// One-time TOML -> DB bootstrap: imports TOML networks only when `racer_networks` is empty,
    /// sealing any inline passwords into `vault_secrets`.
    pub async fn migrate_toml_networks_if_empty(
        &self,
        toml_networks: &[IrcNetworkConfig],
    ) -> Result<usize> {
        if toml_networks.is_empty() {
            return Ok(0);
        }
        let reqs: Vec<RacerNetworkUpsert> =
            toml_networks.iter().map(toml_network_to_upsert).collect();
        let vault = self.vault.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing_count: i64 = tx
                    .query_row("SELECT COUNT(1) FROM racer_networks", [], |row| row.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if existing_count > 0 {
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(0);
                }

                let mut imported = 0usize;
                for req in reqs {
                    let prepared = prepare_network_upsert_with_vault(vault.as_deref(), req)?;
                    exec_network_upsert(&tx, &prepared)?;
                    imported += 1;
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(imported)
            })
            .await
    }

    /// One-time TOML -> DB bootstrap: imports TOML filters only when `racer_filters` is empty.
    /// The store replaces the TOML list at boot, so without this they would be lost, and an
    /// empty list matches everything.
    pub async fn migrate_toml_filters_if_empty(
        &self,
        toml_filters: &[RacerFilterConfig],
    ) -> Result<usize> {
        if toml_filters.is_empty() {
            return Ok(0);
        }
        let filters: Vec<AutobrrFilterConfig> =
            toml_filters.iter().map(AutobrrFilterConfig::from).collect();
        let toml_count = filters.len();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing_count: i64 = tx
                    .query_row("SELECT COUNT(1) FROM racer_filters", [], |row| row.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if existing_count > 0 {
                    return Ok(0);
                }
                compile_filters(&filters)?;
                let mut ids = HashSet::new();
                for mut filter in filters {
                    // Keep the name as the ID, which rate limits and history already use.
                    let id = filter
                        .id
                        .take()
                        .filter(|id| !id.trim().is_empty() && ids.insert(id.clone()))
                        .unwrap_or_else(generate_announce_id);
                    filter.id = Some(id.clone());
                    let json = serde_json::to_string(&filter)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO racer_filters (id, name, enabled, priority, filter_json, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            id,
                            filter.name,
                            i64::from(filter.enabled),
                            i64::from(filter.priority),
                            json,
                            Utc::now().to_rfc3339(),
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(toml_count)
            })
            .await
    }

    // ---- racer_filters CRUD (delegates to Database + ascending priority helper) ----

    pub async fn list_filters(&self) -> Result<Vec<RacerFilterWithActions>> {
        self.db
            .with_conn(|conn| {
                let mut actions_stmt = conn
                    .prepare(
                        "SELECT id, filter_id, name, action_type, enabled, priority,
                                continue_on_error, delay_secs, max_grabs_per_hour,
                                retry_max, retry_backoff_secs, config_json, updated_at
                         FROM racer_actions
                         ORDER BY filter_id ASC, priority ASC, id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let action_rows = actions_stmt
                    .query_map([], map_action_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut actions_by_filter: BTreeMap<String, Vec<RacerActionRow>> = BTreeMap::new();
                for ar in action_rows {
                    let act = ar.map_err(|e| MonarrError::Database(e.to_string()))?;
                    actions_by_filter
                        .entry(act.filter_id.clone())
                        .or_default()
                        .push(act);
                }

                let mut stmt = conn
                    .prepare(
                        "SELECT id, name, enabled, priority, filter_json, updated_at
                         FROM racer_filters ORDER BY priority ASC, name ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        let fj_s: String = row.get(4)?;
                        let u_s: String = row.get(5)?;
                        let id: String = row.get(0)?;
                        Ok(RacerFilterWithActions {
                            id,
                            name: row.get(1)?,
                            enabled: row.get::<_, i64>(2)? != 0,
                            priority: i32::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                            // `{}` would be a filter that matches everything.
                            filter_json: serde_json::from_str(&fj_s).unwrap_or(Value::String(fj_s)),
                            updated_at: DateTime::parse_from_rfc3339(&u_s)
                                .map(|d| d.with_timezone(&Utc))
                                .unwrap_or_else(|_| Utc::now()),
                            actions: Vec::new(),
                        })
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    let mut filter = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(acts) = actions_by_filter.remove(&filter.id) {
                        filter.actions = acts;
                    }
                    out.push(filter);
                }
                Ok(out)
            })
            .await
    }

    pub async fn upsert_filter(&self, row: &RacerFilterRow) -> Result<()> {
        self.db.upsert_racer_filter(row).await
    }

    pub async fn delete_filter(&self, id: &str) -> Result<bool> {
        self.db.delete_racer_filter(id).await
    }

    // ---- racer_actions CRUD ----

    pub async fn list_actions(&self, filter_id: Option<&str>) -> Result<Vec<RacerActionRow>> {
        let fid = filter_id.map(ToOwned::to_owned);
        self.db
            .with_conn(move |conn| {
                let mut out = Vec::new();
                if let Some(ref filter) = fid {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, filter_id, name, action_type, enabled, priority,
                                    continue_on_error, delay_secs, max_grabs_per_hour,
                                    retry_max, retry_backoff_secs, config_json, updated_at
                             FROM racer_actions
                             WHERE filter_id = ?1
                             ORDER BY priority ASC, id ASC",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![filter], map_action_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                } else {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, filter_id, name, action_type, enabled, priority,
                                    continue_on_error, delay_secs, max_grabs_per_hour,
                                    retry_max, retry_backoff_secs, config_json, updated_at
                             FROM racer_actions
                             ORDER BY filter_id ASC, priority ASC, id ASC",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], map_action_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_action(&self, id: &str) -> Result<Option<RacerActionRow>> {
        let aid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT id, filter_id, name, action_type, enabled, priority,
                            continue_on_error, delay_secs, max_grabs_per_hour,
                            retry_max, retry_backoff_secs, config_json, updated_at
                     FROM racer_actions WHERE id = ?1",
                    params![aid],
                    map_action_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn upsert_action(&self, req: RacerActionUpsert) -> Result<RacerActionRow> {
        validate_action_upsert(&req)?;
        let id = req
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(generate_announce_id);

        let mut cfg_json = req.config_json.clone();
        if let Some(ref api_key) = req.api_key {
            if !api_key.expose_secret().trim().is_empty() {
                let slot = format!("racer.action.{id}.api_key");
                self.seal_vault_if_present(
                    &slot,
                    api_key,
                    &format!("Racer action {} API key", req.name),
                )
                .await?;
                if let Some(obj) = cfg_json.as_object_mut() {
                    obj.insert("vault_api_key".to_string(), Value::String(slot));
                }
            }
        }

        let row = RacerActionRow {
            id,
            filter_id: req.filter_id.trim().to_string(),
            name: req.name.trim().to_string(),
            action_type: req.action_type.trim().to_ascii_lowercase(),
            enabled: req.enabled,
            priority: req.priority,
            continue_on_error: req.continue_on_error,
            delay_secs: req.delay_secs,
            max_grabs_per_hour: req.max_grabs_per_hour,
            retry_max: req.retry_max.min(3),
            retry_backoff_secs: req.retry_backoff_secs.clamp(1, 60),
            config_json: cfg_json,
            updated_at: Utc::now(),
        };

        let r = row.clone();
        let cfg_str = serde_json::to_string(&r.config_json)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO racer_actions (
                        id, filter_id, name, action_type, enabled, priority,
                        continue_on_error, delay_secs, max_grabs_per_hour,
                        retry_max, retry_backoff_secs, config_json, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT(id) DO UPDATE SET
                        filter_id = excluded.filter_id,
                        name = excluded.name,
                        action_type = excluded.action_type,
                        enabled = excluded.enabled,
                        priority = excluded.priority,
                        continue_on_error = excluded.continue_on_error,
                        delay_secs = excluded.delay_secs,
                        max_grabs_per_hour = excluded.max_grabs_per_hour,
                        retry_max = excluded.retry_max,
                        retry_backoff_secs = excluded.retry_backoff_secs,
                        config_json = excluded.config_json,
                        updated_at = excluded.updated_at",
                    params![
                        r.id,
                        r.filter_id,
                        r.name,
                        r.action_type,
                        i64::from(r.enabled),
                        i64::from(r.priority),
                        i64::from(r.continue_on_error),
                        i64::try_from(r.delay_secs).unwrap_or(0),
                        r.max_grabs_per_hour.map(i64::from),
                        i64::from(r.retry_max),
                        i64::try_from(r.retry_backoff_secs).unwrap_or(5),
                        cfg_str,
                        r.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;

        Ok(row)
    }

    pub async fn delete_action(&self, id: &str) -> Result<bool> {
        let aid = id.to_string();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute("DELETE FROM racer_actions WHERE id = ?1", params![aid])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    // ---- racer_announces CRUD & bounded 2,000-row ring pruning ----

    pub async fn insert_announce_and_prune(
        &self,
        row: &RacerAnnounceRow,
        max_rows: usize,
    ) -> Result<()> {
        let r = row.clone();
        let cap = max_rows.clamp(1, MAX_RACER_ANNOUNCES_ROWS);
        let summary_str = serde_json::to_string(&r.action_summary)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO racer_announces (
                        id, network_id, tracker_key, channel, sender, title, category,
                        size_bytes, is_freeleech, is_fasttorrent, uploader, info_hash,
                        download_locator, matched_filter_id, matched_filter_name,
                        decision, rejection_reason, action_summary_json, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
                     ON CONFLICT(id) DO UPDATE SET
                        matched_filter_id = excluded.matched_filter_id,
                        matched_filter_name = excluded.matched_filter_name,
                        decision = excluded.decision,
                        rejection_reason = excluded.rejection_reason,
                        action_summary_json = excluded.action_summary_json",
                    params![
                        r.id,
                        r.network_id,
                        r.tracker_key,
                        r.channel,
                        r.sender,
                        strip_irc_formatting(&r.title),
                        r.category,
                        i64::try_from(r.size_bytes).unwrap_or(i64::MAX),
                        i64::from(r.is_freeleech),
                        i64::from(r.is_fasttorrent),
                        r.uploader,
                        r.info_hash,
                        r.download_locator,
                        r.matched_filter_id,
                        r.matched_filter_name,
                        r.decision,
                        r.rejection_reason,
                        summary_str,
                        r.created_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                let total_rows: i64 = tx
                    .query_row("SELECT COUNT(1) FROM racer_announces", [], |row| row.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let total = usize::try_from(total_rows).unwrap_or(0);

                if total > cap {
                    let need_delete = total - cap;
                    let mut delete_rowids = Vec::with_capacity(need_delete);
                    {
                        let mut stmt = tx
                            .prepare(
                                "SELECT rowid, id, decision, action_summary_json
                                 FROM racer_announces
                                 ORDER BY created_at ASC, rowid ASC",
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut rows = stmt
                            .query([])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        while let Some(row) =
                            rows.next().map_err(|e| MonarrError::Database(e.to_string()))?
                        {
                            let rowid: i64 =
                                row.get(0).map_err(|e| MonarrError::Database(e.to_string()))?;
                            if r.decision == "matched" {
                                let row_id = row
                                    .get::<_, String>(1)
                                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                                if row_id == r.id {
                                    continue;
                                }
                            }
                            let decision = row
                                .get::<_, String>(2)
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            if decision == "matched" {
                                let action_summary = row
                                    .get::<_, Option<String>>(3)
                                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                                if action_summary
                                    .as_deref()
                                    .is_some_and(is_pending_action_summary_json)
                                {
                                    continue;
                                }
                            }
                            delete_rowids.push(rowid);
                            if delete_rowids.len() >= need_delete {
                                break;
                            }
                        }
                    }

                    if r.decision == "matched" && delete_rowids.len() < need_delete {
                        return Err(MonarrError::Database(format!(
                            "racer_announces capacity ({cap}) exhausted by pending matched intents"
                        )));
                    }

                    if !delete_rowids.is_empty() {
                        let mut del_stmt = tx
                            .prepare("DELETE FROM racer_announces WHERE rowid = ?1")
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        for rowid in delete_rowids {
                            del_stmt
                                .execute(params![rowid])
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                        }
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn update_announce_actions(
        &self,
        announce_id: &str,
        summary: &[ActionExecutionSummary],
    ) -> Result<()> {
        let aid = announce_id.to_string();
        let summary_str =
            serde_json::to_string(summary).map_err(|e| MonarrError::Database(e.to_string()))?;
        self.db
            .with_conn(move |conn| {
                let updated = conn
                    .execute(
                        "UPDATE racer_announces SET action_summary_json = ?2 WHERE id = ?1",
                        params![aid, summary_str],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if updated == 0 {
                    return Err(MonarrError::NotFound(format!(
                        "racer_announces row '{aid}' not found"
                    )));
                }
                Ok(())
            })
            .await
    }

    pub async fn get_announce(&self, id: &str) -> Result<Option<RacerAnnounceRow>> {
        let aid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT id, network_id, tracker_key, channel, sender, title, category,
                            size_bytes, is_freeleech, is_fasttorrent, uploader, info_hash,
                            download_locator, matched_filter_id, matched_filter_name,
                            decision, rejection_reason, action_summary_json, created_at
                     FROM racer_announces WHERE id = ?1",
                    params![aid],
                    map_announce_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn query_announces(&self, q: &RacerAnnounceQuery) -> Result<Vec<RacerAnnounceRow>> {
        let query = q.clone();
        self.db
            .with_conn(move |conn| {
                let limit = i64::try_from(
                    query
                        .limit
                        .unwrap_or(50)
                        .clamp(1, MAX_RACER_ANNOUNCES_QUERY_LIMIT),
                )
                .unwrap_or(50);
                let offset = i64::try_from(query.offset.unwrap_or(0)).unwrap_or(0);
                let title_like = query
                    .q
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("%{}%", s.to_ascii_lowercase()));
                let tracker = query
                    .tracker_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                let decision = query
                    .decision
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                let filter_id = query
                    .filter_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);

                let mut stmt = conn
                    .prepare(
                        "SELECT id, network_id, tracker_key, channel, sender, title, category,
                                size_bytes, is_freeleech, is_fasttorrent, uploader, info_hash,
                                download_locator, matched_filter_id, matched_filter_name,
                                decision, rejection_reason, action_summary_json, created_at
                         FROM racer_announces
                         WHERE (?1 IS NULL OR lower(tracker_key) = ?1)
                           AND (?2 IS NULL OR lower(decision) = ?2)
                           AND (?3 IS NULL OR matched_filter_id = ?3)
                           AND (?4 IS NULL OR lower(title) LIKE ?4)
                         ORDER BY created_at DESC, rowid DESC
                         LIMIT ?5 OFFSET ?6",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let rows = stmt
                    .query_map(
                        params![tracker, decision, filter_id, title_like, limit, offset],
                        map_announce_row,
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn announce_stats(&self) -> Result<RacerAnnounceStats> {
        let cutoff = (Utc::now() - ChronoDuration::hours(24)).to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let mut stats = RacerAnnounceStats::default();
                {
                    let mut stmt = conn
                        .prepare(
                            "SELECT decision, COUNT(1)
                             FROM racer_announces
                             WHERE created_at >= ?1
                             GROUP BY decision",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![cutoff], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        let (dec, cnt) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                        let u = u64::try_from(cnt).unwrap_or(0);
                        stats.total_24h = stats.total_24h.saturating_add(u);
                        stats.by_decision.insert(dec, u);
                    }
                }
                {
                    let mut stmt = conn
                        .prepare(
                            "SELECT tracker_key, COUNT(1)
                             FROM racer_announces
                             WHERE created_at >= ?1
                             GROUP BY tracker_key",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![cutoff], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        let (tr, cnt) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                        stats.by_tracker.insert(tr, u64::try_from(cnt).unwrap_or(0));
                    }
                }
                Ok(stats)
            })
            .await
    }

    pub async fn is_duplicate_announce(
        &self,
        tracker_key: &str,
        title: &str,
        info_hash: Option<&str>,
        window_hours: i64,
    ) -> Result<bool> {
        let tk = tracker_key.trim().to_ascii_lowercase();
        let tl = title.trim().to_ascii_lowercase();
        let ih = info_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let cutoff = (Utc::now() - ChronoDuration::hours(window_hours.max(1))).to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(1)
                         FROM racer_announces
                         WHERE lower(tracker_key) = ?1
                           AND created_at >= ?2
                           AND decision = 'matched'
                           AND (lower(title) = ?3 OR (?4 IS NOT NULL AND lower(info_hash) = ?4))",
                        params![tk, cutoff, tl, ih],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(count > 0)
            })
            .await
    }

    /// Bounded query of recent accepted `decision = 'matched'` announces since `since`
    /// for restoring in-memory dedup history on fresh boot (newest first).
    pub async fn list_matched_announces_since(
        &self,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<RacerAnnounceRow>> {
        let cap = limit.clamp(1, MAX_RACER_ANNOUNCES_ROWS);
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, network_id, tracker_key, channel, sender, title, category,
                                size_bytes, is_freeleech, is_fasttorrent, uploader, info_hash,
                                download_locator, matched_filter_id, matched_filter_name,
                                decision, rejection_reason, action_summary_json, created_at, rowid
                         FROM racer_announces
                         WHERE decision = 'matched'
                         ORDER BY rowid DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| map_accepted_matched_announce_row(row, since))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut accepted = Vec::new();
                for r in rows {
                    if let Some(item) = r.map_err(|e| MonarrError::Database(e.to_string()))? {
                        accepted.push(item);
                    }
                }
                accepted.sort_by(|a, b| {
                    b.1.created_at
                        .cmp(&a.1.created_at)
                        .then_with(|| b.0.cmp(&a.0))
                });
                accepted.truncate(cap);
                Ok(accepted.into_iter().map(|(_, row)| row).collect())
            })
            .await
    }

    // ---- Durable action hourly rate budgets, dedup receipts & shared reservations ----

    /// Atomically evaluate and (when `!dry_run`) record a per-action / per-tracker hourly grab hit
    /// in SQLite `kv_settings` so restarts never reset hourly action budgets and dry-run previews
    /// never mutate tracker accounting.
    pub async fn try_consume_action_hourly_budget(
        &self,
        action_id: &str,
        tracker_key: &str,
        max_per_hour: Option<u32>,
        max_per_tracker_per_hour: Option<u32>,
        dry_run: bool,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        if max_per_hour.is_none() && max_per_tracker_per_hour.is_none() {
            return Ok(true);
        }
        let kv_key = format!("{KV_RACER_ACTION_HOURLY_PREFIX}{action_id}");
        let norm_tracker = tracker_key.trim().to_ascii_lowercase();
        let wall_now = now.timestamp();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut hits = load_kv_vec_tx::<ActionRateHit>(&tx, &kv_key)?;
                prune_and_clamp_rate_hits(&mut hits, wall_now);

                if let Some(cap) = max_per_hour {
                    if cap == 0 || hits.len() >= cap as usize {
                        tx.commit()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        return Ok(false);
                    }
                }
                if let Some(t_cap) = max_per_tracker_per_hour {
                    let tracker_count = hits
                        .iter()
                        .filter(|h| h.tracker_key == norm_tracker)
                        .count();
                    if t_cap == 0 || tracker_count >= t_cap as usize {
                        tx.commit()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        return Ok(false);
                    }
                }

                if !dry_run {
                    hits.push(ActionRateHit {
                        tracker_key: norm_tracker,
                        at_epoch_secs: wall_now,
                    });
                    let val = serde_json::to_value(&hits)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Database::set_kv_tx(&tx, &kv_key, &val)?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(true)
            })
            .await
    }

    /// Release a single previously recorded hourly budget hit (e.g. when a pre-submission
    /// duplicate reservation or policy gate blocks execution before contacting any external peer).
    pub async fn release_action_hourly_hit(
        &self,
        action_id: &str,
        tracker_key: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let kv_key = format!("{KV_RACER_ACTION_HOURLY_PREFIX}{action_id}");
        let norm_tracker = tracker_key.trim().to_ascii_lowercase();
        let target_ts = at.timestamp();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut hits = load_kv_vec_tx::<ActionRateHit>(&tx, &kv_key)?;
                if let Some(pos) = hits
                    .iter()
                    .rposition(|h| h.tracker_key == norm_tracker && h.at_epoch_secs == target_ts)
                {
                    hits.remove(pos);
                    let val = serde_json::to_value(&hits)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Database::set_kv_tx(&tx, &kv_key, &val)?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    /// Inspect active sliding-window hourly hits for `action_id` at timestamp `now`.
    pub async fn list_action_hourly_hits(
        &self,
        action_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<ActionRateHit>> {
        let kv_key = format!("{KV_RACER_ACTION_HOURLY_PREFIX}{action_id}");
        let wall_now = now.timestamp();
        self.db
            .with_conn(move |conn| {
                let mut hits = load_kv_vec_conn::<ActionRateHit>(conn, &kv_key)?;
                prune_and_clamp_rate_hits(&mut hits, wall_now);
                Ok(hits)
            })
            .await
    }

    /// Atomically claim a durable `"pending"` action dedup receipt for `(action_id, announce_id/title/hash)`.
    /// Returns `Ok(Some(existing))` if an active `"pending"` or `"succeeded"` receipt already matches
    /// within `window_secs`, preventing double-grabs across reconnects and restarts.
    /// Returns `Ok(None)` when a fresh `"pending"` receipt was recorded.
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_action_dedup_receipt(
        &self,
        action_id: &str,
        tracker_key: &str,
        announce_id: &str,
        title: &str,
        info_hash: Option<&str>,
        window_secs: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<ActionDedupReceipt>> {
        let kv_key = format!("{KV_RACER_ACTION_DEDUP_PREFIX}{action_id}");
        let aid = action_id.to_string();
        let norm_tracker = tracker_key.trim().to_ascii_lowercase();
        let ann_id = announce_id.trim().to_string();
        let norm_title = title.trim().to_ascii_lowercase();
        let norm_hash = normalize_opt_hash(info_hash);
        let wall_now = now.timestamp();
        let ttl = window_secs.max(60);

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut receipts = load_kv_vec_tx::<ActionDedupReceipt>(&tx, &kv_key)?;
                let cutoff = wall_now.saturating_sub(ttl);
                receipts.retain(|r| r.updated_at_epoch_secs >= cutoff);

                if let Some(existing) = receipts.iter().find(|r| {
                    matches!(r.status.as_str(), "pending" | "succeeded")
                        && (r.announce_id == ann_id
                            || (r.tracker_key == norm_tracker
                                && (r.title == norm_title
                                    || norm_hash.as_deref().is_some_and(|h| {
                                        r.info_hash.as_deref() == Some(h)
                                            || r.transfer_hash.as_deref() == Some(h)
                                    }))))
                }) {
                    let dup = existing.clone();
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(Some(dup));
                }

                receipts.push(ActionDedupReceipt {
                    action_id: aid,
                    tracker_key: norm_tracker,
                    announce_id: ann_id,
                    title: norm_title,
                    info_hash: norm_hash,
                    status: "pending".to_string(),
                    transfer_hash: None,
                    updated_at_epoch_secs: wall_now,
                });
                if receipts.len() > MAX_ACTION_DEDUP_RECEIPTS {
                    let drain_count = receipts.len() - MAX_ACTION_DEDUP_RECEIPTS;
                    receipts.drain(0..drain_count);
                }
                let val = serde_json::to_value(&receipts)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::set_kv_tx(&tx, &kv_key, &val)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(None)
            })
            .await
    }

    /// Finalize a claimed action dedup receipt: marks `"succeeded"` (attaching optional `transfer_hash`)
    /// or removes the `"pending"` claim on failure so transient errors do not poison future retries.
    pub async fn finalize_action_dedup_receipt(
        &self,
        action_id: &str,
        announce_id: &str,
        succeeded: bool,
        transfer_hash: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let kv_key = format!("{KV_RACER_ACTION_DEDUP_PREFIX}{action_id}");
        let ann_id = announce_id.trim().to_string();
        let norm_hash = normalize_opt_hash(transfer_hash);
        let wall_now = now.timestamp();

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut receipts = load_kv_vec_tx::<ActionDedupReceipt>(&tx, &kv_key)?;
                let mut changed = false;
                if succeeded {
                    if let Some(rec) = receipts.iter_mut().rev().find(|r| r.announce_id == ann_id) {
                        rec.status = "succeeded".to_string();
                        if norm_hash.is_some() {
                            rec.transfer_hash = norm_hash.clone();
                            if rec.info_hash.is_none() {
                                rec.info_hash = norm_hash;
                            }
                        }
                        rec.updated_at_epoch_secs = wall_now;
                        changed = true;
                    }
                } else {
                    let before = receipts.len();
                    receipts.retain(|r| !(r.announce_id == ann_id && r.status == "pending"));
                    changed = receipts.len() != before;
                }
                if changed {
                    let val = serde_json::to_value(&receipts)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Database::set_kv_tx(&tx, &kv_key, &val)?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn list_action_dedup_receipts(
        &self,
        action_id: &str,
    ) -> Result<Vec<ActionDedupReceipt>> {
        let kv_key = format!("{KV_RACER_ACTION_DEDUP_PREFIX}{action_id}");
        self.db
            .with_conn(move |conn| load_kv_vec_conn::<ActionDedupReceipt>(conn, &kv_key))
            .await
    }

    /// Check whether `torrent_attempts` already holds an active (`ended_at IS NULL`) reservation
    /// for `info_hash` (e.g., from P03 RSS/search or manual admission).
    pub async fn active_torrent_attempt_job_for_hash(
        &self,
        info_hash: &str,
    ) -> Result<Option<String>> {
        let Some(norm_hash) = normalize_opt_hash(Some(info_hash)) else {
            return Ok(None);
        };
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT job_id FROM torrent_attempts
                     WHERE lower(info_hash) = ?1 AND ended_at IS NULL
                     LIMIT 1",
                    params![norm_hash],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    /// Atomically claim a shared release/hash reservation reconciled against both active
    /// `torrent_attempts` rows and durable `kv_settings["racer.shared_reservations"]`.
    /// Returns `Ok(Some(existing))` if already reserved/committed, or `Ok(None)` when claimed.
    pub async fn claim_shared_release_reservation(
        &self,
        reservation_id: &str,
        tracker_key: &str,
        title: &str,
        info_hash: Option<&str>,
        window_secs: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<SharedReleaseReservation>> {
        let res_id = reservation_id.trim().to_string();
        let norm_tracker = tracker_key.trim().to_ascii_lowercase();
        let norm_title = title.trim().to_ascii_lowercase();
        let norm_hash = normalize_opt_hash(info_hash);
        let wall_now = now.timestamp();
        let ttl = window_secs.max(60);

        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if let Some(ref h) = norm_hash {
                    let active_attempt: Option<String> = tx
                        .query_row(
                            "SELECT job_id FROM torrent_attempts
                             WHERE lower(info_hash) = ?1 AND ended_at IS NULL
                             LIMIT 1",
                            params![h],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(job_id) = active_attempt {
                        tx.commit()
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        return Ok(Some(SharedReleaseReservation {
                            reservation_id: job_id,
                            tracker_key: norm_tracker,
                            title: norm_title,
                            info_hash: Some(h.clone()),
                            status: "torrent_attempt".to_string(),
                            updated_at_epoch_secs: wall_now,
                        }));
                    }
                }

                let mut items =
                    load_kv_vec_tx::<SharedReleaseReservation>(&tx, KV_RACER_SHARED_RESERVATIONS)?;
                let cutoff = wall_now.saturating_sub(ttl);
                items.retain(|r| r.updated_at_epoch_secs >= cutoff);

                if let Some(existing) = items.iter().find(|r| {
                    (r.tracker_key == norm_tracker && r.title == norm_title)
                        || norm_hash
                            .as_deref()
                            .is_some_and(|h| r.info_hash.as_deref() == Some(h))
                }) {
                    let conflict = existing.clone();
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(Some(conflict));
                }

                items.push(SharedReleaseReservation {
                    reservation_id: res_id,
                    tracker_key: norm_tracker,
                    title: norm_title,
                    info_hash: norm_hash,
                    status: "reserved".to_string(),
                    updated_at_epoch_secs: wall_now,
                });
                if items.len() > MAX_SHARED_RESERVATIONS {
                    let drain_count = items.len() - MAX_SHARED_RESERVATIONS;
                    items.drain(0..drain_count);
                }
                let val = serde_json::to_value(&items)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::set_kv_tx(&tx, KV_RACER_SHARED_RESERVATIONS, &val)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(None)
            })
            .await
    }

    pub async fn commit_canonical_reservation(
        &self,
        reservation_id: &str,
        expected_claim_revision: Option<i64>,
        info_hash: &str,
    ) -> Result<bool> {
        let rid = reservation_id.trim().to_string();
        if rid.is_empty() {
            return Ok(false);
        }
        let norm_hash = normalize_opt_hash(Some(info_hash)).unwrap_or_default();
        self.db
            .with_conn(move |conn| {
                let now = Utc::now().to_rfc3339();
                let changed = conn
                    .execute(
                        "UPDATE release_reservations
                         SET state = 'accepted',
                             info_hash = COALESCE(NULLIF(?1, ''), info_hash),
                             lease_until_ms = 0,
                             updated_at = ?2
                         WHERE reservation_id = ?3
                           AND ended_at IS NULL
                           AND state IN ('reserved', 'fetching', 'submitting', 'unknown', 'accepted')
                           AND (?4 IS NULL OR claim_revision = ?4)",
                        params![norm_hash, now, rid, expected_claim_revision],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(changed == 1)
            })
            .await
    }

    pub async fn commit_shared_release_reservation(
        &self,
        reservation_id: &str,
        info_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let res_id = reservation_id.trim().to_string();
        let norm_hash = normalize_opt_hash(Some(info_hash));
        let wall_now = now.timestamp();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut items =
                    load_kv_vec_tx::<SharedReleaseReservation>(&tx, KV_RACER_SHARED_RESERVATIONS)?;
                if let Some(rec) = items.iter_mut().rev().find(|r| r.reservation_id == res_id) {
                    rec.status = "committed".to_string();
                    if norm_hash.is_some() {
                        rec.info_hash = norm_hash;
                    }
                    rec.updated_at_epoch_secs = wall_now;
                    let val = serde_json::to_value(&items)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Database::set_kv_tx(&tx, KV_RACER_SHARED_RESERVATIONS, &val)?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn release_shared_release_reservation(&self, reservation_id: &str) -> Result<()> {
        let res_id = reservation_id.trim().to_string();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut items =
                    load_kv_vec_tx::<SharedReleaseReservation>(&tx, KV_RACER_SHARED_RESERVATIONS)?;
                let before = items.len();
                items.retain(|r| !(r.reservation_id == res_id && r.status == "reserved"));
                if items.len() != before {
                    let val = serde_json::to_value(&items)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Database::set_kv_tx(&tx, KV_RACER_SHARED_RESERVATIONS, &val)?;
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn is_release_blocklisted(
        &self,
        info_hash: Option<&str>,
        canonical_release_key: Option<&str>,
        source_locator_key: Option<&str>,
        release_title: &str,
    ) -> Result<bool> {
        self.db
            .is_canonical_release_blocklisted(
                info_hash,
                canonical_release_key,
                source_locator_key,
                release_title,
            )
            .await
    }
}

fn normalize_opt_hash(raw: Option<&str>) -> Option<String> {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn prune_and_clamp_rate_hits(hits: &mut Vec<ActionRateHit>, wall_now: i64) {
    let max_allowed = wall_now.saturating_add(FUTURE_CLOCK_CLAMP_SECS);
    let cutoff = wall_now.saturating_sub(HOURLY_WINDOW_SECS);
    for hit in hits.iter_mut() {
        if hit.at_epoch_secs > max_allowed {
            hit.at_epoch_secs = max_allowed;
        }
    }
    hits.retain(|h| h.at_epoch_secs >= cutoff);
    hits.sort_by_key(|h| h.at_epoch_secs);
}

fn load_kv_vec_conn<T: serde::de::DeserializeOwned>(
    conn: &Connection,
    key: &str,
) -> Result<Vec<T>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let Some(json_str) = raw else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str::<Vec<T>>(&json_str).unwrap_or_default())
}

fn load_kv_vec_tx<T: serde::de::DeserializeOwned>(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    key: &str,
) -> Result<Vec<T>> {
    load_kv_vec_conn(tx, key)
}

struct SealedSecretWrite {
    key: String,
    ciphertext: Vec<u8>,
    nonce: [u8; 12],
    label: String,
    hint: String,
}

struct PreparedNetworkUpsert {
    row: RacerNetworkRow,
    chans_json: String,
    bots_json: String,
    secrets: Vec<SealedSecretWrite>,
}

fn seal_secret_for_tx(
    vault: Option<&SecretVault>,
    key: String,
    secret: &SecretString,
    label: String,
) -> Result<Option<SealedSecretWrite>> {
    let plain = secret.expose_secret().trim();
    if plain.is_empty() {
        return Ok(None);
    }
    let vault = vault.ok_or_else(|| {
        MonarrError::Config(format!(
            "cannot persist secret '{key}' without an initialized SecretVault"
        ))
    })?;
    let (ciphertext, nonce) = vault.seal(&key, plain)?;
    let hint = mask_secret_hint(plain);
    Ok(Some(SealedSecretWrite {
        key,
        ciphertext,
        nonce,
        label,
        hint,
    }))
}

fn prepare_network_upsert_with_vault(
    vault: Option<&SecretVault>,
    req: RacerNetworkUpsert,
) -> Result<PreparedNetworkUpsert> {
    validate_network_upsert(&req)?;
    let id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(generate_announce_id);
    let auth_method = req.auth_method.trim().to_ascii_lowercase();
    let mut vault_secret_key = req
        .vault_secret_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let mut secrets = Vec::new();
    if let Some(ref pw) = req.password {
        if !pw.expose_secret().trim().is_empty() {
            let slot = vault_secret_key
                .clone()
                .unwrap_or_else(|| format!("irc.{id}.{auth_method}_password"));
            if let Some(sealed) = seal_secret_for_tx(
                vault,
                slot.clone(),
                pw,
                format!("IRC {} ({})", req.name, auth_method),
            )? {
                secrets.push(sealed);
                vault_secret_key = Some(slot);
            }
        }
    }
    if let Some(ref inv) = req.invite_command {
        if let Some(sealed) = seal_secret_for_tx(
            vault,
            format!("irc.{id}.invite_command"),
            inv,
            format!("IRC {} invite command", req.name),
        )? {
            secrets.push(sealed);
        }
    }

    let row = RacerNetworkRow {
        id,
        name: req.name.trim().to_string(),
        enabled: req.enabled,
        definition_id: req.definition_id.trim().to_ascii_lowercase(),
        indexer_id: req
            .indexer_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        server: req.server.trim().to_string(),
        port: req.port,
        use_tls: req.use_tls,
        nick: req.nick.trim().to_string(),
        auth_method,
        vault_secret_key,
        channels: req
            .channels
            .into_iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect(),
        announce_bots: req
            .announce_bots
            .into_iter()
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty())
            .collect(),
        reconnect_delay_secs: req.reconnect_delay_secs.max(1),
        max_reconnect_delay_secs: req
            .max_reconnect_delay_secs
            .max(req.reconnect_delay_secs.max(1)),
        source: req.source.trim().to_string(),
        invite_bot: req
            .invite_bot
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        updated_at: Utc::now(),
    };
    let chans_json =
        serde_json::to_string(&row.channels).map_err(|e| MonarrError::Database(e.to_string()))?;
    let bots_json = serde_json::to_string(&row.announce_bots)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(PreparedNetworkUpsert {
        row,
        chans_json,
        bots_json,
        secrets,
    })
}

fn ensure_racer_networks_invite_bot_column(conn: &Connection) -> Result<()> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(racer_networks)")
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut has_invite_bot = false;
    for c in cols {
        if c.map_err(|e| MonarrError::Database(e.to_string()))?
            .eq_ignore_ascii_case("invite_bot")
        {
            has_invite_bot = true;
            break;
        }
    }
    drop(stmt);
    if !has_invite_bot {
        conn.execute("ALTER TABLE racer_networks ADD COLUMN invite_bot TEXT", [])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
    }
    Ok(())
}

fn exec_network_upsert(conn: &Connection, prepared: &PreparedNetworkUpsert) -> Result<()> {
    ensure_racer_networks_invite_bot_column(conn)?;
    let r = &prepared.row;
    conn.execute(
        "INSERT INTO racer_networks (
            id, name, enabled, definition_id, indexer_id, server, port,
            use_tls, nick, auth_method, vault_secret_key, channels_json,
            announce_bots_json, reconnect_delay_secs, max_reconnect_delay_secs,
            source, updated_at, invite_bot
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            enabled = excluded.enabled,
            definition_id = excluded.definition_id,
            indexer_id = excluded.indexer_id,
            server = excluded.server,
            port = excluded.port,
            use_tls = excluded.use_tls,
            nick = excluded.nick,
            auth_method = excluded.auth_method,
            vault_secret_key = COALESCE(excluded.vault_secret_key, racer_networks.vault_secret_key),
            channels_json = excluded.channels_json,
            announce_bots_json = excluded.announce_bots_json,
            reconnect_delay_secs = excluded.reconnect_delay_secs,
            max_reconnect_delay_secs = excluded.max_reconnect_delay_secs,
            source = excluded.source,
            updated_at = excluded.updated_at,
            invite_bot = excluded.invite_bot",
        params![
            r.id,
            r.name,
            i64::from(r.enabled),
            r.definition_id,
            r.indexer_id,
            r.server,
            i64::from(r.port),
            i64::from(r.use_tls),
            r.nick,
            r.auth_method,
            r.vault_secret_key,
            prepared.chans_json,
            prepared.bots_json,
            i64::try_from(r.reconnect_delay_secs).unwrap_or(60),
            i64::try_from(r.max_reconnect_delay_secs).unwrap_or(600),
            r.source,
            r.updated_at.to_rfc3339(),
            r.invite_bot,
        ],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;

    for s in &prepared.secrets {
        Database::upsert_vault_secret_on_conn(
            conn,
            &s.key,
            &s.ciphertext,
            &s.nonce,
            &s.label,
            &s.hint,
        )?;
    }
    Ok(())
}

/// Returns true only for vault keys generated and owned by `network_id` (`irc.<id>.*`).
pub fn is_owned_generated_network_secret_key(network_id: &str, key: &str) -> bool {
    let Some(suffix) = key
        .strip_prefix("irc.")
        .and_then(|rest| rest.strip_prefix(network_id))
        .and_then(|rest| rest.strip_prefix('.'))
    else {
        return false;
    };
    matches!(
        suffix,
        "invite_command"
            | "none_password"
            | "nickserv_password"
            | "sasl_plain_password"
            | "sasl_external_password"
            | "server_pass_password"
    )
}

fn toml_network_to_upsert(net: &IrcNetworkConfig) -> RacerNetworkUpsert {
    let (auth_method, password) = if let Some(ref pw) = net.sasl_password {
        ("sasl_plain".to_string(), Some(pw.clone()))
    } else if let Some(ref pw) = net.nickserv_password {
        ("nickserv".to_string(), Some(pw.clone()))
    } else {
        ("none".to_string(), None)
    };
    RacerNetworkUpsert {
        id: None,
        name: net.name.clone(),
        enabled: true,
        definition_id: net
            .tracker_preset
            .clone()
            .unwrap_or_else(|| "generic".to_string()),
        indexer_id: None,
        server: net.server.clone(),
        port: net.port,
        use_tls: net.use_tls,
        nick: net.nick.clone(),
        auth_method,
        vault_secret_key: None,
        channels: net.channels.clone(),
        announce_bots: net.announce_bot.clone().into_iter().collect(),
        reconnect_delay_secs: net.reconnect_delay_secs,
        max_reconnect_delay_secs: net.max_reconnect_delay_secs,
        source: "toml_migrated".to_string(),
        password,
        invite_bot: net.invite_bot.clone(),
        invite_command: net.invite_command.clone(),
    }
}

fn map_network_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<RacerNetworkRow> {
    let chans_s: String = row.get(11)?;
    let bots_s: String = row.get(12)?;
    let upd_s: String = row.get(16)?;
    Ok(RacerNetworkRow {
        id: row.get(0)?,
        name: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        definition_id: row.get(3)?,
        indexer_id: row.get(4)?,
        server: row.get(5)?,
        port: u16::try_from(row.get::<_, i64>(6)?).unwrap_or(6697),
        use_tls: row.get::<_, i64>(7)? != 0,
        nick: row.get(8)?,
        auth_method: row.get(9)?,
        vault_secret_key: row.get(10)?,
        channels: serde_json::from_str(&chans_s).unwrap_or_default(),
        announce_bots: serde_json::from_str(&bots_s).unwrap_or_default(),
        reconnect_delay_secs: u64::try_from(row.get::<_, i64>(13)?).unwrap_or(60),
        max_reconnect_delay_secs: u64::try_from(row.get::<_, i64>(14)?).unwrap_or(600),
        source: row.get(15)?,
        invite_bot: row.get(17)?,
        updated_at: DateTime::parse_from_rfc3339(&upd_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn map_action_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<RacerActionRow> {
    let cfg_s: String = row.get(11)?;
    let upd_s: String = row.get(12)?;
    let max_grabs: Option<i64> = row.get(8)?;
    Ok(RacerActionRow {
        id: row.get(0)?,
        filter_id: row.get(1)?,
        name: row.get(2)?,
        action_type: row.get(3)?,
        enabled: row.get::<_, i64>(4)? != 0,
        priority: i32::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
        continue_on_error: row.get::<_, i64>(6)? != 0,
        delay_secs: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
        max_grabs_per_hour: max_grabs.and_then(|v| u32::try_from(v).ok()),
        retry_max: u32::try_from(row.get::<_, i64>(9)?).unwrap_or(1),
        retry_backoff_secs: u64::try_from(row.get::<_, i64>(10)?).unwrap_or(5),
        config_json: serde_json::from_str(&cfg_s).unwrap_or_else(|_| serde_json::json!({})),
        updated_at: DateTime::parse_from_rfc3339(&upd_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn is_pending_action_summary_json(summary_json: &str) -> bool {
    serde_json::from_str::<Vec<ActionExecutionSummary>>(summary_json)
        .map(|summary| summary.iter().any(|s| s.status == "pending"))
        .unwrap_or(false)
}

fn is_accepted_action_summary(summary: &[ActionExecutionSummary]) -> bool {
    summary.is_empty()
        || summary
            .iter()
            .any(|s| matches!(s.status.as_str(), "succeeded" | "pending"))
}

fn map_accepted_matched_announce_row(
    row: &monarr_db::rusqlite::Row<'_>,
    since: DateTime<Utc>,
) -> monarr_db::rusqlite::Result<Option<(i64, RacerAnnounceRow)>> {
    let summary_opt: Option<String> = row.get(17)?;
    let created_opt: Option<String> = row.get(18)?;
    let rowid: i64 = row.get(19)?;

    let Some(summary_s) = summary_opt else {
        return Ok(None);
    };
    let Ok(action_summary) = serde_json::from_str::<Vec<ActionExecutionSummary>>(&summary_s) else {
        return Ok(None);
    };
    if !is_accepted_action_summary(&action_summary) {
        return Ok(None);
    }

    let Some(created_s) = created_opt else {
        return Ok(None);
    };
    let Ok(created_at) =
        DateTime::parse_from_rfc3339(created_s.trim()).map(|d| d.with_timezone(&Utc))
    else {
        return Ok(None);
    };
    if created_at < since {
        return Ok(None);
    }

    build_announce_row(row, action_summary, created_at).map(|r| Some((rowid, r)))
}

fn map_announce_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<RacerAnnounceRow> {
    let summary_s: String = row.get(17)?;
    let created_s: String = row.get(18)?;
    let action_summary = serde_json::from_str(&summary_s).unwrap_or_default();
    let created_at = DateTime::parse_from_rfc3339(&created_s)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());
    build_announce_row(row, action_summary, created_at)
}

fn build_announce_row(
    row: &monarr_db::rusqlite::Row<'_>,
    action_summary: Vec<ActionExecutionSummary>,
    created_at: DateTime<Utc>,
) -> monarr_db::rusqlite::Result<RacerAnnounceRow> {
    Ok(RacerAnnounceRow {
        id: row.get(0)?,
        network_id: row.get(1)?,
        tracker_key: row.get(2)?,
        channel: row.get(3)?,
        sender: row.get(4)?,
        title: row.get(5)?,
        category: row.get(6)?,
        size_bytes: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
        is_freeleech: row.get::<_, i64>(8)? != 0,
        is_fasttorrent: row.get::<_, i64>(9)? != 0,
        uploader: row.get(10)?,
        info_hash: row.get(11)?,
        download_locator: row.get(12)?,
        matched_filter_id: row.get(13)?,
        matched_filter_name: row.get(14)?,
        decision: row.get(15)?,
        rejection_reason: row.get(16)?,
        action_summary,
        created_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    async fn insert_raw_announce(
        store: &RacerStore,
        id: &str,
        decision: &str,
        summary_json: &str,
        created_at: &str,
    ) {
        let id = id.to_string();
        let decision = decision.to_string();
        let summary_json = summary_json.to_string();
        let created_at = created_at.to_string();
        store
            .db()
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO racer_announces (
                        id, network_id, tracker_key, channel, sender, title, category,
                        size_bytes, is_freeleech, is_fasttorrent, uploader, info_hash,
                        download_locator, matched_filter_id, matched_filter_name,
                        decision, rejection_reason, action_summary_json, created_at
                     ) VALUES (?1, 'ptp', 'ptp', '#announce', 'bot', ?1, NULL,
                               1024, 1, 0, NULL, NULL,
                               'irc://ptp/torrent/1', 'f-1', 'PTP',
                               ?2, NULL, ?3, ?4)",
                    params![id, decision, summary_json, created_at],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn matched_history_filters_before_limit() {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let store = RacerStore::new(db);
        let base = Utc::now();
        let since = base - ChronoDuration::hours(2);
        let plus_2h = FixedOffset::east_opt(2 * 3600).unwrap();
        let minus_5h = FixedOffset::west_opt(5 * 3600).unwrap();
        let plus_5h = FixedOffset::east_opt(5 * 3600).unwrap();

        let summary = |status: &str| {
            serde_json::to_string(&vec![ActionExecutionSummary {
                action_id: "act-1".to_string(),
                action_type: "transfer_client".to_string(),
                status: status.to_string(),
                latency_ms: 10,
                detail: None,
            }])
            .unwrap()
        };

        // Accepted rows with mixed RFC3339 offsets (newest-first order: -5m, -10m, -15m, -30m).
        insert_raw_announce(
            &store,
            "acc-pending-neg5h",
            "matched",
            &summary("pending"),
            &(base - ChronoDuration::minutes(5))
                .with_timezone(&minus_5h)
                .to_rfc3339(),
        )
        .await;
        insert_raw_announce(
            &store,
            "acc-succeeded-plus2h",
            "matched",
            &summary("succeeded"),
            &(base - ChronoDuration::minutes(10))
                .with_timezone(&plus_2h)
                .to_rfc3339(),
        )
        .await;
        insert_raw_announce(
            &store,
            "acc-legacy-utc",
            "matched",
            "[]",
            &(base - ChronoDuration::minutes(15)).to_rfc3339(),
        )
        .await;
        insert_raw_announce(
            &store,
            "acc-older-4th",
            "matched",
            &summary("succeeded"),
            &(base - ChronoDuration::minutes(30)).to_rfc3339(),
        )
        .await;

        // Accepted row before `since` whose +05:00 local string would sort >= `since` if compared as text.
        insert_raw_announce(
            &store,
            "acc-before-since-plus5h",
            "matched",
            "[]",
            &(since - ChronoDuration::minutes(1))
                .with_timezone(&plus_5h)
                .to_rfc3339(),
        )
        .await;

        // Many more recent rejected/failed/dry_run/malformed/invalid-ts rows than `limit = 3`.
        for i in 0..4 {
            let ts = (base - ChronoDuration::seconds(i)).to_rfc3339();
            insert_raw_announce(
                &store,
                &format!("fail-{i}"),
                "matched",
                &summary("failed"),
                &ts,
            )
            .await;
            insert_raw_announce(
                &store,
                &format!("dry-{i}"),
                "matched",
                &summary("dry_run"),
                &ts,
            )
            .await;
            insert_raw_announce(
                &store,
                &format!("unk-{i}"),
                "matched",
                &summary("unknown"),
                &ts,
            )
            .await;
            insert_raw_announce(&store, &format!("rej-{i}"), "rejected", "[]", &ts).await;
        }
        insert_raw_announce(
            &store,
            "bad-json-1",
            "matched",
            "{not-json",
            &base.to_rfc3339(),
        )
        .await;
        insert_raw_announce(&store, "bad-json-2", "matched", "null", &base.to_rfc3339()).await;
        insert_raw_announce(&store, "bad-ts-empty", "matched", "[]", "").await;
        insert_raw_announce(&store, "bad-ts-str", "matched", "[]", "not-a-timestamp").await;

        let got = store.list_matched_announces_since(since, 3).await.unwrap();
        let ids: Vec<&str> = got.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "acc-pending-neg5h",
                "acc-succeeded-plus2h",
                "acc-legacy-utc"
            ]
        );

        // Utc::MIN_UTC cutoff (u32::MAX dedup_window_hours) must not fail SQLite range checks.
        let all = store
            .list_matched_announces_since(DateTime::<Utc>::MIN_UTC, 10)
            .await
            .unwrap();
        let all_ids: Vec<&str> = all.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            all_ids,
            vec![
                "acc-pending-neg5h",
                "acc-succeeded-plus2h",
                "acc-legacy-utc",
                "acc-older-4th",
                "acc-before-since-plus5h",
            ]
        );
    }

    fn make_announce_row(
        id: &str,
        decision: &str,
        status: Option<&str>,
        created_at: DateTime<Utc>,
    ) -> RacerAnnounceRow {
        let action_summary = status
            .map(|st| {
                vec![ActionExecutionSummary {
                    action_id: "act-1".to_string(),
                    action_type: "transfer_client".to_string(),
                    status: st.to_string(),
                    latency_ms: 0,
                    detail: None,
                }]
            })
            .unwrap_or_default();
        RacerAnnounceRow {
            id: id.to_string(),
            network_id: Some("ptp".to_string()),
            tracker_key: "ptp".to_string(),
            channel: "#announce".to_string(),
            sender: "bot".to_string(),
            title: id.to_string(),
            category: None,
            size_bytes: 1024,
            is_freeleech: true,
            is_fasttorrent: false,
            uploader: None,
            info_hash: None,
            download_locator: "irc://ptp/torrent/1".to_string(),
            matched_filter_id: Some("f-1".to_string()),
            matched_filter_name: Some("PTP".to_string()),
            decision: decision.to_string(),
            rejection_reason: None,
            action_summary,
            created_at,
        }
    }

    async fn count_announces(store: &RacerStore) -> i64 {
        store
            .db()
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(1) FROM racer_announces", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_intent_survives_churn_and_malformed_json_prunes() {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let store = RacerStore::new(db);
        let base = Utc::now();

        let pending = make_announce_row(
            "pending-1",
            "matched",
            Some("pending"),
            base - ChronoDuration::minutes(30),
        );
        store.insert_announce_and_prune(&pending, 2).await.unwrap();

        insert_raw_announce(
            &store,
            "malformed-1",
            "matched",
            "{not-json",
            &(base - ChronoDuration::minutes(20)).to_rfc3339(),
        )
        .await;

        for i in 0..4 {
            let rej = make_announce_row(
                &format!("rej-{i}"),
                "rejected",
                None,
                base + ChronoDuration::seconds(i),
            );
            store.insert_announce_and_prune(&rej, 2).await.unwrap();
        }

        assert_eq!(count_announces(&store).await, 2);
        assert!(store.get_announce("pending-1").await.unwrap().is_some());
        assert!(store.get_announce("malformed-1").await.unwrap().is_none());
        assert!(store.get_announce("rej-3").await.unwrap().is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn insert_matched_fails_with_no_effects_when_pending_fills_cap() {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let store = RacerStore::new(db);
        let base = Utc::now();

        let p1 = make_announce_row("p1", "matched", Some("pending"), base);
        let p2 = make_announce_row(
            "p2",
            "matched",
            Some("pending"),
            base + ChronoDuration::seconds(1),
        );
        store.insert_announce_and_prune(&p1, 2).await.unwrap();
        store.insert_announce_and_prune(&p2, 2).await.unwrap();

        let m3 = make_announce_row(
            "m3",
            "matched",
            Some("pending"),
            base + ChronoDuration::seconds(2),
        );
        assert!(store.insert_announce_and_prune(&m3, 2).await.is_err());
        assert_eq!(count_announces(&store).await, 2);
        assert!(store.get_announce("p1").await.unwrap().is_some());
        assert!(store.get_announce("p2").await.unwrap().is_some());
        assert!(store.get_announce("m3").await.unwrap().is_none());

        let rej = make_announce_row(
            "rej-over",
            "rejected",
            None,
            base + ChronoDuration::seconds(3),
        );
        store.insert_announce_and_prune(&rej, 2).await.unwrap();
        assert_eq!(count_announces(&store).await, 2);
        assert!(store.get_announce("rej-over").await.unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_rows_become_prunable_and_absent_update_fails() {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let store = RacerStore::new(db);
        let base = Utc::now();

        let absent_err = store
            .update_announce_actions("missing-id", &[])
            .await
            .unwrap_err();
        assert!(matches!(absent_err, MonarrError::NotFound(_)));

        let p1 = make_announce_row("p1", "matched", Some("pending"), base);
        let p2 = make_announce_row(
            "p2",
            "matched",
            Some("pending"),
            base + ChronoDuration::seconds(1),
        );
        store.insert_announce_and_prune(&p1, 2).await.unwrap();
        store.insert_announce_and_prune(&p2, 2).await.unwrap();

        store
            .update_announce_actions(
                "p1",
                &[ActionExecutionSummary {
                    action_id: "act-1".to_string(),
                    action_type: "transfer_client".to_string(),
                    status: "succeeded".to_string(),
                    latency_ms: 12,
                    detail: None,
                }],
            )
            .await
            .unwrap();

        let m3 = make_announce_row(
            "m3",
            "matched",
            Some("pending"),
            base + ChronoDuration::seconds(2),
        );
        store.insert_announce_and_prune(&m3, 2).await.unwrap();

        assert_eq!(count_announces(&store).await, 2);
        assert!(store.get_announce("p1").await.unwrap().is_none());
        assert!(store.get_announce("p2").await.unwrap().is_some());
        assert!(store.get_announce("m3").await.unwrap().is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unprotected_rows_prune_without_evicting_pending_when_over_cap() {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let store = RacerStore::new(db);
        let base = Utc::now();

        for i in 0..3 {
            let pending = make_announce_row(
                &format!("p{i}"),
                "matched",
                Some("pending"),
                base + ChronoDuration::seconds(i),
            );
            store.insert_announce_and_prune(&pending, 3).await.unwrap();
        }

        let rej = make_announce_row(
            "rej-extra",
            "rejected",
            None,
            base + ChronoDuration::seconds(10),
        );
        store.insert_announce_and_prune(&rej, 2).await.unwrap();

        assert_eq!(count_announces(&store).await, 3);
        assert!(store.get_announce("rej-extra").await.unwrap().is_none());
        for i in 0..3 {
            assert!(store
                .get_announce(&format!("p{i}"))
                .await
                .unwrap()
                .is_some());
        }
    }

    fn make_network_upsert(
        id: Option<&str>,
        name: &str,
        password: Option<&str>,
        invite_command: Option<&str>,
        vault_secret_key: Option<&str>,
    ) -> RacerNetworkUpsert {
        RacerNetworkUpsert {
            id: id.map(str::to_string),
            name: name.to_string(),
            enabled: true,
            definition_id: "generic".to_string(),
            indexer_id: None,
            server: "irc.example.test".to_string(),
            port: 6697,
            use_tls: true,
            nick: "monarr-bot".to_string(),
            auth_method: "nickserv".to_string(),
            vault_secret_key: vault_secret_key.map(str::to_string),
            channels: vec!["#announce".to_string()],
            announce_bots: vec!["AnnounceBot".to_string()],
            reconnect_delay_secs: 60,
            max_reconnect_delay_secs: 600,
            source: "ui".to_string(),
            password: password.map(SecretString::from),
            invite_bot: None,
            invite_command: invite_command.map(SecretString::from),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn upsert_network_duplicate_name_rolls_back_secrets_and_preserves_existing() {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let vault = Arc::new(SecretVault::from_raw_key([7u8; 32]));
        let store = RacerStore::with_vault(Arc::clone(&db), vault);

        store
            .upsert_network(make_network_upsert(
                Some("net-1"),
                "NetOne",
                Some("pass-one"),
                Some("inv-one"),
                None,
            ))
            .await
            .unwrap();
        store
            .upsert_network(make_network_upsert(
                Some("net-2"),
                "NetTwo",
                Some("pass-two"),
                None,
                None,
            ))
            .await
            .unwrap();

        // New insert colliding on unique `name` must not leave orphan vault entries.
        let insert_collision = store
            .upsert_network(make_network_upsert(
                Some("net-new"),
                "NetOne",
                Some("orphan-pass"),
                Some("orphan-inv"),
                None,
            ))
            .await;
        assert!(insert_collision.is_err());
        assert!(store.get_network("net-new").await.unwrap().is_none());
        assert!(db
            .get_vault_secret_blob("irc.net-new.nickserv_password")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_vault_secret_blob("irc.net-new.invite_command")
            .await
            .unwrap()
            .is_none());

        // Existing row update colliding on `name` must not mutate row or kept secrets.
        let mut update_collision_req = make_network_upsert(
            Some("net-1"),
            "NetTwo",
            Some("overwritten-pass"),
            Some("overwritten-inv"),
            None,
        );
        update_collision_req.server = "changed.example.test".to_string();
        assert!(store.upsert_network(update_collision_req).await.is_err());

        let kept_row = store.get_network("net-1").await.unwrap().unwrap();
        assert_eq!(kept_row.name, "NetOne");
        assert_eq!(kept_row.server, "irc.example.test");
        assert_eq!(
            store
                .open_vault_secret_opt("irc.net-1.nickserv_password")
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "pass-one"
        );
        assert_eq!(
            store
                .open_vault_secret_opt("irc.net-1.invite_command")
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "inv-one"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delete_network_cleans_owned_keys_preserves_shared_and_custom_refs_and_rolls_back_on_sql_error(
    ) {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let vault = Arc::new(SecretVault::from_raw_key([9u8; 32]));
        let store = RacerStore::with_vault(Arc::clone(&db), Arc::clone(&vault));

        // 1. Owned generated keys are deleted when unreferenced.
        store
            .upsert_network(make_network_upsert(
                Some("net-owned"),
                "OwnedNet",
                Some("owned-pw"),
                Some("owned-inv"),
                None,
            ))
            .await
            .unwrap();
        assert!(store.delete_network("net-owned").await.unwrap());
        assert!(store.get_network("net-owned").await.unwrap().is_none());
        assert!(db
            .get_vault_secret_blob("irc.net-owned.nickserv_password")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_vault_secret_blob("irc.net-owned.invite_command")
            .await
            .unwrap()
            .is_none());

        // 2. Arbitrary/custom vault_secret_key is never deleted, even if unreferenced.
        let (ct, nonce) = vault.seal("custom.shared.slot", "keep-custom").unwrap();
        db.upsert_vault_secret("custom.shared.slot", &ct, &nonce, "Custom", "••••stom")
            .await
            .unwrap();
        store
            .upsert_network(make_network_upsert(
                Some("net-custom"),
                "CustomNet",
                None,
                None,
                Some("custom.shared.slot"),
            ))
            .await
            .unwrap();
        assert!(store.delete_network("net-custom").await.unwrap());
        assert!(db
            .get_vault_secret_blob("custom.shared.slot")
            .await
            .unwrap()
            .is_some());

        // 3. Key shared with another racer_networks row is preserved on deletion of either row.
        store
            .upsert_network(make_network_upsert(
                Some("net-a"),
                "NetA",
                Some("shared-pw"),
                Some("inv-a"),
                None,
            ))
            .await
            .unwrap();
        store
            .upsert_network(make_network_upsert(
                Some("net-b"),
                "NetB",
                None,
                None,
                Some("irc.net-a.nickserv_password"),
            ))
            .await
            .unwrap();
        assert!(store.delete_network("net-a").await.unwrap());
        assert!(db
            .get_vault_secret_blob("irc.net-a.nickserv_password")
            .await
            .unwrap()
            .is_some());
        assert!(db
            .get_vault_secret_blob("irc.net-a.invite_command")
            .await
            .unwrap()
            .is_none());
        assert!(store.delete_network("net-b").await.unwrap());
        assert!(db
            .get_vault_secret_blob("irc.net-a.nickserv_password")
            .await
            .unwrap()
            .is_some());

        // 4. Key shared with notification_channels is preserved on network deletion.
        store
            .upsert_network(make_network_upsert(
                Some("net-notif"),
                "NotifNet",
                Some("notif-pw"),
                Some("notif-inv"),
                None,
            ))
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO notification_channels (id, name, kind, target, enabled, events_json, vault_secret_key, updated_at)
                 VALUES ('nc-1', 'Discord', 'discord', 'https://example.test', 1, '[]', 'irc.net-notif.nickserv_password', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(store.delete_network("net-notif").await.unwrap());
        assert!(db
            .get_vault_secret_blob("irc.net-notif.nickserv_password")
            .await
            .unwrap()
            .is_some());
        assert!(db
            .get_vault_secret_blob("irc.net-notif.invite_command")
            .await
            .unwrap()
            .is_none());

        // 5. SQL failure during vault cleanup rolls back the network deletion.
        store
            .upsert_network(make_network_upsert(
                Some("net-rb"),
                "RollbackNet",
                Some("rb-pw"),
                None,
                None,
            ))
            .await
            .unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_vault_delete BEFORE DELETE ON secrets_vault
                 WHEN OLD.key = 'irc.net-rb.nickserv_password'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected vault delete failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(store.delete_network("net-rb").await.is_err());
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_vault_delete;")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(store.get_network("net-rb").await.unwrap().is_some());
        assert_eq!(
            store
                .open_vault_secret_opt("irc.net-rb.nickserv_password")
                .await
                .unwrap()
                .unwrap()
                .expose_secret(),
            "rb-pw"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn migrate_toml_networks_if_empty_is_atomic_and_respects_non_empty_db() {
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let vault = Arc::new(SecretVault::from_raw_key([11u8; 32]));
        let store = RacerStore::with_vault(Arc::clone(&db), vault);

        let failing_batch = vec![
            IrcNetworkConfig {
                name: "FirstNet".to_string(),
                server: "irc.one.test".to_string(),
                port: 6697,
                use_tls: true,
                nick: "bot1".to_string(),
                nickserv_password: Some(SecretString::from("pw1")),
                ..IrcNetworkConfig::default()
            },
            IrcNetworkConfig {
                name: "FirstNet".to_string(),
                server: "irc.dup.test".to_string(),
                port: 6697,
                use_tls: true,
                nick: "bot2".to_string(),
                nickserv_password: Some(SecretString::from("pw2")),
                ..IrcNetworkConfig::default()
            },
        ];
        assert!(store
            .migrate_toml_networks_if_empty(&failing_batch)
            .await
            .is_err());
        assert!(store.list_networks().await.unwrap().is_empty());
        assert!(db.list_vault_secrets_meta().await.unwrap().is_empty());

        let valid_batch = vec![
            IrcNetworkConfig {
                name: "AlphaNet".to_string(),
                server: "irc.alpha.test".to_string(),
                port: 6697,
                use_tls: true,
                nick: "alpha-bot".to_string(),
                sasl_password: Some(SecretString::from("sasl-pw")),
                invite_command: Some(SecretString::from("PRIVMSG Bot :invite")),
                ..IrcNetworkConfig::default()
            },
            IrcNetworkConfig {
                name: "BetaNet".to_string(),
                server: "irc.beta.test".to_string(),
                port: 6697,
                use_tls: true,
                nick: "beta-bot".to_string(),
                ..IrcNetworkConfig::default()
            },
        ];
        let migrated = store
            .migrate_toml_networks_if_empty(&valid_batch)
            .await
            .unwrap();
        assert_eq!(migrated, 2);
        assert_eq!(store.list_networks().await.unwrap().len(), 2);

        // Non-empty DB must skip subsequent TOML migration even if input is non-empty.
        assert_eq!(
            store
                .migrate_toml_networks_if_empty(&valid_batch)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn auto016_and_auto017_reject_comma_targets_and_persist_invite_bot() {
        let base = RacerNetworkUpsert {
            name: "PTP".to_string(),
            enabled: true,
            server: "irc.passthepopcorn.me".to_string(),
            port: 6697,
            use_tls: true,
            nick: "monarr-ptp".to_string(),
            auth_method: "none".to_string(),
            channels: vec!["#ptp-announce".to_string()],
            announce_bots: vec!["Hummingbird".to_string()],
            ..Default::default()
        };

        for bad in [
            RacerNetworkUpsert {
                channels: vec!["#safe,#BTN-Support".to_string()],
                ..base.clone()
            },
            RacerNetworkUpsert {
                channels: vec!["#safe, #other".to_string()],
                ..base.clone()
            },
            RacerNetworkUpsert {
                nick: "bad,nick".to_string(),
                ..base.clone()
            },
            RacerNetworkUpsert {
                invite_bot: Some("CableGuy".to_string()),
                ..base.clone()
            },
            RacerNetworkUpsert {
                invite_bot: Some("Drone,CableGuy".to_string()),
                ..base.clone()
            },
            RacerNetworkUpsert {
                announce_bots: vec!["CableGuy".to_string()],
                ..base.clone()
            },
        ] {
            assert!(
                validate_network_upsert(&bad).is_err(),
                "expected validate_network_upsert to reject {bad:?}"
            );
        }

        // Fresh DB from monarr-db migration 0023 lacks invite_bot column; store migrates safely.
        let db = Arc::new(Database::open_in_memory().unwrap());
        let vault = Arc::new(monarr_core::SecretVault::from_raw_key([7u8; 32]));
        let store = RacerStore::with_vault(Arc::clone(&db), vault);
        let saved = store
            .upsert_network(RacerNetworkUpsert {
                invite_bot: Some("Drone".to_string()),
                invite_command: Some(SecretString::from("enter #ptp-announce user pass")),
                ..base
            })
            .await
            .unwrap();
        assert_eq!(saved.invite_bot.as_deref(), Some("Drone"));

        let loaded = store.get_network(&saved.id).await.unwrap().unwrap();
        assert_eq!(loaded.invite_bot.as_deref(), Some("Drone"));

        let specs = store.load_enabled_network_specs().await.unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].config.invite_bot.as_deref(), Some("Drone"));
        assert_eq!(
            specs[0]
                .config
                .invite_command
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("enter #ptp-announce user pass")
        );
    }
}
