use monarr_core::config::BtNativeConfig;
use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Dial keys derived from node configuration / tracker safety policies that must NEVER be overridden by learned RL state.
pub const CONFIG_LEASHED_DIAL_KEYS: &[&str] = &[
    "connection_speed_per_sec",
    "max_half_open_connections",
    "dht_upload_rate_limit_bps",
    "peer_turnover_interval_secs",
    "max_peers_per_torrent",
    "max_global_peers",
];

/// Ordered coupled dial pairs `(low_key, high_key)` that must always satisfy `low <= high`.
pub const COUPLED_DIAL_INVARIANTS: &[(&str, &str)] = &[
    ("min_pipeline_depth", "max_pipeline_depth"),
    ("bdp_window_min_ms", "bdp_window_max_ms"),
    ("disk_backpressure_threshold_mib", "write_queue_max_mib"),
    ("refill_watermark_std_pct", "refill_watermark_fast_pct"),
    ("owner_quota_slow", "owner_quota_std_1m"),
    ("owner_quota_std_1m", "owner_quota_med_3m"),
    ("owner_quota_med_3m", "owner_quota_fast_8m"),
    ("endgame_tail_age_gate_ms", "endgame_age_gate_ms"),
    ("endgame_age_gate_ms", "endgame_wide_age_gate_ms"),
];

/// Validate every coupled dial ordering invariant (`low <= high`) against a merged dial map.
pub fn validate_coupled_invariants(merged: &BTreeMap<String, u64>) -> Result<()> {
    for &(low_k, high_k) in COUPLED_DIAL_INVARIANTS {
        if let (Some(&low_v), Some(&high_v)) = (merged.get(low_k), merged.get(high_k)) {
            if low_v > high_v {
                return Err(MonarrError::Config(format!(
                    "{low_k} ({low_v}) cannot exceed {high_k} ({high_v})"
                )));
            }
        }
    }
    Ok(())
}

/// Returns `true` if `key` is a registered live dial safe for autonomous RL optimization.
pub fn is_rl_tunable(key: &str) -> bool {
    DIAL_SPECS.iter().any(|s| s.key == key) && !CONFIG_LEASHED_DIAL_KEYS.contains(&key)
}

/// Self-describing metadata for a single live-tunable `monarr_bt` performance dial.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct DialSpec {
    pub key: &'static str,
    pub subsystem: &'static str,
    pub unit: &'static str,
    pub default: u64,
    pub hard_min: u64,
    pub hard_max: u64,
    pub regime: &'static str,
    pub tier: &'static str,
    pub paired_sensors: &'static [&'static str],
    pub description: &'static str,
}

/// Optional runtime ceiling/floor locks enforced above individual dial bounds
/// (used for fairness benchmarks, ISP caps, or host safety envelopes).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeashEnvelope {
    pub max_connection_speed_per_sec: Option<u32>,
    pub max_half_open_connections: Option<usize>,
    pub max_dht_upload_rate_limit_bps: Option<u64>,
    pub min_peer_turnover_interval_secs: Option<u64>,
    pub max_peers_per_torrent: Option<usize>,
    #[serde(default)]
    pub max_global_peers: Option<usize>,
}

