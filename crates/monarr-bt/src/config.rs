use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Derived BitTorrent memory ceilings from `monarr_kernel::ContainerMemoryBudget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtMemoryLimits {
    pub in_flight_mem_budget_mib: usize,
    pub write_queue_max_mib: usize,
    pub read_cache_mib: usize,
    pub rss_hard_ceiling_mib: usize,
}

impl BtMemoryLimits {
    pub fn from_budget(budget: &monarr_kernel::memory::ContainerMemoryBudget) -> Self {
        if budget.constrained_256m {
            Self {
                in_flight_mem_budget_mib: 32,
                write_queue_max_mib: 24,
                read_cache_mib: 8,
                rss_hard_ceiling_mib: 200,
            }
        } else {
            Self {
                in_flight_mem_budget_mib: 96,
                write_queue_max_mib: 64,
                read_cache_mib: 32,
                rss_hard_ceiling_mib: 512,
            }
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PrivateTrackerMode {
    /// Automatically engage global strict private mode (closing DHT/PEX/BEP-10)
    /// whenever approved_private_trackers is non-empty or any private=1 torrent is active.
    #[default]
    Auto,
    /// Always keep DHT, PEX, LSD, BEP-10, and WebSeeds hard-disabled engine-wide.
    AlwaysStrict,
    /// Allow public discovery (DHT/PEX) for non-private torrents while still enforcing
    /// BEP-27 isolation per private torrent.
    PublicAllowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionMode {
    #[default]
    Prefer,
    Require,
    Allow,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BtNativeConfig {
    pub listen_addr: String,
    pub download_dir: PathBuf,
    pub resume_dir: PathBuf,
    pub max_peers_per_torrent: usize,
    pub peer_id_prefix: String,
    pub user_agent: String,
    /// Deprecated no-op field kept for config compatibility; BEP-27 `private=1` is always enforced.
    pub allow_private_override: bool,
    #[serde(default)]
    pub private_tracker_mode: PrivateTrackerMode,
    pub enable_dht_public: bool,
    pub enable_pex_public: bool,
    pub enable_lsd_public: bool,
    pub announce_timeout_secs: u64,
    pub shutdown_announce_timeout_secs: u64,
    /// Explicit private tracker domains approved by staff for native_bt (empty = strict-whitelist trackers blocked).
    #[serde(default)]
    pub approved_private_trackers: Vec<String>,
    /// Interval in seconds between JSONL telemetry snapshots in `resume_dir/telemetry.jsonl`.
    #[serde(default = "default_bt_telemetry_interval_secs")]
    pub telemetry_interval_secs: u64,
    /// Outbound peer dial rate cap in connections/second (0 = unlimited).
    #[serde(default)]
    pub connection_speed_per_sec: u32,
    /// Maximum concurrent half-open outbound TCP+handshake dials (0 = unlimited).
    #[serde(default)]
    pub max_half_open_connections: usize,
    /// Outbound DHT UDP packet budget in bytes/second (0 = unlimited).
    #[serde(default)]
    pub dht_upload_rate_limit_bps: u64,
    /// Minimum interval in seconds between slow-peer turnover evictions.
    #[serde(default = "default_bt_peer_turnover_interval_secs")]
    pub peer_turnover_interval_secs: u64,
    /// Block private/loopback/link-local/CGNAT IPs and ports <1024 on public tracker announces, redirects, DHT, PEX, and outbound dials.
    #[serde(default = "default_true")]
    pub ssrf_mitigation: bool,
    /// Optional network interface name (`wg0`, `tun0`, `en0`) to bind all BitTorrent sockets (`SO_BINDTODEVICE`/`IP_BOUND_IF`). Fail-closed if missing.
    #[serde(default)]
    pub bind_interface: Option<String>,
    /// Optional SOCKS5 proxy URL (`socks5://...` or `socks5h://...`) enforcing fail-closed TCP tunneling and blocking UDP trackers/DHT/uTP.
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// Issue `file.sync_data()` before marking downloads completed and announcing completion.
    #[serde(default = "default_true")]
    pub fsync_on_complete: bool,
    /// Minimum free disk reserve (GiB) required beyond remaining torrent bytes before admitting a new transfer (`<= 0.0` disables).
    #[serde(default = "default_bt_min_free_disk_gib")]
    pub min_free_disk_gib: f64,
    /// Enable BEP-42 IP-bound DHT node ID validation and /24 Sybil bucket cap.
    #[serde(default = "default_true")]
    pub enable_bep42_dht: bool,
    /// Opt-in UPnP IGD / NAT-PMP port mapping for incoming peer reachability (auto-disabled when `bind_interface` or `proxy_url` is set).
    #[serde(default)]
    pub enable_port_mapping: bool,
    /// Enable uTP (BEP-29) peer transport alongside TCP.
    #[serde(default = "default_true")]
    pub enable_utp: bool,
    /// Maximum concurrent active uTP peers across all torrents.
    #[serde(default = "default_bt_max_utp_peers")]
    pub max_utp_peers: usize,
    /// Opt-in BEP-19 HTTP WebSeeds for public non-strict torrents (strictly disabled on private/strict torrents).
    #[serde(default)]
    pub enable_webseeds_public: bool,
    /// MSE/PE protocol encryption policy.
    #[serde(default)]
    pub encryption_mode: EncryptionMode,
    /// Whether global default share limits are enabled.
    #[serde(default)]
    pub default_share_limits_enabled: bool,
    /// Report complementary global IPv6/IPv4 address on dual-stack HTTP announces (auto-disabled under proxy).
    #[serde(default = "default_true")]
    pub announce_dual_stack_ip: bool,
    /// Optional explicit global IPv4 override for BEP-7 dual-stack tracker hints.
    #[serde(default)]
    pub announce_ipv4: Option<std::net::Ipv4Addr>,
    /// Optional explicit global IPv6 override for BEP-7 dual-stack tracker hints.
    #[serde(default)]
    pub announce_ipv6: Option<std::net::Ipv6Addr>,
    /// Reject non-private torrents (`private=0`) and `magnet:` links at admission.
    #[serde(default)]
    pub require_private_torrents: bool,
    /// Enforce the built-in strict-whitelist domain blocklist (`STRICT_WHITELIST_TRACKER_DOMAINS`) unless explicitly approved.
    #[serde(default = "default_true")]
    pub use_default_strict_whitelist: bool,
    /// Explicit operator acknowledgment required before overriding non-BTN strict-whitelist protections
    /// (`use_default_strict_whitelist = false` or `approved_private_trackers`). BTN domains remain immutably blocked.
    #[serde(default)]
    pub acknowledge_strict_whitelist_override: bool,
    /// Explicit tracker domains blocked from being contacted by `native_bt` (unless listed in `approved_private_trackers`).
    #[serde(default)]
    pub blocked_trackers: Vec<String>,
}

