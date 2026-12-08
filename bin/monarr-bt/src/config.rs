use monarr_bt::net_guard::validate_interface_name;
use monarr_bt::policy::{
    compiled_wire_identity, generate_honest_peer_id, validate_honest_user_agent,
};
use monarr_capmail::{
    decode_ed25519_pubkey_b64, is_restricted_hostname, is_restricted_ip, SignedCapabilityToken,
    MAX_OUTBOUND_POW_BITS,
};
use monarr_core::config::{BtNativeConfig, McpConfig, PrivateTrackerMode};
use monarr_core::secret::redact_json_secrets;
use monarr_core::{MonarrError, Result, SecretString};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use url::Host;

pub const DEFAULT_DATA_DIR: &str = "./monarr-bt-data";
pub const DEFAULT_HTTP_BIND: &str = "127.0.0.1:8790";
pub const MIN_NON_LOOPBACK_TOKEN_LEN: usize = 16;

/// Deployment topology for this `monarr-bt` daemon (`"local"` default vs `"remote"`).
///
/// CAPMail (`[capmail]`) is strictly restricted to `"remote"` torrent client installs where
/// `monarr` runs locally and `monarr-bt` runs on a remote host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentMode {
    #[default]
    Local,
    Remote,
}

impl DeploymentMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// Standalone daemon operational, HTTP, and private-only admission settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub deployment_mode: DeploymentMode,
    pub data_dir: PathBuf,
    pub download_roots: Vec<PathBuf>,
    pub http_bind: String,
    pub log_format: String,
    pub require_private_torrents: bool,
    pub blocked_trackers: Vec<String>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let data_dir = PathBuf::from(DEFAULT_DATA_DIR);
        Self {
            deployment_mode: DeploymentMode::Local,
            download_roots: vec![data_dir.join("downloads")],
            data_dir,
            http_bind: DEFAULT_HTTP_BIND.to_string(),
            log_format: "pretty".to_string(),
            require_private_torrents: true,
            blocked_trackers: Vec::new(),
        }
    }
}

/// Optional qBittorrent WebAPI v2 compatibility server settings (`[qbit]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QbitConfig {
    pub enabled: bool,
    pub username: String,
    pub password: Option<SecretString>,
    pub url_base: String,
    pub cookie_secure: bool,
}

impl Default for QbitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            username: "admin".to_string(),
            password: None,
            url_base: String::new(),
            cookie_secure: false,
        }
    }
}

/// Optional Muddle Box CAPMail v0.1 federation, scoped capability auth, and remote HITL
/// approval settings (`[capmail]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CapMailConfig {
    pub enabled: bool,
    pub node_domain: String,
    pub muddle_base_url: Option<String>,
    pub muddle_server_pubkey_b64: Option<String>,
    pub muddle_capability_token_json: Option<SecretString>,
    pub alert_recipient: Option<String>,
    pub approval_recipient: Option<String>,
    pub trusted_approvers: BTreeMap<String, String>,
    pub require_remote_approval_for_destructive: bool,
    pub require_webauthn_for_approval: bool,
    pub alert_cooldown_secs: u64,
    pub approval_ttl_secs: u64,
    pub max_outbound_pow_bits: u32,
    pub allow_private_endpoints: bool,
}

impl Default for CapMailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            node_domain: "monarr-bt.local".to_string(),
            muddle_base_url: None,
            muddle_server_pubkey_b64: None,
            muddle_capability_token_json: None,
            alert_recipient: None,
            approval_recipient: None,
            trusted_approvers: BTreeMap::new(),
            require_remote_approval_for_destructive: false,
            require_webauthn_for_approval: false,
            alert_cooldown_secs: 300,
            approval_ttl_secs: 300,
            max_outbound_pow_bits: 18,
            allow_private_endpoints: false,
        }
    }
}

/// Standalone `monarr-bt` configuration loaded from `monarr-bt.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StandaloneBtConfig {
    pub daemon: DaemonConfig,
    #[serde(
        default = "default_standalone_bt_config",
        deserialize_with = "deserialize_standalone_bt_config"
    )]
    pub bt: BtNativeConfig,
    #[serde(
        default = "default_standalone_mcp_config",
        deserialize_with = "deserialize_standalone_mcp_config"
    )]
    pub mcp: McpConfig,
    #[serde(default)]
    pub qbit: QbitConfig,
    #[serde(default)]
    pub capmail: CapMailConfig,
}

impl Default for StandaloneBtConfig {
    fn default() -> Self {
        let daemon = DaemonConfig::default();
        let mut bt = default_standalone_bt_config();
        bt.download_dir = daemon.data_dir.join("downloads");
        bt.resume_dir = daemon.data_dir.join("bt-resume");
        Self {
            daemon,
            bt,
            mcp: default_standalone_mcp_config(),
            qbit: QbitConfig::default(),
            capmail: CapMailConfig::default(),
        }
    }
}

pub fn default_standalone_bt_config() -> BtNativeConfig {
    let data_dir = PathBuf::from(DEFAULT_DATA_DIR);
    let (wire_ua, wire_prefix) = compiled_wire_identity().unwrap_or_else(|_| {
        (
            monarr_bt::policy::ENGINE_WIRE_UA.to_string(),
            "-MN0200-".to_string(),
        )
    });
    BtNativeConfig {
        listen_addr: "0.0.0.0:6881".to_string(),
        download_dir: data_dir.join("downloads"),
        resume_dir: data_dir.join("bt-resume"),
        peer_id_prefix: wire_prefix,
        user_agent: wire_ua,
        private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
        require_private_torrents: true,
        use_default_strict_whitelist: true,
        blocked_trackers: Vec::new(),
        enable_dht_public: false,
        enable_pex_public: false,
        enable_lsd_public: false,
        enable_webseeds_public: false,
        ..BtNativeConfig::default()
    }
}

pub fn default_standalone_mcp_config() -> McpConfig {
    McpConfig {
        enable_stdio: true,
        enable_http: true,
        http_path: "/mcp".to_string(),
        auth_token: None,
        read_only: false,
        require_explicit_confirm_for_destructive: true,
        fence_untrusted_data: true,
        toolsets: vec!["core".into(), "bt".into(), "transfers".into()],
    }
}

fn deserialize_with_standalone_defaults<'de, D, T>(
    deserializer: D,
    defaults: T,
) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Serialize + for<'a> Deserialize<'a>,
{
    let patch = Value::deserialize(deserializer)?;
    let mut base = serde_json::to_value(defaults).map_err(serde::de::Error::custom)?;
    merge_json_values(&mut base, &patch, false);
    serde_json::from_value(base).map_err(serde::de::Error::custom)
}

fn deserialize_standalone_bt_config<'de, D>(
    deserializer: D,
) -> std::result::Result<BtNativeConfig, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_with_standalone_defaults(deserializer, default_standalone_bt_config())
}

