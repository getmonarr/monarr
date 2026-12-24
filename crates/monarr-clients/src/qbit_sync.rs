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
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const SYNC_FRESH_TTL: Duration = Duration::from_secs(15);
const SYNC_STALE_TTL: Duration = Duration::from_secs(90);

fn has_forbidden_path_syntax(raw: &str) -> bool {
    raw.contains('\0')
        || Path::new(raw)
            .components()
            .any(|c| c == Component::ParentDir)
}

/// Choose the remote completion path for a qBittorrent torrent entry.
///
/// Fails closed when `content_path` is nonempty and malformed (no fallback to
/// `save_path/name`), or when `save_path`/`name` are missing or malformed.
fn choose_remote_path(entry: &QbitTorrentJson) -> Result<PathBuf> {
    if !entry.content_path.is_empty() {
        let cp = entry.content_path.trim();
        let sp = entry.save_path.trim();
        if cp.is_empty() || has_forbidden_path_syntax(cp) {
            return Err(MonarrError::Policy(
                "malformed qBit content_path: forbidden traversal or empty whitespace".into(),
            ));
        }
        let cp_path = Path::new(cp);
        if cp_path.file_name().is_none() || (!sp.is_empty() && cp_path == Path::new(sp)) {
            return Err(MonarrError::Policy(
                "malformed qBit content_path: missing file name or matches save_path".into(),
            ));
        }
        return Ok(cp_path.to_path_buf());
    }

    let sp = entry.save_path.trim();
    if sp.is_empty() || has_forbidden_path_syntax(sp) {
        return Err(MonarrError::Config(
            "empty or malformed qBit save_path".into(),
        ));
    }

    let name = entry.name.trim();
    if name.is_empty() || has_forbidden_path_syntax(name) {
        return Err(MonarrError::Policy(
            "empty or malformed qBit torrent name".into(),
        ));
    }
    let name_path = Path::new(name);
    if name_path
        .file_name()
        .is_none_or(|n| n != name_path.as_os_str())
    {
        return Err(MonarrError::Policy(
            "malformed qBit torrent name: must be a single path segment".into(),
        ));
    }

    Ok(Path::new(sp).join(name_path))
}