fn default_bt_telemetry_interval_secs() -> u64 {
    60
}

fn default_bt_peer_turnover_interval_secs() -> u64 {
    5
}

fn default_bt_min_free_disk_gib() -> f64 {
    1.0
}

fn default_bt_max_utp_peers() -> usize {
    150
}

impl Default for BtNativeConfig {
    fn default() -> Self {
        Self {
            listen_addr: "0.0.0.0:6881".to_string(),
            download_dir: PathBuf::from("./monarr-bt-data/downloads"),
            resume_dir: PathBuf::from("./monarr-bt-data/bt-resume"),
            max_peers_per_torrent: 50,
            peer_id_prefix: "-MN0200-".to_string(),
            user_agent: "Monarr/0.2.0".to_string(),
            allow_private_override: false,
            private_tracker_mode: PrivateTrackerMode::Auto,
            enable_dht_public: true,
            enable_pex_public: true,
            enable_lsd_public: false,
            announce_timeout_secs: 15,
            shutdown_announce_timeout_secs: 5,
            approved_private_trackers: Vec::new(),
            telemetry_interval_secs: default_bt_telemetry_interval_secs(),
            connection_speed_per_sec: 0,
            max_half_open_connections: 0,
            dht_upload_rate_limit_bps: 0,
            peer_turnover_interval_secs: default_bt_peer_turnover_interval_secs(),
            ssrf_mitigation: true,
            bind_interface: None,
            proxy_url: None,
            fsync_on_complete: true,
            min_free_disk_gib: default_bt_min_free_disk_gib(),
            enable_bep42_dht: true,
            enable_port_mapping: false,
            enable_utp: true,
            max_utp_peers: default_bt_max_utp_peers(),
            enable_webseeds_public: false,
            encryption_mode: EncryptionMode::Prefer,
            default_share_limits_enabled: false,
            announce_dual_stack_ip: true,
            announce_ipv4: None,
            announce_ipv6: None,
            require_private_torrents: false,
            use_default_strict_whitelist: true,
            acknowledge_strict_whitelist_override: false,
            blocked_trackers: Vec::new(),
        }
    }
}