fn deserialize_standalone_mcp_config<'de, D>(
    deserializer: D,
) -> std::result::Result<McpConfig, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_with_standalone_defaults(deserializer, default_standalone_mcp_config())
}

fn merge_json_values(target: &mut Value, patch: &Value, preserve_redacted: bool) {
    match (target, patch) {
        (Value::Object(t_map), Value::Object(p_map)) => {
            for (k, v) in p_map {
                if preserve_redacted && v.as_str() == Some("[REDACTED]") {
                    continue;
                }
                match t_map.get_mut(k) {
                    Some(existing) => merge_json_values(existing, v, preserve_redacted),
                    None => {
                        t_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (t, p) => {
            if !(preserve_redacted && p.as_str() == Some("[REDACTED]")) {
                *t = p.clone();
            }
        }
    }
}

impl StandaloneBtConfig {
    /// Load and validate a configuration file from disk. Fails if the file does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| {
            MonarrError::Config(format!("failed to read config '{}': {e}", path.display()))
        })?;
        Self::from_toml_str(&raw)
    }

    /// Parse a TOML document into `StandaloneBtConfig`, rebasing omitted path fields under
    /// `[daemon].data_dir`, and run `validate()`.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let raw_table: toml::Value = toml::from_str(raw)
            .map_err(|e| MonarrError::Config(format!("invalid TOML config: {e}")))?;
        let mut cfg: Self = toml::from_str(raw)
            .map_err(|e| MonarrError::Config(format!("invalid standalone config: {e}")))?;

        let bt_table = raw_table.get("bt").and_then(toml::Value::as_table);
        let daemon_table = raw_table.get("daemon").and_then(toml::Value::as_table);

        if bt_table.and_then(|t| t.get("download_dir")).is_none() {
            cfg.bt.download_dir = cfg.daemon.data_dir.join("downloads");
        }
        if bt_table.and_then(|t| t.get("resume_dir")).is_none() {
            cfg.bt.resume_dir = cfg.daemon.data_dir.join("bt-resume");
        }
        if daemon_table.and_then(|t| t.get("download_roots")).is_none() {
            cfg.daemon.download_roots = vec![cfg.bt.download_dir.clone()];
        }
        if bt_table
            .and_then(|t| t.get("require_private_torrents"))
            .is_none()
        {
            cfg.bt.require_private_torrents = cfg.daemon.require_private_torrents;
        }

        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate security, network-bind, private-tracker, and path invariants fail-closed.
    pub fn validate(&mut self) -> Result<()> {
        #[cfg(not(feature = "bt-public-bench"))]
        if monarr_bt::PUBLIC_DISCOVERY_COMPILED {
            return Err(MonarrError::Policy(
                "refusing startup: binary was compiled with bt-public-discovery enabled; rebuild monarr-bt with default-features = false"
                    .into(),
            ));
        }

        if self.daemon.data_dir.as_os_str().is_empty() {
            return Err(MonarrError::Config(
                "[daemon].data_dir must not be empty".into(),
            ));
        }
        if self.bt.download_dir.as_os_str().is_empty() {
            return Err(MonarrError::Config(
                "[bt].download_dir must not be empty".into(),
            ));
        }
        if self.bt.resume_dir.as_os_str().is_empty() {
            return Err(MonarrError::Config(
                "[bt].resume_dir must not be empty".into(),
            ));
        }

        if self
            .daemon
            .download_roots
            .iter()
            .any(|p| p.as_os_str().is_empty())
        {
            return Err(MonarrError::Config(
                "[daemon].download_roots must not contain empty paths".into(),
            ));
        }
        if self.daemon.download_roots.is_empty() {
            self.daemon
                .download_roots
                .push(self.bt.download_dir.clone());
        }

        let http_addr = self.parse_http_bind()?;
        if !http_addr.ip().is_loopback() {
            let valid_token = self
                .mcp
                .auth_token
                .as_ref()
                .is_some_and(is_strong_non_loopback_secret);
            if !valid_token {
                return Err(MonarrError::Policy(format!(
                    "refusing non-loopback [daemon].http_bind '{}' without [mcp].auth_token (>= {MIN_NON_LOOPBACK_TOKEN_LEN} non-whitespace chars)",
                    self.daemon.http_bind
                )));
            }
        }

        let qbit_user = self.qbit.username.trim().to_string();
        if qbit_user.is_empty() {
            return Err(MonarrError::Config(
                "[qbit].username must not be empty".into(),
            ));
        }
        self.qbit.username = qbit_user;

        let mcp_norm = validate_static_route_prefix(
            &self.mcp.http_path,
            "[mcp].http_path",
            false,
            &[
                "/healthz",
                "/metrics",
                "/api/v1",
                "/api/v1/status",
                "/api/v1/doctor",
            ],
        )?;
        self.mcp.http_path = mcp_norm.clone();
        self.qbit.url_base = normalize_and_validate_qbit_url_base(&self.qbit.url_base, &mcp_norm)?;
        if self.qbit.enabled
            && self.qbit.url_base.is_empty()
            && (mcp_norm == "/api/v2" || mcp_norm.starts_with("/api/v2/"))
        {
            return Err(MonarrError::Config(format!(
                "invalid [mcp].http_path '{mcp_norm}'; collides with root qBittorrent /api/v2 routes"
            )));
        }

        if self.qbit.enabled {
            let Some(qbit_pw) = self.effective_qbit_password() else {
                return Err(MonarrError::Policy(
                    "refusing startup with [qbit].enabled = true without [qbit].password or [mcp].auth_token (anonymous qBit API is forbidden)"
                        .into(),
                ));
            };
            if !http_addr.ip().is_loopback() && !is_strong_non_loopback_secret(qbit_pw) {
                return Err(MonarrError::Policy(format!(
                    "refusing non-loopback [daemon].http_bind '{}' with [qbit].enabled = true without strong qBit password (>= {MIN_NON_LOOPBACK_TOKEN_LEN} non-whitespace chars)",
                    self.daemon.http_bind
                )));
            }
        }

        self.bt
            .listen_addr
            .trim()
            .parse::<SocketAddr>()
            .map_err(|e| {
                MonarrError::Config(format!(
                    "invalid [bt].listen_addr '{}': {e}",
                    self.bt.listen_addr
                ))
            })?;

        let fmt_lower = self.daemon.log_format.trim().to_ascii_lowercase();
        if fmt_lower != "json" && fmt_lower != "pretty" {
            return Err(MonarrError::Config(format!(
                "invalid [daemon].log_format '{}'; expected 'json' or 'pretty'",
                self.daemon.log_format
            )));
        }
        self.daemon.log_format = fmt_lower;

        validate_honest_user_agent(&self.bt.user_agent)?;
        generate_honest_peer_id(&self.bt.peer_id_prefix)?;
        let (compiled_ua, compiled_prefix) = compiled_wire_identity()?;
        if self.bt.user_agent != compiled_ua || self.bt.peer_id_prefix != compiled_prefix {
            tracing::warn!(
                configured_ua = %self.bt.user_agent,
                configured_prefix = %self.bt.peer_id_prefix,
                compiled_ua = %compiled_ua,
                compiled_prefix = %compiled_prefix,
                "overriding legacy TOML wire identity with compiled binary identity"
            );
            self.bt.user_agent = compiled_ua;
            self.bt.peer_id_prefix = compiled_prefix;
        }

        if let Some(ref iface) = self.bt.bind_interface {
            if !iface.trim().is_empty() {
                validate_interface_name(iface)?;
            }
        }
        if let Some(ref proxy) = self.bt.proxy_url {
            let trimmed = proxy.trim();
            if !trimmed.is_empty() {
                let parsed = monarr_bt::net_guard::validate_proxy_url(trimmed)?;
                if !matches!(parsed.scheme(), "socks5" | "socks5h") {
                    return Err(MonarrError::Config(format!(
                        "invalid [bt].proxy_url scheme '{}'; expected socks5:// or socks5h://",
                        parsed.scheme()
                    )));
                }
            }
        }

        if self.daemon.require_private_torrents {
            self.bt.require_private_torrents = true;
        }
        for host in &self.daemon.blocked_trackers {
            let norm = normalize_blocked_host(host);
            if !norm.is_empty()
                && !self
                    .bt
                    .blocked_trackers
                    .iter()
                    .any(|existing| normalize_blocked_host(existing) == norm)
            {
                self.bt.blocked_trackers.push(norm);
            }
        }

        if self.capmail.enabled {
            if self.daemon.deployment_mode != DeploymentMode::Remote {
                return Err(MonarrError::Policy(
                    "refusing [capmail].enabled = true on a local monarr-bt install: CAPMail is restricted to remote torrent client installs where monarr is local and monarr-bt runs remotely ([daemon].deployment_mode = \"remote\")"
                        .into(),
                ));
            }
            validate_capmail_config(&mut self.capmail)?;
        }

        Ok(())
    }

    /// Returns `true` iff this daemon is running in remote topology (`deployment_mode = "remote"`)
    /// AND `[capmail].enabled = true`.
    pub fn capmail_active(&self) -> bool {
        self.daemon.deployment_mode == DeploymentMode::Remote && self.capmail.enabled
    }

    pub fn parse_http_bind(&self) -> Result<SocketAddr> {
        self.daemon
            .http_bind
            .trim()
            .parse::<SocketAddr>()
            .map_err(|e| {
                MonarrError::Config(format!(
                    "invalid [daemon].http_bind '{}': {e}",
                    self.daemon.http_bind
                ))
            })
    }

    /// Derive a connectable local URL (`0.0.0.0` -> `127.0.0.1`, `[::]` -> `[::1]`) from `http_bind`.
    pub fn local_http_base_url(&self) -> Result<String> {
        let addr = self.parse_http_bind()?;
        let host = match addr.ip() {
            ip if ip.is_unspecified() => match addr {
                SocketAddr::V4(_) => "127.0.0.1".to_string(),
                SocketAddr::V6(_) => "[::1]".to_string(),
            },
            std::net::IpAddr::V4(v4) => v4.to_string(),
            std::net::IpAddr::V6(v6) => format!("[{v6}]"),
        };
        Ok(format!("http://{host}:{}", addr.port()))
    }

    pub fn db_path(&self) -> PathBuf {
        self.daemon.data_dir.join("monarr-bt.db")
    }

    pub fn capmail_key_path(&self) -> PathBuf {
        self.daemon.data_dir.join(".capmail.key")
    }

    /// Return the effective qBittorrent WebAPI password (`[qbit].password` if non-empty,
    /// otherwise `[mcp].auth_token` if non-empty).
    pub fn effective_qbit_password(&self) -> Option<&SecretString> {
        self.qbit
            .password
            .as_ref()
            .filter(|s| !s.expose_secret().trim().is_empty())
            .or_else(|| {
                self.mcp
                    .auth_token
                    .as_ref()
                    .filter(|s| !s.expose_secret().trim().is_empty())
            })
    }

    pub fn effective_download_roots(&self) -> Vec<PathBuf> {
        let roots: Vec<PathBuf> = self
            .daemon
            .download_roots
            .iter()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .collect();
        if !roots.is_empty() {
            return roots;
        }
        if !self.bt.download_dir.as_os_str().is_empty() {
            return vec![self.bt.download_dir.clone()];
        }
        vec![PathBuf::from(DEFAULT_DATA_DIR).join("downloads")]
    }

    /// Return a JSON representation with `auth_token`, CAPMail tokens, and embedded URL
    /// credentials redacted.
    pub fn to_redacted_json(&self) -> Result<Value> {
        let mut val = serde_json::to_value(self).map_err(|e| MonarrError::Config(e.to_string()))?;
        redact_json_secrets(&mut val);
        if self.capmail.muddle_capability_token_json.is_some() {
            if let Some(cap_obj) = val.get_mut("capmail").and_then(Value::as_object_mut) {
                cap_obj.insert(
                    "muddle_capability_token_json".to_string(),
                    Value::String("[REDACTED]".to_string()),
                );
            }
        }
        Ok(val)
    }

    /// Apply a JSON merge-patch while preserving existing redacted secrets (`"[REDACTED]"`).
    pub fn apply_json_patch(&mut self, patch: &Value) -> Result<()> {
        let mut current =
            serde_json::to_value(&*self).map_err(|e| MonarrError::Config(e.to_string()))?;
        merge_json_values(&mut current, patch, true);
        let prev = self.clone();
        let mut updated: Self = serde_json::from_value(current)
            .map_err(|e| MonarrError::Config(format!("invalid config patch: {e}")))?;
        preserve_redacted_secret(
            &mut updated.mcp.auth_token,
            &prev.mcp.auth_token,
            patch.pointer("/mcp/auth_token"),
        );
        preserve_redacted_secret(
            &mut updated.qbit.password,
            &prev.qbit.password,
            patch.pointer("/qbit/password"),
        );
        preserve_redacted_secret(
            &mut updated.capmail.muddle_capability_token_json,
            &prev.capmail.muddle_capability_token_json,
            patch.pointer("/capmail/muddle_capability_token_json"),
        );
        updated.validate()?;
        *self = updated;
        if self.daemon.require_private_torrents {
            self.bt.require_private_torrents = true;
        }
        for host in &self.daemon.blocked_trackers {
            let norm = normalize_blocked_host(host);
            if !norm.is_empty()
                && !self
                    .bt
                    .blocked_trackers
                    .iter()
                    .any(|existing| normalize_blocked_host(existing) == norm)
            {
                self.bt.blocked_trackers.push(norm);
            }
        }

        if self.capmail.enabled {
            if self.daemon.deployment_mode != DeploymentMode::Remote {
                return Err(MonarrError::Policy(
                    "refusing [capmail].enabled = true on a local monarr-bt install: CAPMail is restricted to remote torrent client installs where monarr is local and monarr-bt runs remotely ([daemon].deployment_mode = \"remote\")"
                        .into(),
                ));
            }
            validate_capmail_config(&mut self.capmail)?;
        }

        Ok(())
    }
}

/// Format an arbitrary path as a valid TOML basic string literal.
fn toml_path_literal(path: &Path) -> String {
    serde_json::to_string(&path.display().to_string()).unwrap_or_else(|_| "\"\"".to_string())
}

fn is_strong_non_loopback_secret(secret: &SecretString) -> bool {
    let tok = secret.expose_secret().trim();
    tok.len() >= MIN_NON_LOOPBACK_TOKEN_LEN && !tok.chars().any(char::is_whitespace)
}

fn preserve_redacted_secret(
    updated: &mut Option<SecretString>,
    prev: &Option<SecretString>,
    patch_val: Option<&Value>,
) {
    if let Some(ref tok) = updated {
        if tok.expose_secret() == "[REDACTED]" {
            *updated = prev.clone();
        }
    } else if patch_val.and_then(Value::as_str) == Some("[REDACTED]") {
        *updated = prev.clone();
    }
}

fn validate_capmail_address(field: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 254
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(MonarrError::Config(format!(
            "invalid [capmail].{field}: must be non-empty without whitespace or control characters"
        )));
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return Err(MonarrError::Config(format!(
            "invalid [capmail].{field} '{trimmed}': expected user@domain address"
        )));
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return Err(MonarrError::Config(format!(
            "invalid [capmail].{field} '{trimmed}': expected user@domain address"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_capmail_config(cfg: &mut CapMailConfig) -> Result<()> {
    let dom = cfg.node_domain.trim().to_ascii_lowercase();
    if dom.is_empty() || dom.len() > 253 || dom.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(MonarrError::Config(
            "[capmail].node_domain must not be empty or contain whitespace".into(),
        ));
    }
    cfg.node_domain = dom;

    if cfg.max_outbound_pow_bits > MAX_OUTBOUND_POW_BITS {
        return Err(MonarrError::Config(format!(
            "[capmail].max_outbound_pow_bits ({}) exceeds hard maximum ({MAX_OUTBOUND_POW_BITS})",
            cfg.max_outbound_pow_bits
        )));
    }

    for (email, pubkey_b64) in &cfg.trusted_approvers {
        let _ = validate_capmail_address("trusted_approvers key", email)?;
        decode_ed25519_pubkey_b64(pubkey_b64).map_err(|e| {
            MonarrError::Config(format!(
                "invalid Ed25519 public key in [capmail].trusted_approvers['{email}']: {e}"
            ))
        })?;
    }

    if let Some(ref pubkey_b64) = cfg.muddle_server_pubkey_b64 {
        if !pubkey_b64.trim().is_empty() {
            decode_ed25519_pubkey_b64(pubkey_b64).map_err(|e| {
                MonarrError::Config(format!(
                    "invalid Ed25519 public key in [capmail].muddle_server_pubkey_b64: {e}"
                ))
            })?;
        }
    }

    if let Some(ref raw_url) = cfg.muddle_base_url {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            let parsed = url::Url::parse(trimmed).map_err(|e| {
                MonarrError::Config(format!("invalid [capmail].muddle_base_url: {e}"))
            })?;
            let host = parsed.host().ok_or_else(|| {
                MonarrError::Config("[capmail].muddle_base_url missing host".into())
            })?;
            if cfg.allow_private_endpoints {
                if !matches!(parsed.scheme(), "https" | "http") {
                    return Err(MonarrError::Config(format!(
                        "invalid [capmail].muddle_base_url scheme '{}'; expected http:// or https://",
                        parsed.scheme()
                    )));
                }
            } else {
                if parsed.scheme() != "https" {
                    return Err(MonarrError::Policy(format!(
                        "refusing non-HTTPS [capmail].muddle_base_url '{}' while allow_private_endpoints = false",
                        parsed.scheme()
                    )));
                }
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(MonarrError::Config(
                        "[capmail].muddle_base_url must not embed credentials".into(),
                    ));
                }
                match host {
                    Host::Ipv4(v4) => {
                        if is_restricted_ip(IpAddr::V4(v4)) {
                            return Err(MonarrError::Policy(format!(
                                "refusing restricted IP in [capmail].muddle_base_url ({v4}) while allow_private_endpoints = false"
                            )));
                        }
                    }
                    Host::Ipv6(v6) => {
                        if is_restricted_ip(IpAddr::V6(v6)) {
                            return Err(MonarrError::Policy(format!(
                                "refusing restricted IP in [capmail].muddle_base_url ({v6}) while allow_private_endpoints = false"
                            )));
                        }
                    }
                    Host::Domain(domain_host) => {
                        if is_restricted_hostname(domain_host) {
                            return Err(MonarrError::Policy(format!(
                                "refusing local/internal host '{domain_host}' in [capmail].muddle_base_url while allow_private_endpoints = false"
                            )));
                        }
                    }
                }
            }
        }
    }

    if let Some(ref cap_secret) = cfg.muddle_capability_token_json {
        let raw = cap_secret.expose_secret().trim();
        if !raw.is_empty() {
            serde_json::from_str::<SignedCapabilityToken>(raw).map_err(|e| {
                MonarrError::Config(format!(
                    "invalid JSON SignedCapabilityToken in [capmail].muddle_capability_token_json: {e}"
                ))
            })?;
        }
    }

    if let Some(ref rcpt) = cfg.alert_recipient {
        if !rcpt.trim().is_empty() {
            let _ = validate_capmail_address("alert_recipient", rcpt)?;
        }
    }
    if let Some(ref rcpt) = cfg.approval_recipient {
        if !rcpt.trim().is_empty() {
            let _ = validate_capmail_address("approval_recipient", rcpt)?;
        }
    }

    Ok(())
}

fn validate_static_route_prefix(
    raw: &str,
    field_name: &str,
    allow_empty_or_root: bool,
    reserved: &[&str],
) -> Result<String> {
    if raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || raw.contains(':')
        || raw.contains('{')
        || raw.contains('}')
        || raw.contains('*')
        || raw.contains('?')
        || raw.contains('#')
    {
        return Err(MonarrError::Config(format!(
            "invalid {field_name} '{raw}'; must be a static route without whitespace, control chars, ':', '{{', '}}', '*', '?', or '#'"
        )));
    }
    if raw.is_empty() {
        if allow_empty_or_root {
            return Ok(String::new());
        }
        return Err(MonarrError::Config(format!(
            "invalid {field_name} '{raw}'; must not be empty"
        )));
    }
    if !raw.starts_with('/') {
        return Err(MonarrError::Config(format!(
            "invalid {field_name} '{raw}'; must {}start with '/'",
            if allow_empty_or_root {
                "be empty or "
            } else {
                ""
            }
        )));
    }
    if raw.contains("//") {
        return Err(MonarrError::Config(format!(
            "invalid {field_name} '{raw}'; must not contain '//'"
        )));
    }
    let norm = raw.trim_end_matches('/');
    if norm.is_empty() {
        if allow_empty_or_root {
            return Ok(String::new());
        }
        return Err(MonarrError::Config(format!(
            "invalid {field_name} '{raw}'; must not be root '/'"
        )));
    }
    for res in reserved {
        if res.is_empty() {
            continue;
        }
        if norm == *res
            || norm.starts_with(&format!("{res}/"))
            || (allow_empty_or_root && res.starts_with(&format!("{norm}/api/v2")))
        {
            return Err(MonarrError::Config(format!(
                "invalid {field_name} '{norm}'; collides with reserved daemon route '{res}'"
            )));
        }
    }
    Ok(norm.to_string())
}

fn normalize_and_validate_qbit_url_base(raw: &str, mcp_http_path: &str) -> Result<String> {
    validate_static_route_prefix(
        raw,
        "[qbit].url_base",
        true,
        &[
            "/api/v1",
            "/api/v1/status",
            "/api/v1/doctor",
            "/healthz",
            "/metrics",
            "/mcp",
            mcp_http_path,
        ],
    )
}

/// Render a well-commented standalone `monarr-bt.toml` configuration with optional `[qbit]` settings.
#[cfg(test)]
pub fn render_annotated_example_toml_with_options(
    token: &str,
    data_dir: &Path,
    qbit_enabled: bool,
    qbit_url_base: &str,
) -> String {
    render_annotated_example_toml_with_topology(token, data_dir, qbit_enabled, qbit_url_base, false)
}

/// Render a well-commented standalone `monarr-bt.toml` configuration specifying local vs remote
/// deployment topology (`--remote` sets `[daemon].deployment_mode = "remote"`).
pub fn render_annotated_example_toml_with_topology(
    token: &str,
    data_dir: &Path,
    qbit_enabled: bool,
    qbit_url_base: &str,
    remote_mode: bool,
) -> String {
    let downloads_dir = data_dir.join("downloads");
    let resume_dir = data_dir.join("bt-resume");
    let data_lit = toml_path_literal(data_dir);
    let dl_lit = toml_path_literal(&downloads_dir);
    let resume_lit = toml_path_literal(&resume_dir);
    let tok_lit = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());
    let qbit_base_lit = serde_json::to_string(qbit_url_base).unwrap_or_else(|_| "\"\"".to_string());
    let mode_lit = if remote_mode {
        "\"remote\""
    } else {
        "\"local\""
    };

    format!(
        r#"# monarr-bt standalone private-tracker BitTorrent + MCP configuration
# Generated with strict private-tracker defaults (zero DHT/PEX/LSD/WebSeed).
# Keep permissions 0600 (owner read/write only) because [mcp].auth_token is a bearer credential.

[daemon]
# Deployment topology: "local" (default, co-located with monarr) or "remote" (remote seedbox/torrent client).
# CAPMail ([capmail]) is strictly permitted only when deployment_mode = "remote".
deployment_mode = {mode_lit}
# Persistent directory for monarr-bt.db (EXCLUSIVE WAL mode) and state.
data_dir = {data_lit}
# Allowed canonical download root directories for add_transfer / set_transfer_location.
download_roots = [{dl_lit}]
# Loopback bind by default; non-loopback binds require [mcp].auth_token >= 16 chars.
http_bind = "127.0.0.1:8790"
# Logging format written to stderr: "pretty" or "json".
log_format = "pretty"
# Fail-closed admission guard: reject magnet links and private=0 .torrent files.
require_private_torrents = true
# Additional tracker domains to block unconditionally (subdomain-matched).
blocked_trackers = []

[bt]
# TCP/uTP listener address for incoming BitTorrent peers.
listen_addr = "0.0.0.0:6881"
download_dir = {dl_lit}
resume_dir = {resume_lit}
max_peers_per_torrent = 50
# Wire identity (User-Agent + -MNxxxx- Peer-ID prefix) is compile-time immutable
# and derived directly from the binary version to prevent config impersonation.
# Always keep DHT, PEX, LSD, BEP-10, and WebSeeds hard-disabled engine-wide.
private_tracker_mode = "always_strict"
require_private_torrents = true
# Built-in strict-whitelist interlock for broadcasthe.net, landof.tv, passthepopcorn.me.
# Stays enabled by default until explicit staff whitelisting is granted.
use_default_strict_whitelist = true
blocked_trackers = []
approved_private_trackers = []
enable_dht_public = false
enable_pex_public = false
enable_lsd_public = false
enable_webseeds_public = false
announce_timeout_secs = 15
shutdown_announce_timeout_secs = 5
ssrf_mitigation = true
fsync_on_complete = true
min_free_disk_gib = 1.0
enable_utp = true
max_utp_peers = 150
encryption_mode = "prefer"
announce_dual_stack_ip = true
# Optional VPN interface pinning (fail-closed if missing):
# bind_interface = "wg0"
# Optional SOCKS5h proxy URL (forces fail-closed TCP tunneling; disables UDP/uTP):
# proxy_url = "socks5h://127.0.0.1:1080"

[mcp]
enable_stdio = true
enable_http = true
http_path = "/mcp"
# Strong bearer token protecting HTTP /mcp, /metrics, /api/v1/status, and /api/v1/doctor.
auth_token = {tok_lit}
# When true, mutating MCP tools fail closed.
read_only = false
# Two-phase confirm_token required for destructive actions (remove, config_patch, peer ban).
require_explicit_confirm_for_destructive = true
fence_untrusted_data = true
# Standalone least-privilege MCP toolsets (excludes media/plex/livetv/arr/guardian/email/youtube).
toolsets = ["core", "bt", "transfers"]

[qbit]
# Optional qBittorrent WebAPI v2 compatibility server for Sonarr, Radarr, and cross-seed.
# Disabled by default; enable via `monarr-bt init --qbit` or `monarr-bt serve --qbit`.
enabled = {qbit_enabled}
username = "admin"
# Optional dedicated qBit password; falls back to [mcp].auth_token when omitted/empty.
# password = ""
# Optional URL base prefix (e.g. "/qbit"); leave "" to mount /api/v2/* at root.
url_base = {qbit_base_lit}
cookie_secure = false

[capmail]
# Optional Muddle Box CAPMail v0.1 federation, scoped capability tokens (cap1.<b64url>),
# and out-of-band HITL approval gate for destructive MCP actions.
# Strictly restricted to remote torrent client installs ([daemon].deployment_mode = "remote").
enabled = false
node_domain = "monarr-bt.local"
# Base URL of your Muddle Box server (must be https:// unless allow_private_endpoints = true).
# muddle_base_url = "https://mail.example.com"
# Pinned Ed25519 verifying key (base64url) from `monarr-bt capmail probe`.
# muddle_server_pubkey_b64 = ""
# Optional pre-authorized Muddle SignedCapabilityToken JSON (secret; redacted in /api/v1/status & config_get).
# muddle_capability_token_json = ""
# alert_recipient = "ops@example.com"
# approval_recipient = "approver@example.com"
# Map of trusted approver email -> pinned Ed25519 verifying key (base64url).
trusted_approvers = {{}}
require_remote_approval_for_destructive = false
require_webauthn_for_approval = false
alert_cooldown_secs = 300
approval_ttl_secs = 300
# Hard ceiling <= 22 bits for Front Porch BLAKE3 PoW knocks.
max_outbound_pow_bits = 18
allow_private_endpoints = false
"#
    )
}

pub fn normalize_blocked_host(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

pub fn host_matches_domain(host: &str, domain: &str) -> bool {
    let h = normalize_blocked_host(host);
    let d = normalize_blocked_host(domain);
    !d.is_empty() && (h == d || h.ends_with(&format!(".{d}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::SecretString;

    #[test]
    fn default_config_is_private_only_and_validates() {
        let mut cfg = StandaloneBtConfig::default();
        #[cfg(not(feature = "bt-public-bench"))]
        assert!(!std::hint::black_box(monarr_bt::PUBLIC_DISCOVERY_COMPILED));
        #[cfg(feature = "bt-public-bench")]
        assert!(std::hint::black_box(monarr_bt::PUBLIC_DISCOVERY_COMPILED));
        assert!(cfg.daemon.require_private_torrents);
        assert!(cfg.bt.require_private_torrents);
        assert!(cfg.bt.use_default_strict_whitelist);
        assert!(cfg.bt.blocked_trackers.is_empty());
        assert_eq!(
            cfg.bt.private_tracker_mode,
            PrivateTrackerMode::AlwaysStrict
        );
        assert!(!cfg.bt.enable_dht_public);
        assert!(!cfg.bt.enable_pex_public);
        assert!(!cfg.bt.enable_lsd_public);
        assert!(!cfg.bt.enable_webseeds_public);
        assert_eq!(
            cfg.mcp.toolsets,
            vec![
                "core".to_string(),
                "bt".to_string(),
                "transfers".to_string()
            ]
        );
        assert!(cfg.mcp.require_explicit_confirm_for_destructive);
        cfg.validate().expect("default config should validate");
    }

    #[test]
    fn partial_toml_preserves_standalone_defaults() {
        let raw = r#"
[daemon]
data_dir = "/tmp/monarr-bt-test"

[bt]
listen_addr = "0.0.0.0:6889"

[mcp]
read_only = true
"#;
        let cfg = StandaloneBtConfig::from_toml_str(raw).expect("partial toml parses");
        assert_eq!(cfg.bt.listen_addr, "0.0.0.0:6889");
        assert_eq!(
            cfg.bt.private_tracker_mode,
            PrivateTrackerMode::AlwaysStrict
        );
        assert!(!cfg.bt.enable_dht_public);
        assert!(!cfg.bt.enable_pex_public);
        assert!(!cfg.bt.enable_lsd_public);
        assert!(!cfg.bt.enable_webseeds_public);
        assert_eq!(
            cfg.bt.download_dir,
            PathBuf::from("/tmp/monarr-bt-test/downloads")
        );
        assert_eq!(
            cfg.bt.resume_dir,
            PathBuf::from("/tmp/monarr-bt-test/bt-resume")
        );
        assert_eq!(
            cfg.daemon.download_roots,
            vec![PathBuf::from("/tmp/monarr-bt-test/downloads")]
        );
        assert!(cfg.mcp.read_only);
        assert_eq!(
            cfg.mcp.toolsets,
            vec![
                "core".to_string(),
                "bt".to_string(),
                "transfers".to_string()
            ]
        );
    }

    #[test]
    fn rejects_non_loopback_http_bind_without_strong_auth_token() {
        let mut cfg = StandaloneBtConfig::default();
        cfg.daemon.http_bind = "0.0.0.0:8790".to_string();
        cfg.mcp.auth_token = None;
        assert!(cfg.validate().is_err());

        cfg.mcp.auth_token = Some(SecretString::new("too-short-15ch"));
        assert!(cfg.validate().is_err());

        cfg.mcp.auth_token = Some(SecretString::new("0123456789abcdef"));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_populates_empty_download_roots_from_bt_download_dir() {
        let mut cfg = StandaloneBtConfig::default();
        cfg.bt.download_dir = PathBuf::from("/srv/torrents");
        cfg.daemon.download_roots.clear();
        cfg.validate().expect("validate fills download_roots");
        assert_eq!(
            cfg.daemon.download_roots,
            vec![PathBuf::from("/srv/torrents")]
        );
    }

    #[test]
    fn rendered_example_toml_round_trips_and_validates() {
        let tok = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let rendered =
            render_annotated_example_toml_with_options(tok, Path::new("/tmp/bt-init"), false, "");
        let parsed = StandaloneBtConfig::from_toml_str(&rendered)
            .expect("rendered config must parse and validate");
        assert_eq!(
            parsed
                .mcp
                .auth_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some(tok)
        );
        assert!(parsed.daemon.require_private_torrents);
        assert!(parsed.bt.require_private_torrents);
        assert!(parsed.bt.use_default_strict_whitelist);
        assert!(parsed.bt.blocked_trackers.is_empty());
        assert_eq!(
            parsed.daemon.download_roots,
            vec![PathBuf::from("/tmp/bt-init/downloads")]
        );
    }

    #[test]
    fn validate_syncs_daemon_policy_into_bt_config() {
        let raw = r#"
[daemon]
require_private_torrents = true
blocked_trackers = ["Evil.Tracker.", "sub.bad.org", "EVIL.TRACKER"]

[bt]
require_private_torrents = false
blocked_trackers = ["sub.bad.org."]
"#;
        let cfg = StandaloneBtConfig::from_toml_str(raw).expect("config validates");
        assert!(cfg.bt.require_private_torrents);
        assert_eq!(
            cfg.bt.blocked_trackers,
            vec!["sub.bad.org.".to_string(), "evil.tracker".to_string()]
        );

        let relaxed = r#"
[daemon]
require_private_torrents = false
"#;
        let relaxed_cfg = StandaloneBtConfig::from_toml_str(relaxed).expect("relaxed validates");
        assert!(!relaxed_cfg.daemon.require_private_torrents);
        assert!(!relaxed_cfg.bt.require_private_torrents);
    }

    #[test]
    fn qbit_config_enforces_password_username_url_base_and_redaction() {
        // 1. Fail closed on loopback when qbit.enabled = true without any password/token.
        let mut cfg = StandaloneBtConfig::default();
        cfg.qbit.enabled = true;
        cfg.qbit.password = None;
        cfg.mcp.auth_token = None;
        assert!(
            cfg.validate().is_err(),
            "anonymous qBit API must fail closed"
        );

        // 2. Falls back to [mcp].auth_token when [qbit].password is empty/whitespace.
        cfg.mcp.auth_token = Some(SecretString::new("mcp-token-0123456789"));
        cfg.qbit.password = Some(SecretString::new("   "));
        cfg.validate().expect("falls back to mcp.auth_token");
        assert_eq!(
            cfg.effective_qbit_password()
                .map(SecretString::expose_secret),
            Some("mcp-token-0123456789")
        );

        // 3. Dedicated [qbit].password takes precedence over [mcp].auth_token.
        cfg.qbit.password = Some(SecretString::new("qbit-pass-0123456789"));
        cfg.validate().expect("dedicated password validates");
        assert_eq!(
            cfg.effective_qbit_password()
                .map(SecretString::expose_secret),
            Some("qbit-pass-0123456789")
        );

        // 4. Non-loopback bind rejects weak qBit password (< 16 chars) even if mcp.auth_token is strong.
        cfg.daemon.http_bind = "0.0.0.0:8790".to_string();
        cfg.qbit.password = Some(SecretString::new("short"));
        assert!(cfg.validate().is_err());

        cfg.qbit.password = Some(SecretString::new("qbit-strong-secret-1234"));
        cfg.validate()
            .expect("strong non-loopback qBit password passes");

        // 5. Empty username rejected.
        cfg.qbit.username = "  ".to_string();
        assert!(cfg.validate().is_err());
        cfg.qbit.username = "admin".to_string();

        // 6. url_base validation and normalization.
        for bad in [
            "qbit",
            "/qbit?foo=1",
            "/qbit#frag",
            "/qbit bad",
            "/api/v1",
            "/api/v1/sub",
            "/healthz",
            "/metrics",
            "/mcp",
        ] {
            cfg.qbit.url_base = bad.to_string();
            assert!(cfg.validate().is_err(), "url_base '{bad}' must be rejected");
        }
        cfg.qbit.url_base = "/qbit/".to_string();
        cfg.validate().expect("trailing slash normalized");
        assert_eq!(cfg.qbit.url_base, "/qbit");

        cfg.qbit.url_base = "/".to_string();
        cfg.validate().expect("root slash normalized to empty");
        assert_eq!(cfg.qbit.url_base, "");

        // 7. Redaction and patch preservation for [qbit].password.
        let redacted = cfg.to_redacted_json().expect("redact");
        assert_eq!(redacted["qbit"]["password"], "[REDACTED]");
        cfg.apply_json_patch(&serde_json::json!({
            "qbit": {
                "password": "[REDACTED]",
                "cookie_secure": true
            }
        }))
        .expect("patch preserving [REDACTED] password");
        assert_eq!(
            cfg.qbit.password.as_ref().map(SecretString::expose_secret),
            Some("qbit-strong-secret-1234")
        );
        assert!(cfg.qbit.cookie_secure);
    }

    #[test]
    fn validate_overrides_legacy_monarr_identity_and_rejects_spoof() {
        let legacy = r#"
[bt]
user_agent = "Monarr/0.0.9"
peer_id_prefix = "-MN0009-"
"#;
        let parsed = StandaloneBtConfig::from_toml_str(legacy).expect("legacy monarr ID overrides");
        let (compiled_ua, compiled_prefix) = compiled_wire_identity().expect("compiled id");
        assert_eq!(parsed.bt.user_agent, compiled_ua);
        assert_eq!(parsed.bt.peer_id_prefix, compiled_prefix);

        let spoof_ua = r#"
[bt]
user_agent = "qBittorrent/5.0.4"
"#;
        assert!(StandaloneBtConfig::from_toml_str(spoof_ua).is_err());

        let spoof_prefix = r#"
[bt]
peer_id_prefix = "-qB5040-"
"#;
        assert!(StandaloneBtConfig::from_toml_str(spoof_prefix).is_err());
    }

    #[test]
    fn validates_proxy_url_and_shared_static_route_prefixes() {
        // #5: slashless, non-socks5, port=0, path/query/fragment proxy URLs fail closed.
        for bad_proxy in [
            "socks5h:127.0.0.1:1080",
            "http://127.0.0.1:8080",
            "https://127.0.0.1:8443",
            "socks5h://127.0.0.1:1080/extra",
            "socks5h://127.0.0.1:1080?x=1",
            "socks5h://127.0.0.1:1080#frag",
            "socks5h://127.0.0.1:0",
            "socks5h://",
        ] {
            let mut cfg = StandaloneBtConfig::default();
            cfg.bt.proxy_url = Some(bad_proxy.to_string());
            assert!(
                cfg.validate().is_err(),
                "proxy_url '{bad_proxy}' must be rejected"
            );
        }
        for ok_proxy in [
            "socks5://127.0.0.1:1080",
            "socks5h://alice:s3cr3t@127.0.0.1:1080",
        ] {
            let mut cfg = StandaloneBtConfig::default();
            cfg.bt.proxy_url = Some(ok_proxy.to_string());
            cfg.validate()
                .unwrap_or_else(|e| panic!("proxy_url '{ok_proxy}' should pass: {e}"));
        }

        // #14: shared static-route validator rejects Axum params/wildcards/control chars/collisions
        // on BOTH [mcp].http_path and [qbit].url_base.
        for bad_route in [
            "mcp",
            "",
            "/",
            "/mcp/:id",
            "/mcp/{id}",
            "/mcp/*rest",
            "/mcp//sub",
            "/mcp?x=1",
            "/mcp#frag",
            "/mcp bad",
            "/mcp\x07",
            "/healthz",
            "/healthz/sub",
            "/metrics",
            "/api/v1",
            "/api/v1/status",
            "/api/v1/doctor",
            "/api/v1/status/extra",
        ] {
            let mut cfg = StandaloneBtConfig::default();
            cfg.mcp.http_path = bad_route.to_string();
            assert!(
                cfg.validate().is_err(),
                "[mcp].http_path '{bad_route}' must be rejected"
            );
        }

        for bad_qbit in [
            "/qbit/:id",
            "/qbit/{id}",
            "/qbit/*",
            "/qbit//sub",
            "/qbit\x07",
            "/api/v1",
            "/api/v1/status",
            "/api/v1/doctor",
            "/healthz",
            "/metrics",
        ] {
            let mut cfg = StandaloneBtConfig::default();
            cfg.qbit.url_base = bad_qbit.to_string();
            assert!(
                cfg.validate().is_err(),
                "[qbit].url_base '{bad_qbit}' must be rejected"
            );
        }

        let mut custom = StandaloneBtConfig::default();
        custom.mcp.http_path = "/custom-mcp/".to_string();
        custom.qbit.url_base = "/qbit".to_string();
        custom.validate().expect("distinct static routes validate");
        assert_eq!(custom.mcp.http_path, "/custom-mcp");

        custom.qbit.url_base = "/custom-mcp".to_string();
        assert!(custom.validate().is_err(), "colliding mcp/qbit paths fail");
    }

    #[test]
    fn capmail_config_validates_fail_closed_and_redacts_capability_json() {
        use chrono::{Duration, Utc};
        use monarr_capmail::{mint_mail_capability, CapabilityClaims, DaemonEd25519Key};

        let mut cfg = StandaloneBtConfig::default();
        assert_eq!(cfg.daemon.deployment_mode, DeploymentMode::Local);
        assert!(!cfg.capmail.enabled);
        assert!(!cfg.capmail_active());
        assert_eq!(cfg.capmail.node_domain, "monarr-bt.local");
        assert_eq!(cfg.capmail.alert_cooldown_secs, 300);
        assert_eq!(cfg.capmail.approval_ttl_secs, 300);
        assert_eq!(cfg.capmail.max_outbound_pow_bits, 18);
        assert!(!cfg.capmail.allow_private_endpoints);

        // Enabling CAPMail on a local deployment MUST fail closed.
        let mut local_bad = cfg.clone();
        local_bad.capmail.enabled = true;
        let local_err = local_bad.validate().unwrap_err();
        assert!(
            matches!(local_err, MonarrError::Policy(_)),
            "expected Policy error when enabling CAPMail in local mode, got: {local_err}"
        );

        let key = DaemonEd25519Key::generate().unwrap();
        let pub_b64 = key.public_key_b64();
        let mail_cap = mint_mail_capability(
            &key,
            CapabilityClaims {
                token_id: "mail-tok-1".into(),
                parent_mcp_token_id: None,
                issuer: "muddle.example".into(),
                recipient_mailbox: "ops@muddle.example".into(),
                subject: "monarr-bt@monarr-bt.local".into(),
                on_behalf_of: None,
                allowed_cards: vec!["markdown".into(), "a2a_approval_request".into()],
                max_amount_usd: None,
                expires_at: Utc::now() + Duration::hours(1),
                renewable: false,
                max_renew_until: None,
            },
        )
        .unwrap();
        let cap_json = serde_json::to_string(&mail_cap).unwrap();

        cfg.daemon.deployment_mode = DeploymentMode::Remote;
        cfg.capmail.enabled = true;
        assert!(cfg.capmail_active());
        cfg.capmail.muddle_base_url = Some("https://mail.example.com".into());
        cfg.capmail.muddle_server_pubkey_b64 = Some(pub_b64.clone());
        cfg.capmail.muddle_capability_token_json = Some(SecretString::new(cap_json.clone()));
        cfg.capmail.alert_recipient = Some("ops@example.com".into());
        cfg.capmail.approval_recipient = Some("approver@example.com".into());
        cfg.capmail
            .trusted_approvers
            .insert("approver@example.com".into(), pub_b64.clone());
        cfg.validate().expect("valid capmail config passes");

        // Redaction must mask muddle_capability_token_json and patch must preserve it.
        let redacted = cfg.to_redacted_json().unwrap();
        assert_eq!(
            redacted["capmail"]["muddle_capability_token_json"],
            "[REDACTED]"
        );
        assert!(!redacted.to_string().contains("mail-tok-1"));
        cfg.apply_json_patch(&serde_json::json!({
            "capmail": { "alert_cooldown_secs": 120 }
        }))
        .expect("unrelated patch preserves redacted muddle_capability_token_json");
        assert_eq!(
            cfg.capmail
                .muddle_capability_token_json
                .as_ref()
                .map(SecretString::expose_secret),
            Some(cap_json.as_str())
        );
        assert_eq!(cfg.capmail.alert_cooldown_secs, 120);

        // Fail-closed validation checks when enabled.
        let mut bad = cfg.clone();
        bad.capmail.node_domain = "   ".into();
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.capmail.max_outbound_pow_bits = 23;
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.capmail.muddle_base_url = Some("http://mail.example.com".into());
        assert!(bad.validate().is_err());
        bad.capmail.allow_private_endpoints = true;
        assert!(bad.validate().is_ok());

        let mut bad = cfg.clone();
        bad.capmail.muddle_base_url = Some("https://127.0.0.1:8443".into());
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.capmail.muddle_server_pubkey_b64 = Some("not-a-valid-key".into());
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.capmail
            .trusted_approvers
            .insert("approver@example.com".into(), "AAAA".into());
        assert!(bad.validate().is_err());

        let mut bad = cfg.clone();
        bad.capmail.muddle_capability_token_json = Some(SecretString::new("{invalid json"));
        assert!(bad.validate().is_err());
    }

    #[cfg(feature = "bt-public-bench")]
    #[test]
    fn public_bench_soak_config_validates_with_local_mode() {
        let raw = r#"
[daemon]
data_dir = "/tmp/monarr-bt-soak-unit"
http_bind = "127.0.0.1:18790"
deployment_mode = "local"
require_private_torrents = false

[bt]
listen_addr = "0.0.0.0:16881"
private_tracker_mode = "public_allowed"
require_private_torrents = false
enable_dht_public = true
enable_pex_public = true
enable_lsd_public = false
enable_webseeds_public = true
min_free_disk_gib = 100.0

[capmail]
enabled = false
"#;
        let cfg = StandaloneBtConfig::from_toml_str(raw)
            .expect("bt-public-bench soak TOML should validate");
        assert!(std::hint::black_box(monarr_bt::PUBLIC_DISCOVERY_COMPILED));
        assert_eq!(cfg.daemon.deployment_mode, DeploymentMode::Local);
        assert!(!cfg.capmail_active());
        assert!(!cfg.daemon.require_private_torrents);
        assert!(!cfg.bt.require_private_torrents);
        assert_eq!(
            cfg.bt.private_tracker_mode,
            PrivateTrackerMode::PublicAllowed
        );
        assert!(cfg.bt.enable_dht_public);
        assert!(cfg.bt.enable_pex_public);
        assert!(!cfg.bt.enable_lsd_public);
        assert!(cfg.bt.enable_webseeds_public);
    }
}