/// Translate a validated remote completion path to a local path.
///
/// Preserves identity mapping when `path_mappings` is empty, and fails closed
/// if `path_mappings` is nonempty but no mapping matches `remote`.
fn translate_completion_remote_path(
    cfg: &monarr_core::config::QbittorrentConfig,
    remote: &Path,
) -> Result<PathBuf> {
    let translated = cfg.translate_remote_to_local(remote)?;
    if cfg.path_mappings.is_empty() {
        return Ok(translated);
    }
    let clean_remote: PathBuf = remote
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    let matched = cfg.path_mappings.iter().any(|m| {
        m.validate()
            .is_ok_and(|(r_pref, _)| clean_remote.strip_prefix(&r_pref).is_ok())
    });
    if !matched {
        return Err(MonarrError::Policy(
            "unmapped qBit remote completion path".into(),
        ));
    }
    Ok(translated)
}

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
    pub completed_generations: HashMap<String, (i64, i64)>,
    pub categories: BTreeMap<String, QbitCategory>,
    pub tags: BTreeSet<String>,
    pub trackers: HashMap<String, Vec<String>>,
    pub server_state: GlobalSpeedLimits,
    pub full_server_state: QbitServerState,
    pub free_space_observed: bool,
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
        self.completed_generations.clear();
        self.categories.clear();
        self.tags.clear();
        self.trackers.clear();
        self.server_state = GlobalSpeedLimits::default();
        self.full_server_state = QbitServerState::default();
        self.free_space_observed = false;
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
        self.flush_stale_config_caches().await;
        let has_creds = self.has_cookie_credentials();
        if prefer_cookie_session && has_creds {
            self.ensure_cookie_auth_with_timeout(crate::QBIT_GET_REQUEST_TIMEOUT)
                .await?;
        } else {
            self.ensure_auth().await?;
        }
        let url = self.endpoint(path);
        let api_key = if prefer_cookie_session && has_creds {
            None
        } else {
            self.should_use_bearer_for_stateless().await?
        };
        let mut using_api_key = api_key.is_some();
        let mut x_api_key_tried = false;
        let mut auth_retried = false;

        loop {
            self.flush_stale_config_caches().await;
            let failed_epoch = self.auth_epoch.load(std::sync::atomic::Ordering::SeqCst);
            let cookie_client = if !using_api_key {
                Some(self.cookie_client(false))
            } else {
                None
            };
            let client = cookie_client.as_ref().unwrap_or(&self.http_stateless);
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
                self.invalidate_trust_caches().await;
                if using_api_key && has_creds && !auth_retried {
                    using_api_key = false;
                    auth_retried = true;
                    let _ = self
                        .relogin_if_stale(failed_epoch, crate::QBIT_GET_REQUEST_TIMEOUT)
                        .await?;
                    continue;
                }
                if !using_api_key && !auth_retried && has_creds {
                    auth_retried = true;
                    let _ = self
                        .relogin_if_stale(failed_epoch, crate::QBIT_GET_REQUEST_TIMEOUT)
                        .await?;
                    continue;
                }
                if using_api_key && !has_creds {
                    return Err(MonarrError::Policy(format!(
                        "{path} rejected API key credentials (HTTP {status}); rotate or reconfigure credentials"
                    )));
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
            let non_monotonic_rid =
                !parsed.full_update && st.initialized && parsed.rid > 0 && parsed.rid < st.rid;
            if non_monotonic_rid {
                tracing::warn!(
                    instance_id = %instance_id,
                    previous_rid = st.rid,
                    observed_rid = parsed.rid,
                    "qBittorrent sync rid moved backwards without full_update; scheduling full baseline resync"
                );
                self.sync_reset_pending
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let was_initialized = st.initialized;
            let was_full_update = parsed.full_update;
            let prev_hashes: HashSet<String> = if was_full_update && was_initialized {
                st.torrents.keys().cloned().collect()
            } else {
                HashSet::new()
            };
            if was_full_update {
                st.torrents.clear();
                st.categories.clear();
                st.tags.clear();
                st.trackers.clear();
                st.peer_sync.clear();
                if always_subcategories {
                    st.full_server_state.use_subcategories = true;
                }
            }

            let mut full_seen_hashes = HashSet::new();
            for (raw_hash, patch_val) in parsed.torrents {
                let Some(patch_obj) = patch_val.as_object() else {
                    continue;
                };
                let hash = raw_hash.to_ascii_lowercase();
                if was_full_update {
                    full_seen_hashes.insert(hash.clone());
                }
                let entry_snapshot = {
                    let entry = st.torrents.entry(hash.clone()).or_default();
                    apply_qbit_torrent_patch(entry, &hash, patch_obj);
                    entry.clone()
                };

                let new_progress = entry_snapshot.progress;
                let name = if entry_snapshot.name.is_empty() {
                    hash.clone()
                } else {
                    entry_snapshot.name.clone()
                };
                let state_ready = !matches!(
                    entry_snapshot.state.as_str(),
                    "checkingDL"
                        | "checkingUP"
                        | "checkingResumeData"
                        | "queuedForChecking"
                        | "checking"
                        | "moving"
                        | "allocating"
                        | "error"
                        | "missingFiles"
                        | "metaDL"
                        | "forcedMetaDL"
                        | "unknown"
                );
                let entry_ready = new_progress >= 1.0 && state_ready;
                if !was_initialized {
                    if entry_ready {
                        st.completed_emitted.insert(hash.clone());
                        st.completed_generations.insert(
                            hash,
                            (entry_snapshot.added_on, entry_snapshot.completion_on),
                        );
                    }
                } else if !entry_ready {
                    // Preserve completed_emitted across transient post-completion recheck/move
                    // states while progress stays 1.0 and generation metadata is unchanged, so
                    // short rechecks never emit duplicate completions regardless of poll alignment.
                    let is_download_regression = new_progress < 1.0
                        || matches!(
                            entry_snapshot.state.as_str(),
                            "downloading" | "stalledDL" | "forcedDL" | "metaDL" | "checkingDL"
                        );
                    let prev_added_changed =
                        st.completed_generations
                            .get(&hash)
                            .is_some_and(|&(prev_added, _)| {
                                entry_snapshot.added_on > 0
                                    && prev_added > 0
                                    && entry_snapshot.added_on != prev_added
                            });
                    if is_download_regression || prev_added_changed {
                        st.completed_emitted.remove(&hash);
                        st.completed_generations.remove(&hash);
                    }
                } else {
                    if let Some(&(prev_added, prev_comp)) = st.completed_generations.get(&hash) {
                        let gen_changed = (entry_snapshot.added_on > 0
                            && prev_added > 0
                            && entry_snapshot.added_on != prev_added)
                            || (entry_snapshot.completion_on > 0
                                && prev_comp > 0
                                && entry_snapshot.completion_on != prev_comp);
                        if gen_changed {
                            st.completed_emitted.remove(&hash);
                        }
                    }
                    if !st.completed_emitted.contains(&hash) {
                        match choose_remote_path(&entry_snapshot).and_then(|remote_path| {
                            translate_completion_remote_path(&cfg, &remote_path)
                        }) {
                            Ok(save_path) => {
                                st.completed_emitted.insert(hash.clone());
                                st.completed_generations.insert(
                                    hash.clone(),
                                    (entry_snapshot.added_on, entry_snapshot.completion_on),
                                );
                                completions.push(TransferDeltaCompletion {
                                    info_hash: hash,
                                    name,
                                    backend: self.kind(),
                                    save_path,
                                });
                            }
                            Err(err) => {
                                tracing::warn!(
                                    instance_id = %instance_id,
                                    hash = %hash,
                                    error = %err,
                                    "skipping qBit completion emit: invalid or unmapped remote path"
                                );
                            }
                        }
                    }
                }

                updated_transfers.push(Self::to_transfer_info(
                    self.with_known_privacy(entry_snapshot),
                    &instance_id,
                ));
            }

            if was_full_update && was_initialized {
                for h in prev_hashes.difference(&full_seen_hashes) {
                    st.completed_emitted.remove(h);
                    st.completed_generations.remove(h);
                    removed_hashes.insert(h.clone());
                }
                let vanished: Vec<String> = st
                    .completed_emitted
                    .iter()
                    .filter(|h| !full_seen_hashes.contains(*h))
                    .cloned()
                    .collect();
                for h in vanished {
                    st.completed_emitted.remove(&h);
                    st.completed_generations.remove(&h);
                    removed_hashes.insert(h);
                }
            }

            for removed in parsed.torrents_removed {
                let h = removed.to_ascii_lowercase();
                st.torrents.remove(&h);
                st.completed_emitted.remove(&h);
                st.completed_generations.remove(&h);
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
                    entry.download_path =
                        crate::qbit_control::parse_qbit_category_download_path(dp_val);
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
                if srv
                    .get("free_space_on_disk")
                    .is_some_and(|v| v.as_u64().is_some() || v.as_i64().is_some())
                {
                    st.free_space_observed = true;
                }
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

        // A hook, cache refresh or poll can advance the same rid. Publish before
        // yielding so the caller that observed the transition cannot lose it.
        if !completions.is_empty() {
            let events = self
                .completion_events
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(bus) = events.as_ref() {
                for comp in &completions {
                    bus.publish(monarr_core::MonarrEvent::TransferCompleted {
                        info_hash: comp.info_hash.clone(),
                        name: comp.name.clone(),
                        backend: comp.backend,
                        save_path: comp.save_path.clone(),
                        at: Utc::now(),
                    });
                }
            }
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
        self.flush_stale_config_caches().await;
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
            out.push(Self::to_transfer_info(
                self.with_known_privacy(q.clone()),
                instance_id,
            ));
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
        self.flush_stale_config_caches().await;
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
        let resolve_qbit_completion_path = |entry: &QbitTorrentJson| {
            crate::completion_path_for_transfer(&QbittorrentBackend::to_transfer_info(
                entry.clone(),
                "test",
            ))
        };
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
        assert_eq!(
            resolve_qbit_completion_path(&QbitTorrentJson {
                name: "../unrelated".into(),
                content_path: "/downloads/tv".into(),
                ..ambiguous
            }),
            None
        );
    }

    #[tokio::test]
    async fn qbit_completion_translation_refuses_malformed_path_and_recovers_on_valid_mapping() {
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::RemotePathMapping;

        let base_cfg = QbittorrentConfig {
            id: Some("qbit-test".into()),
            url: "http://127.0.0.1:8080".into(),
            path_mappings: vec![RemotePathMapping {
                remote_prefix: "/remote".into(),
                local_prefix: "/local".into(),
            }],
            ..Default::default()
        };
        let qb = QbittorrentBackend::new(base_cfg.clone()).unwrap();

        // Hydrate initial sync state so subsequent deltas are eligible to emit completions.
        qb.apply_maindata_body(
            &json!({
                "rid": 1,
                "full_update": true,
                "torrents": {}
            })
            .to_string(),
        )
        .await
        .unwrap();

        let bad_hash = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
        let good_hash = "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222";
        let map_hash = "cccc3333cccc3333cccc3333cccc3333cccc3333";

        // 1. Malformed remote path (`..` traversal) must NOT emit raw path or mark emitted,
        //    while preserving cache/metadata and valid sibling completions.
        let out1 = qb
            .apply_maindata_body(
                &json!({
                    "rid": 2,
                    "full_update": false,
                    "torrents": {
                        bad_hash: {
                            "name": "Bad.Show.S01E01",
                            "state": "uploading",
                            "progress": 1.0,
                            "save_path": "/remote/tv",
                            "content_path": "/remote/../escape/Bad.Show.S01E01.mkv"
                        },
                        good_hash: {
                            "name": "Good.Show.S01E01",
                            "state": "uploading",
                            "progress": 1.0,
                            "save_path": "/remote/tv",
                            "content_path": "/remote/tv/Good.Show.S01E01.mkv"
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(out1.completions.len(), 1);
        assert_eq!(out1.completions[0].info_hash, good_hash);
        assert_eq!(
            out1.completions[0].save_path,
            PathBuf::from("/local/tv/Good.Show.S01E01.mkv")
        );
        assert_eq!(out1.updated.len(), 2);
        assert_eq!(
            qb.cached_transfers(Duration::from_secs(60))
                .await
                .unwrap()
                .len(),
            2
        );
        {
            let st = qb.sync_state.read().await;
            assert!(st.completed_emitted.contains(good_hash));
            assert!(!st.completed_emitted.contains(bad_hash));
        }

        // 2. Same hash recovers once its remote path is valid.
        let out2 = qb
            .apply_maindata_body(
                &json!({
                    "rid": 3,
                    "full_update": false,
                    "torrents": {
                        bad_hash: {
                            "content_path": "/remote/tv/Bad.Show.S01E01.mkv"
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(out2.completions.len(), 1);
        assert_eq!(out2.completions[0].info_hash, bad_hash);
        assert_eq!(
            out2.completions[0].save_path,
            PathBuf::from("/local/tv/Bad.Show.S01E01.mkv")
        );
        assert!(qb
            .sync_state
            .read()
            .await
            .completed_emitted
            .contains(bad_hash));

        // 3. Mapping configuration error refuses completion without marking emitted,
        //    and retries cleanly after corrected mapping via update_config.
        qb.update_config(QbittorrentConfig {
            path_mappings: vec![RemotePathMapping {
                remote_prefix: "/remote/../invalid".into(),
                local_prefix: "/local".into(),
            }],
            ..base_cfg.clone()
        });
        let out3 = qb
            .apply_maindata_body(
                &json!({
                    "rid": 4,
                    "full_update": false,
                    "torrents": {
                        map_hash: {
                            "name": "Mapped.Movie.2025",
                            "state": "stoppedUP",
                            "progress": 1.0,
                            "save_path": "/remote/movies",
                            "content_path": "/remote/movies/Mapped.Movie.2025.mkv"
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(out3.completions.is_empty());
        assert_eq!(
            qb.cached_transfers(Duration::from_secs(60))
                .await
                .unwrap()
                .len(),
            3
        );
        assert!(!qb
            .sync_state
            .read()
            .await
            .completed_emitted
            .contains(map_hash));

        qb.update_config(base_cfg);
        let out4 = qb
            .apply_maindata_body(
                &json!({
                    "rid": 5,
                    "full_update": false,
                    "torrents": {
                        map_hash: {
                            "upspeed": 100
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(out4.completions.len(), 1);
        assert_eq!(out4.completions[0].info_hash, map_hash);
        assert_eq!(
            out4.completions[0].save_path,
            PathBuf::from("/local/movies/Mapped.Movie.2025.mkv")
        );
        assert!(qb
            .sync_state
            .read()
            .await
            .completed_emitted
            .contains(map_hash));

        // 4. No-mappings identity case remains unchanged.
        let qb_identity = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("qbit-identity".into()),
            url: "http://127.0.0.1:8080".into(),
            ..Default::default()
        })
        .unwrap();
        qb_identity
            .apply_maindata_body(
                &json!({
                    "rid": 1,
                    "full_update": true,
                    "torrents": {}
                })
                .to_string(),
            )
            .await
            .unwrap();
        let out_id = qb_identity
            .apply_maindata_body(
                &json!({
                    "rid": 2,
                    "full_update": false,
                    "torrents": {
                        good_hash: {
                            "name": "Identity.Show.S01E01",
                            "state": "stoppedUP",
                            "progress": 1.0,
                            "save_path": "/downloads/tv",
                            "content_path": "/downloads/tv/Identity.Show.S01E01.mkv"
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(out_id.completions.len(), 1);
        assert_eq!(
            out_id.completions[0].save_path,
            PathBuf::from("/downloads/tv/Identity.Show.S01E01.mkv")
        );
    }

    #[test]
    fn choose_remote_path_refuses_malformed_content_path_without_fallback() {
        let malformed_cp = QbitTorrentJson {
            name: "Bad.Show.S01E01".into(),
            save_path: "/remote/tv".into(),
            content_path: "/remote/../escape/Bad.Show.S01E01.mkv".into(),
            ..Default::default()
        };
        assert!(choose_remote_path(&malformed_cp).is_err());

        let bare_cp = QbitTorrentJson {
            name: "Show.S01E01".into(),
            save_path: "/remote/tv".into(),
            content_path: "/remote/tv".into(),
            ..Default::default()
        };
        assert!(choose_remote_path(&bare_cp).is_err());

        let missing_cp = QbitTorrentJson {
            name: "Show.S01E02".into(),
            save_path: "/remote/tv".into(),
            content_path: String::new(),
            ..Default::default()
        };
        assert_eq!(
            choose_remote_path(&missing_cp).unwrap(),
            PathBuf::from("/remote/tv/Show.S01E02")
        );

        let bad_name = QbitTorrentJson {
            name: "../unrelated".into(),
            save_path: "/remote/tv".into(),
            content_path: String::new(),
            ..Default::default()
        };
        assert!(choose_remote_path(&bad_name).is_err());
    }

    #[tokio::test]
    async fn qbit_completion_translation_refuses_unmapped_path_and_recovers_after_mapping_added() {
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::RemotePathMapping;

        let initial_cfg = QbittorrentConfig {
            id: Some("qbit-unmapped".into()),
            url: "http://127.0.0.1:8080".into(),
            path_mappings: vec![RemotePathMapping {
                remote_prefix: "/remote".into(),
                local_prefix: "/local".into(),
            }],
            ..Default::default()
        };
        let qb = QbittorrentBackend::new(initial_cfg.clone()).unwrap();
        qb.apply_maindata_body(
            &json!({
                "rid": 1,
                "full_update": true,
                "torrents": {}
            })
            .to_string(),
        )
        .await
        .unwrap();

        let unmapped_hash = "dddd4444dddd4444dddd4444dddd4444dddd4444";
        let out1 = qb
            .apply_maindata_body(
                &json!({
                    "rid": 2,
                    "full_update": false,
                    "torrents": {
                        unmapped_hash: {
                            "name": "Unmapped.Show.S01E01",
                            "state": "uploading",
                            "progress": 1.0,
                            "save_path": "/other/tv",
                            "content_path": "/other/tv/Unmapped.Show.S01E01.mkv"
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(out1.completions.is_empty());
        assert!(!qb
            .sync_state
            .read()
            .await
            .completed_emitted
            .contains(unmapped_hash));

        qb.update_config(QbittorrentConfig {
            path_mappings: vec![
                RemotePathMapping {
                    remote_prefix: "/remote".into(),
                    local_prefix: "/local".into(),
                },
                RemotePathMapping {
                    remote_prefix: "/other".into(),
                    local_prefix: "/local_other".into(),
                },
            ],
            ..initial_cfg
        });

        let out2 = qb
            .apply_maindata_body(
                &json!({
                    "rid": 3,
                    "full_update": false,
                    "torrents": {
                        unmapped_hash: {
                            "upspeed": 50
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(out2.completions.len(), 1);
        assert_eq!(out2.completions[0].info_hash, unmapped_hash);
        assert_eq!(
            out2.completions[0].save_path,
            PathBuf::from("/local_other/tv/Unmapped.Show.S01E01.mkv")
        );
        assert!(qb
            .sync_state
            .read()
            .await
            .completed_emitted
            .contains(unmapped_hash));
    }

    #[test]
    fn translate_completion_remote_path_omits_untrusted_path_from_error() {
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::RemotePathMapping;

        let cfg = QbittorrentConfig {
            id: Some("qbit-unmapped-err".into()),
            url: "http://127.0.0.1:8080".into(),
            path_mappings: vec![RemotePathMapping {
                remote_prefix: "/remote".into(),
                local_prefix: "/local".into(),
            }],
            ..Default::default()
        };

        let untrusted = Path::new("/untrusted/secret/file.mkv");
        let err = translate_completion_remote_path(&cfg, untrusted).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unmapped qBit remote completion path"));
        assert!(!msg.contains("/untrusted"));
        assert!(!msg.contains("secret"));
    }

    #[tokio::test]
    async fn qbit_two_instances_same_hash_isolate_cookies_sync_and_port_rotation() {
        use axum::{
            extract::{Query, State},
            http::{header, HeaderMap},
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use monarr_core::config::{ExternalClientsConfig, QbittorrentConfig};
        use monarr_core::{DeletePolicy, SecretString, TransferAction};
        use std::sync::{Arc, Mutex};

        const HASH: &str = "abcdef0123456789abcdef0123456789abcdef01";

        #[derive(Clone)]
        struct PeerState {
            expected_user: String,
            expected_pass: String,
            sid_prefix: String,
            sid_gen: u64,
            category: String,
            force_403_once: bool,
            seen_cookies: Vec<String>,
            seen_rids: Vec<i64>,
            writes: Vec<String>,
        }

        async fn spawn_peer(
            user: &str,
            pass: &str,
            sid_prefix: &str,
            category: &str,
        ) -> (String, Arc<Mutex<PeerState>>, tokio::task::JoinHandle<()>) {
            let state = Arc::new(Mutex::new(PeerState {
                expected_user: user.to_string(),
                expected_pass: pass.to_string(),
                sid_prefix: sid_prefix.to_string(),
                sid_gen: 0,
                category: category.to_string(),
                force_403_once: false,
                seen_cookies: Vec::new(),
                seen_rids: Vec::new(),
                writes: Vec::new(),
            }));

            let app = Router::new()
                .route(
                    "/api/v2/auth/login",
                    post(|State(st): State<Arc<Mutex<PeerState>>>, headers: HeaderMap, body: String| async move {
                        let mut db = st.lock().unwrap();
                        if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
                            db.seen_cookies.push(cookie.to_string());
                        }
                        let params: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
                            .into_owned()
                            .collect();
                        if params.get("username").map(String::as_str) != Some(db.expected_user.as_str())
                            || params.get("password").map(String::as_str) != Some(db.expected_pass.as_str())
                        {
                            return (StatusCode::UNAUTHORIZED, "Fails.").into_response();
                        }
                        db.sid_gen += 1;
                        let cookie = format!("SID={}-{}; HttpOnly; Path=/", db.sid_prefix, db.sid_gen);
                        ([(header::SET_COOKIE, cookie)], "Ok.").into_response()
                    }),
                )
                .route(
                    "/api/v2/app/version",
                    get(|State(st): State<Arc<Mutex<PeerState>>>, headers: HeaderMap| async move {
                        let mut db = st.lock().unwrap();
                        if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
                            db.seen_cookies.push(cookie.to_string());
                        }
                        "v5.0.4"
                    }),
                )
                .route(
                    "/api/v2/app/webapiVersion",
                    get(|| async { "2.11.4" }),
                )
                .route(
                    "/api/v2/app/buildInfo",
                    get(|| async { r#"{"libtorrent":"2.0.10"}"# }),
                )
                .route(
                    "/api/v2/sync/maindata",
                    get(|State(st): State<Arc<Mutex<PeerState>>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                        let mut db = st.lock().unwrap();
                        let expected_cookie = format!("SID={}-{}", db.sid_prefix, db.sid_gen);
                        let cookie = headers
                            .get(header::COOKIE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        db.seen_cookies.push(cookie.clone());
                        if db.force_403_once {
                            db.force_403_once = false;
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        if db.sid_gen == 0 || cookie != expected_cookie {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        let rid: i64 = q.get("rid").and_then(|s| s.parse().ok()).unwrap_or(0);
                        db.seen_rids.push(rid);
                        let next_rid = if rid == 0 { 1 } else { rid + 1 };
                        let payload = json!({
                            "rid": next_rid,
                            "full_update": rid == 0,
                            "torrents": {
                                HASH: {
                                    "name": format!("Shared-{}", db.category),
                                    "category": db.category,
                                    "save_path": format!("/downloads/{}", db.category),
                                    "content_path": format!("/downloads/{}/Item.mkv", db.category),
                                    "state": "uploading",
                                    "progress": 1.0,
                                    "size": 100
                                }
                            }
                        });
                        payload.to_string().into_response()
                    }),
                )
                .route(
                    "/api/v2/torrents/info",
                    get(|State(st): State<Arc<Mutex<PeerState>>>, headers: HeaderMap| async move {
                        let mut db = st.lock().unwrap();
                        if let Some(cookie) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
                            db.seen_cookies.push(cookie.to_string());
                        }
                        json!([{
                            "hash": HASH,
                            "name": format!("Shared-{}", db.category),
                            "category": db.category,
                            "save_path": format!("/downloads/{}", db.category),
                            "content_path": format!("/downloads/{}/Item.mkv", db.category),
                            "state": "uploading",
                            "progress": 1.0,
                            "size": 100
                        }])
                        .to_string()
                    }),
                )
                .route(
                    "/api/v2/torrents/stop",
                    post(|State(st): State<Arc<Mutex<PeerState>>>, body: String| async move {
                        st.lock().unwrap().writes.push(format!("stop:{body}"));
                        StatusCode::OK
                    }),
                )
                .route(
                    "/api/v2/torrents/pause",
                    post(|State(st): State<Arc<Mutex<PeerState>>>, body: String| async move {
                        st.lock().unwrap().writes.push(format!("pause:{body}"));
                        StatusCode::OK
                    }),
                )
                .with_state(Arc::clone(&state));

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            (format!("http://{addr}"), state, handle)
        }

        let (alpha_url, alpha_st, alpha_srv) =
            spawn_peer("alpha-u", "alpha-pass", "alpha", "tv-alpha").await;
        let (beta_url, beta_st, beta_srv) =
            spawn_peer("beta-u", "beta-pass", "beta", "tv-beta").await;
        let (gamma_url, gamma_st, gamma_srv) =
            spawn_peer("gamma-u", "gamma-pass", "gamma", "tv-gamma").await;

        let alpha_cfg = QbittorrentConfig {
            id: Some("alpha".into()),
            url: alpha_url.clone(),
            username: "alpha-u".into(),
            password: SecretString::new("alpha-pass"),
            read_only: false,
            ..Default::default()
        };
        let beta_cfg = QbittorrentConfig {
            id: Some("beta".into()),
            url: beta_url.clone(),
            username: "beta-u".into(),
            password: SecretString::new("beta-pass"),
            read_only: false,
            ..Default::default()
        };

        let router = crate::TransferRouter::new(ExternalClientsConfig::default());
        router
            .replace_qbit_instances(vec![alpha_cfg.clone(), beta_cfg.clone()])
            .await
            .unwrap();

        let alpha = router.qbit_backend(Some("alpha")).await.unwrap();
        let beta = router.qbit_backend(Some("beta")).await.unwrap();
        let out_a1 = alpha.sync_maindata_detailed().await.unwrap();
        let out_b1 = beta.sync_maindata_detailed().await.unwrap();
        assert_eq!(out_a1.instance_id, "alpha");
        assert_eq!(out_b1.instance_id, "beta");
        assert_eq!(out_a1.updated[0].category.as_deref(), Some("tv-alpha"));
        assert_eq!(out_b1.updated[0].category.as_deref(), Some("tv-beta"));

        // Expire alpha's session: alpha must re-login and reset maindata rid=0 without touching beta.
        alpha_st.lock().unwrap().force_403_once = true;
        let out_a2 = alpha.sync_maindata_detailed().await.unwrap();
        assert!(
            out_a2.full_update,
            "403 re-login must request rid=0 full baseline"
        );
        let out_b2 = beta.sync_maindata_detailed().await.unwrap();
        assert!(
            !out_b2.full_update,
            "sibling beta sync cursor must stay incremental"
        );
        assert_eq!(alpha_st.lock().unwrap().seen_rids, vec![0, 0]);
        assert_eq!(beta_st.lock().unwrap().seen_rids, vec![0, 1]);

        // Unqualified router mutation on a mirrored hash must fail closed; instance-scoped write
        // reaches only alpha and leaves beta completely untouched.
        assert!(matches!(
            router
                .control_transfer(HASH, TransferAction::Pause, DeletePolicy::TorrentOnly)
                .await,
            Err(MonarrError::Policy(_))
        ));
        alpha
            .control_transfer(HASH, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        assert_eq!(alpha_st.lock().unwrap().writes.len(), 1);
        assert!(beta_st.lock().unwrap().writes.is_empty());

        // Replacing alpha with a different port on the same host (127.0.0.1) and rotated password
        // must allocate a fresh cookie jar so alpha's old SID cookie never leaks to gamma.
        let gamma_cfg = QbittorrentConfig {
            id: Some("alpha".into()),
            url: gamma_url,
            username: "gamma-u".into(),
            password: SecretString::new("gamma-pass"),
            read_only: false,
            ..Default::default()
        };
        router
            .replace_qbit_instances(vec![gamma_cfg, beta_cfg])
            .await
            .unwrap();
        let rotated = router.qbit_backend(Some("alpha")).await.unwrap();
        let out_g = rotated.sync_maindata_detailed().await.unwrap();
        assert_eq!(out_g.updated[0].category.as_deref(), Some("tv-gamma"));

        assert!(
            gamma_st
                .lock()
                .unwrap()
                .seen_cookies
                .iter()
                .all(|c| !c.contains("alpha") && !c.contains("beta")),
            "old SID cookie leaked across same-host port replacement"
        );
        assert!(
            beta_st
                .lock()
                .unwrap()
                .seen_cookies
                .iter()
                .all(|c| !c.contains("alpha") && !c.contains("gamma")),
            "sibling cookie leaked to beta"
        );

        for srv in [alpha_srv, beta_srv, gamma_srv] {
            srv.abort();
        }
    }

    #[tokio::test]
    async fn qbit_full_update_prunes_vanished_hashes_and_rearms_gen2_while_suppressing_same_gen() {
        use axum::{
            extract::State,
            http::header,
            routing::{get, post},
            Router,
        };
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        type QbitGenTuple = (i64, i64, bool, bool);
        let hash = "5555555555555555555555555555555555555555";
        let state = Arc::new(Mutex::new((100_i64, 150_i64, true, false)));
        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(|| async { ([(header::SET_COOKIE, "SID=qb1; Path=/")], "Ok.") }),
            )
            .route("/api/v2/app/version", get(|| async { "v5.0.4" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { r#"{"libtorrent":"2.0.10"}"# }),
            )
            .route(
                "/api/v2/sync/maindata",
                get(
                    move |State(st): State<Arc<Mutex<QbitGenTuple>>>| async move {
                        let (added_on, completion_on, present, force_full) = *st.lock().unwrap();
                        let torrents = if present {
                            json!({
                                hash: {
                                    "name": "GenTest.mkv",
                                    "save_path": "/downloads/tv",
                                    "content_path": "/downloads/tv/GenTest.mkv",
                                    "state": "uploading",
                                    "progress": 1.0,
                                    "size": 100,
                                    "added_on": added_on,
                                    "completion_on": completion_on,
                                }
                            })
                        } else {
                            json!({})
                        };
                        json!({
                            "rid": 2,
                            "full_update": force_full,
                            "torrents": torrents,
                        })
                        .to_string()
                    },
                ),
            )
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(crate::QbittorrentConfig {
            url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap();

        // Initial snapshot suppresses already-completed torrent; full_update with same generation still suppresses.
        assert!(qb.sync_maindata().await.unwrap().is_empty());
        state.lock().unwrap().3 = true;
        assert!(qb.sync_maindata().await.unwrap().is_empty());

        // Vanishes across a full_update reset -> pruned from completed_emitted; returning later emits Gen-2 once.
        *state.lock().unwrap() = (100, 150, false, true);
        assert!(qb.sync_maindata().await.unwrap().is_empty());

        *state.lock().unwrap() = (200, 250, true, false);
        let gen2 = qb.sync_maindata().await.unwrap();
        assert_eq!(gen2.len(), 1);
        assert_eq!(gen2[0].info_hash, hash);
        assert!(qb.sync_maindata().await.unwrap().is_empty());

        srv.abort();
    }

    #[tokio::test]
    async fn qbit_short_rechecks_across_and_between_polls_never_emit_duplicate_completions() {
        use axum::{
            extract::State,
            http::header,
            routing::{get, post},
            Router,
        };
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        let hash = "6666666666666666666666666666666666666666";
        let state = Arc::new(Mutex::new(("uploading".to_string(), 100_i64, 150_i64)));
        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(|| async { ([(header::SET_COOKIE, "SID=qb-chk; Path=/")], "Ok.") }),
            )
            .route("/api/v2/app/version", get(|| async { "v5.3.1" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.16.2" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { r#"{"libtorrent":"2.0.14"}"# }),
            )
            .route(
                "/api/v2/sync/maindata",
                get(
                    move |State(st): State<Arc<Mutex<(String, i64, i64)>>>| async move {
                        let (qstate, added, comp) = st.lock().unwrap().clone();
                        json!({
                            "rid": 1,
                            "full_update": false,
                            "torrents": {
                                hash: {
                                    "name": "Recheck.Movie.mkv",
                                    "save_path": "/downloads/movies",
                                    "content_path": "/downloads/movies/Recheck.Movie.mkv",
                                    "state": qstate,
                                    "progress": 1.0,
                                    "size": 100,
                                    "added_on": added,
                                    "completion_on": comp,
                                }
                            }
                        })
                        .to_string()
                    },
                ),
            )
            .with_state(Arc::clone(&state));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(crate::QbittorrentConfig {
            url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap();

        // Poll 1: initial quiet snapshot (completed).
        assert!(qb.sync_maindata().await.unwrap().is_empty());
        // Short recheck completes between polls: no spurious emission.
        assert!(qb.sync_maindata().await.unwrap().is_empty());
        // Poll 3 observes transient checkingUP while progress stays 1.0.
        state.lock().unwrap().0 = "checkingUP".into();
        assert!(qb.sync_maindata().await.unwrap().is_empty());
        // Poll 4 returns to stoppedUP with same generation -> still 0 duplicate emissions!
        state.lock().unwrap().0 = "stoppedUP".into();
        assert!(qb.sync_maindata().await.unwrap().is_empty());

        srv.abort();
    }

    #[tokio::test]
    async fn cli20_cli31_error_completion_suppression_full_update_removals_and_v5_download_path() {
        let qb = QbittorrentBackend::new(crate::QbittorrentConfig {
            url: "http://127.0.0.1:9".into(),
            ..Default::default()
        })
        .unwrap();
        // Poll 1: initial full_update with h1 downloading and h2 seeding.
        let init = serde_json::json!({
            "rid": 1,
            "full_update": true,
            "torrents": {
                "1111111111111111111111111111111111111111": {
                    "name": "One", "state": "downloading", "progress": 0.5, "save_path": "/dl"
                },
                "2222222222222222222222222222222222222222": {
                    "name": "Two", "state": "uploading", "progress": 1.0, "save_path": "/dl"
                }
            },
            "categories": {
                "tv": { "name": "tv", "savePath": "/dl/tv", "download_path": { "enabled": true, "path": "/incomplete/tv" } },
                "off": { "name": "off", "savePath": "/dl/off", "download_path": { "enabled": false, "path": "/incomplete/off" } }
            },
            "server_state": { "free_space_on_disk": 0 }
        });
        let out1 = qb.apply_maindata_body(&init.to_string()).await.unwrap();
        assert!(out1.completions.is_empty());
        assert!(qb.sync_state.read().await.free_space_observed);
        assert_eq!(
            qb.sync_state.read().await.categories["tv"]
                .download_path
                .as_deref(),
            Some("/incomplete/tv")
        );
        assert_eq!(
            qb.sync_state.read().await.categories["off"].download_path,
            None
        );

        // Poll 2: h1 jumps to 100% with state="missingFiles" -> zero completions!
        let missing = serde_json::json!({
            "rid": 2,
            "torrents": {
                "1111111111111111111111111111111111111111": {
                    "state": "missingFiles", "progress": 1.0
                }
            }
        });
        let out2 = qb.apply_maindata_body(&missing.to_string()).await.unwrap();
        assert!(out2.completions.is_empty());

        // Poll 3: full_update drops h2 -> emitted in removed.
        let full_drop = serde_json::json!({
            "rid": 3,
            "full_update": true,
            "torrents": {
                "1111111111111111111111111111111111111111": {
                    "name": "One", "state": "missingFiles", "progress": 1.0, "save_path": "/dl"
                }
            }
        });
        let out3 = qb
            .apply_maindata_body(&full_drop.to_string())
            .await
            .unwrap();
        assert_eq!(
            out3.removed,
            vec!["2222222222222222222222222222222222222222".to_string()]
        );
    }
}
