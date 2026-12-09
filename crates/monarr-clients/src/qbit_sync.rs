use crate::{parse_tracker_tier, QbitTorrentJson, QbittorrentBackend};
use chrono::{DateTime, Utc};
use monarr_core::{
    GlobalSpeedLimits, MonarrError, QbitCategory, QbitServerState, QbitSyncFreshness,
    QbitSyncStateKind, Result, TransferBackend, TransferDeltaCompletion, TransferInfo,
    TransferPeerInfo,
};
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SYNC_FRESH_TTL: Duration = Duration::from_secs(15);
const SYNC_STALE_TTL: Duration = Duration::from_secs(90);

#[derive(Debug, Default, Clone)]
pub(crate) struct QbitPeerRecord {
    pub ip: String,
    pub port: u16,
    pub client: String,
    pub progress: f64,
    pub dl_speed: u64,
    pub up_speed: u64,
    pub downloaded: u64,
    pub uploaded: u64,
    pub flags: String,
    pub flags_desc: Option<String>,
    pub connection: String,
    pub country: Option<String>,
    pub country_code: Option<String>,
    pub relevance: Option<f64>,
    pub i2p_dest: Option<String>,
    pub host_name: Option<String>,
    pub contribution: Option<f64>,
}

impl QbitPeerRecord {
    pub(crate) fn apply_patch(&mut self, patch: &serde_json::Map<String, serde_json::Value>) {
        for (k, v) in patch {
            match k.as_str() {
                "ip" => {
                    if let Some(s) = v.as_str() {
                        self.ip = s.to_string();
                    }
                }
                "port" => {
                    if let Some(n) = v.as_u64().and_then(|n| u16::try_from(n).ok()) {
                        self.port = n;
                    }
                }
                "client" => {
                    if let Some(s) = v.as_str() {
                        self.client = s.to_string();
                    }
                }
                "progress" => {
                    if let Some(n) = v.as_f64() {
                        self.progress = n;
                    }
                }
                "dl_speed" => {
                    if let Some(n) = v.as_u64() {
                        self.dl_speed = n;
                    }
                }
                "up_speed" => {
                    if let Some(n) = v.as_u64() {
                        self.up_speed = n;
                    }
                }
                "downloaded" => {
                    if let Some(n) = v.as_u64() {
                        self.downloaded = n;
                    }
                }
                "uploaded" => {
                    if let Some(n) = v.as_u64() {
                        self.uploaded = n;
                    }
                }
                "flags" => {
                    if let Some(s) = v.as_str() {
                        self.flags = s.to_string();
                    }
                }
                "flags_desc" => {
                    self.flags_desc = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                "connection" => {
                    if let Some(s) = v.as_str() {
                        self.connection = s.to_string();
                    }
                }
                "country" => {
                    self.country = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                "country_code" => {
                    self.country_code = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                "relevance" => {
                    if let Some(n) = v.as_f64() {
                        self.relevance = Some(n);
                    }
                }
                "i2p_dest" => {
                    self.i2p_dest = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                "host_name" => {
                    self.host_name = v
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                "contribution" => {
                    if let Some(n) = v.as_f64() {
                        self.contribution = Some(n);
                    }
                }
                _ => {}
            }
        }
    }

    pub(crate) fn to_transfer_peer_info(&self) -> TransferPeerInfo {
        let country = self
            .country_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                self.country
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        TransferPeerInfo {
            ip: self.ip.clone(),
            port: self.port,
            client: self.client.clone(),
            progress: self.progress,
            download_rate_bps: self.dl_speed,
            upload_rate_bps: self.up_speed,
            downloaded_bytes: self.downloaded,
            uploaded_bytes: self.uploaded,
            flags: self.flags.clone(),
            flags_desc: self.flags_desc.clone(),
            connection: self.connection.clone(),
            country,
            country_code: self.country_code.clone(),
            relevance: self.relevance,
            i2p_dest: self.i2p_dest.clone(),
            host_name: self.host_name.clone(),
            contribution: self.contribution,
            rtt_ms: None,
            is_inbound: None,
            have_rx_count: 0,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct QbitPeerSyncEntry {
    pub rid: i64,
    pub peers: HashMap<String, QbitPeerRecord>,
    pub last_sync: Option<Instant>,
}

#[derive(Debug, Default)]
pub(crate) struct QbitSyncState {
    pub rid: i64,
    pub initialized: bool,
    pub last_sync: Option<Instant>,
    pub last_sync_utc: Option<DateTime<Utc>>,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub torrents: HashMap<String, QbitTorrentJson>,
    pub completed_emitted: HashSet<String>,
    pub categories: BTreeMap<String, QbitCategory>,
    pub tags: BTreeSet<String>,
    pub trackers: HashMap<String, Vec<String>>,
    pub server_state: GlobalSpeedLimits,
    pub full_server_state: QbitServerState,
    pub peer_sync: HashMap<String, QbitPeerSyncEntry>,
}

impl QbitSyncState {
    pub(crate) fn reset(&mut self) {
        self.rid = 0;
        self.initialized = false;
        self.last_sync = None;
        self.last_sync_utc = None;
        self.consecutive_failures = 0;
        self.last_error = None;
        self.torrents.clear();
        self.completed_emitted.clear();
        self.categories.clear();
        self.tags.clear();
        self.trackers.clear();
        self.server_state = GlobalSpeedLimits::default();
        self.full_server_state = QbitServerState::default();
        self.peer_sync.clear();
    }

    pub(crate) fn freshness(&self, fresh_ttl: Duration, stale_ttl: Duration) -> QbitSyncFreshness {
        let sync_age_ms = self
            .last_sync
            .map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX));
        let state = if !self.initialized || self.consecutive_failures >= 3 {
            QbitSyncStateKind::Offline
        } else if self.consecutive_failures > 0 {
            QbitSyncStateKind::Degraded
        } else if let Some(last) = self.last_sync {
            let elapsed = last.elapsed();
            if elapsed <= fresh_ttl {
                QbitSyncStateKind::Fresh
            } else if elapsed <= stale_ttl {
                QbitSyncStateKind::Stale
            } else {
                QbitSyncStateKind::Degraded
            }
        } else {
            QbitSyncStateKind::Offline
        };
        QbitSyncFreshness {
            state,
            last_sync_at: self.last_sync_utc,
            sync_age_ms,
            consecutive_failures: self.consecutive_failures,
            last_error: self.last_error.clone(),
            rid: self.rid,
        }
    }
}

/// Detailed result of one incremental `sync/maindata` tick for live event fan-out and state updates.
#[derive(Debug, Clone, Default)]
pub struct SyncMaindataOutput {
    pub instance_id: String,
    pub full_update: bool,
    pub completions: Vec<TransferDeltaCompletion>,
    pub updated: Vec<TransferInfo>,
    pub removed: Vec<String>,
    pub server_state: QbitServerState,
}

fn value_as_string(v: &serde_json::Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        Some(s.to_string())
    } else if let Some(n) = v.as_f64() {
        Some(format!("{n:.2}"))
    } else {
        v.as_i64().map(|n| n.to_string())
    }
}

pub(crate) fn apply_qbit_torrent_patch(
    dst: &mut QbitTorrentJson,
    hash: &str,
    patch: &serde_json::Map<String, serde_json::Value>,
) {
    if dst.hash.is_empty() {
        dst.hash = hash.to_string();
    }
    for (k, v) in patch {
        match k.as_str() {
            "hash" => {
                if let Some(s) = v.as_str() {
                    if !s.is_empty() {
                        dst.hash = s.to_string();
                    }
                }
            }
            "name" => {
                if let Some(s) = v.as_str() {
                    dst.name = s.to_string();
                }
            }
            "state" => {
                if let Some(s) = v.as_str() {
                    dst.state = s.to_string();
                }
            }
            "category" => {
                if let Some(s) = v.as_str() {
                    dst.category = s.to_string();
                }
            }
            "tags" => {
                if let Some(s) = v.as_str() {
                    dst.tags = s.to_string();
                }
            }
            "save_path" => {
                if let Some(s) = v.as_str() {
                    dst.save_path = s.to_string();
                }
            }
            "content_path" => {
                if let Some(s) = v.as_str() {
                    dst.content_path = s.to_string();
                }
            }
            "root_path" => {
                if let Some(s) = v.as_str() {
                    dst.root_path = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
            }
            "download_path" => {
                if let Some(s) = v.as_str() {
                    dst.download_path = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
            }
            "size" => {
                if let Some(n) = v.as_u64() {
                    dst.size = n;
                }
            }
            "downloaded" => {
                if let Some(n) = v.as_u64() {
                    dst.downloaded = n;
                }
            }
            "uploaded" => {
                if let Some(n) = v.as_u64() {
                    dst.uploaded = n;
                }
            }
            "dlspeed" => {
                if let Some(n) = v.as_u64() {
                    dst.dlspeed = n;
                }
            }
            "upspeed" => {
                if let Some(n) = v.as_u64() {
                    dst.upspeed = n;
                }
            }
            "progress" => {
                if let Some(n) = v.as_f64() {
                    dst.progress = n;
                }
            }
            "ratio" => {
                if let Some(n) = v.as_f64() {
                    dst.ratio = n;
                }
            }
            "seeding_time" => {
                if let Some(n) = v.as_u64() {
                    dst.seeding_time = n;
                }
            }
            "added_on" => {
                if let Some(n) = v.as_i64() {
                    dst.added_on = n;
                }
            }
            "completion_on" => {
                if let Some(n) = v.as_i64() {
                    dst.completion_on = n;
                }
            }
            "tracker" => {
                if let Some(s) = v.as_str() {
                    dst.tracker = s.to_string();
                }
            }
            "private" => {
                if let Some(b) = v.as_bool() {
                    dst.is_private = Some(b);
                }
            }
            "last_activity" => {
                if let Some(n) = v.as_i64() {
                    dst.last_activity = n;
                }
            }
            "ratio_limit" => {
                if let Some(n) = v.as_f64() {
                    dst.ratio_limit = Some(n);
                }
            }
            "seeding_time_limit" => {
                if let Some(n) = v.as_i64() {
                    dst.seeding_time_limit = Some(n);
                }
            }
            "inactive_seeding_time_limit" => {
                if let Some(n) = v.as_i64() {
                    dst.inactive_seeding_time_limit = Some(n);
                }
            }
            "infohash_v2" => {
                if let Some(s) = v.as_str() {
                    if !s.is_empty() {
                        dst.infohash_v2 = Some(s.to_string());
                    }
                }
            }
            "eta" => {
                if let Some(n) = v.as_i64() {
                    dst.eta = Some(n);
                }
            }
            "num_seeds" => {
                if let Some(n) = v.as_i64() {
                    dst.num_seeds = Some(n);
                }
            }
            "num_leechs" => {
                if let Some(n) = v.as_i64() {
                    dst.num_leechs = Some(n);
                }
            }
            "num_complete" => {
                if let Some(n) = v.as_i64() {
                    dst.num_complete = Some(n);
                }
            }
            "num_incomplete" => {
                if let Some(n) = v.as_i64() {
                    dst.num_incomplete = Some(n);
                }
            }
            "priority" => {
                if let Some(n) = v.as_i64() {
                    dst.priority = Some(n);
                }
            }
            "availability" => {
                if let Some(n) = v.as_f64() {
                    dst.availability = Some(n);
                }
            }
            "amount_left" => {
                if let Some(n) = v.as_u64() {
                    dst.amount_left = Some(n);
                }
            }
            "auto_tmm" => {
                if let Some(b) = v.as_bool() {
                    dst.auto_tmm = Some(b);
                }
            }
            "dl_limit" => {
                if let Some(n) = v.as_i64() {
                    dst.dl_limit = Some(n);
                }
            }
            "up_limit" => {
                if let Some(n) = v.as_i64() {
                    dst.up_limit = Some(n);
                }
            }
            "force_start" => {
                if let Some(b) = v.as_bool() {
                    dst.force_start = Some(b);
                }
            }
            "seq_dl" => {
                if let Some(b) = v.as_bool() {
                    dst.seq_dl = Some(b);
                }
            }
            "f_l_piece_prio" => {
                if let Some(b) = v.as_bool() {
                    dst.f_l_piece_prio = Some(b);
                }
            }
            "super_seeding" => {
                if let Some(b) = v.as_bool() {
                    dst.super_seeding = Some(b);
                }
            }
            "time_active" => {
                if let Some(n) = v.as_u64() {
                    dst.time_active = Some(n);
                }
            }
            "comment" => {
                if let Some(s) = v.as_str() {
                    dst.comment = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
            }
            "popularity" => {
                if let Some(n) = v.as_f64() {
                    dst.popularity = Some(n);
                }
            }
            "has_metadata" => {
                if let Some(b) = v.as_bool() {
                    dst.has_metadata = Some(b);
                }
            }
            "reannounce" => {
                if let Some(n) = v.as_i64() {
                    dst.reannounce = Some(n);
                }
            }
            "share_limit_action" => {
                if let Some(s) = v.as_str() {
                    dst.share_limit_action = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
            }
            "share_limits_mode" => {
                if let Some(s) = v.as_str() {
                    dst.share_limits_mode = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
            }
            "has_tracker_warning" => {
                if let Some(b) = v.as_bool() {
                    dst.has_tracker_warning = Some(b);
                }
            }
            "has_tracker_error" => {
                if let Some(b) = v.as_bool() {
                    dst.has_tracker_error = Some(b);
                }
            }
            "has_other_announce_error" => {
                if let Some(b) = v.as_bool() {
                    dst.has_other_announce_error = Some(b);
                }
            }
            "created_by" => {
                if let Some(s) = v.as_str() {
                    dst.created_by = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
            }
            "creation_date" => {
                if let Some(n) = v.as_i64() {
                    dst.creation_date = (n > 0).then_some(n);
                }
            }
            "piece_size" => {
                if let Some(n) = v.as_u64() {
                    dst.piece_size = (n > 0).then_some(n);
                }
            }
            "pieces_have" => {
                if let Some(n) = v.as_u64() {
                    dst.pieces_have = Some(n);
                }
            }
            "pieces_num" => {
                if let Some(n) = v.as_u64() {
                    dst.pieces_num = (n > 0).then_some(n);
                }
            }
            "total_wasted" => {
                if let Some(n) = v.as_u64() {
                    dst.total_wasted = Some(n);
                }
            }
            "error" => {
                if let Some(s) = v.as_str() {
                    dst.error = if s.is_empty() {
                        None
                    } else {
                        Some(s.to_string())
                    };
                }
            }
            "connections_count" => {
                if let Some(n) = v.as_i64() {
                    dst.connections_count = Some(n);
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn apply_server_state_patch(
    dst: &mut QbitServerState,
    legacy: &mut GlobalSpeedLimits,
    instance_id: &str,
    patch: &serde_json::Map<String, serde_json::Value>,
) {
    legacy.instance_id = instance_id.to_string();
    for (k, v) in patch {
        match k.as_str() {
            "free_space_on_disk" => {
                if let Some(n) = v.as_u64() {
                    dst.free_space_on_disk = n;
                } else if let Some(n) = v.as_i64() {
                    dst.free_space_on_disk = n.max(0) as u64;
                }
            }
            "connection_status" => {
                if let Some(s) = v.as_str() {
                    dst.connection_status = s.to_string();
                }
            }
            "dht_nodes" => {
                if let Some(n) = v.as_u64() {
                    dst.dht_nodes = n;
                }
            }
            "dl_info_speed" => {
                if let Some(n) = v.as_u64() {
                    dst.dl_info_speed = n;
                    legacy.current_dl_rate_bps = n;
                }
            }
            "up_info_speed" => {
                if let Some(n) = v.as_u64() {
                    dst.up_info_speed = n;
                    legacy.current_ul_rate_bps = n;
                }
            }
            "dl_info_data" => {
                if let Some(n) = v.as_u64() {
                    dst.dl_info_data = n;
                }
            }
            "up_info_data" => {
                if let Some(n) = v.as_u64() {
                    dst.up_info_data = n;
                }
            }
            "dl_rate_limit" => {
                if let Some(n) = v.as_u64() {
                    dst.dl_rate_limit = n;
                    legacy.download_limit_bps = n;
                }
            }
            "up_rate_limit" => {
                if let Some(n) = v.as_u64() {
                    dst.up_rate_limit = n;
                    legacy.upload_limit_bps = n;
                }
            }
            "alltime_dl" => {
                if let Some(n) = v.as_u64() {
                    dst.alltime_dl = n;
                }
            }
            "alltime_ul" => {
                if let Some(n) = v.as_u64() {
                    dst.alltime_ul = n;
                }
            }
            "global_ratio" => {
                if let Some(s) = value_as_string(v) {
                    dst.global_ratio = s;
                }
            }
            "use_alt_speed_limits" => {
                if let Some(b) = v.as_bool() {
                    dst.use_alt_speed_limits = b;
                    legacy.alt_speed_enabled = b;
                }
            }
            "queued_io_jobs" => {
                if let Some(n) = v.as_u64() {
                    dst.queued_io_jobs = n;
                }
            }
            "queueing" => {
                if let Some(b) = v.as_bool() {
                    dst.queueing = b;
                }
            }
            "average_time_queue" => {
                if let Some(n) = v.as_u64() {
                    dst.average_time_queue = n;
                }
            }
            "read_cache_hits" => {
                if let Some(s) = value_as_string(v) {
                    dst.read_cache_hits = s;
                }
            }
            "read_cache_overload" => {
                if let Some(s) = value_as_string(v) {
                    dst.read_cache_overload = s;
                }
            }
            "write_cache_overload" => {
                if let Some(s) = value_as_string(v) {
                    dst.write_cache_overload = s;
                }
            }
            "total_buffers_size" => {
                if let Some(n) = v.as_u64() {
                    dst.total_buffers_size = n;
                }
            }
            "total_peer_connections" => {
                if let Some(n) = v.as_u64() {
                    dst.total_peer_connections = n;
                }
            }
            "total_queued_size" => {
                if let Some(n) = v.as_u64() {
                    dst.total_queued_size = n;
                }
            }
            "total_wasted_session" => {
                if let Some(n) = v.as_u64() {
                    dst.total_wasted_session = n;
                }
            }
            "refresh_interval" => {
                if let Some(n) = v.as_u64() {
                    dst.refresh_interval = n;
                }
            }
            "use_subcategories" => {
                if let Some(b) = v.as_bool() {
                    dst.use_subcategories = b;
                }
            }
            "last_external_address_v4" => {
                dst.last_external_address_v4 = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            "last_external_address_v6" => {
                dst.last_external_address_v6 = v
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            "session_state" => {
                // qBittorrent `synccontroller.cpp:588,745` (`WebAPI >= 2.16.2`):
                // `session_state = session->isPaused()`, so `true` means **PAUSED**.
                if let Some(b) = v.as_bool() {
                    dst.session_paused = b;
                }
            }
            "request_latency" => {
                if let Some(n) = v.as_u64() {
                    dst.request_latency = Some(n);
                }
            }
            "queued_tracker_announces" => {
                if let Some(n) = v.as_u64() {
                    dst.queued_tracker_announces = Some(n);
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Deserialize)]
struct MaindataResponse {
    #[serde(default)]
    rid: i64,
    #[serde(default)]
    full_update: bool,
    #[serde(default)]
    torrents: HashMap<String, serde_json::Value>,
    #[serde(default)]
    torrents_removed: Vec<String>,
    #[serde(default)]
    categories: HashMap<String, serde_json::Value>,
    #[serde(default)]
    categories_removed: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    tags_removed: Vec<String>,
    #[serde(default)]
    trackers: HashMap<String, Vec<String>>,
    #[serde(default)]
    trackers_removed: Vec<String>,
    #[serde(default)]
    server_state: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Default, Deserialize)]
struct SyncTorrentPeersResponse {
    #[serde(default)]
    rid: i64,
    #[serde(default)]
    full_update: bool,
    #[serde(default)]
    peers: HashMap<String, serde_json::Value>,
    #[serde(default)]
    peers_removed: Vec<String>,
}

impl QbittorrentBackend {
    pub(crate) async fn get_bytes_with_retry(&self, path: &str) -> Result<Vec<u8>> {
        self.get_bytes_inner(path, false).await
    }

    pub(crate) async fn get_bytes_inner(
        &self,
        path: &str,
        prefer_cookie_session: bool,
    ) -> Result<Vec<u8>> {
        let url = self.endpoint(path);
        let has_creds = self.has_cookie_credentials();
        let api_key = if prefer_cookie_session && has_creds {
            None
        } else {
            self.should_use_bearer_for_stateless().await?
        };
        let mut using_api_key = api_key.is_some();
        let mut x_api_key_tried = false;
        let mut auth_retried = false;

        loop {
            let client = if using_api_key {
                &self.http_stateless
            } else {
                &self.http
            };
            let mut req = client.get(&url);
            if using_api_key {
                if let Some(ref key) = api_key {
                    req = Self::apply_api_key_header(req, key, x_api_key_tried);
                }
            }
            let resp = req.send().await.map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: e.to_string(),
            })?;
            let status = resp.status();
            if matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) {
                if using_api_key && !x_api_key_tried && self.supports_x_api_key_fallback().await {
                    x_api_key_tried = true;
                    continue;
                }
                if using_api_key && has_creds && !auth_retried {
                    using_api_key = false;
                    auth_retried = true;
                    self.authenticated
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    self.login().await?;
                    continue;
                }
                if !using_api_key && !auth_retried && has_creds {
                    auth_retried = true;
                    self.authenticated
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    self.login().await?;
                    continue;
                }
            }
            crate::redirect_error_if_3xx("qbittorrent", path, &resp)?;
            if !status.is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{path} HTTP {status}"),
                });
            }
            return match crate::read_bounded_response_bytes(
                resp,
                crate::QBIT_MAX_BINARY_RESPONSE_BYTES,
                path,
            )
            .await
            {
                Ok(bytes) => Ok(bytes),
                Err(crate::BoundedBodyError::Oversized(msg)) => Err(MonarrError::Policy(msg)),
                Err(crate::BoundedBodyError::Transport(e)) => Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{path} body read failed: {e}"),
                }),
            };
        }
    }

    pub async fn sync_maindata_detailed(&self) -> Result<SyncMaindataOutput> {
        if let Err(err) = self
            .ensure_cookie_auth_with_timeout(crate::QBIT_GET_REQUEST_TIMEOUT)
            .await
        {
            self.record_sync_failure(&err).await;
            return Err(err);
        }
        let _sync_guard = self.sync_mutex.lock().await;
        if self
            .sync_reset_pending
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.sync_state.write().await.reset();
        }
        let rid = self.sync_state.read().await.rid;
        let body = match self
            .get_json_or_text_inner(
                &format!("/api/v2/sync/maindata?rid={rid}"),
                crate::QBIT_GET_REQUEST_TIMEOUT,
                true,
            )
            .await
        {
            Ok(body) => body,
            Err(err) => {
                self.record_sync_failure(&err).await;
                return Err(err);
            }
        };
        match self.apply_maindata_body(&body).await {
            Ok(out) => Ok(out),
            Err(err) => {
                self.record_sync_failure(&err).await;
                Err(err)
            }
        }
    }

    pub(crate) async fn apply_maindata_body(&self, body: &str) -> Result<SyncMaindataOutput> {
        let parsed: MaindataResponse =
            serde_json::from_str(body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /sync/maindata JSON: {e}"),
            })?;

        let instance_id = self.instance_id().to_string();
        let cfg = self.cfg();
        let mut completions = Vec::new();
        let mut updated_transfers = Vec::new();
        let mut removed_hashes: HashSet<String> = HashSet::new();
        let server_state_snapshot;

        let always_subcategories = self
            .cached_capabilities()
            .await
            .is_some_and(|c| c.always_subcategories);

        {
            let mut st = self.sync_state.write().await;
            if parsed.full_update {
                st.torrents.clear();
                st.categories.clear();
                st.tags.clear();
                st.trackers.clear();
                st.peer_sync.clear();
                if always_subcategories {
                    st.full_server_state.use_subcategories = true;
                }
            }

            for (raw_hash, patch_val) in parsed.torrents {
                let Some(patch_obj) = patch_val.as_object() else {
                    continue;
                };
                let hash = raw_hash.to_ascii_lowercase();
                let entry = st.torrents.entry(hash.clone()).or_default();
                apply_qbit_torrent_patch(entry, &hash, patch_obj);

                let new_progress = entry.progress;
                let name = if entry.name.is_empty() {
                    hash.clone()
                } else {
                    entry.name.clone()
                };
                let resolved_save_path = resolve_qbit_completion_path(entry).map(|p| {
                    cfg.translate_remote_to_local(&p)
                        .unwrap_or_else(|_| p.clone())
                });
                let info = Self::to_transfer_info(entry.clone(), &instance_id);
                updated_transfers.push(info);

                let state_ready = !matches!(
                    entry.state.as_str(),
                    "checkingDL" | "checkingUP" | "checkingResumeData" | "moving" | "allocating"
                );
                if !st.initialized {
                    if new_progress >= 1.0 && state_ready {
                        st.completed_emitted.insert(hash);
                    }
                } else if new_progress >= 1.0
                    && state_ready
                    && !st.completed_emitted.contains(&hash)
                {
                    if let Some(save_path) = resolved_save_path {
                        st.completed_emitted.insert(hash.clone());
                        completions.push(TransferDeltaCompletion {
                            info_hash: hash,
                            name,
                            backend: self.kind(),
                            save_path,
                        });
                    } else {
                        tracing::warn!(
                            instance_id = %instance_id,
                            hash = %hash,
                            "skipping qBit completion emit: empty content_path and save_path/name"
                        );
                    }
                }
            }

            for removed in parsed.torrents_removed {
                let h = removed.to_ascii_lowercase();
                st.torrents.remove(&h);
                st.completed_emitted.remove(&h);
                st.peer_sync.remove(&h);
                removed_hashes.insert(h);
            }

            for (cat_name, cat_val) in parsed.categories {
                let Some(obj) = cat_val.as_object() else {
                    continue;
                };
                let entry = st
                    .categories
                    .entry(cat_name.clone())
                    .or_insert_with(|| QbitCategory {
                        name: cat_name.clone(),
                        ..Default::default()
                    });
                if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
                    if !name.is_empty() {
                        entry.name = name.to_string();
                    }
                }
                if let Some(sp) = obj.get("savePath").and_then(|v| v.as_str()) {
                    entry.save_path = sp.to_string();
                }
                if let Some(dp_val) = obj.get("download_path") {
                    if let Some(dp) = dp_val.as_str() {
                        entry.download_path = if dp.is_empty() {
                            None
                        } else {
                            Some(dp.to_string())
                        };
                    } else if dp_val.is_null() || dp_val.as_bool() == Some(false) {
                        entry.download_path = None;
                    }
                }
                if let Some(r) = obj.get("ratio_limit").and_then(|v| v.as_f64()) {
                    entry.ratio_limit = Some(r);
                }
                if let Some(s) = obj.get("seeding_time_limit").and_then(|v| v.as_i64()) {
                    entry.seeding_time_limit = Some(s);
                }
                if let Some(i) = obj
                    .get("inactive_seeding_time_limit")
                    .and_then(|v| v.as_i64())
                {
                    entry.inactive_seeding_time_limit = Some(i);
                }
                if let Some(m) = obj.get("share_limits_mode").and_then(|v| v.as_str()) {
                    entry.share_limits_mode = (!m.is_empty()).then(|| m.to_string());
                }
                if let Some(a) = obj.get("share_limit_action").and_then(|v| v.as_str()) {
                    entry.share_limit_action = (!a.is_empty()).then(|| a.to_string());
                }
            }
            for cat in parsed.categories_removed {
                st.categories.remove(&cat);
            }

            for tag in parsed.tags {
                if !tag.trim().is_empty() {
                    st.tags.insert(tag);
                }
            }
            for tag in parsed.tags_removed {
                st.tags.remove(&tag);
            }

            for (tr_url, hashes) in parsed.trackers {
                st.trackers.insert(tr_url, hashes);
            }
            for tr_url in parsed.trackers_removed {
                st.trackers.remove(&tr_url);
            }

            if let Some(srv) = parsed.server_state.as_ref() {
                let mut full_srv = st.full_server_state.clone();
                let mut legacy_srv = st.server_state.clone();
                apply_server_state_patch(&mut full_srv, &mut legacy_srv, &instance_id, srv);
                if always_subcategories && !srv.contains_key("use_subcategories") {
                    full_srv.use_subcategories = true;
                }
                st.full_server_state = full_srv;
                st.server_state = legacy_srv;
            } else if always_subcategories && !st.initialized {
                st.full_server_state.use_subcategories = true;
            }

            st.rid = parsed.rid;
            st.initialized = true;
            st.last_sync = Some(Instant::now());
            st.last_sync_utc = Some(Utc::now());
            st.consecutive_failures = 0;
            st.last_error = None;
            server_state_snapshot = st.full_server_state.clone();
        }

        if !removed_hashes.is_empty() {
            self.file_cache
                .write()
                .await
                .retain(|(h, _), _| !removed_hashes.contains(h));
            if let Ok(mut locks) = self.peer_sync_locks.write() {
                locks.retain(|h, _| !removed_hashes.contains(h));
            }
        }

        if let Some(snapshot) = self.cached_transfers(SYNC_FRESH_TTL).await {
            *self.last_known_transfers.write().await = Some((Instant::now(), snapshot));
            *self.transfer_refresh_cooldown.write().await = None;
            self.transfer_consecutive_failures
                .store(0, std::sync::atomic::Ordering::Relaxed);
        }

        let mut removed_vec: Vec<String> = removed_hashes.into_iter().collect();
        removed_vec.sort();

        Ok(SyncMaindataOutput {
            instance_id,
            full_update: parsed.full_update,
            completions,
            updated: updated_transfers,
            removed: removed_vec,
            server_state: server_state_snapshot,
        })
    }

    async fn record_sync_failure(&self, err: &MonarrError) {
        let mut st = self.sync_state.write().await;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(monarr_core::redact_audit_detail(&err.to_string()));
        if st.consecutive_failures >= 3 {
            // Force a clean full resync upon reconnect so no deltas are skipped.
            st.rid = 0;
        }
    }

    pub(crate) async fn sync_maindata(&self) -> Result<Vec<TransferDeltaCompletion>> {
        self.sync_maindata_detailed().await.map(|o| o.completions)
    }

    pub async fn sync_freshness(&self) -> QbitSyncFreshness {
        self.sync_state
            .read()
            .await
            .freshness(SYNC_FRESH_TTL, SYNC_STALE_TTL)
    }

    pub async fn cached_server_state(&self) -> QbitServerState {
        self.sync_state.read().await.full_server_state.clone()
    }

    pub(crate) async fn cached_transfers(&self, max_age: Duration) -> Option<Vec<TransferInfo>> {
        let st = self.sync_state.read().await;
        if !st.initialized {
            return None;
        }
        let last = st.last_sync?;
        if last.elapsed() > max_age {
            return None;
        }
        let instance_id = self.instance_id();
        let mut out = Vec::with_capacity(st.torrents.len());
        for q in st.torrents.values() {
            out.push(Self::to_transfer_info(q.clone(), instance_id));
        }
        out.sort_by(|a, b| a.info_hash.cmp(&b.info_hash));
        Some(out)
    }

    pub(crate) async fn cached_global_limits(
        &self,
        max_age: Duration,
    ) -> Option<GlobalSpeedLimits> {
        let st = self.sync_state.read().await;
        if !st.initialized {
            return None;
        }
        let last = st.last_sync?;
        if last.elapsed() <= max_age {
            let mut limits = st.server_state.clone();
            if limits.instance_id.is_empty() {
                limits.instance_id = self.instance_id().to_string();
            }
            Some(limits)
        } else {
            None
        }
    }

    pub(crate) async fn cached_categories(&self, max_age: Duration) -> Option<Vec<QbitCategory>> {
        let st = self.sync_state.read().await;
        if !st.initialized {
            return None;
        }
        let last = st.last_sync?;
        if last.elapsed() > max_age {
            return None;
        }
        Some(st.categories.values().cloned().collect())
    }

    pub(crate) async fn cached_tags(&self, max_age: Duration) -> Option<Vec<String>> {
        let st = self.sync_state.read().await;
        if !st.initialized {
            return None;
        }
        let last = st.last_sync?;
        if last.elapsed() > max_age {
            return None;
        }
        Some(st.tags.iter().cloned().collect())
    }

    pub(crate) async fn cached_active_peer_candidates(
        &self,
        max_age: Duration,
    ) -> Option<Vec<QbitTorrentJson>> {
        let st = self.sync_state.read().await;
        if !st.initialized {
            return None;
        }
        let last = st.last_sync?;
        if last.elapsed() > max_age {
            return None;
        }
        Some(st.torrents.values().cloned().collect())
    }

    fn peer_sync_lock_for(&self, hash: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        if let Some(existing) = self
            .peer_sync_locks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(hash)
            .cloned()
        {
            return existing;
        }
        let mut guard = self
            .peer_sync_locks
            .write()
            .unwrap_or_else(|e| e.into_inner());
        std::sync::Arc::clone(
            guard
                .entry(hash.to_string())
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    pub(crate) async fn sync_torrent_peers_delta(
        &self,
        info_hash: &str,
        timeout: Duration,
    ) -> Result<Vec<TransferPeerInfo>> {
        let hash = info_hash.to_ascii_lowercase();
        // qBittorrent `SyncController` stores an independent `rid` per torrent hash
        // (`m_torrentPeersSyncBuf[hash]`), so serializing per-hash prevents same-hash `rid`
        // clobbering while keeping multi-torrent globe fan-out fast within its 1.2s budget.
        let hash_lock = self.peer_sync_lock_for(&hash);
        tokio::time::timeout(timeout, async {
            self.ensure_cookie_auth_with_timeout(timeout).await?;
            let _peer_guard = hash_lock.lock().await;
            let rid = {
                let st = self.sync_state.read().await;
                st.peer_sync.get(&hash).map_or(0, |e| e.rid)
            };
            let path = format!("/api/v2/sync/torrentPeers?hash={hash}&rid={rid}");
            let body = self.get_json_or_text_inner(&path, timeout, true).await?;
            let parsed: SyncTorrentPeersResponse =
                serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("invalid /sync/torrentPeers JSON: {e}"),
                })?;

            let mut st = self.sync_state.write().await;
            let entry = st.peer_sync.entry(hash.clone()).or_default();
            if parsed.full_update || (parsed.rid == 0 && rid == 0) {
                entry.peers.clear();
            }
            for (peer_key, patch_val) in parsed.peers {
                let Some(patch_obj) = patch_val.as_object() else {
                    continue;
                };
                let peer = entry.peers.entry(peer_key).or_default();
                peer.apply_patch(patch_obj);
            }
            for removed_key in parsed.peers_removed {
                entry.peers.remove(&removed_key);
            }
            if parsed.rid > 0 {
                entry.rid = parsed.rid;
            }
            entry.last_sync = Some(Instant::now());

            Ok(entry
                .peers
                .values()
                .map(QbitPeerRecord::to_transfer_peer_info)
                .collect())
        })
        .await
        .map_err(|_| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("timed out fetching /sync/torrentPeers for '{hash}'"),
        })?
    }
}

pub(crate) fn resolve_qbit_completion_path(entry: &QbitTorrentJson) -> Option<PathBuf> {
    let cp = entry.content_path.trim();
    if !cp.is_empty() {
        return Some(PathBuf::from(cp));
    }
    let sp = entry.save_path.trim();
    let name = entry.name.trim();
    if !sp.is_empty() && !name.is_empty() {
        return Some(PathBuf::from(sp).join(name));
    }
    None
}

pub(crate) fn map_qbit_tracker_status(status: i64) -> String {
    match status {
        0 => "disabled".to_string(),
        1 => "not_contacted".to_string(),
        2 => "working".to_string(),
        3 => "updating".to_string(),
        4 => "error".to_string(),
        5 => "tracker_error".to_string(),
        6 => "unreachable".to_string(),
        other => format!("unknown({other})"),
    }
}

pub(crate) fn parse_qbit_tracker_rows(
    rows: Vec<crate::QbitTrackerJson>,
) -> Vec<monarr_core::TransferTrackerInfo> {
    rows.into_iter()
        .filter(|tr| {
            !tr.url.starts_with("**[") && parse_tracker_tier(&tr.tier).is_none_or(|tier| tier >= 0)
        })
        .map(|tr| monarr_core::TransferTrackerInfo {
            url: monarr_core::redact_url_secrets(&tr.url),
            tier: parse_tracker_tier(&tr.tier),
            status: map_qbit_tracker_status(tr.status),
            num_peers: tr.num_peers,
            num_seeds: tr.num_seeds,
            num_leeches: tr.num_leeches,
            msg: monarr_core::redact_embedded_urls(&tr.msg),
            next_announce: tr.next_announce,
            min_announce: tr.min_announce,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn apply_qbit_patch_updates_all_typed_fields_and_preserves_private_across_deltas() {
        let mut t = QbitTorrentJson::default();
        let initial = json!({
            "name": "Example.Show.S01E01",
            "state": "downloading",
            "progress": 0.45,
            "size": 1024,
            "private": true,
            "eta": 120,
            "num_seeds": 4,
            "num_leechs": 2,
            "priority": 3,
            "auto_tmm": true,
            "dl_limit": 500000,
            "up_limit": 250000,
            "force_start": false,
            "seq_dl": false,
            "f_l_piece_prio": true,
            "super_seeding": false,
            "root_path": "/downloads/tv/Example.Show.S01",
            "download_path": "/incomplete/tv",
            "comment": "BTN release",
            "popularity": 1.75,
            "has_metadata": true,
            "reannounce": 1800,
            "share_limit_action": "Stop",
            "magnet_uri": "magnet:?xt=urn:btih:very_long_unused_payload",
            "trackers_count": 3
        })
        .as_object()
        .unwrap()
        .clone();
        apply_qbit_torrent_patch(&mut t, "abc123", &initial);
        assert_eq!(t.hash, "abc123");
        assert_eq!(t.name, "Example.Show.S01E01");
        assert_eq!(t.state, "downloading");
        assert_eq!(t.is_private, Some(true));
        assert_eq!(t.eta, Some(120));
        assert_eq!(t.num_seeds, Some(4));
        assert_eq!(t.priority, Some(3));
        assert_eq!(t.auto_tmm, Some(true));
        assert_eq!(t.dl_limit, Some(500000));
        assert_eq!(t.share_limit_action.as_deref(), Some("Stop"));
        assert_eq!(t.has_metadata, Some(true));

        // Incremental delta omits `private` — must NOT wipe out `Some(true)`!
        let delta = json!({
            "state": "uploading",
            "progress": 1.0,
            "upspeed": 50000,
            "eta": 8640000
        })
        .as_object()
        .unwrap()
        .clone();
        apply_qbit_torrent_patch(&mut t, "abc123", &delta);
        assert_eq!(t.name, "Example.Show.S01E01");
        assert_eq!(t.state, "uploading");
        assert!((t.progress - 1.0).abs() < f64::EPSILON);
        assert_eq!(t.upspeed, 50000);
        assert_eq!(t.is_private, Some(true));
        assert_eq!(t.share_limit_action.as_deref(), Some("Stop"));
    }

    #[test]
    fn apply_server_state_patch_populates_full_and_legacy_fields() {
        let mut full = QbitServerState::default();
        let mut legacy = GlobalSpeedLimits::default();
        let patch = json!({
            "free_space_on_disk": 123_456_789_000u64,
            "connection_status": "connected",
            "dht_nodes": 0,
            "dl_info_speed": 10_000,
            "up_info_speed": 25_000,
            "dl_rate_limit": 500_000,
            "up_rate_limit": 200_000,
            "use_alt_speed_limits": true,
            "global_ratio": "3.42",
            "total_peer_connections": 42,
            "last_external_address_v4": "198.51.100.7"
        })
        .as_object()
        .unwrap()
        .clone();

        apply_server_state_patch(&mut full, &mut legacy, "seedbox-a", &patch);
        assert_eq!(full.free_space_on_disk, 123_456_789_000);
        assert_eq!(full.connection_status, "connected");
        assert!(full.use_alt_speed_limits);
        assert_eq!(full.global_ratio, "3.42");
        assert_eq!(full.total_peer_connections, 42);
        assert_eq!(
            full.last_external_address_v4.as_deref(),
            Some("198.51.100.7")
        );
        assert_eq!(legacy.instance_id, "seedbox-a");
        assert_eq!(legacy.download_limit_bps, 500_000);
        assert_eq!(legacy.upload_limit_bps, 200_000);
        assert!(legacy.alt_speed_enabled);
        assert_eq!(legacy.current_dl_rate_bps, 10_000);
        assert_eq!(legacy.current_ul_rate_bps, 25_000);
    }

    #[test]
    fn resolve_qbit_completion_path_avoids_bare_parent_directory_fallback() {
        let with_cp = QbitTorrentJson {
            name: "Show.S01E01".into(),
            save_path: "/downloads/tv".into(),
            content_path: "/downloads/tv/Show.S01E01.mkv".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_qbit_completion_path(&with_cp),
            Some(PathBuf::from("/downloads/tv/Show.S01E01.mkv"))
        );

        let missing_cp = QbitTorrentJson {
            name: "Show.S01E02".into(),
            save_path: "/downloads/tv".into(),
            content_path: "".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_qbit_completion_path(&missing_cp),
            Some(PathBuf::from("/downloads/tv/Show.S01E02"))
        );

        let ambiguous = QbitTorrentJson {
            name: "".into(),
            save_path: "/downloads/tv".into(),
            content_path: "".into(),
            ..Default::default()
        };
        assert_eq!(resolve_qbit_completion_path(&ambiguous), None);
    }
}