/// Compile-time metadata registry for all live-tunable `monarr_bt` dials.
pub const DIAL_SPECS: &[DialSpec] = &[
    // --- Discovery & Dialing ---
    DialSpec {
        key: "connection_speed_per_sec",
        subsystem: "discovery",
        unit: "dials/s",
        default: 0,
        hard_min: 0,
        hard_max: 500,
        regime: "cold_start",
        tier: "macro",
        paired_sensors: &[
            "outbound_dials_attempted",
            "outbound_dials_succeeded",
            "dial_connect_timeouts",
        ],
        description: "Outbound TCP dial rate cap (0 = unlimited).",
    },
    DialSpec {
        key: "max_half_open_connections",
        subsystem: "discovery",
        unit: "sockets",
        default: 0,
        hard_min: 0,
        hard_max: 256,
        regime: "cold_start",
        tier: "macro",
        paired_sensors: &["half_open_saturated_count", "dial_connect_timeouts"],
        description: "Maximum concurrent SYN_SENT half-open TCP connects (0 = unlimited).",
    },
    DialSpec {
        key: "cold_start_connect_timeout_ms",
        subsystem: "discovery",
        unit: "ms",
        default: 900,
        hard_min: 300,
        hard_max: 3000,
        regime: "cold_start",
        tier: "advanced",
        paired_sensors: &["dial_connect_timeouts", "outbound_dials_succeeded"],
        description: "TCP connect timeout while connected_peers < 10.",
    },
    DialSpec {
        key: "steady_connect_timeout_ms",
        subsystem: "discovery",
        unit: "ms",
        default: 2000,
        hard_min: 1000,
        hard_max: 5000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["dial_connect_timeouts", "outbound_dials_succeeded"],
        description: "TCP connect timeout once swarm has >= 10 peers.",
    },
    DialSpec {
        key: "cold_start_handshake_timeout_ms",
        subsystem: "discovery",
        unit: "ms",
        default: 1200,
        hard_min: 500,
        hard_max: 3000,
        regime: "cold_start",
        tier: "advanced",
        paired_sensors: &["handshake_timeouts", "handshake_failures"],
        description: "BitTorrent handshake read timeout while connected_peers < 10.",
    },
    DialSpec {
        key: "steady_handshake_timeout_ms",
        subsystem: "discovery",
        unit: "ms",
        default: 2000,
        hard_min: 1000,
        hard_max: 5000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["handshake_timeouts", "handshake_failures"],
        description: "BitTorrent handshake read timeout once swarm has >= 10 peers.",
    },
    DialSpec {
        key: "dht_upload_rate_limit_bps",
        subsystem: "discovery",
        unit: "B/s",
        default: 0,
        hard_min: 0,
        hard_max: 250_000,
        regime: "cold_start",
        tier: "macro",
        paired_sensors: &["dht_queries_sent", "dht_peers_discovered"],
        description: "Outbound public DHT UDP packet rate budget (0 = unlimited).",
    },
    DialSpec {
        key: "dht_interleave_front_k",
        subsystem: "discovery",
        unit: "peers",
        default: 4,
        hard_min: 0,
        hard_max: 16,
        regime: "cold_start",
        tier: "advanced",
        paired_sensors: &["dht_peers_discovered", "outbound_dials_succeeded"],
        description: "Shuffled IPv4 peers interleaved near queue front per DHT response.",
    },
    DialSpec {
        key: "start_swarm_init_wait_ms",
        subsystem: "discovery",
        unit: "ms",
        default: 100,
        hard_min: 0,
        hard_max: 500,
        regime: "cold_start",
        tier: "advanced",
        paired_sensors: &["announces_ok", "dht_queries_sent"],
        description: "Initial wait for first Started tracker announce before add_transfer returns.",
    },
    // --- Swarm Hygiene ---
    DialSpec {
        key: "max_peers_per_torrent",
        subsystem: "hygiene",
        unit: "peers",
        default: 50,
        hard_min: 1,
        hard_max: 500,
        regime: "all",
        tier: "macro",
        paired_sensors: &["evictions_slow_turnover", "snubbed_peers_evicted"],
        description: "Maximum simultaneous peer connections per torrent.",
    },
    DialSpec {
        key: "max_global_peers",
        subsystem: "hygiene",
        unit: "peers",
        default: 500,
        hard_min: 50,
        hard_max: 2000,
        regime: "all",
        tier: "macro",
        paired_sensors: &["snubbed_peers_evicted", "half_open_saturated_count"],
        description: "Maximum simultaneous peer connections across all torrents.",
    },
    DialSpec {
        key: "dead_uninterested_evict_ms",
        subsystem: "hygiene",
        unit: "ms",
        default: 8000,
        hard_min: 3000,
        hard_max: 30_000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["evictions_uninterested", "snubbed_peers_evicted"],
        description: "Age threshold to evict peers with zero pieces we need.",
    },
    DialSpec {
        key: "dead_choked_idle_evict_ms",
        subsystem: "hygiene",
        unit: "ms",
        default: 10_000,
        hard_min: 4000,
        hard_max: 30_000,
        regime: "steady_state",
        tier: "macro",
        paired_sensors: &["evictions_choked_idle", "snubbed_peers_evicted"],
        description: "Age/idle threshold to evict choked peers delivering 0 B/s.",
    },
    DialSpec {
        key: "dead_unchoked_snub_evict_ms",
        subsystem: "hygiene",
        unit: "ms",
        default: 12_000,
        hard_min: 5000,
        hard_max: 30_000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["evictions_unchoked_snub", "snubbed_peers_evicted"],
        description: "Age threshold to evict unchoked zombie peers below 32 KiB/s.",
    },
    DialSpec {
        key: "dead_sweep_cooldown_ms",
        subsystem: "hygiene",
        unit: "ms",
        default: 2000,
        hard_min: 500,
        hard_max: 10_000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["snubbed_peers_evicted"],
        description: "Minimum interval between dead-peer eviction sweeps.",
    },
    DialSpec {
        key: "dead_sweep_batch_cap",
        subsystem: "hygiene",
        unit: "peers",
        default: 4,
        hard_min: 1,
        hard_max: 8,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["snubbed_peers_evicted"],
        description: "Maximum dead peers evicted per sweep.",
    },
    DialSpec {
        key: "peer_turnover_interval_secs",
        subsystem: "hygiene",
        unit: "s",
        default: 5,
        hard_min: 5,
        hard_max: 3600,
        regime: "steady_state",
        tier: "macro",
        paired_sensors: &["evictions_slow_turnover", "snubbed_peers_evicted"],
        description: "Minimum interval between slow-peer hill-climbing turnovers.",
    },
    DialSpec {
        key: "peer_turnover_pct",
        subsystem: "hygiene",
        unit: "%",
        default: 4,
        hard_min: 1,
        hard_max: 20,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["evictions_slow_turnover"],
        description: "Share of max_peers rotated per hill-climbing turnover interval.",
    },
    // --- Request Pipeline ---
    DialSpec {
        key: "min_pipeline_depth",
        subsystem: "pipeline",
        unit: "blocks",
        default: 48,
        hard_min: 16,
        hard_max: 128,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_empty_stalls"],
        description: "Floor for per-peer in-flight 16 KiB block request depth.",
    },
    DialSpec {
        key: "default_peer_reqq",
        subsystem: "pipeline",
        unit: "blocks",
        default: 500,
        hard_min: 128,
        hard_max: 512,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_reqq_clamped_hits"],
        description: "Assumed remote reqq ceiling when peer omits BEP-10 reqq.",
    },
    DialSpec {
        key: "max_pipeline_depth",
        subsystem: "pipeline",
        unit: "blocks",
        default: 1024,
        hard_min: 256,
        hard_max: 1536,
        regime: "steady_state",
        tier: "macro",
        paired_sensors: &["pipeline_reqq_clamped_hits", "tx_channel_full_drops"],
        description: "Hard ceiling on per-peer in-flight 16 KiB block requests.",
    },
    DialSpec {
        key: "bdp_rtt_multiplier",
        subsystem: "pipeline",
        unit: "x",
        default: 8,
        hard_min: 4,
        hard_max: 16,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_empty_stalls", "pipeline_reqq_clamped_hits"],
        description: "Multiplier applied to connect_rtt_ms to size per-peer BDP window.",
    },
    DialSpec {
        key: "bdp_window_min_ms",
        subsystem: "pipeline",
        unit: "ms",
        default: 1500,
        hard_min: 500,
        hard_max: 3000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_empty_stalls"],
        description: "Lower clamp on per-peer BDP request window.",
    },
    DialSpec {
        key: "bdp_window_max_ms",
        subsystem: "pipeline",
        unit: "ms",
        default: 2500,
        hard_min: 1000,
        hard_max: 4000,
        regime: "steady_state",
        tier: "macro",
        paired_sensors: &["pipeline_empty_stalls", "pipeline_reqq_clamped_hits"],
        description: "Upper clamp on per-peer BDP request window.",
    },
    DialSpec {
        key: "refill_watermark_fast_pct",
        subsystem: "pipeline",
        unit: "%",
        default: 87,
        hard_min: 60,
        hard_max: 95,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_empty_stalls"],
        description: "Refill trigger watermark (% of target_depth) for peers >= 4 MiB/s.",
    },
    DialSpec {
        key: "refill_watermark_std_pct",
        subsystem: "pipeline",
        unit: "%",
        default: 75,
        hard_min: 50,
        hard_max: 90,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_empty_stalls"],
        description: "Refill trigger watermark (% of target_depth) for standard peers.",
    },
    DialSpec {
        key: "msg_burst_drain_limit",
        subsystem: "pipeline",
        unit: "msgs",
        default: 16,
        hard_min: 4,
        hard_max: 64,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_empty_stalls"],
        description: "Inbound peer messages drained per event-loop turn before pumping requests.",
    },
    DialSpec {
        key: "pump_tick_ms",
        subsystem: "pipeline",
        unit: "ms",
        default: 250,
        hard_min: 100,
        hard_max: 1000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_empty_stalls"],
        description: "Periodic safety-pump tick interval per peer session.",
    },
    DialSpec {
        key: "rate_meter_mid_window_ms",
        subsystem: "pipeline",
        unit: "ms",
        default: 500,
        hard_min: 250,
        hard_max: 1000,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["pipeline_reqq_clamped_hits"],
        description: "Minimum elapsed window before mid-second RateMeter upward ratchet.",
    },
    // --- Piece Picker & Endgame ---
    DialSpec {
        key: "max_in_flight_pieces_cap",
        subsystem: "picker",
        unit: "pieces",
        default: 384,
        hard_min: 32,
        hard_max: 512,
        regime: "steady_state",
        tier: "macro",
        paired_sensors: &["in_flight_cap_hits", "picker_scan_iters_total"],
        description: "Upper cap on concurrently open in-flight pieces.",
    },
    DialSpec {
        key: "in_flight_mem_budget_mib",
        subsystem: "picker",
        unit: "MiB",
        default: 128,
        hard_min: 16,
        hard_max: 256,
        regime: "steady_state",
        tier: "macro",
        paired_sensors: &["in_flight_cap_hits"],
        description: "Target RAM budget across open in-flight pieces before piece cap.",
    },
    DialSpec {
        key: "owner_quota_fast_8m",
        subsystem: "picker",
        unit: "pieces",
        default: 56,
        hard_min: 12,
        hard_max: 96,
        regime: "steady_state",
        tier: "macro",
        paired_sensors: &["owner_quota_cap_hits"],
        description: "Owned in-flight piece quota near saturation for >= 8 MiB/s peers.",
    },
    DialSpec {
        key: "owner_quota_med_3m",
        subsystem: "picker",
        unit: "pieces",
        default: 36,
        hard_min: 8,
        hard_max: 64,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["owner_quota_cap_hits"],
        description: "Owned in-flight piece quota near saturation for >= 3 MiB/s peers.",
    },
    DialSpec {
        key: "owner_quota_std_1m",
        subsystem: "picker",
        unit: "pieces",
        default: 20,
        hard_min: 6,
        hard_max: 32,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["owner_quota_cap_hits"],
        description: "Owned in-flight piece quota near saturation for >= 1 MiB/s peers.",
    },
    DialSpec {
        key: "owner_quota_slow",
        subsystem: "picker",
        unit: "pieces",
        default: 8,
        hard_min: 2,
        hard_max: 16,
        regime: "steady_state",
        tier: "advanced",
        paired_sensors: &["owner_quota_cap_hits"],
        description: "Owned in-flight piece quota near saturation for < 1 MiB/s peers.",
    },
    DialSpec {
        key: "ttfb_rescue_age_ms",
        subsystem: "picker",
        unit: "ms",
        default: 150,
        hard_min: 50,
        hard_max: 1000,
        regime: "cold_start",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Age gate before idle peers duplicate first piece blocks for fast TTFB.",
    },
    DialSpec {
        key: "ttfb_rescue_max_blocks",
        subsystem: "picker",
        unit: "blocks",
        default: 16,
        hard_min: 0,
        hard_max: 32,
        regime: "cold_start",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Maximum duplicated rescue blocks on first piece while have == 0.",
    },
    DialSpec {
        key: "endgame_piece_threshold",
        subsystem: "picker",
        unit: "pieces",
        default: 12,
        hard_min: 4,
        hard_max: 24,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Maximum remaining in-flight pieces to trigger endgame hedging.",
    },
    DialSpec {
        key: "endgame_age_gate_ms",
        subsystem: "picker",
        unit: "ms",
        default: 1500,
        hard_min: 150,
        hard_max: 3000,
        regime: "endgame",
        tier: "macro",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Minimum request age before duplicating endgame blocks (> 4 pieces left).",
    },
    DialSpec {
        key: "endgame_tail_age_gate_ms",
        subsystem: "picker",
        unit: "ms",
        default: 1500,
        hard_min: 100,
        hard_max: 2000,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Minimum request age before duplicating final <= 4 endgame pieces.",
    },
    DialSpec {
        key: "endgame_max_fanout",
        subsystem: "picker",
        unit: "peers",
        default: 3,
        hard_min: 2,
        hard_max: 5,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Maximum concurrent peer fanout per block during final straggler rescue.",
    },
    DialSpec {
        key: "endgame_budget_tail",
        subsystem: "picker",
        unit: "blocks",
        default: 2,
        hard_min: 1,
        hard_max: 8,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Maximum hedged endgame blocks issued per peer pump when <= 4 pieces remain.",
    },
    DialSpec {
        key: "endgame_in_flight_expiry_ms",
        subsystem: "picker",
        unit: "ms",
        default: 8000,
        hard_min: 2000,
        hard_max: 10_000,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Local peer request map expiry during endgame tail.",
    },
    DialSpec {
        key: "endgame_wide_age_gate_ms",
        subsystem: "picker",
        unit: "ms",
        default: 2800,
        hard_min: 500,
        hard_max: 6000,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["total_duplicate_block_bytes"],
        description: "Minimum request age before duplicating stragglers when > endgame_piece_threshold remain.",
    },
    DialSpec {
        key: "eft_convergence_margin_ms",
        subsystem: "picker",
        unit: "ms",
        default: 5000,
        hard_min: 500,
        hard_max: 8000,
        regime: "endgame",
        tier: "macro",
        paired_sensors: &["eft_slow_peer_gated_hits", "pipeline_empty_stalls"],
        description: "Rolling makespan finish window margin (T_finish + margin) for peer ETA admission.",
    },
    DialSpec {
        key: "eft_preempt_min_age_ms",
        subsystem: "picker",
        unit: "ms",
        default: 2000,
        hard_min: 400,
        hard_max: 4000,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["eft_straggler_preemptions", "total_duplicate_block_bytes"],
        description: "Minimum block in-flight age before EFT preempts a slow straggler with BEP-3 Cancel.",
    },
    DialSpec {
        key: "eft_preempt_speed_ratio",
        subsystem: "picker",
        unit: "ratio",
        default: 4,
        hard_min: 2,
        hard_max: 8,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["eft_straggler_preemptions", "total_duplicate_block_bytes"],
        description: "Minimum rescuer/holder speed ratio required for EFT straggler preemption.",
    },
    DialSpec {
        key: "eft_min_swarm_rate_kib",
        subsystem: "picker",
        unit: "KiB/s",
        default: 512,
        hard_min: 128,
        hard_max: 4096,
        regime: "endgame",
        tier: "advanced",
        paired_sensors: &["eft_slow_peer_gated_hits", "pipeline_empty_stalls"],
        description: "Minimum aggregate torrent download rate before EFT peer ETA gating activates.",
    },
    // --- Seedbox Upload & Seeding ---
    DialSpec {
        key: "max_unchoked_peers",
        subsystem: "seeding",
        unit: "peers",
        default: 5,
        hard_min: 2,
        hard_max: 32,
        regime: "seeding",
        tier: "macro",
        paired_sensors: &["total_pieces_served"],
        description: "Maximum simultaneously unchoked upload peer slots per torrent.",
    },
    DialSpec {
        key: "max_pending_uploads_per_peer",
        subsystem: "seeding",
        unit: "blocks",
        default: 64,
        hard_min: 16,
        hard_max: 256,
        regime: "seeding",
        tier: "advanced",
        paired_sensors: &["total_pieces_served", "tx_channel_full_drops"],
        description: "Maximum queued inbound 16 KiB upload block requests buffered per peer.",
    },
    DialSpec {
        key: "choke_rotation_secs",
        subsystem: "seeding",
        unit: "s",
        default: 10,
        hard_min: 5,
        hard_max: 30,
        regime: "seeding",
        tier: "advanced",
        paired_sensors: &["total_pieces_served"],
        description: "Tit-for-tat unchoke and optimistic-unchoke rotation interval.",
    },
    // --- Storage & Disk I/O ---
    DialSpec {
        key: "write_queue_max_mib",
        subsystem: "storage",
        unit: "MiB",
        default: 48,
        hard_min: 8,
        hard_max: 128,
        regime: "storage",
        tier: "macro",
        paired_sensors: &["write_queue_pending_bytes", "write_budget_wait_us_total"],
        description: "Target verified piece write queue memory budget.",
    },
    DialSpec {
        key: "write_workers_target",
        subsystem: "storage",
        unit: "workers",
        default: 4,
        hard_min: 2,
        hard_max: 12,
        regime: "storage",
        tier: "macro",
        paired_sensors: &["write_budget_wait_count", "write_budget_wait_us_total"],
        description: "Target concurrent async piece SHA-1 + write worker concurrency.",
    },
    DialSpec {
        key: "disk_backpressure_threshold_mib",
        subsystem: "storage",
        unit: "MiB",
        default: 32,
        hard_min: 8,
        hard_max: 96,
        regime: "storage",
        tier: "macro",
        paired_sensors: &["write_queue_pending_bytes", "write_budget_wait_us_total"],
        description: "Pending write queue threshold above which slow-peer hillclimb pauses.",
    },
];

