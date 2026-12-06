use crate::definitions::strip_irc_formatting;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::IrcNetworkConfig;
use monarr_core::vault::mask_secret_hint;
use monarr_core::{MonarrError, Result, SecretString, SecretVault};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::{Database, RacerFilterRow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const MAX_RACER_ANNOUNCES_ROWS: usize = 2000;
pub const MAX_RACER_ANNOUNCES_QUERY_LIMIT: usize = 200;
pub const KV_RACER_LISTEN_ONLY: &str = "racer.listen_only";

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
    bot_low == "cableguy"
        || cmd_low.contains("cableguy")
        || cmd_low.contains("irckey")
        || cmd_low.contains("irc_key")
        || cmd_low.contains("irc key")
}

pub fn is_blocked_btn_support_channel(chan: &str) -> bool {
    let base = chan.split_whitespace().next().unwrap_or(chan).trim();
    base.eq_ignore_ascii_case("#BTN-Support")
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

pub fn validate_network_upsert(req: &RacerNetworkUpsert) -> Result<()> {
    let has_ctrl = |s: &str| s.chars().any(|c| matches!(c, '\r' | '\n' | '\0'));
    if req.name.trim().is_empty() || has_ctrl(&req.name) {
        return Err(MonarrError::Parse(
            "network 'name' is required and cannot contain control chars".into(),
        ));
    }
    if req.server.trim().is_empty() || has_ctrl(&req.server) {
        return Err(MonarrError::Parse(
            "network 'server' is required and cannot contain control chars".into(),
        ));
    }
    if req.port == 0 {
        return Err(MonarrError::Parse("network 'port' must be > 0".into()));
    }
    if req.nick.trim().is_empty() || has_ctrl(&req.nick) {
        return Err(MonarrError::Parse(
            "network 'nick' is required and cannot contain control chars".into(),
        ));
    }
    match req.auth_method.trim().to_ascii_lowercase().as_str() {
        "none" | "nickserv" | "sasl_plain" | "sasl_external" | "server_pass" => {}
        other => {
            return Err(MonarrError::Parse(format!(
                "unsupported auth_method '{other}'; expected none|nickserv|sasl_plain|sasl_external|server_pass"
            )));
        }
    }
    for chan in &req.channels {
        if has_ctrl(chan) || chan.trim().is_empty() {
            return Err(MonarrError::Parse(
                "channel names cannot be empty or contain control chars".into(),
            ));
        }
        if is_blocked_btn_support_channel(chan) {
            return Err(MonarrError::Policy(
                "auto-joining #BTN-Support is prohibited by BTN policy".into(),
            ));
        }
    }
    if let Some(ref bot) = req
        .announce_bots
        .iter()
        .find(|b| b.eq_ignore_ascii_case("cableguy"))
    {
        return Err(MonarrError::Policy(format!(
            "forbidden IRC bot '{bot}' rejected by policy"
        )));
    }
    let inv_bot = req.invite_bot.as_deref().unwrap_or("");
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
                let mut stmt = conn
                    .prepare(
                        "SELECT id, name, enabled, definition_id, indexer_id, server, port,
                                use_tls, nick, auth_method, vault_secret_key, channels_json,
                                announce_bots_json, reconnect_delay_secs, max_reconnect_delay_secs,
                                source, updated_at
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
                conn.query_row(
                    "SELECT id, name, enabled, definition_id, indexer_id, server, port,
                            use_tls, nick, auth_method, vault_secret_key, channels_json,
                            announce_bots_json, reconnect_delay_secs, max_reconnect_delay_secs,
                            source, updated_at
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

        if let Some(ref pw) = req.password {
            if !pw.expose_secret().trim().is_empty() {
                let slot = vault_secret_key
                    .clone()
                    .unwrap_or_else(|| format!("irc.{id}.{auth_method}_password"));
                self.seal_vault_if_present(
                    &slot,
                    pw,
                    &format!("IRC {} ({})", req.name, auth_method),
                )
                .await?;
                vault_secret_key = Some(slot);
            }
        }
        if let Some(ref inv) = req.invite_command {
            if !inv.expose_secret().trim().is_empty() {
                let slot = format!("irc.{id}.invite_command");
                self.seal_vault_if_present(&slot, inv, &format!("IRC {} invite command", req.name))
                    .await?;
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
            updated_at: Utc::now(),
        };

        let r = row.clone();
        let chans_json =
            serde_json::to_string(&r.channels).map_err(|e| MonarrError::Database(e.to_string()))?;
        let bots_json = serde_json::to_string(&r.announce_bots)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO racer_networks (
                        id, name, enabled, definition_id, indexer_id, server, port,
                        use_tls, nick, auth_method, vault_secret_key, channels_json,
                        announce_bots_json, reconnect_delay_secs, max_reconnect_delay_secs,
                        source, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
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
                        updated_at = excluded.updated_at",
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
                        chans_json,
                        bots_json,
                        i64::try_from(r.reconnect_delay_secs).unwrap_or(60),
                        i64::try_from(r.max_reconnect_delay_secs).unwrap_or(600),
                        r.source,
                        r.updated_at.to_rfc3339(),
                    ],
                )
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
                let n = conn
                    .execute("DELETE FROM racer_networks WHERE id = ?1", params![nid])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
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
        let existing = self.list_networks().await?;
        if !existing.is_empty() {
            return Ok(0);
        }
        let mut imported = 0usize;
        for net in toml_networks {
            let (auth_method, password) = if let Some(ref pw) = net.sasl_password {
                ("sasl_plain".to_string(), Some(pw.clone()))
            } else if let Some(ref pw) = net.nickserv_password {
                ("nickserv".to_string(), Some(pw.clone()))
            } else {
                ("none".to_string(), None)
            };
            let req = RacerNetworkUpsert {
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
            };
            if self.upsert_network(req).await.is_ok() {
                imported += 1;
            }
        }
        Ok(imported)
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
                            filter_json: serde_json::from_str(&fj_s)
                                .unwrap_or_else(|_| serde_json::json!({})),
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
        let cap = i64::try_from(max_rows.clamp(1, MAX_RACER_ANNOUNCES_ROWS)).unwrap_or(2000);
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

                tx.execute(
                    "DELETE FROM racer_announces
                     WHERE rowid NOT IN (
                        SELECT rowid FROM racer_announces
                        ORDER BY created_at DESC, rowid DESC
                        LIMIT ?1
                     )",
                    params![cap],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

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
                conn.execute(
                    "UPDATE racer_announces SET action_summary_json = ?2 WHERE id = ?1",
                    params![aid, summary_str],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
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

fn map_announce_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<RacerAnnounceRow> {
    let summary_s: String = row.get(17)?;
    let created_s: String = row.get(18)?;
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
        action_summary: serde_json::from_str(&summary_s).unwrap_or_default(),
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}
