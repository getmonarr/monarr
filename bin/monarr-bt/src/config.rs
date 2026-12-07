use monarr_bt::net_guard::validate_interface_name;
use monarr_bt::policy::{generate_honest_peer_id, validate_honest_user_agent};
use monarr_core::config::{BtNativeConfig, McpConfig, PrivateTrackerMode};
use monarr_core::secret::redact_json_secrets;
use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub const DEFAULT_DATA_DIR: &str = "./monarr-bt-data";
pub const DEFAULT_HTTP_BIND: &str = "127.0.0.1:8790";
pub const MIN_NON_LOOPBACK_TOKEN_LEN: usize = 16;

/// Standalone daemon operational, HTTP, and private-only admission settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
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
            download_roots: vec![data_dir.join("downloads")],
            data_dir,
            http_bind: DEFAULT_HTTP_BIND.to_string(),
            log_format: "pretty".to_string(),
            require_private_torrents: true,
            blocked_trackers: Vec::new(),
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
        }
    }
}

pub fn default_standalone_bt_config() -> BtNativeConfig {
    let data_dir = PathBuf::from(DEFAULT_DATA_DIR);
    BtNativeConfig {
        listen_addr: "0.0.0.0:6881".to_string(),
        download_dir: data_dir.join("downloads"),
        resume_dir: data_dir.join("bt-resume"),
        private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
        require_private_torrents: true,
        use_default_strict_whitelist: false,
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
                .map(|s| s.expose_secret().trim())
                .is_some_and(|tok| {
                    tok.len() >= MIN_NON_LOOPBACK_TOKEN_LEN && !tok.chars().any(char::is_whitespace)
                });
            if !valid_token {
                return Err(MonarrError::Policy(format!(
                    "refusing non-loopback [daemon].http_bind '{}' without [mcp].auth_token (>= {MIN_NON_LOOPBACK_TOKEN_LEN} non-whitespace chars)",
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

        let http_path = self.mcp.http_path.trim();
        if http_path.is_empty()
            || !http_path.starts_with('/')
            || http_path.chars().any(char::is_whitespace)
        {
            return Err(MonarrError::Config(format!(
                "invalid [mcp].http_path '{}'; must start with '/' and contain no whitespace",
                self.mcp.http_path
            )));
        }

        validate_honest_user_agent(&self.bt.user_agent)?;
        generate_honest_peer_id(&self.bt.peer_id_prefix)?;

        if let Some(ref iface) = self.bt.bind_interface {
            if !iface.trim().is_empty() {
                validate_interface_name(iface)?;
            }
        }
        if let Some(ref proxy) = self.bt.proxy_url {
            let trimmed = proxy.trim();
            if !trimmed.is_empty() {
                let parsed = url::Url::parse(trimmed).map_err(|e| {
                    MonarrError::Config(format!("invalid [bt].proxy_url '{trimmed}': {e}"))
                })?;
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

        Ok(())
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

    /// Return a JSON representation with `auth_token` and any embedded URL credentials redacted.
    pub fn to_redacted_json(&self) -> Result<Value> {
        let mut val = serde_json::to_value(self).map_err(|e| MonarrError::Config(e.to_string()))?;
        redact_json_secrets(&mut val);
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
        if let Some(ref tok) = updated.mcp.auth_token {
            if tok.expose_secret() == "[REDACTED]" {
                updated.mcp.auth_token = prev.mcp.auth_token.clone();
            }
        } else if patch.pointer("/mcp/auth_token").and_then(Value::as_str) == Some("[REDACTED]") {
            updated.mcp.auth_token = prev.mcp.auth_token.clone();
        }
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

        Ok(())
    }
}

/// Format an arbitrary path as a valid TOML basic string literal.
fn toml_path_literal(path: &Path) -> String {
    serde_json::to_string(&path.display().to_string()).unwrap_or_else(|_| "\"\"".to_string())
}

/// Render a well-commented standalone `monarr-bt.toml` configuration for `monarr-bt init`.
pub fn render_annotated_example_toml(token: &str, data_dir: &Path) -> String {
    let downloads_dir = data_dir.join("downloads");
    let resume_dir = data_dir.join("bt-resume");
    let data_lit = toml_path_literal(data_dir);
    let dl_lit = toml_path_literal(&downloads_dir);
    let resume_lit = toml_path_literal(&resume_dir);
    let tok_lit = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r#"# monarr-bt standalone private-tracker BitTorrent + MCP configuration
# Generated with strict private-tracker defaults (zero DHT/PEX/LSD/WebSeed).
# Keep permissions 0600 (owner read/write only) because [mcp].auth_token is a bearer credential.

[daemon]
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
# Honest client identification per private-tracker staff compliance rules.
peer_id_prefix = "-MN0100-"
user_agent = "Monarr/0.1.0"
# Always keep DHT, PEX, LSD, BEP-10, and WebSeeds hard-disabled engine-wide.
private_tracker_mode = "always_strict"
require_private_torrents = true
# Opt-in strict-whitelist interlock for broadcasthe.net, landof.tv, passthepopcorn.me.
# Set true to block those domains unless explicitly listed in approved_private_trackers.
use_default_strict_whitelist = false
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
        assert!(!std::hint::black_box(monarr_bt::PUBLIC_DISCOVERY_COMPILED));
        assert!(cfg.daemon.require_private_torrents);
        assert!(cfg.bt.require_private_torrents);
        assert!(!cfg.bt.use_default_strict_whitelist);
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
        let rendered = render_annotated_example_toml(tok, Path::new("/tmp/bt-init"));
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
        assert!(!parsed.bt.use_default_strict_whitelist);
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
}