/// Lock-free atomic bank holding all live-tunable `monarr_bt` dials.
#[derive(Debug)]
pub struct BtTuningDials {
    pub tuning_epoch: AtomicU64,
    pub leash: Mutex<LeashEnvelope>,

    // Discovery
    pub connection_speed_per_sec: AtomicU64,
    pub max_half_open_connections: AtomicU64,
    pub cold_start_connect_timeout_ms: AtomicU64,
    pub steady_connect_timeout_ms: AtomicU64,
    pub cold_start_handshake_timeout_ms: AtomicU64,
    pub steady_handshake_timeout_ms: AtomicU64,
    pub dht_upload_rate_limit_bps: AtomicU64,
    pub dht_interleave_front_k: AtomicU64,
    pub start_swarm_init_wait_ms: AtomicU64,

    // Hygiene
    pub max_peers_per_torrent: AtomicU64,
    pub max_global_peers: AtomicU64,
    pub dead_uninterested_evict_ms: AtomicU64,
    pub dead_choked_idle_evict_ms: AtomicU64,
    pub dead_unchoked_snub_evict_ms: AtomicU64,
    pub dead_sweep_cooldown_ms: AtomicU64,
    pub dead_sweep_batch_cap: AtomicU64,
    pub peer_turnover_interval_secs: AtomicU64,
    pub peer_turnover_pct: AtomicU64,

