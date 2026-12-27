use crate::storage_io::DiskCacheStats;
use crate::tracker::AnnounceTelemetryRecord;
use chrono::{DateTime, Utc};
use monarr_core::{Result, TransferState};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TELEMETRY_MAX_BYTES: u64 = 10 * 1024 * 1024;
const MAX_SECURITY_EVENTS: usize = 200;
const RESUME_PERMS_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtSecurityEvent {
    pub ts_utc: DateTime<Utc>,
    pub event: String,
    pub severity: String,
    pub peer_ip: Option<String>,
    pub info_hash: Option<String>,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct BtTelemetryCounters {
    pub total_verified_downloaded_bytes: AtomicU64,
    pub total_flushed_uploaded_bytes: AtomicU64,
    pub total_wire_rx_bytes: AtomicU64,
    pub total_wire_tx_bytes: AtomicU64,
    pub total_duplicate_block_bytes: AtomicU64,
    pub total_corrupt_pieces: AtomicU64,
    pub total_corrupt_bytes: AtomicU64,
    pub total_pieces_verified: AtomicU64,
    pub total_pieces_served: AtomicU64,
    pub total_disk_read_errors: AtomicU64,
    pub total_disk_write_errors: AtomicU64,
    pub disk_fault_stops: AtomicU64,
    pub disk_fault_recoveries: AtomicU64,
    pub malformed_torrent_stops: AtomicU64,

    pub inbound_connections_accepted: AtomicU64,
    pub inbound_connections_rejected_banned: AtomicU64,
    pub inbound_connections_rejected_unknown: AtomicU64,
    pub inbound_connections_rejected_cap: AtomicU64,
    pub inbound_connections_rejected_ip_limit: AtomicU64,
    pub outbound_dials_attempted: AtomicU64,
    pub outbound_dials_succeeded: AtomicU64,
    pub outbound_dials_failed: AtomicU64,
    pub handshake_failures: AtomicU64,
    pub protocol_errors: AtomicU64,
    pub corrupt_auto_bans: AtomicU64,

    pub announces_total: AtomicU64,
    pub announces_ok: AtomicU64,
    pub announces_failed: AtomicU64,
    pub announces_suppressed_min_interval: AtomicU64,
    pub announces_suppressed_permanent: AtomicU64,
    pub announces_dormant: AtomicU64,
    pub announces_retried_backoff: AtomicU64,
    pub bep27_tracker_switches: AtomicU64,
    pub parked_stops_delivered: AtomicU64,
    pub parked_stops_abandoned: AtomicU64,
    pub events_started_sent: AtomicU64,
    pub events_completed_sent: AtomicU64,
    pub events_stopped_sent: AtomicU64,
    pub events_periodic_sent: AtomicU64,
    pub bep27_private_guards_enforced: AtomicU64,
    pub bep10_private_drops: AtomicU64,
    pub bep9_private_drops: AtomicU64,
    pub utp_dht_crosstalk_blocked: AtomicU64,
    pub strict_whitelist_blocks: AtomicU64,
    pub infohash_collision_blocks: AtomicU64,
    pub dht_queries_sent: AtomicU64,
    pub dht_peers_discovered: AtomicU64,
    pub pex_messages_rx: AtomicU64,
    pub pex_messages_tx: AtomicU64,
    pub pex_peers_discovered: AtomicU64,
    pub write_queue_pending_bytes: AtomicU64,
    pub file_pool_hits: AtomicU64,
    pub file_pool_misses: AtomicU64,
    pub snubbed_peers_evicted: AtomicU64,

    // Causal per-dial saturation & mechanism sensors
    pub in_flight_cap_hits: AtomicU64,
    pub owner_quota_cap_hits: AtomicU64,
    pub picker_scan_iters_total: AtomicU64,
    pub pipeline_empty_stalls: AtomicU64,
    pub pipeline_reqq_clamped_hits: AtomicU64,
    pub tx_channel_full_drops: AtomicU64,
    pub half_open_saturated_count: AtomicU64,
    pub dial_connect_timeouts: AtomicU64,
    pub dial_conn_refused: AtomicU64,
    pub handshake_timeouts: AtomicU64,
    pub evictions_uninterested: AtomicU64,
    pub evictions_choked_idle: AtomicU64,
    pub evictions_unchoked_snub: AtomicU64,
    pub evictions_slow_turnover: AtomicU64,
    pub write_budget_wait_count: AtomicU64,
    pub write_budget_wait_us_total: AtomicU64,
    pub eft_slow_peer_gated_hits: AtomicU64,
    pub eft_straggler_preemptions: AtomicU64,
    pub ssrf_blocks: AtomicU64,
    pub vpn_kill_switch_blocks: AtomicU64,
    pub mse_handshakes_succeeded: AtomicU64,
    pub mse_handshakes_failed: AtomicU64,
    pub mse_rc4_sessions: AtomicU64,
    pub dht_bep42_rejected: AtomicU64,
    pub utp_connections_accepted: AtomicU64,
    pub utp_dials_succeeded: AtomicU64,
    pub utp_dials_failed: AtomicU64,
    pub utp_retransmits: AtomicU64,
    pub webseed_bytes_downloaded: AtomicU64,

    recent_security_events: Mutex<VecDeque<BtSecurityEvent>>,
    security_log_tx: Mutex<Option<tokio::sync::mpsc::Sender<BtSecurityEvent>>>,
}

impl BtTelemetryCounters {
    pub fn set_security_log_sender(&self, tx: tokio::sync::mpsc::Sender<BtSecurityEvent>) {
        if let Ok(mut g) = self.security_log_tx.lock() {
            *g = Some(tx);
        }
    }

    pub fn clear_security_log_sender(&self) {
        if let Ok(mut g) = self.security_log_tx.lock() {
            *g = None;
        }
    }

    pub fn record_security_event(
        &self,
        event: &str,
        severity: &str,
        peer_ip: Option<IpAddr>,
        info_hash: Option<&str>,
        reason: impl Into<String>,
    ) {
        let ev = BtSecurityEvent {
            ts_utc: Utc::now(),
            event: event.to_string(),
            severity: severity.to_string(),
            peer_ip: peer_ip.map(|ip| ip.to_string()),
            info_hash: info_hash.map(str::to_string),
            reason: reason.into(),
        };
        if let Ok(mut q) = self.recent_security_events.lock() {
            if q.len() >= MAX_SECURITY_EVENTS {
                q.pop_front();
            }
            q.push_back(ev.clone());
        }
        if let Ok(tx_guard) = self.security_log_tx.lock() {
            if let Some(ref tx) = *tx_guard {
                let _ = tx.try_send(ev);
            }
        }
    }

    pub fn recent_security_events_snapshot(&self) -> Vec<BtSecurityEvent> {
        self.recent_security_events
            .lock()
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> BtGlobalCountersSnapshot {
        BtGlobalCountersSnapshot {
            total_verified_downloaded_bytes: self
                .total_verified_downloaded_bytes
                .load(Ordering::Relaxed),
            total_flushed_uploaded_bytes: self.total_flushed_uploaded_bytes.load(Ordering::Relaxed),
            total_wire_rx_bytes: self.total_wire_rx_bytes.load(Ordering::Relaxed),
            total_wire_tx_bytes: self.total_wire_tx_bytes.load(Ordering::Relaxed),
            total_duplicate_block_bytes: self.total_duplicate_block_bytes.load(Ordering::Relaxed),
            total_corrupt_pieces: self.total_corrupt_pieces.load(Ordering::Relaxed),
            total_corrupt_bytes: self.total_corrupt_bytes.load(Ordering::Relaxed),
            total_pieces_verified: self.total_pieces_verified.load(Ordering::Relaxed),
            total_pieces_served: self.total_pieces_served.load(Ordering::Relaxed),
            total_disk_read_errors: self.total_disk_read_errors.load(Ordering::Relaxed),
            total_disk_write_errors: self.total_disk_write_errors.load(Ordering::Relaxed),
            disk_fault_stops: self.disk_fault_stops.load(Ordering::Relaxed),
            disk_fault_recoveries: self.disk_fault_recoveries.load(Ordering::Relaxed),
            malformed_torrent_stops: self.malformed_torrent_stops.load(Ordering::Relaxed),
            inbound_connections_accepted: self.inbound_connections_accepted.load(Ordering::Relaxed),
            inbound_connections_rejected_banned: self
                .inbound_connections_rejected_banned
                .load(Ordering::Relaxed),
            inbound_connections_rejected_unknown: self
                .inbound_connections_rejected_unknown
                .load(Ordering::Relaxed),
            inbound_connections_rejected_cap: self
                .inbound_connections_rejected_cap
                .load(Ordering::Relaxed),
            inbound_connections_rejected_ip_limit: self
                .inbound_connections_rejected_ip_limit
                .load(Ordering::Relaxed),
            outbound_dials_attempted: self.outbound_dials_attempted.load(Ordering::Relaxed),
            outbound_dials_succeeded: self.outbound_dials_succeeded.load(Ordering::Relaxed),
            outbound_dials_failed: self.outbound_dials_failed.load(Ordering::Relaxed),
            handshake_failures: self.handshake_failures.load(Ordering::Relaxed),
            protocol_errors: self.protocol_errors.load(Ordering::Relaxed),
            corrupt_auto_bans: self.corrupt_auto_bans.load(Ordering::Relaxed),
            announces_total: self.announces_total.load(Ordering::Relaxed),
            announces_ok: self.announces_ok.load(Ordering::Relaxed),
            announces_failed: self.announces_failed.load(Ordering::Relaxed),
            announces_suppressed_min_interval: self
                .announces_suppressed_min_interval
                .load(Ordering::Relaxed),
            announces_suppressed_permanent: self
                .announces_suppressed_permanent
                .load(Ordering::Relaxed),
            announces_dormant: self.announces_dormant.load(Ordering::Relaxed),
            announces_retried_backoff: self.announces_retried_backoff.load(Ordering::Relaxed),
            bep27_tracker_switches: self.bep27_tracker_switches.load(Ordering::Relaxed),
            parked_stops_delivered: self.parked_stops_delivered.load(Ordering::Relaxed),
            parked_stops_abandoned: self.parked_stops_abandoned.load(Ordering::Relaxed),
            events_started_sent: self.events_started_sent.load(Ordering::Relaxed),
            events_completed_sent: self.events_completed_sent.load(Ordering::Relaxed),
            events_stopped_sent: self.events_stopped_sent.load(Ordering::Relaxed),
            events_periodic_sent: self.events_periodic_sent.load(Ordering::Relaxed),
            bep27_private_guards_enforced: self
                .bep27_private_guards_enforced
                .load(Ordering::Relaxed),
            bep10_private_drops: self.bep10_private_drops.load(Ordering::Relaxed),
            bep9_private_drops: self.bep9_private_drops.load(Ordering::Relaxed),
            utp_dht_crosstalk_blocked: self.utp_dht_crosstalk_blocked.load(Ordering::Relaxed),
            strict_whitelist_blocks: self.strict_whitelist_blocks.load(Ordering::Relaxed),
            infohash_collision_blocks: self.infohash_collision_blocks.load(Ordering::Relaxed),
            dht_queries_sent: self.dht_queries_sent.load(Ordering::Relaxed),
            dht_peers_discovered: self.dht_peers_discovered.load(Ordering::Relaxed),
            pex_messages_rx: self.pex_messages_rx.load(Ordering::Relaxed),
            pex_messages_tx: self.pex_messages_tx.load(Ordering::Relaxed),
            pex_peers_discovered: self.pex_peers_discovered.load(Ordering::Relaxed),
            write_queue_pending_bytes: self.write_queue_pending_bytes.load(Ordering::Relaxed),
            file_pool_hits: self.file_pool_hits.load(Ordering::Relaxed),
            file_pool_misses: self.file_pool_misses.load(Ordering::Relaxed),
            snubbed_peers_evicted: self.snubbed_peers_evicted.load(Ordering::Relaxed),
            in_flight_cap_hits: self.in_flight_cap_hits.load(Ordering::Relaxed),
            owner_quota_cap_hits: self.owner_quota_cap_hits.load(Ordering::Relaxed),
            picker_scan_iters_total: self.picker_scan_iters_total.load(Ordering::Relaxed),
            pipeline_empty_stalls: self.pipeline_empty_stalls.load(Ordering::Relaxed),
            pipeline_reqq_clamped_hits: self.pipeline_reqq_clamped_hits.load(Ordering::Relaxed),
            tx_channel_full_drops: self.tx_channel_full_drops.load(Ordering::Relaxed),
            half_open_saturated_count: self.half_open_saturated_count.load(Ordering::Relaxed),
            dial_connect_timeouts: self.dial_connect_timeouts.load(Ordering::Relaxed),
            dial_conn_refused: self.dial_conn_refused.load(Ordering::Relaxed),
            handshake_timeouts: self.handshake_timeouts.load(Ordering::Relaxed),
            evictions_uninterested: self.evictions_uninterested.load(Ordering::Relaxed),
            evictions_choked_idle: self.evictions_choked_idle.load(Ordering::Relaxed),
            evictions_unchoked_snub: self.evictions_unchoked_snub.load(Ordering::Relaxed),
            evictions_slow_turnover: self.evictions_slow_turnover.load(Ordering::Relaxed),
            write_budget_wait_count: self.write_budget_wait_count.load(Ordering::Relaxed),
            write_budget_wait_us_total: self.write_budget_wait_us_total.load(Ordering::Relaxed),
            eft_slow_peer_gated_hits: self.eft_slow_peer_gated_hits.load(Ordering::Relaxed),
            eft_straggler_preemptions: self.eft_straggler_preemptions.load(Ordering::Relaxed),
            ssrf_blocks: self.ssrf_blocks.load(Ordering::Relaxed),
            vpn_kill_switch_blocks: self.vpn_kill_switch_blocks.load(Ordering::Relaxed),
            mse_handshakes_succeeded: self.mse_handshakes_succeeded.load(Ordering::Relaxed),
            mse_handshakes_failed: self.mse_handshakes_failed.load(Ordering::Relaxed),
            mse_rc4_sessions: self.mse_rc4_sessions.load(Ordering::Relaxed),
            dht_bep42_rejected: self.dht_bep42_rejected.load(Ordering::Relaxed),
            utp_connections_accepted: self.utp_connections_accepted.load(Ordering::Relaxed),
            utp_dials_succeeded: self.utp_dials_succeeded.load(Ordering::Relaxed),
            utp_dials_failed: self.utp_dials_failed.load(Ordering::Relaxed),
            utp_retransmits: self.utp_retransmits.load(Ordering::Relaxed),
            webseed_bytes_downloaded: self.webseed_bytes_downloaded.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BtGlobalCountersSnapshot {
    pub total_verified_downloaded_bytes: u64,
    pub total_flushed_uploaded_bytes: u64,
    pub total_wire_rx_bytes: u64,
    pub total_wire_tx_bytes: u64,
    pub total_duplicate_block_bytes: u64,
    pub total_corrupt_pieces: u64,
    pub total_corrupt_bytes: u64,
    pub total_pieces_verified: u64,
    pub total_pieces_served: u64,
    pub total_disk_read_errors: u64,
    pub total_disk_write_errors: u64,
    #[serde(default)]
    pub disk_fault_stops: u64,
    #[serde(default)]
    pub disk_fault_recoveries: u64,
    #[serde(default)]
    pub malformed_torrent_stops: u64,
    pub inbound_connections_accepted: u64,
    pub inbound_connections_rejected_banned: u64,
    pub inbound_connections_rejected_unknown: u64,
    #[serde(default)]
    pub inbound_connections_rejected_cap: u64,
    #[serde(default)]
    pub inbound_connections_rejected_ip_limit: u64,
    pub outbound_dials_attempted: u64,
    pub outbound_dials_succeeded: u64,
    pub outbound_dials_failed: u64,
    pub handshake_failures: u64,
    pub protocol_errors: u64,
    pub corrupt_auto_bans: u64,
    pub announces_total: u64,
    pub announces_ok: u64,
    pub announces_failed: u64,
    pub announces_suppressed_min_interval: u64,
    #[serde(default)]
    pub announces_suppressed_permanent: u64,
    #[serde(default)]
    pub announces_dormant: u64,
    pub announces_retried_backoff: u64,
    #[serde(default)]
    pub bep27_tracker_switches: u64,
    #[serde(default)]
    pub parked_stops_delivered: u64,
    #[serde(default)]
    pub parked_stops_abandoned: u64,
    pub events_started_sent: u64,
    pub events_completed_sent: u64,
    pub events_stopped_sent: u64,
    pub events_periodic_sent: u64,
    pub bep27_private_guards_enforced: u64,
    pub bep10_private_drops: u64,
    #[serde(default)]
    pub bep9_private_drops: u64,
    #[serde(default)]
    pub utp_dht_crosstalk_blocked: u64,
    pub strict_whitelist_blocks: u64,
    pub infohash_collision_blocks: u64,
    #[serde(default)]
    pub dht_queries_sent: u64,
    #[serde(default)]
    pub dht_peers_discovered: u64,
    #[serde(default)]
    pub pex_messages_rx: u64,
    #[serde(default)]
    pub pex_messages_tx: u64,
    #[serde(default)]
    pub pex_peers_discovered: u64,
    #[serde(default)]
    pub write_queue_pending_bytes: u64,
    #[serde(default)]
    pub file_pool_hits: u64,
    #[serde(default)]
    pub file_pool_misses: u64,
    #[serde(default)]
    pub snubbed_peers_evicted: u64,
    #[serde(default)]
    pub in_flight_cap_hits: u64,
    #[serde(default)]
    pub owner_quota_cap_hits: u64,
    #[serde(default)]
    pub picker_scan_iters_total: u64,
    #[serde(default)]
    pub pipeline_empty_stalls: u64,
    #[serde(default)]
    pub pipeline_reqq_clamped_hits: u64,
    #[serde(default)]
    pub tx_channel_full_drops: u64,
    #[serde(default)]
    pub half_open_saturated_count: u64,
    #[serde(default)]
    pub dial_connect_timeouts: u64,
    #[serde(default)]
    pub dial_conn_refused: u64,
    #[serde(default)]
    pub handshake_timeouts: u64,
    #[serde(default)]
    pub evictions_uninterested: u64,
    #[serde(default)]
    pub evictions_choked_idle: u64,
    #[serde(default)]
    pub evictions_unchoked_snub: u64,
    #[serde(default)]
    pub evictions_slow_turnover: u64,
    #[serde(default)]
    pub write_budget_wait_count: u64,
    #[serde(default)]
    pub write_budget_wait_us_total: u64,
    #[serde(default)]
    pub eft_slow_peer_gated_hits: u64,
    #[serde(default)]
    pub eft_straggler_preemptions: u64,
    #[serde(default)]
    pub ssrf_blocks: u64,
    #[serde(default)]
    pub vpn_kill_switch_blocks: u64,
    #[serde(default)]
    pub mse_handshakes_succeeded: u64,
    #[serde(default)]
    pub mse_handshakes_failed: u64,
    #[serde(default)]
    pub mse_rc4_sessions: u64,
    #[serde(default)]
    pub dht_bep42_rejected: u64,
    #[serde(default)]
    pub utp_connections_accepted: u64,
    #[serde(default)]
    pub utp_dials_succeeded: u64,
    #[serde(default)]
    pub utp_dials_failed: u64,
    #[serde(default)]
    pub utp_retransmits: u64,
    #[serde(default)]
    pub webseed_bytes_downloaded: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtComplianceAuditReport {
    pub honest_immutable_identity: bool,
    pub strict_whitelist_interlock_active: bool,
    pub zero_bep27_leaks: bool,
    pub dht_socket_closed_when_strict: bool,
    pub zero_pex_or_dht_on_private: bool,
    pub downloaded_matches_verified_only: bool,
    pub completed_fired_at_most_once: bool,
    pub min_interval_respected: bool,
    pub persistent_session_key_verified: bool,
    pub file_permissions_0600: bool,
    #[serde(default = "default_true_bool")]
    pub zero_utp_dht_crosstalk_when_strict: bool,
    #[serde(default = "default_true_bool")]
    pub partfile_permissions_0600: bool,
    #[serde(default = "default_true_bool")]
    pub zero_bep9_on_private: bool,
    pub overall_compliant: bool,
    pub violations: Vec<String>,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtTorrentTelemetry {
    pub info_hash: String,
    pub name: String,
    pub state: TransferState,
    pub is_private: bool,
    pub dht_enabled: bool,
    pub pex_enabled: bool,
    pub lsd_enabled: bool,
    pub tracker_domain: Option<String>,
    pub total_bytes: u64,
    pub verified_bytes: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub session_downloaded: u64,
    pub session_uploaded: u64,
    pub download_rate_bps: u64,
    pub upload_rate_bps: u64,
    pub progress: f64,
    pub seed_time_secs: u64,
    pub pieces_verified: usize,
    pub total_pieces: usize,
    pub in_flight_pieces: usize,
    pub duplicate_blocks: u64,
    pub duplicate_block_bytes: u64,
    pub request_timeouts: u64,
    pub endgame_cancels: u64,
    pub connected_peers: usize,
    pub candidate_peers: usize,
    pub session_key: String,
    pub session_started: bool,
    pub completed_sent: bool,
    pub completed_fire_count: u32,
    pub interval_secs: u64,
    pub min_interval_secs: u64,
    pub consecutive_failures: u32,
    pub recent_announces: Vec<AnnounceTelemetryRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtEngineTelemetry {
    pub captured_at: DateTime<Utc>,
    pub uptime_secs: u64,
    #[serde(default)]
    pub tuning_epoch: u64,
    pub peer_id_prefix: String,
    pub user_agent: String,
    pub listen_port: u16,
    pub listener_running: bool,
    #[serde(default)]
    pub private_tracker_mode: String,
    #[serde(default)]
    pub strict_private_mode_active: bool,
    #[serde(default)]
    pub public_discovery_compiled: bool,
    #[serde(default)]
    pub dht_socket_running: bool,
    pub active_torrents: usize,
    #[serde(default)]
    pub downloading_torrents: usize,
    #[serde(default)]
    pub seeding_torrents: usize,
    pub connected_peers_total: usize,
    #[serde(default)]
    pub global_active_peers: usize,
    pub banned_ips_count: usize,
    pub process_rss_bytes: Option<u64>,
    #[serde(default)]
    pub host_memory: HostMemorySnapshot,
    pub disk_cache: DiskCacheStats,
    pub counters: BtGlobalCountersSnapshot,
    pub compliance_audit: BtComplianceAuditReport,
    #[serde(default)]
    pub recent_security_events: Vec<BtSecurityEvent>,
    pub torrents: Vec<BtTorrentTelemetry>,
    #[serde(flatten, default)]
    pub extras: BtEngineTelemetryExtras,
}

/// Additive network-guard / VPN kill-switch health snapshot for telemetry and diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BtNetGuardTelemetry {
    pub bind_interface: Option<String>,
    pub interface_index: Option<u32>,
    pub interface_up: bool,
    pub active_ipv4: Option<String>,
    pub active_ipv6: Option<String>,
    pub proxy_configured: bool,
    pub kill_switch_tripped: bool,
    pub dns_leak_risk: bool,
    pub kill_switch_blocks: u64,
    pub ssrf_blocks: u64,
}

impl From<&crate::net_guard::NetGuardStatus> for BtNetGuardTelemetry {
    fn from(status: &crate::net_guard::NetGuardStatus) -> Self {
        Self {
            bind_interface: status.bind_interface.clone(),
            interface_index: status.interface_index,
            interface_up: status.interface_up,
            active_ipv4: None,
            active_ipv6: None,
            proxy_configured: false,
            kill_switch_tripped: status.bind_interface.is_some() && !status.interface_up,
            dns_leak_risk: status.dns_leak_risk,
            kill_switch_blocks: 0,
            ssrf_blocks: 0,
        }
    }
}

/// Additive NAT port-mapping (PCP / NAT-PMP / UPnP) reachability snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BtPortMapTelemetry {
    pub protocol: String,
    pub active: bool,
    pub mapped_external_ip: Option<String>,
    pub mapped_external_port: Option<u16>,
    pub lease_secs: Option<u32>,
    pub last_error: Option<String>,
}

impl From<&crate::portmap::PortMapStatus> for BtPortMapTelemetry {
    fn from(status: &crate::portmap::PortMapStatus) -> Self {
        let protocol = match status.protocol {
            crate::portmap::PortMapProtocol::None => "none",
            crate::portmap::PortMapProtocol::Pcp => "pcp",
            crate::portmap::PortMapProtocol::NatPmp => "natpmp",
            crate::portmap::PortMapProtocol::Upnp => "upnp",
        }
        .to_string();
        Self {
            protocol,
            active: status.active,
            mapped_external_ip: status.external_ip.map(|ip| ip.to_string()),
            mapped_external_port: status.external_port,
            lease_secs: status.lease_secs,
            last_error: status.last_error.clone(),
        }
    }
}

/// Additive uTP (BEP-29 / LEDBAT) congestion, queueing delay, and buffer-utilization snapshot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BtUtpTelemetry {
    pub active_connections: usize,
    pub mean_queue_delay_ms: f64,
    pub retransmits_total: u64,
    pub buffer_used_bytes: usize,
    pub buffer_cap_bytes: usize,
    pub buffer_utilization_pct: f64,
    pub dials_succeeded: u64,
    pub dials_failed: u64,
    pub connections_accepted: u64,
}

/// Additive disk I/O read/write/fsync latency and SHA-1 hash queue depth snapshot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BtDiskIoTelemetry {
    pub read_latency_ema_ms: f64,
    pub read_latency_p95_ms: f64,
    pub write_latency_ema_ms: f64,
    pub write_latency_p95_ms: f64,
    pub fsync_latency_ema_ms: f64,
    pub fsync_latency_p95_ms: f64,
    pub hash_queue_depth: usize,
    pub write_queue_pending_bytes: u64,
}

/// Additive optional subsystem telemetry bundle (ready to flatten onto `BtEngineTelemetry`
/// or pass alongside `BtEngineTelemetry` in `diagnose_telemetry_with_extras`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BtEngineTelemetryExtras {
    #[serde(default)]
    pub network_guard: Option<BtNetGuardTelemetry>,
    #[serde(default)]
    pub port_mapping: Option<BtPortMapTelemetry>,
    #[serde(default)]
    pub utp_stats: Option<BtUtpTelemetry>,
    #[serde(default)]
    pub disk_io_stats: Option<BtDiskIoTelemetry>,
}

/// Lightweight O(1) engine telemetry summary omitting `Vec<BtTorrentTelemetry>` and
/// `Vec<BtSecurityEvent>` for high-frequency JSONL logging without 10 MiB rotation storms.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtEngineSummaryTelemetry {
    pub captured_at: DateTime<Utc>,
    pub uptime_secs: u64,
    #[serde(default)]
    pub tuning_epoch: u64,
    pub listen_port: u16,
    pub listener_running: bool,
    #[serde(default)]
    pub strict_private_mode_active: bool,
    #[serde(default)]
    pub dht_socket_running: bool,
    pub active_torrents: usize,
    #[serde(default)]
    pub downloading_torrents: usize,
    #[serde(default)]
    pub seeding_torrents: usize,
    pub connected_peers_total: usize,
    #[serde(default)]
    pub global_active_peers: usize,
    pub banned_ips_count: usize,
    pub process_rss_bytes: Option<u64>,
    #[serde(default)]
    pub host_memory: HostMemorySnapshot,
    pub disk_cache: DiskCacheStats,
    pub counters: BtGlobalCountersSnapshot,
    pub overall_compliant: bool,
    #[serde(default)]
    pub violations_count: usize,
    #[serde(default)]
    pub security_events_count: usize,
    #[serde(default)]
    pub network_guard: Option<BtNetGuardTelemetry>,
    #[serde(default)]
    pub port_mapping: Option<BtPortMapTelemetry>,
    #[serde(default)]
    pub utp_stats: Option<BtUtpTelemetry>,
    #[serde(default)]
    pub disk_io_stats: Option<BtDiskIoTelemetry>,
}

impl BtEngineSummaryTelemetry {
    /// Project a full `BtEngineTelemetry` snapshot (plus optional subsystem extras) into an
    /// O(1)-size summary suitable for periodic JSONL persistence.
    pub fn from_full(snap: &BtEngineTelemetry, extras: Option<&BtEngineTelemetryExtras>) -> Self {
        Self {
            captured_at: snap.captured_at,
            uptime_secs: snap.uptime_secs,
            tuning_epoch: snap.tuning_epoch,
            listen_port: snap.listen_port,
            listener_running: snap.listener_running,
            strict_private_mode_active: snap.strict_private_mode_active,
            dht_socket_running: snap.dht_socket_running,
            active_torrents: snap.active_torrents,
            downloading_torrents: snap.downloading_torrents,
            seeding_torrents: snap.seeding_torrents,
            connected_peers_total: snap.connected_peers_total,
            global_active_peers: snap.global_active_peers,
            banned_ips_count: snap.banned_ips_count,
            process_rss_bytes: snap.process_rss_bytes,
            host_memory: snap.host_memory,
            disk_cache: snap.disk_cache.clone(),
            counters: snap.counters.clone(),
            overall_compliant: snap.compliance_audit.overall_compliant,
            violations_count: snap.compliance_audit.violations.len(),
            security_events_count: snap.recent_security_events.len(),
            network_guard: extras.and_then(|e| e.network_guard.clone()),
            port_mapping: extras.and_then(|e| e.port_mapping.clone()),
            utp_stats: extras.and_then(|e| e.utp_stats.clone()),
            disk_io_stats: extras.and_then(|e| e.disk_io_stats.clone()),
        }
    }
}

impl From<&BtEngineTelemetry> for BtEngineSummaryTelemetry {
    fn from(snap: &BtEngineTelemetry) -> Self {
        Self::from_full(snap, Some(&snap.extras))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressureLevel {
    #[default]
    Normal,
    Elevated,
    High,
    Critical,
}

impl MemoryPressureLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Elevated => "elevated",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    pub fn scale_bps(self) -> u32 {
        match self {
            Self::Normal => 10_000,
            Self::Elevated => 5_500,
            Self::High => 3_000,
            Self::Critical => 1_500,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HostMemorySnapshot {
    pub process_rss_bytes: Option<u64>,
    pub process_swap_bytes: Option<u64>,
    pub host_mem_total_bytes: Option<u64>,
    pub host_mem_available_bytes: Option<u64>,
    pub host_swap_used_bytes: Option<u64>,
    pub host_pswpin_pages: Option<u64>,
    pub host_pswpout_pages: Option<u64>,
    pub pressure_level: MemoryPressureLevel,
    pub mem_budget_scale_bps: u32,
}

impl Default for HostMemorySnapshot {
    fn default() -> Self {
        Self {
            process_rss_bytes: None,
            process_swap_bytes: None,
            host_mem_total_bytes: None,
            host_mem_available_bytes: None,
            host_swap_used_bytes: None,
            host_pswpin_pages: None,
            host_pswpout_pages: None,
            pressure_level: MemoryPressureLevel::Normal,
            mem_budget_scale_bps: MemoryPressureLevel::Normal.scale_bps(),
        }
    }
}

fn parse_proc_kb_field(line: &str, key: &str) -> Option<u64> {
    let rest = line.strip_prefix(key)?;
    let num_str = rest.split_whitespace().next()?;
    num_str
        .parse::<u64>()
        .ok()
        .map(|kb| kb.saturating_mul(1024))
}

pub fn parse_proc_status_rss_and_swap(content: &str) -> (Option<u64>, Option<u64>) {
    let mut rss = None;
    let mut swap = None;
    for line in content.lines() {
        if rss.is_none() {
            if let Some(b) = parse_proc_kb_field(line, "VmRSS:") {
                rss = Some(b);
            }
        }
        if swap.is_none() {
            if let Some(b) = parse_proc_kb_field(line, "VmSwap:") {
                swap = Some(b);
            }
        }
        if rss.is_some() && swap.is_some() {
            break;
        }
    }
    (rss, swap)
}

pub fn parse_proc_meminfo(content: &str) -> (Option<u64>, Option<u64>, Option<u64>) {
    let mut mem_total = None;
    let mut mem_avail = None;
    let mut swap_total = None;
    let mut swap_free = None;
    for line in content.lines() {
        if mem_total.is_none() {
            if let Some(b) = parse_proc_kb_field(line, "MemTotal:") {
                mem_total = Some(b);
                continue;
            }
        }
        if mem_avail.is_none() {
            if let Some(b) = parse_proc_kb_field(line, "MemAvailable:") {
                mem_avail = Some(b);
                continue;
            }
        }
        if swap_total.is_none() {
            if let Some(b) = parse_proc_kb_field(line, "SwapTotal:") {
                swap_total = Some(b);
                continue;
            }
        }
        if swap_free.is_none() {
            if let Some(b) = parse_proc_kb_field(line, "SwapFree:") {
                swap_free = Some(b);
                continue;
            }
        }
    }
    let swap_used = match (swap_total, swap_free) {
        (Some(tot), Some(free)) => Some(tot.saturating_sub(free)),
        _ => None,
    };
    (mem_total, mem_avail, swap_used)
}

pub fn parse_proc_vmstat_swap_pages(content: &str) -> (Option<u64>, Option<u64>) {
    let mut pswpin = None;
    let mut pswpout = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("pswpin ") {
            if let Ok(v) = rest.trim().parse::<u64>() {
                pswpin = Some(v);
            }
        } else if let Some(rest) = line.strip_prefix("pswpout ") {
            if let Ok(v) = rest.trim().parse::<u64>() {
                pswpout = Some(v);
            }
        }
        if pswpin.is_some() && pswpout.is_some() {
            break;
        }
    }
    (pswpin, pswpout)
}

/// Classify host + process memory pressure from swap I/O rate, process swap residency,
/// host MemAvailable percentage, and host swap consumption.
pub fn classify_memory_pressure(
    snap: &HostMemorySnapshot,
    swap_pages_per_sec: f64,
) -> (MemoryPressureLevel, u32) {
    let avail_pct = match (snap.host_mem_available_bytes, snap.host_mem_total_bytes) {
        (Some(avail), Some(total)) if total > 0 => Some((avail.saturating_mul(100)) / total),
        _ => None,
    };
    let proc_swap_mib = snap.process_swap_bytes.unwrap_or(0) / (1024 * 1024);
    let host_swap_used_mib = snap.host_swap_used_bytes.unwrap_or(0) / (1024 * 1024);

    let level = if swap_pages_per_sec >= 512.0
        || proc_swap_mib >= 32
        || avail_pct.is_some_and(|p| p <= 8)
    {
        MemoryPressureLevel::Critical
    } else if swap_pages_per_sec >= 64.0
        || proc_swap_mib >= 8
        || avail_pct.is_some_and(|p| p <= 15)
        || (host_swap_used_mib >= 2048 && avail_pct.is_some_and(|p| p <= 25))
    {
        MemoryPressureLevel::High
    } else if swap_pages_per_sec >= 8.0
        || proc_swap_mib >= 2
        || avail_pct.is_some_and(|p| p <= 25)
        || host_swap_used_mib >= 1024
    {
        MemoryPressureLevel::Elevated
    } else {
        MemoryPressureLevel::Normal
    };
    (level, level.scale_bps())
}

#[cfg(target_os = "linux")]
fn read_linux_host_memory_snapshot() -> HostMemorySnapshot {
    let (status_rss, process_swap_bytes) = std::fs::read_to_string("/proc/self/status")
        .ok()
        .map(|s| parse_proc_status_rss_and_swap(&s))
        .unwrap_or((None, None));
    let process_rss_bytes = status_rss.or_else(read_linux_proc_statm_rss);
    let (host_mem_total_bytes, host_mem_available_bytes, host_swap_used_bytes) =
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .map(|s| parse_proc_meminfo(&s))
            .unwrap_or((None, None, None));
    let (host_pswpin_pages, host_pswpout_pages) = std::fs::read_to_string("/proc/vmstat")
        .ok()
        .map(|s| parse_proc_vmstat_swap_pages(&s))
        .unwrap_or((None, None));

    let mut snap = HostMemorySnapshot {
        process_rss_bytes,
        process_swap_bytes,
        host_mem_total_bytes,
        host_mem_available_bytes,
        host_swap_used_bytes,
        host_pswpin_pages,
        host_pswpout_pages,
        pressure_level: MemoryPressureLevel::Normal,
        mem_budget_scale_bps: MemoryPressureLevel::Normal.scale_bps(),
    };
    let (level, scale_bps) = classify_memory_pressure(&snap, 0.0);
    snap.pressure_level = level;
    snap.mem_budget_scale_bps = scale_bps;
    snap
}

pub async fn read_host_memory_snapshot_async() -> HostMemorySnapshot {
    #[cfg(target_os = "linux")]
    {
        read_linux_host_memory_snapshot()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let rss = read_process_rss_bytes_async().await;
        HostMemorySnapshot {
            process_rss_bytes: rss,
            ..HostMemorySnapshot::default()
        }
    }
}

#[cfg(target_os = "linux")]
fn read_linux_proc_statm_rss() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let rss_pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    Some(rss_pages.saturating_mul(4096))
}

pub fn read_process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    if let Some(rss) = read_linux_proc_statm_rss() {
        return Some(rss);
    }
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let kb = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kb.saturating_mul(1024))
}

/// Async RSS lookup that preserves the Linux `/proc/self/statm` fast path and runs
/// the blocking `ps` subprocess on `tokio::task::spawn_blocking` on non-Linux hosts.
pub async fn read_process_rss_bytes_async() -> Option<u64> {
    #[cfg(target_os = "linux")]
    if let Some(rss) = read_linux_proc_statm_rss() {
        return Some(rss);
    }
    tokio::task::spawn_blocking(read_process_rss_bytes)
        .await
        .ok()
        .flatten()
}

pub fn check_resume_file_permissions(resume_dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for sub in ["state", "torrents"] {
            let dir = resume_dir.join(sub);
            if !dir.exists() {
                continue;
            }
            if let Ok(meta) = std::fs::metadata(&dir) {
                if (meta.permissions().mode() & 0o077) != 0 {
                    return false;
                }
            }
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if let Ok(m) = entry.metadata() {
                        if m.is_file() && (m.permissions().mode() & 0o177) != 0 {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = resume_dir;
        true
    }
}

#[derive(Debug, Default)]
struct ResumePermissionsState {
    last_ok: bool,
    checked_at: Option<Instant>,
    refreshing: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ResumePermissionsCache {
    state: Arc<Mutex<ResumePermissionsState>>,
}

impl ResumePermissionsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return cached resume-directory permission status, refreshing off the async executor
    /// via `spawn_blocking` on cold start or once the TTL has elapsed (stale-while-revalidate).
    pub async fn check(&self, resume_dir: PathBuf) -> bool {
        self.check_with(resume_dir, check_resume_file_permissions)
            .await
    }

    /// Return cached permission status computed by `check_fn`, refreshing off the async
    /// executor via `spawn_blocking` on cold start or once the TTL has elapsed
    /// (stale-while-revalidate).
    pub async fn check_with<F>(&self, resume_dir: PathBuf, check_fn: F) -> bool
    where
        F: FnOnce(&Path) -> bool + Send + 'static,
    {
        let now = Instant::now();
        enum Action {
            Return(bool),
            ColdStart,
            StaleRefresh(bool),
        }

        let action = match self.state.lock() {
            Ok(mut st) => match st.checked_at {
                None => Action::ColdStart,
                Some(checked_at)
                    if now.saturating_duration_since(checked_at) < RESUME_PERMS_CACHE_TTL =>
                {
                    Action::Return(st.last_ok)
                }
                Some(_) => {
                    if !st.refreshing {
                        st.refreshing = true;
                        Action::StaleRefresh(st.last_ok)
                    } else {
                        Action::Return(st.last_ok)
                    }
                }
            },
            Err(_) => Action::ColdStart,
        };

        match action {
            Action::Return(ok) => ok,
            Action::ColdStart => {
                let ok = tokio::task::spawn_blocking(move || check_fn(&resume_dir))
                    .await
                    .unwrap_or(true);
                if let Ok(mut st) = self.state.lock() {
                    st.last_ok = ok;
                    st.checked_at = Some(Instant::now());
                    st.refreshing = false;
                }
                ok
            }
            Action::StaleRefresh(stale_ok) => {
                let state = Arc::clone(&self.state);
                tokio::task::spawn_blocking(move || {
                    let ok = check_fn(&resume_dir);
                    if let Ok(mut st) = state.lock() {
                        st.last_ok = ok;
                        st.checked_at = Some(Instant::now());
                        st.refreshing = false;
                    }
                });
                stale_ok
            }
        }
    }
}

fn append_secure_jsonl<T: Serialize>(resume_dir: &Path, filename: &str, value: &T) -> Result<()> {
    crate::resume::create_dir_all_0700(resume_dir)?;

    let path = resume_dir.join(filename);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() >= TELEMETRY_MAX_BYTES {
            let rotated = resume_dir.join(format!("{filename}.1"));
            let _ = std::fs::rename(&path, rotated);
        }
    }

    let line = serde_json::to_string(value)
        .map_err(|e| monarr_core::MonarrError::Internal(e.to_string()))?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&path)?;
    writeln!(f, "{line}")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

pub fn append_telemetry_jsonl(resume_dir: &Path, snapshot: &BtEngineTelemetry) -> Result<()> {
    append_secure_jsonl(resume_dir, "telemetry.jsonl", snapshot)
}

/// Append a lightweight O(1) `BtEngineSummaryTelemetry` line to `telemetry.jsonl` (0600)
/// without embedding per-torrent arrays or security event history.
pub fn append_summary_telemetry_jsonl(
    resume_dir: &Path,
    summary: &BtEngineSummaryTelemetry,
) -> Result<()> {
    append_secure_jsonl(resume_dir, "telemetry.jsonl", summary)
}

pub fn append_security_event_jsonl(resume_dir: &Path, ev: &BtSecurityEvent) -> Result<()> {
    append_secure_jsonl(resume_dir, "security_events.jsonl", ev)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn security_event_ring_buffer_caps_and_appends_jsonl_0600() {
        let counters = BtTelemetryCounters::default();
        for i in 0..250usize {
            counters.record_security_event(
                "protocol_error",
                "info",
                Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, (i % 250) as u8))),
                Some("deadbeef"),
                format!("bad frame #{i}"),
            );
        }
        let recent = counters.recent_security_events_snapshot();
        assert_eq!(recent.len(), MAX_SECURITY_EVENTS);
        assert!(recent.last().unwrap().reason.contains("#249"));

        let dir = tempfile::tempdir().unwrap();
        append_security_event_jsonl(dir.path(), recent.last().unwrap()).unwrap();
        let path = dir.path().join("security_events.jsonl");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("protocol_error"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn parses_proc_memory_files_and_classifies_pressure_tiers() {
        let status_raw =
            "Name:\tmonarr-bench\nVmHWM:\t318200 kB\nVmRSS:\t14004 kB\nVmSwap:\t107928 kB\n";
        let (rss, pswap) = parse_proc_status_rss_and_swap(status_raw);
        assert_eq!(rss, Some(14_004 * 1024));
        assert_eq!(pswap, Some(107_928 * 1024));

        let meminfo_raw = "MemTotal:       16108928 kB\nMemFree:         3011336 kB\nMemAvailable:    2842316 kB\nSwapTotal:      31868412 kB\nSwapFree:       27559836 kB\n";
        let (mtotal, mavail, hswap) = parse_proc_meminfo(meminfo_raw);
        assert_eq!(mtotal, Some(16_108_928 * 1024));
        assert_eq!(mavail, Some(2_842_316 * 1024));
        assert_eq!(hswap, Some((31_868_412 - 27_559_836) * 1024));

        let vmstat_raw = "pgpgin 1234\npswpin 843953\npswpout 482230\n";
        assert_eq!(
            parse_proc_vmstat_swap_pages(vmstat_raw),
            (Some(843_953), Some(482_230))
        );

        let base = HostMemorySnapshot {
            process_rss_bytes: Some(80 * 1024 * 1024),
            process_swap_bytes: Some(0),
            host_mem_total_bytes: Some(16 * 1024 * 1024 * 1024),
            host_mem_available_bytes: Some(8 * 1024 * 1024 * 1024),
            host_swap_used_bytes: Some(0),
            ..HostMemorySnapshot::default()
        };
        assert_eq!(
            classify_memory_pressure(&base, 0.0),
            (MemoryPressureLevel::Normal, 10_000)
        );

        let elevated = HostMemorySnapshot {
            host_swap_used_bytes: Some(1500 * 1024 * 1024),
            ..base
        };
        assert_eq!(
            classify_memory_pressure(&elevated, 0.0),
            (MemoryPressureLevel::Elevated, 5_500)
        );

        let high = HostMemorySnapshot {
            host_mem_available_bytes: Some(2 * 1024 * 1024 * 1024), // 12.5% free
            ..base
        };
        assert_eq!(
            classify_memory_pressure(&high, 0.0),
            (MemoryPressureLevel::High, 3_000)
        );

        let critical_swap = HostMemorySnapshot {
            process_swap_bytes: pswap, // ~105 MiB swapped out even with 14 MiB RSS!
            ..base
        };
        assert_eq!(
            classify_memory_pressure(&critical_swap, 0.0),
            (MemoryPressureLevel::Critical, 1_500)
        );
        assert_eq!(
            classify_memory_pressure(&base, 700.0),
            (MemoryPressureLevel::Critical, 1_500)
        );
    }

    #[test]
    fn enriched_counters_and_summary_telemetry_jsonl_are_compact_and_serde_default() {
        let counters = BtTelemetryCounters::default();
        counters.utp_dials_failed.fetch_add(3, Ordering::Relaxed);
        counters.utp_retransmits.fetch_add(17, Ordering::Relaxed);
        counters
            .mse_handshakes_failed
            .fetch_add(2, Ordering::Relaxed);
        let snap_c = counters.snapshot();
        assert_eq!(snap_c.utp_dials_failed, 3);
        assert_eq!(snap_c.utp_retransmits, 17);
        assert_eq!(snap_c.mse_handshakes_failed, 2);

        // Deserializing old JSON without the new fields succeeds via #[serde(default)].
        let empty_extras: BtEngineTelemetryExtras = serde_json::from_str("{}").unwrap();
        assert!(empty_extras.network_guard.is_none());
        assert!(empty_extras.port_mapping.is_none());
        assert!(empty_extras.utp_stats.is_none());
        assert!(empty_extras.disk_io_stats.is_none());

        let extras = BtEngineTelemetryExtras {
            network_guard: Some(BtNetGuardTelemetry {
                bind_interface: Some("wg0".to_string()),
                interface_index: Some(4),
                interface_up: true,
                kill_switch_tripped: false,
                ..BtNetGuardTelemetry::default()
            }),
            port_mapping: Some(BtPortMapTelemetry {
                protocol: "pcp".to_string(),
                active: true,
                mapped_external_port: Some(51413),
                ..BtPortMapTelemetry::default()
            }),
            utp_stats: Some(BtUtpTelemetry {
                active_connections: 12,
                mean_queue_delay_ms: 14.5,
                retransmits_total: 17,
                ..BtUtpTelemetry::default()
            }),
            disk_io_stats: Some(BtDiskIoTelemetry {
                read_latency_ema_ms: 3.2,
                write_latency_ema_ms: 7.4,
                fsync_latency_ema_ms: 12.1,
                hash_queue_depth: 2,
                ..BtDiskIoTelemetry::default()
            }),
        };

        let summary = BtEngineSummaryTelemetry {
            captured_at: Utc::now(),
            uptime_secs: 120,
            tuning_epoch: 3,
            listen_port: 6881,
            listener_running: true,
            strict_private_mode_active: true,
            dht_socket_running: false,
            active_torrents: 2500,
            downloading_torrents: 2,
            seeding_torrents: 2498,
            connected_peers_total: 40,
            global_active_peers: 40,
            banned_ips_count: 1,
            process_rss_bytes: Some(96 * 1024 * 1024),
            host_memory: HostMemorySnapshot::default(),
            disk_cache: DiskCacheStats {
                max_bytes: 16 * 1024 * 1024,
                used_bytes: 4 * 1024 * 1024,
                entry_count: 64,
                hits: 1000,
                misses: 50,
            },
            counters: snap_c,
            overall_compliant: true,
            violations_count: 0,
            security_events_count: 0,
            network_guard: extras.network_guard,
            port_mapping: extras.port_mapping,
            utp_stats: extras.utp_stats,
            disk_io_stats: extras.disk_io_stats,
        };

        let dir = tempfile::tempdir().unwrap();
        append_summary_telemetry_jsonl(dir.path(), &summary).unwrap();
        let path = dir.path().join("telemetry.jsonl");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.len() < 4096,
            "O(1) summary JSONL line must stay compact (< 4 KiB), got {} bytes",
            raw.len()
        );
        let parsed: BtEngineSummaryTelemetry = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(parsed.active_torrents, 2500);
        assert_eq!(parsed.counters.utp_retransmits, 17);
        assert_eq!(
            parsed.port_mapping.as_ref().unwrap().mapped_external_port,
            Some(51413)
        );
    }
}