impl BtNativeConfig {
    /// Construct a hardened configuration strictly for an authorized `MonarrSwarm` instance.
    ///
    /// Keeps all public discovery (`DHT`, `PEX`, `LSD`, `WebSeeds`, `BEP-42`) and port mapping
    /// disabled, enforces `AlwaysStrict` private mode, `require_private_torrents = true`,
    /// `use_default_strict_whitelist = true`, `allow_private_override = false`, and dedicated
    /// listen address / data directories isolated from external BTN/PTP clients.
    pub fn for_authorized_swarm(
        listen_addr: impl Into<String>,
        download_dir: impl Into<PathBuf>,
        resume_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            listen_addr: listen_addr.into(),
            download_dir: download_dir.into(),
            resume_dir: resume_dir.into(),
            allow_private_override: false,
            private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
            enable_dht_public: false,
            enable_pex_public: false,
            enable_lsd_public: false,
            enable_bep42_dht: false,
            enable_port_mapping: false,
            enable_webseeds_public: false,
            approved_private_trackers: Vec::new(),
            ssrf_mitigation: true,
            encryption_mode: EncryptionMode::Require,
            require_private_torrents: true,
            use_default_strict_whitelist: true,
            acknowledge_strict_whitelist_override: false,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorized_swarm_config_disables_all_public_discovery_and_locks_strict_whitelist() {
        let cfg = BtNativeConfig::for_authorized_swarm(
            "0.0.0.0:17881",
            "./swarm-data/seeds",
            "./swarm-data/bt-resume",
        );
        assert_eq!(cfg.listen_addr, "0.0.0.0:17881");
        assert_eq!(cfg.download_dir, PathBuf::from("./swarm-data/seeds"));
        assert_eq!(cfg.resume_dir, PathBuf::from("./swarm-data/bt-resume"));
        assert!(!cfg.enable_dht_public);
        assert!(!cfg.enable_pex_public);
        assert!(!cfg.enable_lsd_public);
        assert!(!cfg.enable_bep42_dht);
        assert!(!cfg.enable_port_mapping);
        assert!(!cfg.enable_webseeds_public);
        assert!(!cfg.allow_private_override);
        assert_eq!(cfg.private_tracker_mode, PrivateTrackerMode::AlwaysStrict);
        assert!(cfg.require_private_torrents);
        assert!(cfg.use_default_strict_whitelist);
        assert!(!cfg.acknowledge_strict_whitelist_override);
        assert!(cfg.approved_private_trackers.is_empty());
        assert!(cfg.ssrf_mitigation);
        assert_eq!(cfg.encryption_mode, EncryptionMode::Require);
    }
}