    // Pipeline
    pub min_pipeline_depth: AtomicU64,
    pub default_peer_reqq: AtomicU64,
    pub max_pipeline_depth: AtomicU64,
    pub bdp_rtt_multiplier: AtomicU64,
    pub bdp_window_min_ms: AtomicU64,
    pub bdp_window_max_ms: AtomicU64,
    pub refill_watermark_fast_pct: AtomicU64,
    pub refill_watermark_std_pct: AtomicU64,
    pub msg_burst_drain_limit: AtomicU64,
    pub pump_tick_ms: AtomicU64,
    pub rate_meter_mid_window_ms: AtomicU64,

    // Picker & Endgame
    pub max_in_flight_pieces_cap: AtomicU64,
    pub in_flight_mem_budget_mib: AtomicU64,
    pub owner_quota_fast_8m: AtomicU64,
    pub owner_quota_med_3m: AtomicU64,
    pub owner_quota_std_1m: AtomicU64,
    pub owner_quota_slow: AtomicU64,
    pub ttfb_rescue_age_ms: AtomicU64,
    pub ttfb_rescue_max_blocks: AtomicU64,
    pub endgame_piece_threshold: AtomicU64,
    pub endgame_age_gate_ms: AtomicU64,
    pub endgame_tail_age_gate_ms: AtomicU64,
    pub endgame_max_fanout: AtomicU64,
    pub endgame_budget_tail: AtomicU64,
    pub endgame_in_flight_expiry_ms: AtomicU64,
    pub endgame_wide_age_gate_ms: AtomicU64,
    pub eft_convergence_margin_ms: AtomicU64,
    pub eft_preempt_min_age_ms: AtomicU64,
    pub eft_preempt_speed_ratio: AtomicU64,
    pub eft_min_swarm_rate_kib: AtomicU64,

    // Seedbox Upload & Seeding
    pub max_unchoked_peers: AtomicU64,
    pub max_pending_uploads_per_peer: AtomicU64,
    pub choke_rotation_secs: AtomicU64,

    // Storage
    pub write_queue_max_mib: AtomicU64,
    pub write_workers_target: AtomicU64,
    pub disk_backpressure_threshold_mib: AtomicU64,
}

impl Default for BtTuningDials {
    fn default() -> Self {
        Self::from_config(&BtNativeConfig::default())
    }
}

impl BtTuningDials {
    pub fn from_config(cfg: &BtNativeConfig) -> Self {
        let dials = Self {
            tuning_epoch: AtomicU64::new(1),
            leash: Mutex::new(LeashEnvelope::default()),
            connection_speed_per_sec: AtomicU64::new(u64::from(cfg.connection_speed_per_sec)),
            max_half_open_connections: AtomicU64::new(cfg.max_half_open_connections as u64),
            cold_start_connect_timeout_ms: AtomicU64::new(900),
            steady_connect_timeout_ms: AtomicU64::new(2000),
            cold_start_handshake_timeout_ms: AtomicU64::new(1200),
            steady_handshake_timeout_ms: AtomicU64::new(2000),
            dht_upload_rate_limit_bps: AtomicU64::new(cfg.dht_upload_rate_limit_bps),
            dht_interleave_front_k: AtomicU64::new(4),
            start_swarm_init_wait_ms: AtomicU64::new(100),
            max_peers_per_torrent: AtomicU64::new(cfg.max_peers_per_torrent.clamp(1, 500) as u64),
            max_global_peers: AtomicU64::new(500),
            dead_uninterested_evict_ms: AtomicU64::new(8000),
            dead_choked_idle_evict_ms: AtomicU64::new(10_000),
            dead_unchoked_snub_evict_ms: AtomicU64::new(12_000),
            dead_sweep_cooldown_ms: AtomicU64::new(2000),
            dead_sweep_batch_cap: AtomicU64::new(4),
            peer_turnover_interval_secs: AtomicU64::new(
                cfg.peer_turnover_interval_secs.clamp(5, 3600),
            ),
            peer_turnover_pct: AtomicU64::new(4),
            min_pipeline_depth: AtomicU64::new(48),
            default_peer_reqq: AtomicU64::new(500),
            max_pipeline_depth: AtomicU64::new(1024),
            bdp_rtt_multiplier: AtomicU64::new(8),
            bdp_window_min_ms: AtomicU64::new(1500),
            bdp_window_max_ms: AtomicU64::new(2500),
            refill_watermark_fast_pct: AtomicU64::new(87),
            refill_watermark_std_pct: AtomicU64::new(75),
            msg_burst_drain_limit: AtomicU64::new(16),
            pump_tick_ms: AtomicU64::new(250),
            rate_meter_mid_window_ms: AtomicU64::new(500),
            max_in_flight_pieces_cap: AtomicU64::new(384),
            in_flight_mem_budget_mib: AtomicU64::new(128),
            owner_quota_fast_8m: AtomicU64::new(56),
            owner_quota_med_3m: AtomicU64::new(36),
            owner_quota_std_1m: AtomicU64::new(20),
            owner_quota_slow: AtomicU64::new(8),
            ttfb_rescue_age_ms: AtomicU64::new(150),
            ttfb_rescue_max_blocks: AtomicU64::new(16),
            endgame_piece_threshold: AtomicU64::new(12),
            endgame_age_gate_ms: AtomicU64::new(1500),
            endgame_tail_age_gate_ms: AtomicU64::new(1500),
            endgame_max_fanout: AtomicU64::new(3),
            endgame_budget_tail: AtomicU64::new(2),
            endgame_in_flight_expiry_ms: AtomicU64::new(8000),
            endgame_wide_age_gate_ms: AtomicU64::new(2800),
            eft_convergence_margin_ms: AtomicU64::new(5000),
            eft_preempt_min_age_ms: AtomicU64::new(2000),
            eft_preempt_speed_ratio: AtomicU64::new(4),
            eft_min_swarm_rate_kib: AtomicU64::new(512),
            max_unchoked_peers: AtomicU64::new(5),
            max_pending_uploads_per_peer: AtomicU64::new(64),
            choke_rotation_secs: AtomicU64::new(10),
            write_queue_max_mib: AtomicU64::new(48),
            write_workers_target: AtomicU64::new(4),
            disk_backpressure_threshold_mib: AtomicU64::new(32),
        };
        dials.clamp_all_to_specs();
        dials
    }

    pub fn describe_all() -> &'static [DialSpec] {
        DIAL_SPECS
    }

    pub fn set_leash(&self, leash: LeashEnvelope) -> Result<()> {
        let mut g = self
            .leash
            .lock()
            .map_err(|_| MonarrError::Internal("dial leash mutex poisoned".into()))?;
        *g = leash;
        Ok(())
    }

    pub fn leash_snapshot(&self) -> LeashEnvelope {
        self.leash.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn slot_by_key(&self, key: &str) -> Option<&AtomicU64> {
        Some(match key {
            "connection_speed_per_sec" => &self.connection_speed_per_sec,
            "max_half_open_connections" => &self.max_half_open_connections,
            "cold_start_connect_timeout_ms" => &self.cold_start_connect_timeout_ms,
            "steady_connect_timeout_ms" => &self.steady_connect_timeout_ms,
            "cold_start_handshake_timeout_ms" => &self.cold_start_handshake_timeout_ms,
            "steady_handshake_timeout_ms" => &self.steady_handshake_timeout_ms,
            "dht_upload_rate_limit_bps" => &self.dht_upload_rate_limit_bps,
            "dht_interleave_front_k" => &self.dht_interleave_front_k,
            "start_swarm_init_wait_ms" => &self.start_swarm_init_wait_ms,
            "max_peers_per_torrent" => &self.max_peers_per_torrent,
            "max_global_peers" => &self.max_global_peers,
            "dead_uninterested_evict_ms" => &self.dead_uninterested_evict_ms,
            "dead_choked_idle_evict_ms" => &self.dead_choked_idle_evict_ms,
            "dead_unchoked_snub_evict_ms" => &self.dead_unchoked_snub_evict_ms,
            "dead_sweep_cooldown_ms" => &self.dead_sweep_cooldown_ms,
            "dead_sweep_batch_cap" => &self.dead_sweep_batch_cap,
            "peer_turnover_interval_secs" => &self.peer_turnover_interval_secs,
            "peer_turnover_pct" => &self.peer_turnover_pct,
            "min_pipeline_depth" => &self.min_pipeline_depth,
            "default_peer_reqq" => &self.default_peer_reqq,
            "max_pipeline_depth" => &self.max_pipeline_depth,
            "bdp_rtt_multiplier" => &self.bdp_rtt_multiplier,
            "bdp_window_min_ms" => &self.bdp_window_min_ms,
            "bdp_window_max_ms" => &self.bdp_window_max_ms,
            "refill_watermark_fast_pct" => &self.refill_watermark_fast_pct,
            "refill_watermark_std_pct" => &self.refill_watermark_std_pct,
            "msg_burst_drain_limit" => &self.msg_burst_drain_limit,
            "pump_tick_ms" => &self.pump_tick_ms,
            "rate_meter_mid_window_ms" => &self.rate_meter_mid_window_ms,
            "max_in_flight_pieces_cap" => &self.max_in_flight_pieces_cap,
            "in_flight_mem_budget_mib" => &self.in_flight_mem_budget_mib,
            "owner_quota_fast_8m" => &self.owner_quota_fast_8m,
            "owner_quota_med_3m" => &self.owner_quota_med_3m,
            "owner_quota_std_1m" => &self.owner_quota_std_1m,
            "owner_quota_slow" => &self.owner_quota_slow,
            "ttfb_rescue_age_ms" => &self.ttfb_rescue_age_ms,
            "ttfb_rescue_max_blocks" => &self.ttfb_rescue_max_blocks,
            "endgame_piece_threshold" => &self.endgame_piece_threshold,
            "endgame_age_gate_ms" => &self.endgame_age_gate_ms,
            "endgame_tail_age_gate_ms" => &self.endgame_tail_age_gate_ms,
            "endgame_max_fanout" => &self.endgame_max_fanout,
            "endgame_budget_tail" => &self.endgame_budget_tail,
            "endgame_in_flight_expiry_ms" => &self.endgame_in_flight_expiry_ms,
            "endgame_wide_age_gate_ms" => &self.endgame_wide_age_gate_ms,
            "eft_convergence_margin_ms" => &self.eft_convergence_margin_ms,
            "eft_preempt_min_age_ms" => &self.eft_preempt_min_age_ms,
            "eft_preempt_speed_ratio" => &self.eft_preempt_speed_ratio,
            "eft_min_swarm_rate_kib" => &self.eft_min_swarm_rate_kib,
            "max_unchoked_peers" => &self.max_unchoked_peers,
            "max_pending_uploads_per_peer" => &self.max_pending_uploads_per_peer,
            "choke_rotation_secs" => &self.choke_rotation_secs,
            "write_queue_max_mib" => &self.write_queue_max_mib,
            "write_workers_target" => &self.write_workers_target,
            "disk_backpressure_threshold_mib" => &self.disk_backpressure_threshold_mib,
            _ => return None,
        })
    }

    fn clamp_all_to_specs(&self) {
        for spec in DIAL_SPECS {
            if let Some(slot) = self.slot_by_key(spec.key) {
                let v = slot.load(Ordering::Relaxed);
                slot.store(v.clamp(spec.hard_min, spec.hard_max), Ordering::Relaxed);
            }
        }
    }

    pub fn epoch(&self) -> u64 {
        self.tuning_epoch.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        let mut out = BTreeMap::new();
        for spec in DIAL_SPECS {
            if let Some(slot) = self.slot_by_key(spec.key) {
                out.insert(spec.key.to_string(), slot.load(Ordering::Relaxed));
            }
        }
        out
    }

    /// Validate every key/value in `patch` against static `[hard_min, hard_max]` bounds
    /// AND active `LeashEnvelope` ceilings/floors atomically before storing any updates.
    pub fn apply_patch(&self, patch: &BTreeMap<String, u64>) -> Result<u64> {
        if patch.is_empty() {
            return Ok(self.epoch());
        }
        let leash = self
            .leash
            .lock()
            .map_err(|_| MonarrError::Internal("dial leash mutex poisoned".into()))?
            .clone();

        let mut validated: Vec<(&AtomicU64, u64)> = Vec::with_capacity(patch.len());
        for (key, &val) in patch {
            let spec = DIAL_SPECS
                .iter()
                .find(|s| s.key == key)
                .ok_or_else(|| MonarrError::Config(format!("unknown bt tuning dial '{key}'")))?;
            if val < spec.hard_min || val > spec.hard_max {
                return Err(MonarrError::Config(format!(
                    "dial '{key}'={val} outside bounds [{}..={}]",
                    spec.hard_min, spec.hard_max
                )));
            }
            Self::validate_leash_for_dial(key, val, &leash)?;
            let slot = self
                .slot_by_key(key)
                .ok_or_else(|| MonarrError::Internal(format!("missing slot for dial '{key}'")))?;
            validated.push((slot, val));
        }

        // Reject coupled inversions inside a single patch or against live peer fields.
        let mut merged = self.snapshot();
        for (key, &val) in patch {
            merged.insert(key.clone(), val);
        }
        validate_coupled_invariants(&merged)?;

        for (slot, val) in validated {
            slot.store(val, Ordering::Release);
        }
        let next_epoch = self.tuning_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(next_epoch)
    }

    fn validate_leash_for_dial(key: &str, val: u64, leash: &LeashEnvelope) -> Result<()> {
        match key {
            "connection_speed_per_sec" => {
                if let Some(cap) = leash.max_connection_speed_per_sec {
                    if val == 0 || val > u64::from(cap) {
                        return Err(MonarrError::Policy(format!(
                            "dial '{key}'={val} violates active leash cap 1..={cap}"
                        )));
                    }
                }
            }
            "max_half_open_connections" => {
                if let Some(cap) = leash.max_half_open_connections {
                    if val == 0 || val > cap as u64 {
                        return Err(MonarrError::Policy(format!(
                            "dial '{key}'={val} violates active leash cap 1..={cap}"
                        )));
                    }
                }
            }
            "dht_upload_rate_limit_bps" => {
                if let Some(cap) = leash.max_dht_upload_rate_limit_bps {
                    if val == 0 || val > cap {
                        return Err(MonarrError::Policy(format!(
                            "dial '{key}'={val} violates active leash cap 1..={cap}"
                        )));
                    }
                }
            }
            "peer_turnover_interval_secs" => {
                if let Some(floor) = leash.min_peer_turnover_interval_secs {
                    if val < floor {
                        return Err(MonarrError::Policy(format!(
                            "dial '{key}'={val} violates active leash floor >= {floor}s"
                        )));
                    }
                }
            }
            "max_peers_per_torrent" => {
                if let Some(cap) = leash.max_peers_per_torrent {
                    if val > cap as u64 {
                        return Err(MonarrError::Policy(format!(
                            "dial '{key}'={val} violates active leash cap <= {cap}"
                        )));
                    }
                }
            }
            "max_global_peers" => {
                if let Some(cap) = leash.max_global_peers {
                    if val > cap as u64 {
                        return Err(MonarrError::Policy(format!(
                            "dial '{key}'={val} violates active leash cap <= {cap}"
                        )));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Persist all non-leashed learned dial values atomically to `resume_dir/dials_learned.json` with 0600 permissions.
    pub fn save_learned(&self, resume_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(resume_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(resume_dir, std::fs::Permissions::from_mode(0o700));
        }
        let filtered: BTreeMap<String, u64> = self
            .snapshot()
            .into_iter()
            .filter(|(k, _)| is_rl_tunable(k))
            .collect();
        let payload = serde_json::json!({
            "version": 1,
            "dials": filtered,
        });
        let raw = serde_json::to_vec_pretty(&payload)
            .map_err(|e| MonarrError::Internal(format!("serialize dials_learned: {e}")))?;
        crate::resume::create_dir_all_0700(resume_dir)?;
        let tmp = resume_dir.join("dials_learned.json.tmp");
        let dst = resume_dir.join("dials_learned.json");
        crate::resume::write_file_atomic_0600(&tmp, &dst, &raw)?;
        Ok(())
    }

    /// Load previously persisted learned dial values from `resume_dir/dials_learned.json`,
    /// ignoring unknown or config-leashed keys and clamping safely to `[hard_min, hard_max]`.
    pub fn load_learned(&self, resume_dir: &Path) -> Result<usize> {
        let path = resume_dir.join("dials_learned.json");
        if !path.exists() {
            return Ok(0);
        }
        let Ok(raw) = std::fs::read(&path) else {
            return Ok(0);
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            return Ok(0);
        };
        let Some(map) = val.get("dials").and_then(|v| v.as_object()) else {
            return Ok(0);
        };
        let mut raw_values = BTreeMap::new();
        let mut to_apply = BTreeMap::new();
        for (k, v) in map {
            if !is_rl_tunable(k) {
                continue;
            }
            let Some(num) = v.as_u64() else {
                continue;
            };
            if let Some(spec) = DIAL_SPECS.iter().find(|s| s.key == k) {
                raw_values.insert(k.clone(), num);
                to_apply.insert(k.clone(), num.clamp(spec.hard_min, spec.hard_max));
            }
        }
        // Preserve ALL coupled invariants against merged live values (checking both raw persisted
        // values and clamped values so partial/single-key inversions like min_pipeline_depth=1500
        // or disk_backpressure_threshold_mib > live write_queue_max_mib are cleanly rejected).
        let live = self.snapshot();
        loop {
            let mut removed_any = false;
            for &(low_k, high_k) in COUPLED_DIAL_INVARIANTS {
                let low_raw = raw_values
                    .get(low_k)
                    .copied()
                    .or_else(|| live.get(low_k).copied());
                let high_raw = raw_values
                    .get(high_k)
                    .copied()
                    .or_else(|| live.get(high_k).copied());
                let low_clamped = to_apply
                    .get(low_k)
                    .copied()
                    .or_else(|| live.get(low_k).copied());
                let high_clamped = to_apply
                    .get(high_k)
                    .copied()
                    .or_else(|| live.get(high_k).copied());

                let raw_inverted = matches!((low_raw, high_raw), (Some(l), Some(h)) if l > h);
                let clamped_inverted =
                    matches!((low_clamped, high_clamped), (Some(l), Some(h)) if l > h);

                if raw_inverted || clamped_inverted {
                    if to_apply.remove(low_k).is_some() {
                        removed_any = true;
                    }
                    raw_values.remove(low_k);
                    if to_apply.remove(high_k).is_some() {
                        removed_any = true;
                    }
                    raw_values.remove(high_k);
                }
            }
            if !removed_any {
                break;
            }
        }
        let mut applied = 0usize;
        for (k, num) in to_apply {
            if let Some(slot) = self.slot_by_key(&k) {
                slot.store(num, Ordering::Release);
                applied += 1;
            }
        }
        if applied > 0 {
            self.tuning_epoch.fetch_add(1, Ordering::AcqRel);
        }
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_config_propagates_fields_and_spec_registry_is_complete() {
        let cfg = BtNativeConfig {
            connection_speed_per_sec: 30,
            max_half_open_connections: 30,
            dht_upload_rate_limit_bps: 8000,
            peer_turnover_interval_secs: 300,
            max_peers_per_torrent: 50,
            ..BtNativeConfig::default()
        };
        let dials = BtTuningDials::from_config(&cfg);
        let snap = dials.snapshot();
        assert_eq!(snap.len(), BtTuningDials::describe_all().len());
        assert_eq!(snap.get("connection_speed_per_sec"), Some(&30));
        assert_eq!(snap.get("max_half_open_connections"), Some(&30));
        assert_eq!(snap.get("dht_upload_rate_limit_bps"), Some(&8000));
        assert_eq!(snap.get("peer_turnover_interval_secs"), Some(&300));
        assert_eq!(snap.get("max_peers_per_torrent"), Some(&50));
        assert_eq!(snap.get("max_global_peers"), Some(&500));
        assert_eq!(snap.get("max_in_flight_pieces_cap"), Some(&384));
        assert_eq!(snap.get("endgame_wide_age_gate_ms"), Some(&2800));
        assert_eq!(snap.get("default_peer_reqq"), Some(&500));
        assert_eq!(snap.get("max_pipeline_depth"), Some(&1024));
    }

    #[test]
    fn apply_patch_validates_bounds_and_atomically_bumps_epoch() {
        let dials = BtTuningDials::default();
        assert_eq!(dials.epoch(), 1);

        let mut bad = BTreeMap::new();
        bad.insert("max_in_flight_pieces_cap".to_string(), 384);
        bad.insert("endgame_max_fanout".to_string(), 99);
        assert!(dials.apply_patch(&bad).is_err());
        assert_eq!(dials.epoch(), 1);

        let mut ok = BTreeMap::new();
        ok.insert("max_in_flight_pieces_cap".to_string(), 448);
        ok.insert("owner_quota_fast_8m".to_string(), 42);
        let new_ep = dials.apply_patch(&ok).expect("valid patch should apply");
        assert_eq!(new_ep, 2);
        assert_eq!(dials.max_in_flight_pieces_cap.load(Ordering::Relaxed), 448);
        assert_eq!(dials.owner_quota_fast_8m.load(Ordering::Relaxed), 42);
    }

    #[test]
    fn apply_patch_enforces_leash_envelope_ceilings_and_floors() {
        let dials = BtTuningDials::from_config(&BtNativeConfig {
            connection_speed_per_sec: 30,
            max_half_open_connections: 30,
            dht_upload_rate_limit_bps: 8000,
            peer_turnover_interval_secs: 300,
            max_peers_per_torrent: 50,
            ..BtNativeConfig::default()
        });
        dials
            .set_leash(LeashEnvelope {
                max_connection_speed_per_sec: Some(30),
                max_half_open_connections: Some(30),
                max_dht_upload_rate_limit_bps: Some(8000),
                min_peer_turnover_interval_secs: Some(300),
                max_peers_per_torrent: Some(50),
                max_global_peers: Some(500),
            })
            .unwrap();

        for (k, v) in [
            ("connection_speed_per_sec", 0),
            ("connection_speed_per_sec", 31),
            ("max_half_open_connections", 35),
            ("dht_upload_rate_limit_bps", 9000),
            ("peer_turnover_interval_secs", 60),
            ("max_peers_per_torrent", 80),
            ("max_global_peers", 600),
        ] {
            let mut p = BTreeMap::new();
            p.insert(k.to_string(), v);
            assert!(
                dials.apply_patch(&p).is_err(),
                "expected leash violation for {k}={v}"
            );
        }

        let mut allowed = BTreeMap::new();
        allowed.insert("connection_speed_per_sec".to_string(), 25);
        allowed.insert("peer_turnover_interval_secs".to_string(), 300);
        assert_eq!(dials.apply_patch(&allowed).unwrap(), 2);
    }

    #[test]
    fn learned_dials_persist_0600_and_never_override_config_leashed_caps() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = BtNativeConfig {
            connection_speed_per_sec: 30,
            max_half_open_connections: 30,
            dht_upload_rate_limit_bps: 8000,
            peer_turnover_interval_secs: 300,
            max_peers_per_torrent: 50,
            ..BtNativeConfig::default()
        };
        let dials = BtTuningDials::from_config(&cfg);
        let mut patch = BTreeMap::new();
        patch.insert("eft_convergence_margin_ms".to_string(), 4500);
        patch.insert("max_unchoked_peers".to_string(), 12);
        dials.apply_patch(&patch).unwrap();
        dials.save_learned(dir.path()).unwrap();

        let learned_path = dir.path().join("dials_learned.json");
        assert!(learned_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&learned_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Inject a malicious/tampered config-leashed dial override into JSON and ensure loader ignores it.
        let mut raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&learned_path).unwrap()).unwrap();
        raw["dials"]["connection_speed_per_sec"] = serde_json::json!(499);
        raw["dials"]["max_peers_per_torrent"] = serde_json::json!(450);
        std::fs::write(&learned_path, serde_json::to_vec(&raw).unwrap()).unwrap();

        let fresh = BtTuningDials::from_config(&cfg);
        let restored = fresh.load_learned(dir.path()).unwrap();
        assert_eq!(restored, 48);
        assert_eq!(
            fresh.eft_convergence_margin_ms.load(Ordering::Relaxed),
            4500
        );
        assert_eq!(fresh.max_unchoked_peers.load(Ordering::Relaxed), 12);
        assert_eq!(fresh.connection_speed_per_sec.load(Ordering::Relaxed), 30);
        assert_eq!(fresh.max_peers_per_torrent.load(Ordering::Relaxed), 50);
        assert_eq!(fresh.epoch(), 2);
    }

    #[test]
    fn coupled_dial_bounds_enforced_in_apply_patch_and_load_learned_with_epoch_bump() {
        let dials = BtTuningDials::default();
        assert_eq!(dials.epoch(), 1);

        // 1. disk_backpressure_threshold_mib > write_queue_max_mib rejected in apply_patch.
        let mut bad_disk = BTreeMap::new();
        bad_disk.insert("disk_backpressure_threshold_mib".to_string(), 64);
        assert!(dials.apply_patch(&bad_disk).is_err());
        assert_eq!(dials.epoch(), 1);

        // 2. refill_watermark_std_pct > refill_watermark_fast_pct rejected.
        let mut bad_refill = BTreeMap::new();
        bad_refill.insert("refill_watermark_std_pct".to_string(), 90);
        assert!(dials.apply_patch(&bad_refill).is_err());

        // 3. non-monotonic owner_quota_* rejected.
        let mut bad_quota = BTreeMap::new();
        bad_quota.insert("owner_quota_med_3m".to_string(), 60); // > fast_8m (56)
        assert!(dials.apply_patch(&bad_quota).is_err());
        let mut bad_quota2 = BTreeMap::new();
        bad_quota2.insert("owner_quota_slow".to_string(), 16);
        bad_quota2.insert("owner_quota_std_1m".to_string(), 12);
        assert!(dials.apply_patch(&bad_quota2).is_err());

        // 4. endgame_tail_age_gate_ms <= endgame_age_gate_ms <= endgame_wide_age_gate_ms enforced.
        let mut bad_endgame = BTreeMap::new();
        bad_endgame.insert("endgame_tail_age_gate_ms".to_string(), 1800); // > age_gate (1500)
        assert!(dials.apply_patch(&bad_endgame).is_err());
        let mut bad_endgame2 = BTreeMap::new();
        bad_endgame2.insert("endgame_age_gate_ms".to_string(), 2900); // > wide (2800)
        assert!(dials.apply_patch(&bad_endgame2).is_err());

        // Valid coupled patch succeeds.
        let mut good_disk = BTreeMap::new();
        good_disk.insert("write_queue_max_mib".to_string(), 64);
        good_disk.insert("disk_backpressure_threshold_mib".to_string(), 48);
        assert_eq!(dials.apply_patch(&good_disk).unwrap(), 2);

        // 5. load_learned rejects single-key inversions against live values AND bumps tuning_epoch.
        let dir = tempfile::tempdir().unwrap();
        let learned_path = dir.path().join("dials_learned.json");
        let payload = serde_json::json!({
            "version": 1,
            "dials": {
                "min_pipeline_depth": 1500,
                "disk_backpressure_threshold_mib": 80,
                "refill_watermark_std_pct": 90,
                "owner_quota_med_3m": 60,
                "endgame_tail_age_gate_ms": 1900,
                "max_unchoked_peers": 10
            }
        });
        std::fs::write(&learned_path, serde_json::to_vec(&payload).unwrap()).unwrap();

        let fresh = BtTuningDials::default();
        assert_eq!(fresh.epoch(), 1);
        let applied = fresh.load_learned(dir.path()).unwrap();
        // Only max_unchoked_peers is valid; all 5 single-key inversions are rejected.
        assert_eq!(applied, 1);
        assert_eq!(
            fresh.epoch(),
            2,
            "load_learned must bump tuning_epoch when applied > 0"
        );
        assert_eq!(fresh.max_unchoked_peers.load(Ordering::Relaxed), 10);
        assert_eq!(fresh.min_pipeline_depth.load(Ordering::Relaxed), 48);
        assert_eq!(
            fresh
                .disk_backpressure_threshold_mib
                .load(Ordering::Relaxed),
            32
        );
        assert_eq!(fresh.refill_watermark_std_pct.load(Ordering::Relaxed), 75);
        assert_eq!(fresh.owner_quota_med_3m.load(Ordering::Relaxed), 36);
        assert_eq!(fresh.endgame_tail_age_gate_ms.load(Ordering::Relaxed), 1500);
    }
}
