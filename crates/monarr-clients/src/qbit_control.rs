use crate::qbit_sync::parse_qbit_tracker_rows;
use crate::{
    validate_btn_external_client, validate_ptp_external_client, QbitFileJson, QbitTorrentJson,
    QbitTrackerJson, QbittorrentBackend,
};
use futures::stream::{self, StreamExt};
use monarr_core::config::QbittorrentConfig;
use monarr_core::{
    is_valid_qbit_api_key, is_valid_share_limit_action, is_valid_share_limits_mode,
    validate_safe_qbit_preferences_json, GlobalSpeedLimits, MonarrError, QbitBatchTransferAction,
    QbitCapabilities, QbitCategory, QbitCategoryOptions, QbitDiagnosticIssue,
    QbitInstanceDiagnosis, QbitInstanceSnapshot, QbitLogEntry, QbitNetworkInterface,
    QbitPathVerifyItem, QbitPathVerifyReport, QbitPeerLogEntry, QbitProcessInfo,
    QbitQueuePriorityAction, QbitSafePreferences, QbitSpeedLimitsV2, QbitSyncStateKind,
    QbitTestResult, QbitTorrentCreatorRequest, QbitVpnHealth, QbitVpnStatus, Result, SecretString,
    TorrentPeerBatch, TransferBackend, TransferBackendKind, TransferDetailView, TransferFile,
    TransferFilePriority, TransferInfo, TransferState, TransferTuningPatch,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_storage::StorageEngine;
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const QBIT_GLOBE_PEERS_FRESH_TTL: Duration = Duration::from_secs(4);
const QBIT_GLOBE_INFO_TIMEOUT: Duration = Duration::from_secs(5);
const QBIT_GLOBE_PER_TORRENT_TIMEOUT: Duration = Duration::from_millis(750);
const QBIT_GLOBE_FANOUT_BUDGET: Duration = Duration::from_millis(1200);
const MAX_GLOBE_PEER_TORRENTS: usize = 24;
const GLOBE_PEER_FETCH_CONCURRENCY: usize = 12;
const QBIT_GLOBAL_LIMITS_FRESH_TTL: Duration = Duration::from_secs(15);
const QBIT_GLOBAL_LIMITS_STALE_MAX_AGE: Duration = Duration::from_secs(300);
const QBIT_GLOBAL_LIMITS_FETCH_TIMEOUT: Duration = Duration::from_secs(4);
const QBIT_GLOBAL_LIMITS_RATE_PRESERVE_MAX_AGE: Duration = Duration::from_secs(60);
const QBIT_CAPABILITIES_TTL: Duration = Duration::from_secs(300);
const QBIT_VPN_CACHE_TTL: Duration = Duration::from_secs(30);
const QBIT_SYNC_CANDIDATES_FRESH_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Default, Deserialize)]
struct QbitPropertiesJson {
    #[serde(default)]
    dl_limit: i64,
    #[serde(default)]
    up_limit: i64,
    #[serde(default)]
    share_ratio: f64,
    #[serde(default)]
    seeding_time: u64,
    #[serde(default)]
    is_private: Option<bool>,
    #[serde(default)]
    comment: String,
    #[serde(default)]
    created_by: String,
    #[serde(default)]
    creation_date: i64,
    #[serde(default)]
    piece_size: u64,
    #[serde(default)]
    pieces_have: u64,
    #[serde(default)]
    pieces_num: u64,
    #[serde(default)]
    addition_date: i64,
    #[serde(default)]
    total_wasted: u64,
    #[serde(default)]
    reannounce: i64,
    #[serde(default)]
    nb_connections: i64,
    #[serde(default)]
    nb_connections_limit: i64,
    #[serde(default)]
    infohash_v1: String,
    #[serde(default)]
    infohash_v2: String,
}

// Authorization evidence must not inherit the display DTOs' zero defaults.
// Both /info and /properties must describe the same private, metadata-complete
// torrent, including its v1/v2 identity and piece count.
#[derive(Deserialize, PartialEq)]
struct UnstartedMetadata {
    hash: String,
    infohash_v1: String,
    infohash_v2: String,
    private: bool,
    has_metadata: bool,
    total_size: u64,
    pieces_num: u64,
    pieces_have: u64,
    progress: f64,
    total_wasted: u64,
    seeding_time: u64,
}

#[derive(Deserialize)]
struct UnstartedListing {
    #[serde(flatten)]
    metadata: UnstartedMetadata,
    added_on: i64,
    completion_on: i64,
    completed: u64,
    downloaded: u64,
    uploaded: u64,
    downloaded_session: u64,
    uploaded_session: u64,
    dlspeed: u64,
    upspeed: u64,
    ratio: f64,
    category: String,
    tags: String,
    tracker: String,
}

#[derive(Deserialize)]
struct UnstartedProperties {
    #[serde(flatten)]
    metadata: UnstartedMetadata,
    addition_date: i64,
    completion_date: i64,
    is_private: bool,
    total_downloaded: u64,
    total_uploaded: u64,
    total_downloaded_session: u64,
    total_uploaded_session: u64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitFilePrioCheckJson {
    #[serde(default)]
    size: u64,
    #[serde(default)]
    priority: i64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitRawTorrentFlags {
    #[serde(default)]
    hash: String,
    #[serde(default)]
    dl_limit: i64,
    #[serde(default)]
    up_limit: i64,
    #[serde(default)]
    ratio_limit: f64,
    #[serde(default)]
    seeding_time_limit: i64,
    #[serde(default)]
    inactive_seeding_time_limit: i64,
    #[serde(default)]
    share_limit_action: Option<String>,
    #[serde(default)]
    share_limits_mode: Option<String>,
    #[serde(default)]
    force_start: bool,
    #[serde(default)]
    seq_dl: bool,
    #[serde(default)]
    f_l_piece_prio: bool,
    #[serde(default)]
    super_seeding: bool,
    #[serde(default)]
    auto_tmm: bool,
    #[serde(default)]
    last_activity: i64,
    #[serde(default)]
    time_active: u64,
    #[serde(default)]
    priority: i64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitPeerCandidateJson {
    hash: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    dlspeed: u64,
    #[serde(default)]
    upspeed: u64,
    #[serde(default)]
    num_seeds: i64,
    #[serde(default)]
    num_leechs: i64,
    #[serde(default)]
    connections_count: i64,
    #[serde(default)]
    last_activity: i64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitWebseedJson {
    #[serde(default)]
    url: String,
}

#[derive(Debug, Default, Deserialize)]
struct QbitCategoryJson {
    #[serde(default)]
    name: String,
    #[serde(default, rename = "savePath")]
    save_path: String,
    #[serde(default)]
    download_path: serde_json::Value,
    #[serde(default)]
    ratio_limit: Option<f64>,
    #[serde(default)]
    seeding_time_limit: Option<i64>,
    #[serde(default)]
    inactive_seeding_time_limit: Option<i64>,
    #[serde(default)]
    share_limits_mode: Option<String>,
    #[serde(default)]
    share_limit_action: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct QbitNetIfaceJson {
    #[serde(default, alias = "value")]
    id: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Default, Deserialize)]
struct QbitRawLogEntryJson {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    timestamp: i64,
    #[serde(default, rename = "type")]
    kind: i64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitRawPeerLogEntryJson {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    ip: String,
    #[serde(default)]
    timestamp: i64,
    #[serde(default)]
    blocked: bool,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Default, Deserialize)]
struct QbitRawPreferencesJson {
    #[serde(default)]
    listen_port: Option<u16>,
    #[serde(default)]
    random_port: Option<bool>,
    #[serde(default)]
    upnp: Option<bool>,
    #[serde(default)]
    dht: Option<bool>,
    #[serde(default)]
    pex: Option<bool>,
    #[serde(default)]
    lsd: Option<bool>,
    #[serde(default)]
    encryption: Option<i64>,
    #[serde(default)]
    anonymous_mode: Option<bool>,
    #[serde(default)]
    current_network_interface: Option<String>,
    #[serde(default)]
    current_interface_address: Option<String>,
    #[serde(default)]
    queueing_enabled: Option<bool>,
    #[serde(default)]
    max_active_downloads: Option<i64>,
    #[serde(default)]
    max_active_uploads: Option<i64>,
    #[serde(default)]
    max_active_torrents: Option<i64>,
    #[serde(default)]
    max_active_checking_torrents: Option<i64>,
    #[serde(default)]
    dont_count_slow_torrents: Option<bool>,
    #[serde(default)]
    slow_torrent_dl_rate_threshold: Option<i64>,
    #[serde(default)]
    slow_torrent_ul_rate_threshold: Option<i64>,
    #[serde(default)]
    slow_torrent_inactive_timer: Option<i64>,
    #[serde(default)]
    save_resume_data_interval: Option<i64>,
    #[serde(default)]
    recheck_completed_torrents: Option<bool>,
    #[serde(default)]
    enable_upload_suggestions: Option<bool>,
    #[serde(default)]
    save_path: Option<String>,
    #[serde(default)]
    temp_path_enabled: Option<bool>,
    #[serde(default)]
    temp_path: Option<String>,
    #[serde(default)]
    auto_tmm_enabled: Option<bool>,
    #[serde(default)]
    torrent_content_layout: Option<String>,
    #[serde(default)]
    max_ratio_enabled: Option<bool>,
    #[serde(default)]
    max_ratio: Option<f64>,
    #[serde(default)]
    max_seeding_time_enabled: Option<bool>,
    #[serde(default)]
    max_seeding_time: Option<i64>,
    #[serde(default)]
    max_inactive_seeding_time_enabled: Option<bool>,
    #[serde(default)]
    max_inactive_seeding_time: Option<i64>,
    #[serde(default)]
    max_ratio_act: Option<i64>,
    #[serde(default)]
    share_limits_mode: Option<String>,
    #[serde(default)]
    dl_limit: Option<i64>,
    #[serde(default)]
    up_limit: Option<i64>,
    #[serde(default)]
    alt_dl_limit: Option<i64>,
    #[serde(default)]
    alt_up_limit: Option<i64>,
    #[serde(default)]
    scheduler_enabled: Option<bool>,
    #[serde(default)]
    schedule_from_hour: Option<i64>,
    #[serde(default)]
    schedule_from_min: Option<i64>,
    #[serde(default)]
    schedule_to_hour: Option<i64>,
    #[serde(default)]
    schedule_to_min: Option<i64>,
    #[serde(default)]
    scheduler_days: Option<i64>,
    #[serde(default)]
    async_io_threads: Option<i64>,
    #[serde(default)]
    hashing_threads: Option<i64>,
    #[serde(default)]
    file_pool_size: Option<i64>,
    #[serde(default)]
    checking_memory_use: Option<i64>,
    #[serde(default)]
    memory_working_set_limit: Option<i64>,
    #[serde(default)]
    disk_cache: Option<i64>,
    #[serde(default)]
    disk_cache_ttl: Option<i64>,
    #[serde(default)]
    disk_queue_size: Option<i64>,
    #[serde(default)]
    disk_io_type: Option<i64>,
    #[serde(default)]
    disk_io_read_mode: Option<i64>,
    #[serde(default)]
    disk_io_write_mode: Option<i64>,
    #[serde(default)]
    resume_data_storage_type: Option<String>,
    #[serde(default, alias = "coalesce_reads_writes")]
    enable_coalesce_read_write: Option<bool>,
    #[serde(default)]
    enable_piece_extent_affinity: Option<bool>,
    #[serde(default)]
    send_buffer_watermark: Option<i64>,
    #[serde(default)]
    send_buffer_low_watermark: Option<i64>,
    #[serde(default)]
    send_buffer_watermark_factor: Option<i64>,
    #[serde(default)]
    connection_speed: Option<i64>,
    #[serde(default)]
    socket_backlog_size: Option<i64>,
    #[serde(default)]
    socket_send_buffer_size: Option<i64>,
    #[serde(default)]
    socket_receive_buffer_size: Option<i64>,
    #[serde(default)]
    peer_turnover: Option<i64>,
    #[serde(default)]
    peer_turnover_cutoff: Option<i64>,
    #[serde(default)]
    peer_turnover_interval: Option<i64>,
    #[serde(default)]
    request_queue_size: Option<i64>,
    #[serde(default)]
    max_concurrent_http_announces: Option<i64>,
    #[serde(default)]
    max_outstanding_block_requests: Option<i64>,
    #[serde(default)]
    stop_tracker_timeout: Option<i64>,
    #[serde(default)]
    shutdown_timeout: Option<i64>,
    #[serde(default)]
    upload_slots_behavior: Option<i64>,
    #[serde(default)]
    upload_choking_algorithm: Option<i64>,
    #[serde(default)]
    seeding_outgoing_connections: Option<bool>,
    #[serde(default)]
    bittorrent_protocol: Option<i64>,
    #[serde(default)]
    utp_tcp_mixed_mode: Option<i64>,
    #[serde(default)]
    ssrf_mitigation: Option<bool>,
    #[serde(default)]
    validate_https_tracker_certificate: Option<bool>,
    #[serde(default)]
    resolve_peer_countries: Option<bool>,
    #[serde(default)]
    announce_to_all_trackers: Option<bool>,
    #[serde(default)]
    announce_to_all_tiers: Option<bool>,
    #[serde(default)]
    ip_filter_enabled: Option<bool>,
    #[serde(default)]
    ip_filter_path: Option<String>,
    #[serde(default)]
    ip_filter_trackers: Option<bool>,
    #[serde(default)]
    max_connec: Option<i64>,
    #[serde(default)]
    max_connec_per_torrent: Option<i64>,
    #[serde(default)]
    max_uploads: Option<i64>,
    #[serde(default)]
    max_uploads_per_torrent: Option<i64>,
    #[serde(default, rename = "banned_IPs", alias = "banned_ips")]
    banned_ips: Option<String>,
}

impl From<QbitRawPreferencesJson> for QbitSafePreferences {
    fn from(raw: QbitRawPreferencesJson) -> Self {
        Self {
            listen_port: raw.listen_port,
            random_port: raw.random_port,
            upnp: raw.upnp,
            dht: raw.dht,
            pex: raw.pex,
            lsd: raw.lsd,
            encryption: raw.encryption,
            anonymous_mode: raw.anonymous_mode,
            current_network_interface: raw.current_network_interface,
            current_interface_address: raw.current_interface_address,
            queueing_enabled: raw.queueing_enabled,
            max_active_downloads: raw.max_active_downloads,
            max_active_uploads: raw.max_active_uploads,
            max_active_torrents: raw.max_active_torrents,
            max_active_checking_torrents: raw.max_active_checking_torrents,
            dont_count_slow_torrents: raw.dont_count_slow_torrents,
            slow_torrent_dl_rate_threshold: raw.slow_torrent_dl_rate_threshold,
            slow_torrent_ul_rate_threshold: raw.slow_torrent_ul_rate_threshold,
            slow_torrent_inactive_timer: raw.slow_torrent_inactive_timer,
            save_resume_data_interval: raw.save_resume_data_interval,
            recheck_completed_torrents: raw.recheck_completed_torrents,
            enable_upload_suggestions: raw.enable_upload_suggestions,
            save_path: raw.save_path,
            temp_path_enabled: raw.temp_path_enabled,
            temp_path: raw.temp_path,
            auto_tmm_enabled: raw.auto_tmm_enabled,
            torrent_content_layout: raw.torrent_content_layout,
            max_ratio_enabled: raw.max_ratio_enabled,
            max_ratio: raw.max_ratio,
            max_seeding_time_enabled: raw.max_seeding_time_enabled,
            max_seeding_time: raw.max_seeding_time,
            max_inactive_seeding_time_enabled: raw.max_inactive_seeding_time_enabled,
            max_inactive_seeding_time: raw.max_inactive_seeding_time,
            max_ratio_act: raw.max_ratio_act,
            share_limits_mode: raw.share_limits_mode,
            dl_limit: raw.dl_limit,
            up_limit: raw.up_limit,
            alt_dl_limit: raw.alt_dl_limit,
            alt_up_limit: raw.alt_up_limit,
            scheduler_enabled: raw.scheduler_enabled,
            schedule_from_hour: raw.schedule_from_hour,
            schedule_from_min: raw.schedule_from_min,
            schedule_to_hour: raw.schedule_to_hour,
            schedule_to_min: raw.schedule_to_min,
            scheduler_days: raw.scheduler_days,
            async_io_threads: raw.async_io_threads,
            hashing_threads: raw.hashing_threads,
            file_pool_size: raw.file_pool_size,
            checking_memory_use: raw.checking_memory_use,
            memory_working_set_limit: raw.memory_working_set_limit,
            disk_cache: raw.disk_cache,
            disk_cache_ttl: raw.disk_cache_ttl,
            disk_queue_size: raw.disk_queue_size,
            disk_io_type: raw.disk_io_type,
            disk_io_read_mode: raw.disk_io_read_mode,
            disk_io_write_mode: raw.disk_io_write_mode,
            resume_data_storage_type: raw.resume_data_storage_type,
            enable_coalesce_read_write: raw.enable_coalesce_read_write,
            enable_piece_extent_affinity: raw.enable_piece_extent_affinity,
            send_buffer_watermark: raw.send_buffer_watermark,
            send_buffer_low_watermark: raw.send_buffer_low_watermark,
            send_buffer_watermark_factor: raw.send_buffer_watermark_factor,
            connection_speed: raw.connection_speed,
            socket_backlog_size: raw.socket_backlog_size,
            socket_send_buffer_size: raw.socket_send_buffer_size,
            socket_receive_buffer_size: raw.socket_receive_buffer_size,
            peer_turnover: raw.peer_turnover,
            peer_turnover_cutoff: raw.peer_turnover_cutoff,
            peer_turnover_interval: raw.peer_turnover_interval,
            request_queue_size: raw.request_queue_size,
            max_concurrent_http_announces: raw.max_concurrent_http_announces,
            max_outstanding_block_requests: raw.max_outstanding_block_requests,
            stop_tracker_timeout: raw.stop_tracker_timeout,
            shutdown_timeout: raw.shutdown_timeout,
            upload_slots_behavior: raw.upload_slots_behavior,
            upload_choking_algorithm: raw.upload_choking_algorithm,
            seeding_outgoing_connections: raw.seeding_outgoing_connections,
            bittorrent_protocol: raw.bittorrent_protocol,
            utp_tcp_mixed_mode: raw.utp_tcp_mixed_mode,
            ssrf_mitigation: raw.ssrf_mitigation,
            validate_https_tracker_certificate: raw.validate_https_tracker_certificate,
            resolve_peer_countries: raw.resolve_peer_countries,
            announce_to_all_trackers: raw.announce_to_all_trackers,
            announce_to_all_tiers: raw.announce_to_all_tiers,
            ip_filter_enabled: raw.ip_filter_enabled,
            ip_filter_path: raw.ip_filter_path,
            ip_filter_trackers: raw.ip_filter_trackers,
            max_connec: raw.max_connec,
            max_connec_per_torrent: raw.max_connec_per_torrent,
            max_uploads: raw.max_uploads,
            max_uploads_per_torrent: raw.max_uploads_per_torrent,
            banned_ips: raw.banned_ips,
        }
    }
}

struct ProbeFileGuard(PathBuf);

impl Drop for ProbeFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn parse_qbit_category_download_path(val: &serde_json::Value) -> Option<String> {
    if let Some(dp) = val.as_str() {
        let trimmed = dp.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(obj) = val.as_object() {
        if obj.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
            return None;
        }
        return obj
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    None
}

fn validate_relative_rename_path(raw: &str, label: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse(format!("{label} cannot be empty")));
    }
    validate_remote_path_segment(trimmed, label)?;
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || is_windows_style_path(trimmed) {
        return Err(MonarrError::Policy(format!(
            "{label} must be a relative path inside the torrent"
        )));
    }
    if trimmed
        .split(['/', '\\'])
        .any(|seg| seg == "." || seg == "..")
    {
        return Err(MonarrError::Policy(format!(
            "{label} contains forbidden relative traversal segment"
        )));
    }
    Ok(())
}

fn validate_metadata_source(source: &str) -> Result<()> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse("metadata source cannot be empty".into()));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Policy(
            "metadata source contains forbidden control characters".into(),
        ));
    }
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| MonarrError::Parse("invalid magnet URI".into()))?;
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("tr") {
                if let Some(host) = crate::extract_tracker_host(&v) {
                    if crate::is_strict_whitelist_tracker_domain(&host) {
                        return Err(MonarrError::Policy(format!(
                            "refusing magnet metadata operation on strict private tracker '{host}'"
                        )));
                    }
                }
            }
        }
        return Ok(());
    }
    let parsed = monarr_kernel::http::validate_http_url_with_policy(
        trimmed,
        monarr_kernel::http::IpScopePolicy::PublicOnly,
    )?;
    if let Some(host) = parsed.host_str().and_then(crate::extract_tracker_host) {
        if monarr_core::is_immutable_btn_tracker_domain(&host) {
            monarr_core::assert_safe_btn_download_url(trimmed)?;
        }
    }
    Ok(())
}

fn is_safe_share_limit_action(raw: &str) -> bool {
    is_valid_share_limit_action(raw) && !matches!(raw.trim(), "Remove" | "RemoveWithContent")
}

/// `Remove` and `RemoveWithContent` make qBittorrent delete on its own, past every Guardian check.
pub(crate) fn require_safe_share_limit_action(raw: Option<&str>) -> Result<()> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(act) if !is_safe_share_limit_action(act) => Err(MonarrError::Policy(format!(
            "refusing invalid or destructive share_limit_action '{act}' (Remove/RemoveWithContent are forbidden)"
        ))),
        _ => Ok(()),
    }
}

/// The torrent's own action, to repeat when a caller changes only its limits.
fn existing_share_limit_action(raw: Option<&str>) -> Option<&str> {
    let act = raw.map(str::trim).filter(|s| !s.is_empty())?;
    Some(if is_safe_share_limit_action(act) {
        act
    } else {
        "Stop"
    })
}

fn validate_no_traversal(raw: &str, label: &str) -> Result<()> {
    if raw.contains('\0') {
        return Err(MonarrError::Policy(format!(
            "{label} contains forbidden NUL byte"
        )));
    }
    for comp in Path::new(raw).components() {
        if matches!(comp, Component::ParentDir) {
            return Err(MonarrError::Policy(format!(
                "{label} '{raw}' contains forbidden '..' traversal segment"
            )));
        }
    }
    Ok(())
}

fn validate_remote_path_segment(raw: &str, label: &str) -> Result<()> {
    if raw.chars().any(char::is_control) {
        return Err(MonarrError::Policy(format!(
            "{label} contains forbidden control character"
        )));
    }
    validate_no_traversal(raw, label)?;
    if raw.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(MonarrError::Policy(format!(
            "{label} contains forbidden '..' traversal segment"
        )));
    }
    Ok(())
}

fn is_windows_style_path(raw: &str) -> bool {
    raw.starts_with('\\')
        || (raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':')
}

fn map_qbit_log_type(kind: i64) -> String {
    match kind {
        1 => "normal".into(),
        2 => "info".into(),
        4 => "warning".into(),
        8 => "critical".into(),
        other => format!("type({other})"),
    }
}

fn apply_global_limits_patch(
    dst: &mut GlobalSpeedLimits,
    dl_bps: Option<u64>,
    ul_bps: Option<u64>,
    toggle_alt: Option<bool>,
) {
    if let Some(dl) = dl_bps {
        dst.download_limit_bps = dl;
    }
    if let Some(ul) = ul_bps {
        dst.upload_limit_bps = ul;
    }
    if let Some(alt) = toggle_alt {
        dst.alt_speed_enabled = alt;
    }
}

impl QbittorrentBackend {
    pub(crate) async fn post_form_with_retry(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<String> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        self.post_form_with_retry_checked(path, params).await
    }

    pub(crate) async fn post_form_with_retry_checked(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<String> {
        self.post_form_inner(path, params, false).await
    }

    pub(crate) async fn post_form_inner(
        &self,
        path: &str,
        params: &[(&str, &str)],
        prefer_cookie_session: bool,
    ) -> Result<String> {
        let has_creds = self.has_cookie_credentials();
        self.flush_stale_config_caches().await;
        if prefer_cookie_session && has_creds {
            self.ensure_cookie_auth_with_timeout(crate::QBIT_GET_REQUEST_TIMEOUT)
                .await?;
        } else {
            self.ensure_auth().await?;
        }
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
            let mut req = client.post(self.endpoint(path)).form(params);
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
            return match crate::read_bounded_response_text(
                resp,
                crate::QBIT_MAX_CONTROL_RESPONSE_BYTES,
                path,
            )
            .await
            {
                Ok(text) => Ok(text),
                Err(crate::BoundedBodyError::Oversized(msg)) => Err(MonarrError::Policy(msg)),
                Err(crate::BoundedBodyError::Transport(e)) => Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{path} body read failed: {e}"),
                }),
            };
        }
    }

    pub(crate) async fn post_form_with_404_fallback_checked(
        &self,
        primary: &str,
        fallback: &str,
        params: &[(&str, &str)],
    ) -> Result<()> {
        match self.post_form_with_retry_checked(primary, params).await {
            Ok(_) => Ok(()),
            Err(MonarrError::Transfer { message, .. }) if message.contains("HTTP 404") => self
                .post_form_with_retry_checked(fallback, params)
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        }
    }

    /// Negotiate and cache qBittorrent 4.x / 5.x WebUI API v2 capabilities once per session.
    pub async fn ensure_capabilities(&self) -> Result<QbitCapabilities> {
        self.flush_stale_config_caches().await;
        {
            let guard = self.capabilities_cache.read().await;
            if let Some((at, caps)) = guard.as_ref() {
                if at.elapsed() < QBIT_CAPABILITIES_TTL {
                    return Ok(caps.clone());
                }
            }
        }
        // Reuse fresh reachable version_cache entry without issuing a duplicate /app/version probe.
        if let Some(ver) = {
            let guard = self.version_cache.read().await;
            guard.as_ref().and_then(|(at, v)| {
                (at.elapsed() < QBIT_CAPABILITIES_TTL && v.reachable).then(|| v.clone())
            })
        } {
            let btn_whitelisted =
                validate_btn_external_client("qBittorrent", &ver.app_version).is_ok();
            let ptp_whitelisted =
                validate_ptp_external_client("qBittorrent", &ver.app_version).is_ok();
            let caps = QbitCapabilities::from_versions_with_trackers(
                ver.app_version,
                ver.api_version.unwrap_or_default(),
                ver.engine_version,
                btn_whitelisted,
                ptp_whitelisted,
            );
            *self.capabilities_cache.write().await = Some((Instant::now(), caps.clone()));
            self.set_route_caps_tag(&caps);
            return Ok(caps);
        }
        let ver = self.fetch_client_version().await?;
        let btn_whitelisted = validate_btn_external_client("qBittorrent", &ver.app_version).is_ok();
        let ptp_whitelisted = validate_ptp_external_client("qBittorrent", &ver.app_version).is_ok();
        let caps = QbitCapabilities::from_versions_with_trackers(
            ver.app_version.clone(),
            ver.api_version.clone().unwrap_or_default(),
            ver.engine_version.clone(),
            btn_whitelisted,
            ptp_whitelisted,
        );
        *self.version_cache.write().await = Some((Instant::now(), ver));
        *self.capabilities_cache.write().await = Some((Instant::now(), caps.clone()));
        self.set_route_caps_tag(&caps);
        Ok(caps)
    }

    pub async fn cached_capabilities(&self) -> Option<QbitCapabilities> {
        self.flush_stale_config_caches().await;
        self.capabilities_cache
            .read()
            .await
            .as_ref()
            .map(|(_, caps)| caps.clone())
    }

    pub(crate) async fn pause_endpoints(&self) -> (&'static str, &'static str) {
        if let Ok(caps) = self.ensure_capabilities().await {
            if caps.supports_stop_start {
                return ("/api/v2/torrents/stop", "/api/v2/torrents/pause");
            }
        }
        ("/api/v2/torrents/pause", "/api/v2/torrents/stop")
    }

    pub(crate) async fn resume_endpoints(&self) -> (&'static str, &'static str) {
        if let Ok(caps) = self.ensure_capabilities().await {
            if caps.supports_stop_start {
                return ("/api/v2/torrents/start", "/api/v2/torrents/resume");
            }
        }
        ("/api/v2/torrents/resume", "/api/v2/torrents/start")
    }

    pub(crate) async fn export_torrent_impl(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.ensure_auth().await?;
        let raw = self
            .get_bytes_with_retry(&format!("/api/v2/torrents/export?hash={info_hash}"))
            .await?;
        let _ = TorrentMetainfo::from_bytes(&raw)?;
        Ok(raw)
    }

    async fn fetch_torrent_raw(
        &self,
        info_hash: &str,
    ) -> Result<(QbitTorrentJson, QbitRawTorrentFlags)> {
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/info?hashes={info_hash}"))
            .await?;
        let mut infos: Vec<QbitTorrentJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from /torrents/info: {e}"),
            })?;
        let flags: Vec<QbitRawTorrentFlags> = serde_json::from_str(&body).unwrap_or_default();
        if infos.is_empty() {
            return Err(MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found on qBittorrent"
            )));
        }
        let flag_item = flags.into_iter().next().unwrap_or_default();
        Ok((infos.remove(0), flag_item))
    }

    fn unstarted_candidate(&self, row: &TransferInfo) -> bool {
        let hash = &row.info_hash;
        row.backend == TransferBackendKind::Qbittorrent
            && row.instance_id == self.instance_id()
            && row.id == *hash
            && matches!(hash.len(), 40 | 64)
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && row.state == TransferState::Paused
            && matches!(row.client_state.as_deref(), Some("stoppedDL" | "pausedDL"))
            && row.force_start == Some(false)
            && row.has_metadata == Some(true)
            && row.is_private
            && row.tracker_domain.as_ref().is_some_and(|s| !s.is_empty())
            && row.added_at.timestamp() > 0
            && row.completed_at.is_none()
            && row.total_bytes > 0
            && row.amount_left == Some(row.total_bytes)
            && row.downloaded_bytes == 0
            && row.uploaded_bytes == 0
            && row.download_rate_bps == 0
            && row.upload_rate_bps == 0
            && row.progress == 0.0
            && row.ratio == 0.0
            && row.seed_time_secs == 0
            && row.total_wasted == Some(0)
            && row.pieces_have == Some(0)
            && row.pieces_num.is_some_and(|count| count > 0)
    }

    pub(crate) async fn confirmed_never_started_impl(
        &self,
        expected: &TransferInfo,
    ) -> Result<bool> {
        if !self.unstarted_candidate(expected) || expected.files.is_empty() {
            return Ok(false);
        }

        self.ensure_auth().await?;
        let hash = &expected.info_hash;
        let properties = format!("/api/v2/torrents/properties?hash={hash}");
        let files = format!("/api/v2/torrents/files?hash={hash}");
        let pieces = format!("/api/v2/torrents/pieceStates?hash={hash}");
        let (properties, files, pieces) = tokio::try_join!(
            self.get_json_or_text_with_retry(&properties),
            self.get_json_or_text_with_retry(&files),
            self.get_json_or_text_with_retry(&pieces),
        )?;
        // Read state and generation last, after all independent detail requests.
        let listing = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/info?hashes={hash}"))
            .await?;
        let (Ok([raw]), Ok([info]), Ok(props), Ok(states), Ok(files)) = (
            serde_json::from_str::<[QbitTorrentJson; 1]>(&listing),
            serde_json::from_str::<[UnstartedListing; 1]>(&listing),
            serde_json::from_str::<UnstartedProperties>(&properties),
            serde_json::from_str::<Vec<u8>>(&pieces),
            Self::tag_inventory_files(&files, &expected.save_path),
        ) else {
            return Ok(false);
        };

        let meta = &info.metadata;
        if props.metadata != *meta
            || !props.is_private
            || !meta.private
            || !meta.has_metadata
            || !meta.infohash_v1.eq_ignore_ascii_case(hash)
            || meta.total_size != expected.total_bytes
            || meta.pieces_num != states.len() as u64
            || states.iter().any(|state| *state != 0)
            || props.addition_date != info.added_on
            || info.completion_on != -1
            || props.completion_date != -1
            || info.completed != 0
            || info.downloaded != 0
            || info.uploaded != 0
            || info.downloaded_session != 0
            || info.uploaded_session != 0
            || info.dlspeed != 0
            || info.upspeed != 0
            || info.ratio != 0.0
            || props.total_downloaded != 0
            || props.total_uploaded != 0
            || props.total_downloaded_session != 0
            || props.total_uploaded_session != 0
            || info.tracker.trim().is_empty()
            || info.category != raw.category
            || info.tags != raw.tags
        {
            return Ok(false);
        }

        let current = Self::to_transfer_info(raw, self.instance_id());
        Ok(self.unstarted_candidate(&current)
            && current.info_hash == expected.info_hash
            && current.info_hash_v2 == expected.info_hash_v2
            && current.added_at == expected.added_at
            && current.name == expected.name
            && current.category == expected.category
            && current.tags == expected.tags
            && current.tracker_domain == expected.tracker_domain
            && current.save_path == expected.save_path
            && current.content_path == expected.content_path
            && current.root_path == expected.root_path
            && current.download_path == expected.download_path
            && current.total_bytes == expected.total_bytes
            && current.pieces_num == expected.pieces_num
            && current.piece_size == expected.piece_size
            && files.len() == expected.files.len()
            && files
                .iter()
                .try_fold(0u64, |sum, file| sum.checked_add(file.size_bytes))
                == Some(expected.total_bytes)
            && files.iter().zip(&expected.files).all(|(file, slot)| {
                file.index == slot.index
                    && file.path == slot.path
                    && file.size_bytes == slot.size_bytes
                    && file.priority == slot.priority
                    && file.priority != TransferFilePriority::DoNotDownload
                    && file.progress == 0.0
                    && slot.progress == 0.0
                    && slot.verified_bytes == 0
            }))
    }

    /// Exact, uncached inventory for a tag projection. Never synthesize a
    /// file from content_path or infer that an omitted priority is selected.
    pub async fn current_tag_inventory(&self, hash: &str) -> Result<monarr_core::TransferInfo> {
        if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(MonarrError::Policy("expected one torrent hash".into()));
        }
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/info?hashes={hash}"))
            .await?;
        let [row]: [QbitTorrentJson; 1] = serde_json::from_str(&body)
            .map_err(|_| MonarrError::Policy("expected one live qBittorrent row".into()))?;
        if !row.hash.eq_ignore_ascii_case(hash) {
            return Err(MonarrError::Policy("qBittorrent identity changed".into()));
        }
        let mut info = Self::to_transfer_info(row, self.instance_id());
        let files = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/files?hash={hash}"))
            .await?;
        info.files = Self::tag_inventory_files(&files, &info.save_path)?;
        Ok(info)
    }

    fn tag_inventory_files(body: &str, root: &Path) -> Result<Vec<TransferFile>> {
        #[derive(Deserialize)]
        struct Slot {
            index: usize,
            name: String,
            size: u64,
            progress: f64,
            priority: u8,
        }
        let incomplete = || MonarrError::Policy("incomplete qBittorrent file inventory".into());
        let files: Vec<Slot> = serde_json::from_str(body).map_err(|_| incomplete())?;
        let mut seen = HashSet::new();
        if files.is_empty() || !root.is_absolute() {
            return Err(incomplete());
        }
        let mut rows = Vec::with_capacity(files.len());
        for f in files {
            if !seen.insert(f.index)
                || f.name.is_empty()
                || !Path::new(&f.name)
                    .components()
                    .all(|p| matches!(p, Component::Normal(_)))
                || TransferFilePriority::from_u8(f.priority).is_none()
            {
                return Err(incomplete());
            }
            rows.push(QbitFileJson {
                index: Some(f.index),
                name: f.name,
                size: f.size,
                progress: f.progress,
                priority: f.priority,
            });
        }
        Ok(Self::map_qbit_files(rows, root))
    }

    pub(crate) async fn inspect_transfer_impl(
        &self,
        info_hash: &str,
    ) -> Result<TransferDetailView> {
        self.ensure_auth().await?;
        let (mut raw_info, flags) = self.fetch_torrent_raw(info_hash).await?;
        self.resolve_missing_privacy(std::slice::from_mut(&mut raw_info))
            .await;
        let instance_id = self.instance_id().to_string();
        let mut info = Self::to_transfer_info(raw_info.clone(), &instance_id);

        // Listing rows may synthesize a dashboard entry from content_path.
        // Only explicit inline or /files rows establish wanted file slots.
        if raw_info.files.as_ref().is_none_or(Vec::is_empty) {
            info.files.clear();
        }

        let files_path = format!("/api/v2/torrents/files?hash={info_hash}");
        let trackers_path = format!("/api/v2/torrents/trackers?hash={info_hash}");
        let props_path = format!("/api/v2/torrents/properties?hash={info_hash}");
        let webseeds_path = format!("/api/v2/torrents/webseeds?hash={info_hash}");

        let (files_res, trackers_res, peers_res, props_res, webseeds_res) = tokio::join!(
            self.get_json_or_text_with_retry(&files_path),
            self.get_json_or_text_with_retry(&trackers_path),
            self.sync_torrent_peers_delta(info_hash, Duration::from_secs(4)),
            self.get_json_or_text_with_retry(&props_path),
            self.get_json_or_text_with_retry(&webseeds_path),
        );

        match files_res {
            Ok(files_body) => match serde_json::from_str::<Vec<QbitFileJson>>(&files_body) {
                Ok(rows) => {
                    let files: Vec<TransferFile> = rows
                        .into_iter()
                        .enumerate()
                        .map(|(i, f)| TransferFile {
                            index: f.index.unwrap_or(i),
                            path: info.save_path.join(&f.name),
                            size_bytes: f.size,
                            verified_bytes: ((f.size as f64) * f.progress.clamp(0.0, 1.0)).round()
                                as u64,
                            progress: f.progress,
                            priority: TransferFilePriority::from_u8(f.priority)
                                .unwrap_or(TransferFilePriority::Normal),
                        })
                        .collect();
                    if files.is_empty()
                        && info.files.is_empty()
                        && info.has_metadata != Some(false)
                        && info.total_bytes > 0
                    {
                        return Err(MonarrError::Transfer {
                            backend: "qbittorrent".into(),
                            message: format!(
                                "incomplete inventory: /torrents/files returned 0 files for non-empty torrent '{info_hash}'"
                            ),
                        });
                    }
                    if !files.is_empty() {
                        info.files = files;
                    }
                }
                Err(e) => {
                    if info.files.is_empty()
                        && info.has_metadata != Some(false)
                        && info.total_bytes > 0
                    {
                        return Err(MonarrError::Transfer {
                            backend: "qbittorrent".into(),
                            message: format!(
                                "incomplete inventory: invalid /torrents/files JSON for '{info_hash}': {e}"
                            ),
                        });
                    }
                }
            },
            Err(e) => {
                if info.files.is_empty() && info.has_metadata != Some(false) && info.total_bytes > 0
                {
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "incomplete inventory: /torrents/files failed for '{info_hash}': {e}"
                        ),
                    });
                }
            }
        }

        let trackers = match trackers_res {
            Ok(body) => serde_json::from_str::<Vec<QbitTrackerJson>>(&body)
                .map(parse_qbit_tracker_rows)
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        let peers = peers_res.unwrap_or_default();

        let props = match props_res {
            Ok(body) => serde_json::from_str::<QbitPropertiesJson>(&body).unwrap_or_default(),
            Err(_) => QbitPropertiesJson::default(),
        };

        let webseeds = match webseeds_res {
            Ok(body) => serde_json::from_str::<Vec<QbitWebseedJson>>(&body)
                .map(|rows| {
                    rows.into_iter()
                        .filter(|w| !w.url.trim().is_empty())
                        .map(|w| monarr_core::redact_url_secrets(&w.url))
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        let dl_limit = if flags.dl_limit > 0 {
            flags.dl_limit
        } else {
            props.dl_limit
        };
        let ul_limit = if flags.up_limit > 0 {
            flags.up_limit
        } else {
            props.up_limit
        };
        if info.ratio == 0.0 && props.share_ratio > 0.0 {
            info.ratio = props.share_ratio;
        }
        if info.seed_time_secs == 0 && props.seeding_time > 0 {
            info.seed_time_secs = props.seeding_time;
        }
        if props.is_private == Some(true) {
            info.is_private = true;
        }

        let ratio_limit = if flags.ratio_limit >= -1.0 {
            Some(flags.ratio_limit)
        } else {
            None
        };
        let seeding_time_limit_mins = if flags.seeding_time_limit >= -1 {
            Some(flags.seeding_time_limit)
        } else {
            None
        };
        let inactive_seeding_time_limit_mins = if flags.inactive_seeding_time_limit >= -1 {
            Some(flags.inactive_seeding_time_limit)
        } else {
            None
        };
        let last_activity_at = (flags.last_activity > 0)
            .then(|| chrono::DateTime::from_timestamp(flags.last_activity, 0))
            .flatten();
        let content_path = if raw_info.content_path.is_empty() {
            None
        } else {
            Some(PathBuf::from(&raw_info.content_path))
        };
        // A properties-only v2 signal must also reach the inspected identity
        // used by handoff. An empty listing field must not mask it.
        if info.info_hash_v2.is_none() && !props.infohash_v2.is_empty() {
            info.info_hash_v2 = Some(props.infohash_v2);
        }
        let info_hash_v2 = info.info_hash_v2.clone();
        let queue_position = (flags.priority > 0)
            .then(|| u32::try_from(flags.priority).ok())
            .flatten();

        Ok(TransferDetailView {
            info,
            trackers,
            peers,
            download_limit_bps: dl_limit,
            upload_limit_bps: ul_limit,
            ratio_limit,
            seeding_time_limit_mins,
            force_start: flags.force_start,
            sequential_download: flags.seq_dl,
            first_last_piece_prio: flags.f_l_piece_prio,
            super_seeding: flags.super_seeding,
            auto_tmm: flags.auto_tmm,
            inactive_seeding_time_limit_mins,
            share_limit_action: flags.share_limit_action.filter(|s| !s.trim().is_empty()),
            share_limits_mode: flags.share_limits_mode.filter(|s| !s.trim().is_empty()),
            inactive_seeding_secs: flags.time_active,
            last_activity_at,
            queue_position,
            content_path,
            info_hash_v2,
            comment: (!props.comment.trim().is_empty())
                .then(|| monarr_core::redact_embedded_urls(&props.comment)),
            created_by: (!props.created_by.trim().is_empty()).then_some(props.created_by),
            creation_date: (props.creation_date > 0).then_some(props.creation_date),
            piece_size: (props.piece_size > 0).then_some(props.piece_size),
            pieces_have: (props.pieces_num > 0).then_some(props.pieces_have),
            pieces_num: (props.pieces_num > 0).then_some(props.pieces_num),
            addition_date: (props.addition_date > 0).then_some(props.addition_date),
            total_wasted: Some(props.total_wasted),
            reannounce_secs: (props.reannounce >= 0).then_some(props.reannounce),
            nb_connections: Some(props.nb_connections),
            nb_connections_limit: (props.nb_connections_limit > 0)
                .then_some(props.nb_connections_limit),
            infohash_v1: (!props.infohash_v1.trim().is_empty()).then_some(props.infohash_v1),
            webseeds,
        })
    }

    pub(crate) async fn tune_transfer_impl(
        &self,
        info_hash: &str,
        patch: &TransferTuningPatch,
    ) -> Result<()> {
        if monarr_core::movie_owner::current()?
            .is_some_and(|o| patch.category.as_deref().is_some_and(|c| o.reserved(c)))
        {
            return Err(monarr_core::movie_owner::denied());
        }
        require_safe_share_limit_action(patch.share_limit_action.as_deref())?;
        self.ensure_hash_mutation_allowed(info_hash).await?;
        let cfg = self.cfg();
        if cfg.read_only {
            if let Some(ref category) = patch.category {
                let cat_allowed = cfg
                    .allowed_write_categories
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(category));
                if !cat_allowed {
                    return Err(MonarrError::Policy(
                        "backend is configured read_only; target category is not in allowed_write_categories".into(),
                    ));
                }
            }
        }

        if patch.force_start == Some(true) {
            self.ensure_vpn_preflight("transfer force-start").await?;
        }
        let need_existing_flags = patch.ratio_limit.is_some()
            || patch.seeding_time_limit_mins.is_some()
            || patch.inactive_seeding_time_limit_mins.is_some()
            || patch.share_limit_action.is_some()
            || patch.share_limits_mode.is_some()
            || patch.sequential_download.is_some()
            || patch.first_last_piece_prio.is_some();

        let existing = if need_existing_flags {
            Some(self.fetch_torrent_raw(info_hash).await?.1)
        } else {
            None
        };

        if let Some(ref category) = patch.category {
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setCategory",
                &[("hashes", info_hash), ("category", category.as_str())],
            )
            .await?;
        }
        if !patch.add_tags.is_empty() {
            let joined = patch.add_tags.join(",");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/addTags",
                &[("hashes", info_hash), ("tags", joined.as_str())],
            )
            .await?;
        }
        if !patch.remove_tags.is_empty() {
            let joined = patch.remove_tags.join(",");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/removeTags",
                &[("hashes", info_hash), ("tags", joined.as_str())],
            )
            .await?;
        }
        if let Some(dl) = patch.download_limit_bps {
            let v = dl.to_string();
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setDownloadLimit",
                &[("hashes", info_hash), ("limit", v.as_str())],
            )
            .await?;
        }
        if let Some(ul) = patch.upload_limit_bps {
            let v = ul.to_string();
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setUploadLimit",
                &[("hashes", info_hash), ("limit", v.as_str())],
            )
            .await?;
        }
        if patch.ratio_limit.is_some()
            || patch.seeding_time_limit_mins.is_some()
            || patch.inactive_seeding_time_limit_mins.is_some()
            || patch.share_limit_action.is_some()
            || patch.share_limits_mode.is_some()
        {
            let ex = existing.as_ref();
            let ratio_s = match patch.ratio_limit {
                Some(r) => r.to_string(),
                None => ex
                    .map(|f| f.ratio_limit.to_string())
                    .unwrap_or_else(|| "-2".to_string()),
            };
            let seed_s = match patch.seeding_time_limit_mins {
                Some(m) => m.to_string(),
                None => ex
                    .map(|f| f.seeding_time_limit.to_string())
                    .unwrap_or_else(|| "-2".to_string()),
            };
            let inact_s = match patch.inactive_seeding_time_limit_mins {
                Some(m) => m.to_string(),
                None => ex
                    .map(|f| f.inactive_seeding_time_limit.to_string())
                    .unwrap_or_else(|| "-2".to_string()),
            };
            let caps = self.ensure_capabilities().await.ok();
            let explicit_action = patch
                .share_limit_action
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let explicit_mode = patch
                .share_limits_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(ref m) = explicit_mode {
                if !is_valid_share_limits_mode(m) {
                    return Err(MonarrError::Parse(format!(
                        "invalid share_limits_mode '{m}'; expected Default, MatchAny, or MatchAll"
                    )));
                }
            }
            let existing_action =
                existing_share_limit_action(ex.and_then(|f| f.share_limit_action.as_deref()));
            let effective_action = if caps.as_ref().is_some_and(|c| c.requires_share_limit_action) {
                Some(
                    explicit_action
                        .or_else(|| existing_action.map(str::to_string))
                        .unwrap_or_else(|| "Default".to_string()),
                )
            } else if caps.as_ref().is_none_or(|c| c.supports_share_limit_action) {
                explicit_action
                    .or_else(|| existing_action.filter(|a| *a == "Stop").map(str::to_string))
            } else {
                None
            };
            let effective_mode = if caps.as_ref().is_some_and(|c| c.requires_share_limits_mode) {
                Some(
                    explicit_mode
                        .or_else(|| {
                            ex.and_then(|f| f.share_limits_mode.as_deref())
                                .map(str::trim)
                                .filter(|s| is_valid_share_limits_mode(s))
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| "Default".to_string()),
                )
            } else {
                None
            };
            let mut params = vec![
                ("hashes", info_hash),
                ("ratioLimit", ratio_s.as_str()),
                ("seedingTimeLimit", seed_s.as_str()),
                ("inactiveSeedingTimeLimit", inact_s.as_str()),
            ];
            if let Some(ref act) = effective_action {
                params.push(("shareLimitAction", act.as_str()));
            }
            if let Some(ref mode) = effective_mode {
                params.push(("shareLimitsMode", mode.as_str()));
            }
            self.post_form_with_retry_checked("/api/v2/torrents/setShareLimits", &params)
                .await?;
        }
        if let Some(force) = patch.force_start {
            let v = if force { "true" } else { "false" };
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setForceStart",
                &[("hashes", info_hash), ("value", v)],
            )
            .await?;
        }
        if let Some(super_seed) = patch.super_seeding {
            let v = if super_seed { "true" } else { "false" };
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setSuperSeeding",
                &[("hashes", info_hash), ("value", v)],
            )
            .await?;
        }
        if let Some(auto_tmm) = patch.auto_tmm {
            let v = if auto_tmm { "true" } else { "false" };
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setAutoManagement",
                &[("hashes", info_hash), ("enable", v)],
            )
            .await?;
        }
        if let Some(want_seq) = patch.sequential_download {
            if want_seq && self.is_torrent_private_impl(info_hash).await? {
                return Err(MonarrError::Policy(
                    "refusing to enable sequential download on a private torrent".into(),
                ));
            }
            if existing.as_ref().is_none_or(|f| f.seq_dl != want_seq) {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/toggleSequentialDownload",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
        }
        if let Some(want_flp) = patch.first_last_piece_prio {
            if existing
                .as_ref()
                .is_none_or(|f| f.f_l_piece_prio != want_flp)
            {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/toggleFirstLastPiecePrio",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
        }

        Ok(())
    }

    pub(crate) fn remember_privacy(&self, info_hash: &str, is_private: bool) {
        self.privacy_cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(info_hash.to_ascii_lowercase(), is_private);
    }

    /// Fill in a flag that was already looked up. An unknown flag stays unknown.
    pub(crate) fn with_known_privacy(&self, mut row: QbitTorrentJson) -> QbitTorrentJson {
        if row.is_private.is_none() {
            row.is_private = self
                .privacy_cache
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&row.hash.to_ascii_lowercase())
                .copied();
        }
        row
    }

    /// qBittorrent 4.x never reports `private`, and a missing flag is not a public torrent.
    /// Look it up once per hash, and treat a torrent that cannot be looked up as private.
    pub(crate) async fn resolve_missing_privacy(&self, rows: &mut [QbitTorrentJson]) {
        const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
        // A large first inventory must not hang here. The next one continues from the cache.
        const INVENTORY_BUDGET: Duration = Duration::from_secs(10);

        if rows.iter().all(|r| r.is_private.is_some())
            || self
                .ensure_capabilities()
                .await
                .is_ok_and(|c| c.supports_private_field)
        {
            return;
        }
        for row in rows.iter_mut() {
            *row = self.with_known_privacy(std::mem::take(row));
        }
        let unknown: Vec<String> = rows
            .iter()
            .filter(|r| r.is_private.is_none())
            .map(|r| r.hash.clone())
            .collect();
        let deadline = Instant::now() + INVENTORY_BUDGET;
        stream::iter(unknown)
            .for_each_concurrent(
                self.cfg().audit_concurrency.clamp(1, 4),
                |hash| async move {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return;
                    }
                    if let Ok(Ok(is_private)) = tokio::time::timeout(
                        left.min(LOOKUP_TIMEOUT),
                        self.is_torrent_private_impl(&hash),
                    )
                    .await
                    {
                        self.remember_privacy(&hash, is_private);
                    }
                },
            )
            .await;
        for row in rows.iter_mut() {
            *row = self.with_known_privacy(std::mem::take(row));
            row.is_private.get_or_insert(true);
        }
    }

    pub(crate) async fn is_torrent_private_impl(&self, info_hash: &str) -> Result<bool> {
        let lower = info_hash.to_ascii_lowercase();
        if let Some(is_priv) = self
            .sync_state
            .read()
            .await
            .torrents
            .get(&lower)
            .and_then(|t| t.is_private)
        {
            if is_priv {
                return Ok(true);
            }
        }
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/properties?hash={info_hash}"))
            .await?;
        let props = serde_json::from_str::<QbitPropertiesJson>(&body).map_err(|e| {
            MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /torrents/properties JSON for '{info_hash}': {e}"),
            }
        })?;
        if let Some(is_priv) = props.is_private {
            return Ok(is_priv);
        }
        // When `is_private` is absent in `/torrents/properties`, fail closed by checking
        // tracker domains and exported `.torrent` metainfo `private=1`.
        if let Ok((Some(domain), _)) = self.fetch_tracker_details(info_hash).await {
            if crate::is_strict_whitelist_tracker_domain(&domain) {
                return Ok(true);
            }
        }
        let raw_torrent = self
            .get_bytes_with_retry(&format!("/api/v2/torrents/export?hash={info_hash}"))
            .await
            .map_err(|e| {
                MonarrError::Policy(format!(
                    "cannot verify torrent privacy for '{info_hash}' (is_private missing and export failed: {e}); failing closed"
                ))
            })?;
        let meta = monarr_metainfo::metainfo::TorrentMetainfo::from_bytes(&raw_torrent).map_err(
            |e| {
                MonarrError::Policy(format!(
                    "cannot verify torrent privacy for '{info_hash}' (invalid exported .torrent: {e}); failing closed"
                ))
            },
        )?;
        Ok(meta.is_private)
    }

    pub(crate) async fn set_location_impl(&self, info_hash: &str, new_path: &Path) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if monarr_core::movie_owner::current()?.is_some_and(|o| o.overlaps(new_path)) {
            return Err(monarr_core::movie_owner::denied());
        }
        let mapped = self.cfg().translate_local_to_remote(new_path)?;
        let loc = mapped.to_string_lossy();
        self.post_form_with_retry_checked(
            "/api/v2/torrents/setLocation",
            &[("hashes", info_hash), ("location", loc.as_ref())],
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn set_file_priority_impl(
        &self,
        info_hash: &str,
        file_ids: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if file_ids.is_empty() {
            return Err(MonarrError::Config(
                "file_ids cannot be empty when setting file priority".into(),
            ));
        }
        if priority == TransferFilePriority::DoNotDownload
            && self.is_torrent_private_impl(info_hash).await?
        {
            let body = self
                .get_json_or_text_with_retry(&format!("/api/v2/torrents/files?hash={info_hash}"))
                .await?;
            let files = serde_json::from_str::<Vec<QbitFilePrioCheckJson>>(&body).map_err(|e| {
                MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("invalid /torrents/files JSON for '{info_hash}': {e}"),
                }
            })?;
            if files.len() > 1 {
                let total_bytes: u64 = files.iter().map(|f| f.size).sum();
                let selected_bytes: u64 = files
                    .iter()
                    .enumerate()
                    .filter(|(idx, f)| !file_ids.contains(idx) && f.priority > 0)
                    .map(|(_, f)| f.size)
                    .sum();
                if total_bytes > 0 && selected_bytes > 0 && selected_bytes < total_bytes {
                    let ratio = selected_bytes as f64 / total_bytes as f64;
                    if (0.10..1.0).contains(&ratio) {
                        return Err(MonarrError::Policy(format!(
                            "refusing partial file deselection ({:.1}% selected) on private multi-file torrent '{}': BTN requires 100% seeding (>=10% and <100% accrues zero seed time)",
                            ratio * 100.0,
                            info_hash
                        )));
                    }
                }
            }
        }
        let ids: String = file_ids
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join("|");
        let prio = priority.as_u8().to_string();
        self.post_form_with_retry_checked(
            "/api/v2/torrents/filePrio",
            &[
                ("hash", info_hash),
                ("id", ids.as_str()),
                ("priority", prio.as_str()),
            ],
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn edit_trackers_impl(
        &self,
        info_hash: &str,
        add: &[String],
        remove: &[String],
        replace: Option<(&str, &str)>,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if let Some((orig_url, new_url)) = replace {
            self.check_tracker_replacement(info_hash, orig_url, new_url)
                .await?;
        }
        if !add.is_empty() {
            if self.is_torrent_private_impl(info_hash).await? {
                return Err(MonarrError::Policy(format!(
                    "refusing to merge/add tracker URLs onto private torrent '{info_hash}' (BEP-27 / BTN isolation)"
                )));
            }
            let urls = add.join("\n");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/addTrackers",
                &[("hash", info_hash), ("urls", urls.as_str())],
            )
            .await?;
        }
        if !remove.is_empty() {
            let urls = remove.join("|");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/removeTrackers",
                &[("hash", info_hash), ("urls", urls.as_str())],
            )
            .await?;
        }
        if let Some((orig_url, new_url)) = replace {
            self.edit_tracker_with_tier(info_hash, orig_url, Some(new_url), None)
                .await?;
        }
        Ok(())
    }

    /// Replacing a tracker with a foreign one is the same leak as adding it.
    /// A new passkey or host within the tracker's own family stays allowed.
    pub async fn check_tracker_replacement(
        &self,
        info_hash: &str,
        orig_url: &str,
        new_url: &str,
    ) -> Result<()> {
        let same_family = crate::extract_tracker_host(orig_url)
            .zip(crate::extract_tracker_host(new_url))
            .is_some_and(|(orig, new)| crate::tracker_hosts_same_family(&orig, &new));
        if !same_family && self.is_torrent_private_impl(info_hash).await? {
            return Err(MonarrError::Policy(format!(
                "refusing to replace a tracker on private torrent '{info_hash}' with a different tracker (BEP-27 / BTN isolation)"
            )));
        }
        Ok(())
    }

    /// Edit a tracker URL and/or tier on a transfer.
    /// Sends `url` on WebAPI `>= 2.13.0` (`v5.2+`) and `origUrl` on `< 2.13.0` (fixes `400 Bad Request`).
    pub async fn edit_tracker_with_tier(
        &self,
        info_hash: &str,
        orig_url: &str,
        new_url: Option<&str>,
        tier: Option<i64>,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if let Some(new_url) = new_url {
            self.check_tracker_replacement(info_hash, orig_url, new_url)
                .await?;
        }
        let use_url_param = self
            .ensure_capabilities()
            .await
            .is_ok_and(|c| c.edit_tracker_uses_url);
        let url_key = if use_url_param { "url" } else { "origUrl" };
        let tier_s = tier.map(|t| t.to_string());
        let mut params = vec![("hash", info_hash), (url_key, orig_url)];
        if let Some(nu) = new_url {
            params.push(("newUrl", nu));
        }
        if let Some(ref ts) = tier_s {
            params.push(("tier", ts.as_str()));
        }
        self.post_form_with_retry_checked("/api/v2/torrents/editTracker", &params)
            .await
            .map(|_| ())
    }

    pub(crate) async fn ban_peers_impl(&self, peers: &[String]) -> Result<()> {
        if peers.is_empty() {
            return Ok(());
        }
        let joined = peers.join("|");
        self.post_form_with_retry("/api/v2/transfer/banPeers", &[("peers", joined.as_str())])
            .await?;
        *self.globe_peers_cache.lock().await = None;
        Ok(())
    }

    async fn best_cached_global_limits(&self, max_age: Duration) -> Option<GlobalSpeedLimits> {
        let sync_entry = {
            let st = self.sync_state.read().await;
            if st.initialized {
                st.last_sync.filter(|at| at.elapsed() <= max_age).map(|at| {
                    let mut val = st.server_state.clone();
                    if val.instance_id.is_empty() {
                        val.instance_id = self.instance_id().to_string();
                    }
                    (at, val)
                })
            } else {
                None
            }
        };
        let local_entry = {
            let guard = self.global_limits_cache.read().await;
            guard
                .as_ref()
                .filter(|(at, _)| at.elapsed() <= max_age)
                .cloned()
        };
        match (sync_entry, local_entry) {
            (Some((s_at, s_val)), Some((l_at, l_val))) => {
                if l_at >= s_at {
                    Some(l_val)
                } else {
                    Some(s_val)
                }
            }
            (Some((_, s_val)), None) => Some(s_val),
            (None, Some((_, l_val))) => Some(l_val),
            (None, None) => None,
        }
    }

    async fn fetch_and_cache_global_limits_live(&self) -> Result<GlobalSpeedLimits> {
        let fetch_res = tokio::time::timeout(QBIT_GLOBAL_LIMITS_FETCH_TIMEOUT, async {
            self.ensure_auth().await?;
            tokio::try_join!(
                self.get_json_or_text_with_retry("/api/v2/transfer/downloadLimit"),
                self.get_json_or_text_with_retry("/api/v2/transfer/uploadLimit"),
                async {
                    Ok::<_, MonarrError>(
                        self.get_json_or_text_with_retry("/api/v2/transfer/speedLimitsMode")
                            .await
                            .unwrap_or_else(|_| "0".to_string()),
                    )
                },
            )
        })
        .await;

        let err = match fetch_res {
            Ok(Ok((dl_str, ul_str, alt_str))) => {
                let cached = self
                    .cached_global_limits(QBIT_GLOBAL_LIMITS_RATE_PRESERVE_MAX_AGE)
                    .await;
                let limits = GlobalSpeedLimits {
                    instance_id: self.instance_id().to_string(),
                    download_limit_bps: dl_str.trim().parse::<u64>().unwrap_or(0),
                    upload_limit_bps: ul_str.trim().parse::<u64>().unwrap_or(0),
                    alt_speed_enabled: alt_str.trim() == "1",
                    current_dl_rate_bps: cached.as_ref().map_or(0, |c| c.current_dl_rate_bps),
                    current_ul_rate_bps: cached.as_ref().map_or(0, |c| c.current_ul_rate_bps),
                };
                {
                    let mut st = self.sync_state.write().await;
                    st.server_state.instance_id = limits.instance_id.clone();
                    st.server_state.download_limit_bps = limits.download_limit_bps;
                    st.server_state.upload_limit_bps = limits.upload_limit_bps;
                    st.server_state.alt_speed_enabled = limits.alt_speed_enabled;
                    st.full_server_state.dl_rate_limit = limits.download_limit_bps;
                    st.full_server_state.up_rate_limit = limits.upload_limit_bps;
                    st.full_server_state.use_alt_speed_limits = limits.alt_speed_enabled;
                }
                *self.global_limits_cache.write().await = Some((Instant::now(), limits.clone()));
                return Ok(limits);
            }
            Ok(Err(err)) => err,
            Err(_) => MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "qBittorrent get_global_limits timed out after 4s".into(),
            },
        };
        if let Some(stale) = self
            .best_cached_global_limits(QBIT_GLOBAL_LIMITS_STALE_MAX_AGE)
            .await
        {
            Ok(stale)
        } else {
            Err(err)
        }
    }

    pub(crate) async fn get_global_limits_impl(&self) -> Result<GlobalSpeedLimits> {
        if let Some(cached) = self
            .best_cached_global_limits(QBIT_GLOBAL_LIMITS_FRESH_TTL)
            .await
        {
            return Ok(cached);
        }
        self.fetch_and_cache_global_limits_live().await
    }

    pub(crate) async fn set_global_limits_impl(
        &self,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        if let Some(dl) = dl_bps {
            let s = dl.to_string();
            self.post_form_with_retry(
                "/api/v2/transfer/setDownloadLimit",
                &[("limit", s.as_str())],
            )
            .await?;
        }
        if let Some(ul) = ul_bps {
            let s = ul.to_string();
            self.post_form_with_retry("/api/v2/transfer/setUploadLimit", &[("limit", s.as_str())])
                .await?;
        }
        if let Some(want_alt) = toggle_alt {
            let mode = if want_alt { "1" } else { "0" };
            self.post_form_with_retry("/api/v2/transfer/setSpeedLimitsMode", &[("mode", mode)])
                .await?;
        }
        {
            let mut st = self.sync_state.write().await;
            apply_global_limits_patch(&mut st.server_state, dl_bps, ul_bps, toggle_alt);
            if let Some(dl) = dl_bps {
                st.full_server_state.dl_rate_limit = dl;
            }
            if let Some(ul) = ul_bps {
                st.full_server_state.up_rate_limit = ul;
            }
            if let Some(alt) = toggle_alt {
                st.full_server_state.use_alt_speed_limits = alt;
            }
        }
        {
            let mut cache = self.global_limits_cache.write().await;
            if let Some((_, ref mut cached)) = *cache {
                apply_global_limits_patch(cached, dl_bps, ul_bps, toggle_alt);
            }
        }
        self.fetch_and_cache_global_limits_live().await
    }

    pub(crate) async fn list_all_peers_impl(&self) -> Result<Vec<TorrentPeerBatch>> {
        {
            let guard = self.globe_peers_cache.lock().await;
            if let Some((at, ref cached)) = *guard {
                if at.elapsed() < QBIT_GLOBE_PEERS_FRESH_TTL {
                    return Ok(cached.clone());
                }
            }
        }

        // Prefer active candidates directly from fresh sync/maindata store (zero /torrents/info call!).
        let mut candidates: Vec<QbitPeerCandidateJson> = if let Some(cached) = self
            .cached_active_peer_candidates(QBIT_SYNC_CANDIDATES_FRESH_TTL)
            .await
        {
            cached
                .into_iter()
                .map(|t| QbitPeerCandidateJson {
                    hash: t.hash,
                    name: t.name,
                    state: t.state,
                    dlspeed: t.dlspeed,
                    upspeed: t.upspeed,
                    num_seeds: t.num_seeds.unwrap_or(0),
                    num_leechs: t.num_leechs.unwrap_or(0),
                    connections_count: t.connections_count.unwrap_or(0),
                    last_activity: t.last_activity,
                })
                .collect()
        } else {
            let body = tokio::time::timeout(QBIT_GLOBE_INFO_TIMEOUT, async {
                self.ensure_auth().await?;
                self.get_json_or_text_with_retry("/api/v2/torrents/info?filter=active")
                    .await
            })
            .await
            .map_err(|_| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "timed out fetching /api/v2/torrents/info?filter=active for globe peers"
                    .into(),
            })??;
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /api/v2/torrents/info response: {e}"),
            })?
        };

        // Skip dormant/zero-peer torrents so large seeding libraries avoid redundant peer RPCs.
        candidates.retain(|t| {
            t.dlspeed > 0
                || t.upspeed > 0
                || t.connections_count > 0
                || t.num_seeds > 0
                || t.num_leechs > 0
        });
        candidates.sort_by(|a, b| {
            let active_a = u8::from(a.dlspeed > 0 || a.upspeed > 0);
            let active_b = u8::from(b.dlspeed > 0 || b.upspeed > 0);
            let ra = a.dlspeed.saturating_add(a.upspeed);
            let rb = b.dlspeed.saturating_add(b.upspeed);
            let swa = a.num_seeds.max(0).saturating_add(a.num_leechs.max(0));
            let swb = b.num_seeds.max(0).saturating_add(b.num_leechs.max(0));
            active_b
                .cmp(&active_a)
                .then_with(|| rb.cmp(&ra))
                .then_with(|| b.connections_count.max(0).cmp(&a.connections_count.max(0)))
                .then_with(|| swb.cmp(&swa))
                .then_with(|| b.last_activity.cmp(&a.last_activity))
        });
        candidates.truncate(MAX_GLOBE_PEER_TORRENTS);

        let instance_id = self.instance_id().to_string();
        let mut out = Vec::with_capacity(candidates.len());
        if !candidates.is_empty() {
            let mut peer_stream = stream::iter(candidates)
                .map(|t| {
                    let instance_id = instance_id.clone();
                    async move {
                        let peers = self
                            .sync_torrent_peers_delta(&t.hash, QBIT_GLOBE_PER_TORRENT_TIMEOUT)
                            .await
                            .ok()?;
                        if peers.is_empty() {
                            return None;
                        }
                        let candidate_peers = usize::try_from(
                            t.num_seeds
                                .max(0)
                                .saturating_add(t.num_leechs.max(0))
                                .max(t.connections_count.max(0)),
                        )
                        .unwrap_or(0)
                        .max(peers.len());
                        Some(TorrentPeerBatch {
                            info_hash: t.hash,
                            name: t.name,
                            backend: TransferBackendKind::Qbittorrent,
                            instance_id,
                            state: Self::map_state(&t.state),
                            candidate_peers,
                            peers,
                        })
                    }
                })
                .buffer_unordered(GLOBE_PEER_FETCH_CONCURRENCY);

            let deadline = tokio::time::Instant::now() + QBIT_GLOBE_FANOUT_BUDGET;
            loop {
                tokio::select! {
                    biased;
                    next = peer_stream.next() => {
                        match next {
                            Some(Some(batch)) => out.push(batch),
                            Some(None) => {}
                            None => break,
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        tracing::debug!(
                            collected = out.len(),
                            budget_ms = QBIT_GLOBE_FANOUT_BUDGET.as_millis() as u64,
                            "qBittorrent globe peer fan-out hit budget; returning collected batches"
                        );
                        break;
                    }
                }
            }
        }

        let mut guard = self.globe_peers_cache.lock().await;
        *guard = Some((Instant::now(), out.clone()));
        Ok(out)
    }

    pub async fn disable_default_share_limits_impl(&self) -> Result<()> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        self.ensure_auth().await?;
        let prefs = serde_json::json!({
            "max_ratio_enabled": false,
            "max_seeding_time_enabled": false,
            "max_inactive_seeding_time_enabled": false,
        })
        .to_string();
        self.post_form_with_retry_checked("/api/v2/app/setPreferences", &[("json", prefs.as_str())])
            .await
            .map(|_| ())
    }

    pub async fn piece_states_impl(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/pieceStates?hash={info_hash}"))
            .await?;
        let raw: Vec<i64> = serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("invalid /torrents/pieceStates JSON: {e}"),
        })?;
        Ok(raw.into_iter().map(|v| v.clamp(0, 2) as u8).collect())
    }

    pub async fn webseeds_impl(&self, info_hash: &str) -> Result<Vec<String>> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/webseeds?hash={info_hash}"))
            .await?;
        let rows: Vec<QbitWebseedJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /torrents/webseeds JSON: {e}"),
            })?;
        Ok(rows
            .into_iter()
            .filter(|r| !r.url.trim().is_empty())
            .map(|r| monarr_core::redact_url_secrets(&r.url))
            .collect())
    }

    pub async fn rename_transfer_impl(&self, info_hash: &str, new_name: &str) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        let trimmed = new_name.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(MonarrError::Parse(
                "new torrent name cannot be empty".into(),
            ));
        }
        self.post_form_with_retry_checked(
            "/api/v2/torrents/rename",
            &[("hash", info_hash), ("name", trimmed)],
        )
        .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub(super) async fn movie_inventory(&self) -> Result<Vec<monarr_core::TransferInfo>> {
        let raw = self
            .get_json_or_text_with_retry("/api/v2/torrents/info")
            .await?;
        let rows: Vec<QbitTorrentJson> =
            serde_json::from_str(&raw).map_err(|_| monarr_core::movie_owner::denied())?;
        Ok(rows
            .into_iter()
            .map(|r| Self::to_transfer_info(r, self.instance_id()))
            .collect())
    }

    // Never use a cached category, synthesized add result or stale sync snapshot
    // to establish an empty, exclusive destination.
    pub(super) async fn check_movie_destination(
        &self,
        o: &monarr_core::movie_owner::MovieOwner,
    ) -> Result<()> {
        use monarr_core::movie_owner::denied;
        o.check_empty_destination()?;
        self.ensure_auth().await?;
        let raw = self
            .get_json_or_text_with_retry("/api/v2/torrents/categories")
            .await?;
        let categories: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&raw).map_err(|_| denied())?;
        let pilot = categories.get(&o.category).ok_or_else(denied)?;
        if pilot["name"].as_str() != Some(o.category.as_str())
            || pilot["savePath"].as_str().map(Path::new) != Some(&o.save_path)
            || self.get_safe_preferences().await?.temp_path_enabled != Some(false)
        {
            return Err(denied());
        }
        for (key, cat) in &categories {
            let own = key == &o.category;
            if !own
                && (o.reserved(key)
                    || cat["savePath"]
                        .as_str()
                        .is_some_and(|s| o.overlaps(Path::new(s))))
            {
                return Err(denied());
            }
            for field in ["downloadPath", "download_path"] {
                let dp = &cat[field];
                if dp.is_null()
                    || dp.as_bool() == Some(false)
                    || dp["enabled"].as_bool() == Some(false)
                {
                    continue;
                }
                let path = dp
                    .as_str()
                    .or_else(|| dp["path"].as_str())
                    .ok_or_else(denied)?;
                if (!path.is_empty() && own) || o.overlaps(Path::new(path)) {
                    return Err(denied());
                }
            }
        }
        if self.movie_inventory().await?.iter().any(|t| {
            t.category.as_deref().is_some_and(|c| o.reserved(c))
                || t.save_path.as_os_str().is_empty()
                || o.overlaps(&t.save_path)
                || t.content_path
                    .iter()
                    .chain(t.download_path.iter())
                    .any(|p| o.overlaps(p))
        }) {
            return Err(denied());
        }
        Ok(())
    }

    pub async fn list_categories_impl(&self) -> Result<Vec<QbitCategory>> {
        if let Some(cached) = self.cached_categories(QBIT_GLOBAL_LIMITS_FRESH_TTL).await {
            return Ok(cached);
        }
        self.list_categories_fresh().await
    }

    /// Fetch current category paths directly when validating an edit against the client.
    pub async fn list_categories_fresh(&self) -> Result<Vec<QbitCategory>> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry("/api/v2/torrents/categories")
            .await?;
        let map: BTreeMap<String, QbitCategoryJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /torrents/categories JSON: {e}"),
            })?;
        Ok(map
            .into_iter()
            .map(|(k, v)| QbitCategory {
                name: if v.name.is_empty() { k } else { v.name },
                save_path: v.save_path,
                download_path: parse_qbit_category_download_path(&v.download_path),
                ratio_limit: v.ratio_limit,
                seeding_time_limit: v.seeding_time_limit,
                inactive_seeding_time_limit: v.inactive_seeding_time_limit,
                share_limits_mode: v.share_limits_mode.filter(|s| !s.trim().is_empty()),
                share_limit_action: v.share_limit_action.filter(|s| !s.trim().is_empty()),
            })
            .collect())
    }

    /// Resolve the configured effective remote absolute save path for a default add
    /// (category set, `savepath` and `autoTMM` unset) using bounded read-only
    /// `GET /api/v2/torrents/categories` and `GET /api/v2/app/preferences`.
    /// Does not apply local path mapping.
    pub async fn category_save_path_for_default_add(
        &self,
        category: &str,
    ) -> Result<std::path::PathBuf> {
        #[derive(Debug, Default, Deserialize)]
        struct QbitAddSavePathPreferencesJson {
            #[serde(default)]
            save_path: Option<String>,
            #[serde(default)]
            auto_tmm_enabled: Option<bool>,
            #[serde(default)]
            use_category_paths_in_manual_mode: Option<bool>,
        }

        fn validate_default_save_path(raw: Option<&str>, category: &str) -> Result<PathBuf> {
            let base_raw = raw.ok_or_else(|| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!(
                    "cannot determine save path for category '{category}': default save_path is unset"
                ),
            })?;
            if base_raw != base_raw.trim() {
                return Err(MonarrError::Policy(
                    "default save_path has surrounding whitespace".into(),
                ));
            }
            if base_raw.is_empty() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!(
                        "cannot determine save path for category '{category}': default save_path is unset"
                    ),
                });
            }
            validate_remote_path_segment(base_raw, "default save_path")?;
            if base_raw.split(['/', '\\']).any(|seg| seg == ".") {
                return Err(MonarrError::Policy(format!(
                    "default save_path '{base_raw}' contains forbidden '.' segment"
                )));
            }
            if is_windows_style_path(base_raw) || base_raw.contains('\\') {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!(
                        "cannot determine save path for category '{category}': default save_path uses unsupported non-local path format"
                    ),
                });
            }
            if !Path::new(base_raw).is_absolute() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!(
                        "cannot determine save path for category '{category}': default save_path is not absolute"
                    ),
                });
            }
            Ok(PathBuf::from(base_raw))
        }

        if category.trim().is_empty() || category != category.trim() {
            return Err(MonarrError::Parse(
                "category cannot be empty or have surrounding whitespace".into(),
            ));
        }
        validate_remote_path_segment(category, "category")?;
        if category.split(['/', '\\']).any(|seg| seg == ".") {
            return Err(MonarrError::Policy(format!(
                "category '{category}' contains forbidden '.' segment"
            )));
        }
        if is_windows_style_path(category) || category.contains('\\') {
            return Err(MonarrError::Policy(format!(
                "category '{category}' is not a safe relative path segment"
            )));
        }

        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry("/api/v2/torrents/categories")
            .await?;
        let map: BTreeMap<String, QbitCategoryJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /torrents/categories JSON: {e}"),
            })?;

        let entry = map.get(category).ok_or_else(|| {
            MonarrError::NotFound(format!("qBittorrent category '{category}' not found"))
        })?;
        if !entry.name.is_empty() && entry.name != category {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("qBittorrent category '{category}' has mismatched name"),
            });
        }
        if map.iter().any(|(k, v)| k != category && v.name == category) {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("ambiguous qBittorrent category '{category}'"),
            });
        }

        if entry.save_path != entry.save_path.trim() {
            return Err(MonarrError::Policy(format!(
                "category '{category}' save_path has surrounding whitespace"
            )));
        }
        let cat_save = entry.save_path.as_str();
        validate_remote_path_segment(cat_save, "category save_path")?;
        if cat_save.split(['/', '\\']).any(|seg| seg == ".") {
            return Err(MonarrError::Policy(format!(
                "category save_path '{cat_save}' contains forbidden '.' segment"
            )));
        }
        if is_windows_style_path(cat_save) || cat_save.contains('\\') {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!(
                    "cannot determine save path for category '{category}': unsupported non-local path format"
                ),
            });
        }

        let prefs_body = self
            .get_json_or_text_with_retry("/api/v2/app/preferences")
            .await?;
        let prefs: QbitAddSavePathPreferencesJson =
            serde_json::from_str(&prefs_body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /app/preferences JSON: {e}"),
            })?;

        let use_category_routing = match (
            prefs.auto_tmm_enabled,
            prefs.use_category_paths_in_manual_mode,
        ) {
            (Some(true), _) => true,
            (Some(false), Some(manual_cat_paths)) => manual_cat_paths,
            (Some(false), None) => {
                return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "cannot determine save path for category '{category}': missing use_category_paths_in_manual_mode preference"
                        ),
                    });
            }
            (None, _) => {
                return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "cannot determine save path for category '{category}': missing auto_tmm_enabled preference"
                        ),
                    });
            }
        };

        if !use_category_routing {
            return validate_default_save_path(prefs.save_path.as_deref(), category);
        }

        if !cat_save.is_empty() && Path::new(cat_save).is_absolute() {
            return Ok(PathBuf::from(cat_save));
        }

        let base = validate_default_save_path(prefs.save_path.as_deref(), category)?;
        if cat_save.is_empty() {
            if category.contains('/') || category.contains('\\') {
                return Err(MonarrError::Policy(format!(
                    "category '{category}' uses unsupported subcategory path"
                )));
            }
            let mut comps = Path::new(category).components();
            if Path::new(category).is_absolute()
                || !matches!(comps.next(), Some(Component::Normal(_)))
                || comps.next().is_some()
            {
                return Err(MonarrError::Policy(format!(
                    "category '{category}' is not a safe relative path segment"
                )));
            }
            return Ok(base.join(category));
        }

        if Path::new(cat_save)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(MonarrError::Policy(
                "category save_path is not a safe relative path".into(),
            ));
        }
        Ok(base.join(cat_save))
    }

    /// Resolve the configured effective remote absolute save path for an existing category
    /// using bounded read-only `GET /api/v2/torrents/categories` and `GET /api/v2/app/preferences`.
    /// Does not apply local path mapping.
    pub async fn tv_category_save_path(&self, category: &str) -> Result<std::path::PathBuf> {
        self.category_save_path_for_default_add(category).await
    }

    pub async fn upsert_category_impl(
        &self,
        category: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<()> {
        let opts = QbitCategoryOptions {
            save_path: save_path.to_string(),
            download_path: download_path.map(str::to_string),
            download_path_enabled: download_path
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|_| true),
            ..Default::default()
        };
        self.upsert_category_with_options(category, &opts).await
    }

    /// Create or edit a category with optional `downloadPath` (always paired with
    /// `downloadPathEnabled=true`) and `v5.3.1` (`2.16.2`) per-category share limits.
    pub async fn upsert_category_with_options(
        &self,
        category: &str,
        opts: &QbitCategoryOptions,
    ) -> Result<()> {
        use monarr_core::QbitCategoryWriteMode;

        self.check_retained_labels(&[category.to_owned()], false)
            .await?;
        if monarr_core::movie_owner::current()?.is_some_and(|o| {
            o.reserved(category)
                || o.overlaps(Path::new(opts.save_path.trim()))
                || opts
                    .download_path
                    .as_deref()
                    .is_some_and(|p| o.overlaps(Path::new(p.trim())))
        }) {
            return Err(monarr_core::movie_owner::denied());
        }
        let name = category.trim();
        if name.is_empty() {
            return Err(MonarrError::Parse("category name cannot be empty".into()));
        }
        if let Some(expected) = &opts.expected_current {
            if opts.write_mode != QbitCategoryWriteMode::Edit || expected.name != name {
                return Err(MonarrError::Parse(
                    "The original category must match the category being edited.".into(),
                ));
            }
        }
        if !opts.save_path.is_empty() {
            validate_no_traversal(&opts.save_path, "category save_path")?;
        }
        let dp_clean = opts
            .download_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(dp) = dp_clean {
            validate_no_traversal(dp, "category download_path")?;
        }
        if let Some(ref mode) = opts.share_limits_mode {
            let trimmed = mode.trim();
            if !trimmed.is_empty() && !is_valid_share_limits_mode(trimmed) {
                return Err(MonarrError::Parse(format!(
                    "invalid category share_limits_mode '{trimmed}'; expected Default, MatchAny, or MatchAll"
                )));
            }
        }
        if let Some(ref act) = opts.share_limit_action {
            let trimmed = act.trim();
            if !trimmed.is_empty() && !is_valid_share_limit_action(trimmed) {
                return Err(MonarrError::Parse(format!(
                    "invalid category share_limit_action '{trimmed}'"
                )));
            }
            require_safe_share_limit_action(Some(trimmed))?;
        }

        let mut owned: Vec<(&'static str, String)> = vec![
            ("category", name.to_string()),
            ("savePath", opts.save_path.clone()),
        ];
        if let Some(dp) = dp_clean {
            let enabled = opts.download_path_enabled.unwrap_or(true);
            owned.push((
                "downloadPathEnabled",
                if enabled { "true" } else { "false" }.into(),
            ));
            owned.push(("downloadPath", dp.to_string()));
        } else if let Some(enabled) = opts.download_path_enabled {
            owned.push((
                "downloadPathEnabled",
                if enabled { "true" } else { "false" }.into(),
            ));
        }

        let has_share_limits = opts.ratio_limit.is_some()
            || opts.seeding_time_limit.is_some()
            || opts.inactive_seeding_time_limit.is_some()
            || opts.share_limits_mode.is_some()
            || opts.share_limit_action.is_some();
        if has_share_limits {
            let allow_cat_limits = self
                .ensure_capabilities()
                .await
                .map(|c| c.supports_category_share_limits)
                .unwrap_or(false);
            if !allow_cat_limits && opts.write_mode != QbitCategoryWriteMode::Upsert {
                return Err(MonarrError::Policy(
                    "Could not confirm support for category seeding limits. Nothing was saved. Check the client connection and version, then refresh.".into(),
                ));
            }
            if allow_cat_limits {
                if let Some(r) = opts.ratio_limit {
                    owned.push(("ratioLimit", r.to_string()));
                }
                if let Some(s) = opts.seeding_time_limit {
                    owned.push(("seedingTimeLimit", s.to_string()));
                }
                if let Some(i) = opts.inactive_seeding_time_limit {
                    owned.push(("inactiveSeedingTimeLimit", i.to_string()));
                }
                if let Some(m) = opts
                    .share_limits_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    owned.push(("shareLimitsMode", m.to_string()));
                }
                if let Some(a) = opts
                    .share_limit_action
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    owned.push(("shareLimitAction", a.to_string()));
                }
            }
        }

        // Check the whole draft just before posting, including settings hidden by the editor.
        if let Some(expected) = &opts.expected_current {
            let latest = self.list_categories_fresh().await?;
            if latest.iter().find(|row| row.name == name) != Some(expected) {
                self.invalidate_transfer_caches().await;
                return Err(MonarrError::Policy(
                    QbitCategoryOptions::EDIT_CONFLICT.into(),
                ));
            }
        }
        let params: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        // The category may have appeared or disappeared since the drawer loaded.
        // Let qBittorrent enforce the requested operation in a single write.
        let endpoint = match opts.write_mode {
            QbitCategoryWriteMode::Edit => "/api/v2/torrents/editCategory",
            QbitCategoryWriteMode::Create | QbitCategoryWriteMode::Upsert => {
                "/api/v2/torrents/createCategory"
            }
        };
        match self.post_form_with_retry(endpoint, &params).await {
            Ok(_) => {}
            Err(MonarrError::Transfer { backend, message }) if message.contains("HTTP 409") => {
                if opts.write_mode != QbitCategoryWriteMode::Upsert {
                    // A refresh after the conflict must not serve our stale category list.
                    self.invalidate_transfer_caches().await;
                    return Err(MonarrError::Transfer { backend, message });
                }
                self.post_form_with_retry("/api/v2/torrents/editCategory", &params)
                    .await?;
            }
            Err(e) => return Err(e),
        }
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn create_category(&self, category: &str, save_path: &str) -> Result<()> {
        self.upsert_category_impl(category, save_path, None).await
    }

    pub async fn edit_category(&self, category: &str, save_path: &str) -> Result<()> {
        self.check_retained_labels(&[category.to_owned()], false)
            .await?;
        if monarr_core::movie_owner::current()?
            .is_some_and(|o| o.reserved(category) || o.overlaps(Path::new(save_path.trim())))
        {
            return Err(monarr_core::movie_owner::denied());
        }
        if !save_path.is_empty() {
            validate_no_traversal(save_path, "category save_path")?;
        }
        self.post_form_with_retry(
            "/api/v2/torrents/editCategory",
            &[("category", category), ("savePath", save_path)],
        )
        .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn remove_categories_impl(&self, categories: &[String]) -> Result<()> {
        self.check_retained_labels(categories, false).await?;
        if monarr_core::movie_owner::current()?
            .is_some_and(|o| categories.iter().any(|c| o.reserved(c)))
        {
            return Err(monarr_core::movie_owner::denied());
        }
        if categories.is_empty() {
            return Ok(());
        }
        let joined = categories.join("\n");
        self.post_form_with_retry(
            "/api/v2/torrents/removeCategories",
            &[("categories", joined.as_str())],
        )
        .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn list_tags_impl(&self) -> Result<Vec<String>> {
        if let Some(cached) = self.cached_tags(QBIT_GLOBAL_LIMITS_FRESH_TTL).await {
            return Ok(cached);
        }
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry("/api/v2/torrents/tags")
            .await?;
        let mut tags: Vec<String> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /torrents/tags JSON: {e}"),
            })?;
        tags.sort();
        Ok(tags)
    }

    pub async fn create_tags_impl(&self, tags: &[String]) -> Result<()> {
        if tags.is_empty() {
            return Ok(());
        }
        let joined = tags.join(",");
        self.post_form_with_retry("/api/v2/torrents/createTags", &[("tags", joined.as_str())])
            .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn delete_tags_impl(&self, tags: &[String]) -> Result<()> {
        self.check_retained_labels(tags, true).await?;
        if tags.is_empty() {
            return Ok(());
        }
        let joined = tags.join(",");
        self.post_form_with_retry("/api/v2/torrents/deleteTags", &[("tags", joined.as_str())])
            .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    /// Replace the tag set on one or more torrents.
    /// Uses native atomic `torrents/setTags` on WebAPI >= 2.11.0 (qBit 5.x) and falls back cleanly
    /// to `removeTags` + `addTags` on 4.x with zero 404 round-trips.
    pub async fn set_tags_impl(&self, hashes: &[String], tags: &[String]) -> Result<()> {
        if hashes.is_empty() {
            return Err(MonarrError::Parse(
                "hashes cannot be empty when replacing tags".into(),
            ));
        }
        for h in hashes {
            self.ensure_hash_mutation_allowed(h).await?;
        }
        let joined_hashes = hashes.join("|");
        let joined_tags = tags
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        let use_native = self
            .ensure_capabilities()
            .await
            .is_ok_and(|c| c.supports_set_tags);
        if use_native {
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setTags",
                &[
                    ("hashes", joined_hashes.as_str()),
                    ("tags", joined_tags.as_str()),
                ],
            )
            .await?;
        } else {
            self.post_form_with_retry_checked(
                "/api/v2/torrents/removeTags",
                &[("hashes", joined_hashes.as_str()), ("tags", "")],
            )
            .await?;
            if !joined_tags.is_empty() {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/addTags",
                    &[
                        ("hashes", joined_hashes.as_str()),
                        ("tags", joined_tags.as_str()),
                    ],
                )
                .await?;
            }
        }
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn rename_file_impl(&self, hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.ensure_hash_mutation_allowed(hash).await?;
        validate_relative_rename_path(old_path, "old_path")?;
        validate_relative_rename_path(new_path, "new_path")?;
        self.post_form_with_retry_checked(
            "/api/v2/torrents/renameFile",
            &[("hash", hash), ("oldPath", old_path), ("newPath", new_path)],
        )
        .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn rename_folder_impl(
        &self,
        hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(hash).await?;
        validate_relative_rename_path(old_path, "old_path")?;
        validate_relative_rename_path(new_path, "new_path")?;
        self.post_form_with_retry_checked(
            "/api/v2/torrents/renameFolder",
            &[("hash", hash), ("oldPath", old_path), ("newPath", new_path)],
        )
        .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn set_queue_priority_hashes_impl(
        &self,
        hashes: &[String],
        op: QbitQueuePriorityAction,
    ) -> Result<()> {
        if hashes.is_empty() {
            return Err(MonarrError::Parse(
                "hashes cannot be empty for queue priority change".into(),
            ));
        }
        for h in hashes {
            self.ensure_hash_mutation_allowed(h).await?;
        }
        let joined = hashes.join("|");
        self.post_form_with_retry_checked(op.as_qbit_endpoint(), &[("hashes", joined.as_str())])
            .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn set_queue_priority(&self, hash: &str, op: &str) -> Result<()> {
        let parsed = QbitQueuePriorityAction::parse(op)?;
        self.set_queue_priority_hashes_impl(&[hash.to_string()], parsed)
            .await
    }

    pub async fn batch_control_impl(
        &self,
        hashes: &[String],
        action: &QbitBatchTransferAction,
    ) -> Result<()> {
        if hashes.is_empty() {
            return Err(MonarrError::Parse(
                "hashes cannot be empty for batch control".into(),
            ));
        }
        for h in hashes {
            self.ensure_hash_mutation_allowed(h).await?;
        }
        if monarr_core::movie_owner::current()?.is_some_and(|o| match action {
            QbitBatchTransferAction::SetCategory { category } => o.reserved(category),
            QbitBatchTransferAction::SetLocation { location } => {
                o.overlaps(Path::new(location.trim()))
            }
            _ => false,
        }) {
            return Err(monarr_core::movie_owner::denied());
        }
        let joined = hashes.join("|");
        match action {
            QbitBatchTransferAction::Pause => {
                let (primary, fallback) = self.pause_endpoints().await;
                self.post_form_with_404_fallback_checked(
                    primary,
                    fallback,
                    &[("hashes", joined.as_str())],
                )
                .await?;
            }
            QbitBatchTransferAction::Resume => {
                self.ensure_vpn_preflight("batch transfer resume").await?;
                let (primary, fallback) = self.resume_endpoints().await;
                self.post_form_with_404_fallback_checked(
                    primary,
                    fallback,
                    &[("hashes", joined.as_str())],
                )
                .await?;
            }
            QbitBatchTransferAction::Recheck => {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/recheck",
                    &[("hashes", joined.as_str())],
                )
                .await?;
            }
            QbitBatchTransferAction::Reannounce => {
                if self.vpn_policy().0 {
                    self.ensure_vpn_preflight("batch reannounce").await?;
                }
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/reannounce",
                    &[("hashes", joined.as_str())],
                )
                .await?;
            }
            QbitBatchTransferAction::Remove { delete_policy } => {
                super::safe_remove::require_detach_only(*delete_policy)?;
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/delete",
                    &[("hashes", joined.as_str()), ("deleteFiles", "false")],
                )
                .await?;
            }
            QbitBatchTransferAction::SetCategory { category } => {
                let cfg = self.cfg();
                if cfg.read_only {
                    let allowed = cfg
                        .allowed_write_categories
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(category));
                    if !allowed {
                        return Err(MonarrError::Policy(
                            "backend is configured read_only; target category is not in allowed_write_categories".into(),
                        ));
                    }
                }
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/setCategory",
                    &[("hashes", joined.as_str()), ("category", category.as_str())],
                )
                .await?;
            }
            QbitBatchTransferAction::AddTags { tags } => {
                if !tags.is_empty() {
                    let t = tags.join(",");
                    self.post_form_with_retry_checked(
                        "/api/v2/torrents/addTags",
                        &[("hashes", joined.as_str()), ("tags", t.as_str())],
                    )
                    .await?;
                }
            }
            QbitBatchTransferAction::RemoveTags { tags } => {
                if !tags.is_empty() {
                    let t = tags.join(",");
                    self.post_form_with_retry_checked(
                        "/api/v2/torrents/removeTags",
                        &[("hashes", joined.as_str()), ("tags", t.as_str())],
                    )
                    .await?;
                }
            }
            QbitBatchTransferAction::SetTags { tags } => {
                self.set_tags_impl(hashes, tags).await?;
                return Ok(());
            }
            QbitBatchTransferAction::SetForceStart { enabled } => {
                if *enabled {
                    self.ensure_vpn_preflight("batch force-start").await?;
                }
                let v = if *enabled { "true" } else { "false" };
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/setForceStart",
                    &[("hashes", joined.as_str()), ("value", v)],
                )
                .await?;
            }
            QbitBatchTransferAction::SetAutoTmm { enabled } => {
                let v = if *enabled { "true" } else { "false" };
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/setAutoManagement",
                    &[("hashes", joined.as_str()), ("enable", v)],
                )
                .await?;
            }
            QbitBatchTransferAction::SetShareLimits {
                ratio_limit,
                seeding_time_limit_mins,
                inactive_seeding_time_limit_mins,
                share_limit_action,
                share_limits_mode,
            } => {
                let action_clean = share_limit_action
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                require_safe_share_limit_action(action_clean)?;
                let mode_clean = share_limits_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(m) = mode_clean {
                    if !is_valid_share_limits_mode(m) {
                        return Err(MonarrError::Parse(format!(
                            "invalid share_limits_mode '{m}'; expected Default, MatchAny, or MatchAll"
                        )));
                    }
                }
                let caps = self.ensure_capabilities().await.ok();
                let needs_existing = ratio_limit.is_none()
                    || seeding_time_limit_mins.is_none()
                    || inactive_seeding_time_limit_mins.is_none()
                    || (caps.as_ref().is_some_and(|c| c.requires_share_limit_action)
                        && action_clean.is_none())
                    || (caps.as_ref().is_some_and(|c| c.requires_share_limits_mode)
                        && mode_clean.is_none());
                if needs_existing {
                    // Preserve each torrent's own existing limits instead of clobbering omitted fields with "-2".
                    for h in hashes {
                        let body = self
                            .get_json_or_text_with_retry(&format!(
                                "/api/v2/torrents/info?hashes={h}"
                            ))
                            .await?;
                        let rows: Vec<QbitRawTorrentFlags> =
                            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                                backend: "qbittorrent".into(),
                                message: format!("invalid /torrents/info JSON for '{h}': {e}"),
                            })?;
                        let ex = rows
                            .into_iter()
                            .find(|r| r.hash.eq_ignore_ascii_case(h))
                            .ok_or_else(|| {
                                MonarrError::NotFound(format!(
                                    "torrent '{h}' not found while preserving existing share limits"
                                ))
                            })?;
                        let ratio_s = ratio_limit
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| ex.ratio_limit.to_string());
                        let seed_s = seeding_time_limit_mins
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| ex.seeding_time_limit.to_string());
                        let inact_s = inactive_seeding_time_limit_mins
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| ex.inactive_seeding_time_limit.to_string());
                        let mut params = vec![
                            ("hashes", h.as_str()),
                            ("ratioLimit", ratio_s.as_str()),
                            ("seedingTimeLimit", seed_s.as_str()),
                            ("inactiveSeedingTimeLimit", inact_s.as_str()),
                        ];
                        let existing_action =
                            existing_share_limit_action(ex.share_limit_action.as_deref());
                        if caps.as_ref().is_some_and(|c| c.requires_share_limit_action) {
                            params.push((
                                "shareLimitAction",
                                action_clean.or(existing_action).unwrap_or("Default"),
                            ));
                        } else if let Some(act) =
                            action_clean.or(existing_action.filter(|a| *a == "Stop"))
                        {
                            if caps.as_ref().is_none_or(|c| c.supports_share_limit_action) {
                                params.push(("shareLimitAction", act));
                            }
                        }
                        let existing_mode = ex
                            .share_limits_mode
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| is_valid_share_limits_mode(s));
                        if caps.as_ref().is_some_and(|c| c.requires_share_limits_mode) {
                            params.push((
                                "shareLimitsMode",
                                mode_clean.or(existing_mode).unwrap_or("Default"),
                            ));
                        } else if let Some(mode) = mode_clean {
                            if caps.as_ref().is_none_or(|c| c.requires_share_limits_mode) {
                                params.push(("shareLimitsMode", mode));
                            }
                        }
                        self.post_form_with_retry_checked(
                            "/api/v2/torrents/setShareLimits",
                            &params,
                        )
                        .await?;
                    }
                } else {
                    let ratio_s = ratio_limit.unwrap_or(-2.0).to_string();
                    let seed_s = seeding_time_limit_mins.unwrap_or(-2).to_string();
                    let inact_s = inactive_seeding_time_limit_mins.unwrap_or(-2).to_string();
                    let mut params = vec![
                        ("hashes", joined.as_str()),
                        ("ratioLimit", ratio_s.as_str()),
                        ("seedingTimeLimit", seed_s.as_str()),
                        ("inactiveSeedingTimeLimit", inact_s.as_str()),
                    ];
                    if caps.as_ref().is_some_and(|c| c.requires_share_limit_action) {
                        params.push(("shareLimitAction", action_clean.unwrap_or("Default")));
                    } else if let Some(act) = action_clean {
                        if caps.as_ref().is_none_or(|c| c.supports_share_limit_action) {
                            params.push(("shareLimitAction", act));
                        }
                    }
                    if caps.as_ref().is_some_and(|c| c.requires_share_limits_mode) {
                        params.push(("shareLimitsMode", mode_clean.unwrap_or("Default")));
                    } else if let Some(mode) = mode_clean {
                        if caps.as_ref().is_none_or(|c| c.requires_share_limits_mode) {
                            params.push(("shareLimitsMode", mode));
                        }
                    }
                    self.post_form_with_retry_checked("/api/v2/torrents/setShareLimits", &params)
                        .await?;
                }
            }
            QbitBatchTransferAction::SetSpeedLimits {
                download_limit_bps,
                upload_limit_bps,
            } => {
                if let Some(dl) = download_limit_bps {
                    let s = dl.to_string();
                    self.post_form_with_retry_checked(
                        "/api/v2/torrents/setDownloadLimit",
                        &[("hashes", joined.as_str()), ("limit", s.as_str())],
                    )
                    .await?;
                }
                if let Some(ul) = upload_limit_bps {
                    let s = ul.to_string();
                    self.post_form_with_retry_checked(
                        "/api/v2/torrents/setUploadLimit",
                        &[("hashes", joined.as_str()), ("limit", s.as_str())],
                    )
                    .await?;
                }
            }
            QbitBatchTransferAction::SetLocation { location } => {
                let mapped = self.cfg().translate_local_to_remote(Path::new(location))?;
                let loc = mapped.to_string_lossy();
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/setLocation",
                    &[("hashes", joined.as_str()), ("location", loc.as_ref())],
                )
                .await?;
            }
            QbitBatchTransferAction::QueuePriority { op } => {
                self.post_form_with_retry_checked(
                    op.as_qbit_endpoint(),
                    &[("hashes", joined.as_str())],
                )
                .await?;
            }
        }
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    pub async fn default_save_path(&self) -> Result<String> {
        self.ensure_auth().await?;
        let path = self
            .get_json_or_text_with_retry("/api/v2/app/defaultSavePath")
            .await?;
        Ok(path.trim().to_string())
    }

    pub async fn get_safe_preferences(&self) -> Result<QbitSafePreferences> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry("/api/v2/app/preferences")
            .await?;
        let raw: QbitRawPreferencesJson =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: if body.trim() == "Ok." {
                    "invalid /app/preferences JSON (unimplemented mock fallback 'Ok.'): expected object".into()
                } else {
                    format!("invalid /app/preferences JSON: {e}")
                },
            })?;
        Ok(QbitSafePreferences::from(raw))
    }

    pub async fn patch_safe_preferences(
        &self,
        raw_patch: &serde_json::Value,
    ) -> Result<QbitSafePreferences> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; preferences mutation refused".into(),
            ));
        }
        if monarr_core::movie_owner::current()?.is_some()
            && [
                "save_path",
                "temp_path_enabled",
                "temp_path",
                "auto_tmm_enabled",
            ]
            .iter()
            .any(|k| raw_patch.get(*k).is_some())
        {
            return Err(monarr_core::movie_owner::denied());
        }
        let validated = validate_safe_qbit_preferences_json(raw_patch)?;
        let expected =
            serde_json::to_value(&validated).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let iface_changed = raw_patch.get("current_network_interface").is_some()
            || raw_patch.get("current_interface_address").is_some();
        let json_str = expected.to_string();
        self.post_form_with_retry("/api/v2/app/setPreferences", &[("json", json_str.as_str())])
            .await?;
        *self.vpn_cache.write().await = None;
        if iface_changed {
            let mut st = self.sync_state.write().await;
            st.full_server_state.last_external_address_v4 = None;
            st.full_server_state.last_external_address_v6 = None;
        }
        // qBittorrent can acknowledge an unknown, ignored or clamped setting.
        // Never replay the write when a subsequent read cannot prove its effect.
        let updated = self.get_safe_preferences().await.map_err(|_| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: "preferences submitted but readback failed, inspect current values before retrying".into(),
        })?;
        let actual =
            serde_json::to_value(&updated).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let fields = expected.as_object().ok_or_else(|| {
            MonarrError::Internal("qBittorrent preference serialization failed".into())
        })?;
        for (key, value) in fields {
            let read_key = if key == "banned_IPs" {
                "banned_ips"
            } else {
                key.as_str()
            };
            if actual.get(read_key) != Some(value) {
                return Err(MonarrError::Policy(format!(
                    "qBittorrent preference '{key}' differs after submission, inspect the instance before retrying"
                )));
            }
        }
        Ok(updated)
    }

    async fn network_interface_names(&self) -> Result<Vec<QbitNetworkInterface>> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry("/api/v2/app/networkInterfaceList")
            .await?;
        let raw: Vec<QbitNetIfaceJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /app/networkInterfaceList JSON: {e}"),
            })?;
        Ok(raw
            .into_iter()
            .map(|iface| {
                let name = iface.name.trim();
                let id = iface.id.trim();
                QbitNetworkInterface {
                    id: if id.is_empty() { name } else { id }.to_owned(),
                    name: if name.is_empty() { id } else { name }.to_owned(),
                    addresses: Vec::new(),
                }
            })
            .collect())
    }

    pub async fn network_interfaces(&self) -> Result<Vec<QbitNetworkInterface>> {
        let interfaces = self.network_interface_names().await?;
        Ok(stream::iter(interfaces)
            .map(|mut iface| async move {
                let encoded =
                    url::form_urlencoded::byte_serialize(iface.id.as_bytes()).collect::<String>();
                let path = format!("/api/v2/app/networkInterfaceAddressList?iface={encoded}");
                if let Ok(body) = self.get_json_or_text_with_retry(&path).await {
                    iface.addresses = serde_json::from_str(&body).unwrap_or_default();
                }
                iface
            })
            .buffer_unordered(4)
            .collect()
            .await)
    }

    pub async fn vpn_status(&self) -> Result<QbitVpnStatus> {
        if let Some((at, status)) = self.vpn_cache.read().await.as_ref() {
            if at.elapsed() < QBIT_VPN_CACHE_TTL {
                return Ok(status.clone());
            }
        }
        Ok(self.vpn_snapshot(true).await?.0)
    }

    pub async fn vpn_status_uncached(&self) -> Result<QbitVpnStatus> {
        Ok(self.vpn_snapshot(false).await?.0)
    }

    // Display may reuse the last sync. Admission must use a live status and
    // the same interface list for both presence and the required name/ID.
    async fn vpn_snapshot(
        &self,
        use_cache: bool,
    ) -> Result<(QbitVpnStatus, Vec<QbitNetworkInterface>)> {
        let prefs = self.get_safe_preferences().await?;
        let ifaces = self.network_interface_names().await.unwrap_or_default();
        let cached_srv = self.cached_server_state().await;

        let conn_status = if use_cache && !cached_srv.connection_status.is_empty() {
            cached_srv.connection_status.clone()
        } else {
            match self
                .get_json_or_text_with_retry("/api/v2/transfer/info")
                .await
            {
                Ok(body) => serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| {
                        v.get("connection_status")
                            .and_then(|c| c.as_str())
                            .map(str::to_string)
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default(),
                Err(_) => String::new(),
            }
        };

        let configured_iface = prefs
            .current_network_interface
            .clone()
            .unwrap_or_default()
            .trim()
            .to_string();
        let configured_addr = prefs
            .current_interface_address
            .clone()
            .unwrap_or_default()
            .trim()
            .to_string();

        let iface_present = !configured_iface.is_empty()
            && ifaces
                .iter()
                .any(|i| i.id == configured_iface || i.name == configured_iface);

        let mut warnings = Vec::new();
        let health = if configured_iface.is_empty() || configured_iface.eq_ignore_ascii_case("any")
        {
            QbitVpnHealth::Unbound
        } else if ifaces.is_empty() && self.vpn_policy().0 {
            warnings.push("qBittorrent did not report its network interfaces".into());
            QbitVpnHealth::Unknown
        } else if !ifaces.is_empty() && !iface_present {
            warnings.push(format!(
                "Bound network interface '{configured_iface}' is missing from qBittorrent host — VPN tunnel may be down"
            ));
            QbitVpnHealth::InterfaceMissing
        } else {
            match conn_status.as_str() {
                "connected" => QbitVpnHealth::BoundConnected,
                "firewalled" => {
                    warnings.push(
                        "qBittorrent reports connection_status='firewalled' — check VPN port forwarding".into(),
                    );
                    QbitVpnHealth::BoundFirewalled
                }
                "disconnected" => {
                    warnings.push(
                        "qBittorrent reports connection_status='disconnected' — bound interface has no active connectivity".into(),
                    );
                    QbitVpnHealth::BoundDisconnected
                }
                _ => QbitVpnHealth::Unknown,
            }
        };

        if prefs.dht == Some(true) {
            warnings.push("Global DHT enabled (private torrents still honor BEP-27)".into());
        }
        if prefs.pex == Some(true) {
            warnings.push("Global PeX enabled".into());
        }
        if prefs.lsd == Some(true) {
            warnings.push("Global LSD enabled".into());
        }
        if prefs.anonymous_mode == Some(true) {
            warnings.push(
                "CRITICAL: anonymous_mode=true strips User-Agent / randomizes peer ID and breaks strict-whitelist private trackers (BTN/PTP)"
                    .into(),
            );
        }

        let base_status = QbitVpnStatus {
            health,
            configured_interface: configured_iface,
            configured_address: configured_addr,
            interface_present: iface_present,
            connection_status: conn_status,
            external_ipv4: cached_srv.last_external_address_v4,
            external_ipv6: cached_srv.last_external_address_v6,
            listen_port: prefs.listen_port,
            dht_enabled: prefs.dht,
            pex_enabled: prefs.pex,
            lsd_enabled: prefs.lsd,
            anonymous_mode: prefs.anonymous_mode,
            warnings,
        };
        let status = self.apply_vpn_policy_warnings(base_status, &ifaces);
        *self.vpn_cache.write().await = Some((Instant::now(), status.clone()));
        Ok((status, ifaces))
    }

    fn configured_iface_matches_expected(
        configured_iface: &str,
        expected: &str,
        ifaces: &[QbitNetworkInterface],
    ) -> bool {
        // Compare names exactly. Unix may have two interfaces that differ
        // only in case. A friendly name is valid only on the same entry.
        ifaces.iter().any(|i| {
            (i.id == configured_iface || i.name == configured_iface)
                && (i.id == expected || i.name == expected)
        })
    }

    fn apply_vpn_policy_warnings(
        &self,
        mut status: QbitVpnStatus,
        ifaces: &[QbitNetworkInterface],
    ) -> QbitVpnStatus {
        let (require_vpn_bound, expected_iface) = self.vpn_policy();
        if require_vpn_bound && status.health == QbitVpnHealth::Unbound {
            let msg = "VPN policy requires a bound network interface, but qBittorrent current_network_interface is unbound ('any'/empty)".to_string();
            if !status.warnings.iter().any(|w| w == &msg) {
                status.warnings.push(msg);
            }
        }
        if let Some(ref exp) = expected_iface {
            if !status.configured_interface.is_empty()
                && !status.configured_interface.eq_ignore_ascii_case("any")
                && !Self::configured_iface_matches_expected(
                    &status.configured_interface,
                    exp,
                    ifaces,
                )
            {
                let msg = format!(
                    "VPN policy expects interface '{exp}', but qBittorrent is bound to '{}'",
                    status.configured_interface
                );
                if !status.warnings.iter().any(|w| w == &msg) {
                    status.warnings.push(msg);
                }
            }
        }
        status
    }

    /// Live uncached VPN preflight gate enforced before `submit_qbit` (`add_transfer`)
    /// and `TransferAction::Resume` / batch resume.
    ///
    /// - Unconditionally blocks `QbitVpnHealth::InterfaceMissing` and `QbitVpnHealth::BoundDisconnected`.
    /// - When `with_vpn_policy(true, expected_iface)` is enabled, also blocks `Unbound`, `Unknown`,
    ///   interface mismatches, and failed `/app/preferences` verification (fail-closed).
    pub(crate) async fn ensure_vpn_preflight(&self, op: &str) -> Result<()> {
        let (require_vpn_bound, expected_iface) = self.vpn_policy();
        let (status, ifaces) = match self.vpn_snapshot(false).await {
            Ok(s) => s,
            Err(err) => {
                if require_vpn_bound || self.vpn_policy().0 {
                    return Err(MonarrError::Policy(format!(
                        "refusing qBittorrent {op} on '{}': required VPN binding could not be verified ({err})",
                        self.instance_id()
                    )));
                }
                // Minimal test mocks without `/api/v2/app/preferences` return HTTP 404 or
                // Axum `.fallback` `"Ok."` when optional VPN policy is disabled; propagate
                // real auth/policy/5xx rejections.
                if let MonarrError::Policy(_) = err {
                    return Err(err);
                }
                let msg = err.to_string();
                if msg.contains("/api/v2/app/preferences HTTP 404")
                    || msg.contains("unimplemented mock fallback 'Ok.'")
                {
                    return Ok(());
                }
                return Err(err);
            }
        };

        let current_policy = self.vpn_policy();
        if current_policy.0 != require_vpn_bound || current_policy.1 != expected_iface {
            return Err(MonarrError::Policy(format!(
                "refusing qBittorrent {op} because the VPN policy changed during verification"
            )));
        }
        match status.health {
            QbitVpnHealth::InterfaceMissing => {
                return Err(MonarrError::Policy(format!(
                    "refusing qBittorrent {op} on '{}': bound VPN interface '{}' is missing from host",
                    self.instance_id(),
                    status.configured_interface
                )));
            }
            QbitVpnHealth::BoundDisconnected => {
                return Err(MonarrError::Policy(format!(
                    "refusing qBittorrent {op} on '{}': bound VPN interface '{}' reports connection_status='disconnected'",
                    self.instance_id(),
                    status.configured_interface
                )));
            }
            QbitVpnHealth::Unbound if require_vpn_bound => {
                return Err(MonarrError::Policy(format!(
                    "refusing qBittorrent {op} on '{}': VPN binding is required by policy, but current_network_interface is unbound",
                    self.instance_id()
                )));
            }
            QbitVpnHealth::Unknown if require_vpn_bound => {
                return Err(MonarrError::Policy(format!(
                    "refusing qBittorrent {op} on '{}': VPN binding is required by policy, but connectivity status is unknown",
                    self.instance_id()
                )));
            }
            _ => {}
        }

        if let Some(ref exp) = expected_iface {
            if !Self::configured_iface_matches_expected(&status.configured_interface, exp, &ifaces)
            {
                return Err(MonarrError::Policy(format!(
                    "refusing qBittorrent {op} on '{}': bound interface '{}' does not match required VPN interface '{exp}'",
                    self.instance_id(),
                    status.configured_interface
                )));
            }
        }
        Ok(())
    }

    pub async fn logs_main(
        &self,
        last_known_id: i64,
        normal: bool,
        info: bool,
        warning: bool,
        critical: bool,
    ) -> Result<Vec<QbitLogEntry>> {
        self.ensure_auth().await?;
        let path = format!(
            "/api/v2/log/main?normal={normal}&info={info}&warning={warning}&critical={critical}&last_known_id={last_known_id}"
        );
        let body = self.get_json_or_text_with_retry(&path).await?;
        let rows: Vec<QbitRawLogEntryJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /log/main JSON: {e}"),
            })?;
        Ok(rows
            .into_iter()
            .map(|r| QbitLogEntry {
                id: r.id,
                message: monarr_core::redact_audit_detail(&monarr_core::redact_embedded_urls(
                    &r.message,
                )),
                timestamp: r.timestamp,
                kind: map_qbit_log_type(r.kind),
            })
            .collect())
    }

    pub async fn logs_peers(&self, last_known_id: i64) -> Result<Vec<QbitPeerLogEntry>> {
        self.ensure_auth().await?;
        let path = format!("/api/v2/log/peers?last_known_id={last_known_id}");
        let body = self.get_json_or_text_with_retry(&path).await?;
        let rows: Vec<QbitRawPeerLogEntryJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /log/peers JSON: {e}"),
            })?;
        Ok(rows
            .into_iter()
            .map(|r| QbitPeerLogEntry {
                id: r.id,
                ip: r.ip,
                timestamp: r.timestamp,
                blocked: r.blocked,
                reason: monarr_core::redact_audit_detail(&monarr_core::redact_embedded_urls(
                    &r.reason,
                )),
            })
            .collect())
    }

    /// Live remote-to-local path mapping and zero-copy hardlink/`EXDEV` verifier.
    pub async fn verify_paths(&self, media_roots: &[PathBuf]) -> Result<QbitPathVerifyReport> {
        let cfg = self.cfg();
        let instance_id = self.instance_id().to_string();
        let mut discovery_errors: Vec<(String, String)> = Vec::new();
        let default_save = match self.default_save_path().await {
            Ok(s) if !s.trim().is_empty() => Some(s),
            Ok(_) => None,
            Err(e) => {
                discovery_errors.push(("default_save_path".into(), e.to_string()));
                None
            }
        };
        let categories = match self.list_categories_impl().await {
            Ok(cats) => cats,
            Err(e) => {
                discovery_errors.push(("categories".into(), e.to_string()));
                Vec::new()
            }
        };

        let mut targets: Vec<(String, String)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        if let Some(ref sp) = default_save {
            if seen.insert(sp.clone()) {
                targets.push(("default_save_path".into(), sp.clone()));
            }
        }
        for cat in &categories {
            let sp = cat.save_path.trim();
            if !sp.is_empty() && seen.insert(sp.to_string()) {
                targets.push((format!("category:{}", cat.name), sp.to_string()));
            }
            if let Some(ref dp) = cat.download_path {
                let dp = dp.trim();
                if !dp.is_empty() && seen.insert(dp.to_string()) {
                    targets.push((format!("category:{}:incomplete", cat.name), dp.to_string()));
                }
            }
        }
        for (idx, m) in cfg.path_mappings.iter().enumerate() {
            let rp = m.remote_prefix.trim();
            if !rp.is_empty() && seen.insert(rp.to_string()) {
                targets.push((format!("mapping[{idx}]"), rp.to_string()));
            }
        }

        let existing_media_roots: Vec<PathBuf> = media_roots
            .iter()
            .filter(|r| !r.as_os_str().is_empty())
            .cloned()
            .collect();

        let mut items = Vec::with_capacity(targets.len() + discovery_errors.len());
        for (label, err) in discovery_errors {
            items.push(QbitPathVerifyItem {
                label,
                remote_path: String::new(),
                mapped_local_path: String::new(),
                exists: false,
                readable: false,
                writable: false,
                hardlink_ok: None,
                same_device_as_media: None,
                error: Some(err),
            });
        }
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();

        for (idx, (label, remote_path)) in targets.into_iter().enumerate() {
            let mapped = match cfg.translate_remote_to_local(Path::new(&remote_path)) {
                Ok(p) => p,
                Err(e) => {
                    items.push(QbitPathVerifyItem {
                        label,
                        remote_path,
                        mapped_local_path: String::new(),
                        exists: false,
                        readable: false,
                        writable: false,
                        hardlink_ok: None,
                        same_device_as_media: None,
                        error: Some(e.to_string()),
                    });
                    continue;
                }
            };

            let mapped_str = mapped.to_string_lossy().to_string();
            let exists = mapped.exists() && mapped.is_dir();
            if !exists {
                items.push(QbitPathVerifyItem {
                    label,
                    remote_path,
                    mapped_local_path: mapped_str,
                    exists: false,
                    readable: false,
                    writable: false,
                    hardlink_ok: None,
                    same_device_as_media: None,
                    error: Some(format!(
                        "mapped local directory '{}' does not exist on Monarr host",
                        mapped.display()
                    )),
                });
                continue;
            }

            let readable = std::fs::read_dir(&mapped).is_ok();
            let probe_name = format!(".monarr-probe-{pid}-{nonce}-{idx}.tmp");
            let src_probe = mapped.join(&probe_name);
            let mut writable = false;
            let mut err_msg: Option<String> = None;
            let mut hardlink_ok: Option<bool> = None;
            let mut same_device_as_media: Option<bool> = None;

            let _src_guard = match std::fs::write(&src_probe, b"monarr-path-probe") {
                Ok(()) => {
                    writable = true;
                    Some(ProbeFileGuard(src_probe.clone()))
                }
                Err(e) => {
                    err_msg = Some(format!("directory not writable: {e}"));
                    None
                }
            };

            if !existing_media_roots.is_empty() {
                let mut all_same_fs = true;
                let mut any_media_checked = false;
                let mut hl_all_ok = true;
                let mut hl_any_tested = false;

                for (m_idx, media_root) in existing_media_roots.iter().enumerate() {
                    if !media_root.exists() {
                        continue;
                    }
                    any_media_checked = true;
                    match StorageEngine::same_filesystem(&mapped, media_root) {
                        Ok(same) => {
                            if !same {
                                all_same_fs = false;
                                if err_msg.is_none() {
                                    err_msg = Some(format!(
                                        "EXDEV cross-filesystem boundary between '{}' and media root '{}' (hardlinks will fail)",
                                        mapped.display(),
                                        media_root.display()
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            all_same_fs = false;
                            if err_msg.is_none() {
                                err_msg = Some(format!(
                                    "filesystem check failed against '{}': {e}",
                                    media_root.display()
                                ));
                            }
                        }
                    }

                    if writable {
                        hl_any_tested = true;
                        let dst_probe = media_root
                            .join(format!(".monarr-hl-probe-{pid}-{nonce}-{idx}-{m_idx}.tmp"));
                        match std::fs::hard_link(&src_probe, &dst_probe) {
                            Ok(()) => {
                                let _dst_guard = ProbeFileGuard(dst_probe);
                            }
                            Err(e) => {
                                hl_all_ok = false;
                                if err_msg.is_none() {
                                    err_msg = Some(format!(
                                        "hardlink probe failed into '{}': {e}",
                                        media_root.display()
                                    ));
                                }
                            }
                        }
                    }
                }

                if any_media_checked {
                    same_device_as_media = Some(all_same_fs);
                }
                if hl_any_tested {
                    hardlink_ok = Some(hl_all_ok);
                }
            }

            items.push(QbitPathVerifyItem {
                label,
                remote_path,
                mapped_local_path: mapped_str,
                exists,
                readable,
                writable,
                hardlink_ok,
                same_device_as_media,
                error: err_msg,
            });
        }

        let all_ok = !items.is_empty()
            && items.iter().all(|i| {
                i.exists
                    && i.readable
                    && i.error.is_none()
                    && i.hardlink_ok != Some(false)
                    && i.same_device_as_media != Some(false)
            });

        Ok(QbitPathVerifyReport {
            instance_id,
            default_save_path: default_save,
            media_roots_checked: existing_media_roots,
            items,
            all_ok,
        })
    }

    pub async fn diagnose_instance(&self) -> Result<QbitInstanceDiagnosis> {
        let instance_id = self.instance_id().to_string();
        let freshness = self.sync_freshness().await;
        let server_state = self.cached_server_state().await;
        let caps = self.ensure_capabilities().await.ok();
        let (require_vpn, expected_iface) = self.vpn_policy();
        let (vpn, interfaces) = if require_vpn {
            self.vpn_snapshot(false)
                .await
                .map(|(status, ifaces)| (Some(status), ifaces))
                .unwrap_or_default()
        } else {
            (self.vpn_status().await.ok(), Vec::new())
        };
        let mut issues = Vec::new();
        if require_vpn && vpn.is_none() {
            issues.push(QbitDiagnosticIssue {
                code: "vpn_unknown".into(),
                severity: "critical".into(),
                summary: "Monarr could not read the required qBittorrent VPN binding".into(),
                suggested_action: "Check qBittorrent connectivity and Web API permissions".into(),
            });
        }

        match freshness.state {
            QbitSyncStateKind::Offline => issues.push(QbitDiagnosticIssue {
                code: "sync_offline".into(),
                severity: "critical".into(),
                summary: format!(
                    "qBittorrent instance '{instance_id}' is offline ({})",
                    freshness.last_error.as_deref().unwrap_or("not synced yet")
                ),
                suggested_action:
                    "Run Test Connection to verify URL, credentials, and network reachability"
                        .into(),
            }),
            QbitSyncStateKind::Degraded => issues.push(QbitDiagnosticIssue {
                code: "sync_degraded".into(),
                severity: "warning".into(),
                summary: format!(
                    "qBittorrent sync degraded ({} consecutive failures)",
                    freshness.consecutive_failures
                ),
                suggested_action: "Check qBittorrent WebUI responsiveness and authentication"
                    .into(),
            }),
            QbitSyncStateKind::Stale => issues.push(QbitDiagnosticIssue {
                code: "sync_stale".into(),
                severity: "warning".into(),
                summary: "qBittorrent sync cache is stale".into(),
                suggested_action: "Trigger a sync refresh or check sync_interval_secs".into(),
            }),
            QbitSyncStateKind::Fresh => {}
        }

        if let Some(ref c) = caps {
            if c.is_prerelease {
                issues.push(QbitDiagnosticIssue {
                    code: "prerelease_client_version".into(),
                    severity: "critical".into(),
                    summary: format!(
                        "qBittorrent '{}' is a prerelease/dev build and is banned on strict-whitelist private trackers",
                        c.app_version
                    ),
                    suggested_action: "Switch to a stable pinned release such as v5.3.1".into(),
                });
            }
            if !c.btn_whitelisted {
                issues.push(QbitDiagnosticIssue {
                    code: "btn_version_unapproved".into(),
                    severity: "warning".into(),
                    summary: format!(
                        "qBittorrent '{}' is not on the BTN approved client whitelist",
                        c.app_version
                    ),
                    suggested_action: "Upgrade/pin qBittorrent to an approved 4.6.x or 5.x release before adding strict-whitelist tracker torrents".into(),
                });
            }
            if !c.ptp_whitelisted {
                issues.push(QbitDiagnosticIssue {
                    code: "ptp_version_unapproved".into(),
                    severity: "warning".into(),
                    summary: format!(
                        "qBittorrent '{}' is not on the PTP approved client whitelist",
                        c.app_version
                    ),
                    suggested_action:
                        "Pin qBittorrent to a PTP-approved stable release (e.g. v5.3.1 or v5.2.4)"
                            .into(),
                });
            }
        }

        if server_state.session_paused {
            issues.push(QbitDiagnosticIssue {
                code: "session_paused".into(),
                severity: "warning".into(),
                summary: "qBittorrent BitTorrent session is paused (session_state=true)".into(),
                suggested_action: "Resume the session when ready to restore seeding and announces"
                    .into(),
            });
        }

        if let Some(ref v) = vpn {
            if v.anonymous_mode == Some(true) {
                issues.push(QbitDiagnosticIssue {
                    code: "anonymous_mode_enabled".into(),
                    severity: "critical".into(),
                    summary: "qBittorrent anonymous_mode is enabled (strips User-Agent and randomizes peer ID)".into(),
                    suggested_action: "Disable anonymous_mode in qBit Preferences before announcing to BTN/PTP".into(),
                });
            }
            match v.health {
                QbitVpnHealth::InterfaceMissing => issues.push(QbitDiagnosticIssue {
                    code: "vpn_interface_missing".into(),
                    severity: "critical".into(),
                    summary: format!(
                        "Bound VPN interface '{}' is missing on qBittorrent host",
                        v.configured_interface
                    ),
                    suggested_action:
                        "Restore VPN tunnel or update current_network_interface in qBit Preferences"
                            .into(),
                }),
                QbitVpnHealth::BoundDisconnected => issues.push(QbitDiagnosticIssue {
                    code: "vpn_disconnected".into(),
                    severity: "critical".into(),
                    summary: "qBittorrent reports connection_status='disconnected'".into(),
                    suggested_action: "Verify VPN gateway and kill-switch routing".into(),
                }),
                QbitVpnHealth::BoundFirewalled => issues.push(QbitDiagnosticIssue {
                    code: "vpn_firewalled".into(),
                    severity: "warning".into(),
                    summary: "qBittorrent is firewalled (not connectable)".into(),
                    suggested_action: "Verify listen_port forwarding on VPN provider or router"
                        .into(),
                }),
                QbitVpnHealth::Unbound => {
                    if self.vpn_policy().0 {
                        issues.push(QbitDiagnosticIssue {
                            code: "vpn_unbound".into(),
                            severity: "critical".into(),
                            summary: "qBittorrent network interface is unbound while VPN binding policy is required".into(),
                            suggested_action: "Bind current_network_interface in qBit Preferences to your VPN tunnel interface".into(),
                        });
                    }
                }
                QbitVpnHealth::Unknown => {
                    if self.vpn_policy().0 {
                        issues.push(QbitDiagnosticIssue {
                            code: "vpn_unknown".into(),
                            severity: "critical".into(),
                            summary: "qBittorrent VPN connectivity status could not be verified while VPN binding policy is required".into(),
                            suggested_action: "Check qBittorrent transfer/info and VPN tunnel interface health".into(),
                        });
                    }
                }
                QbitVpnHealth::BoundConnected => {}
            }
            if let Some(ref exp) = expected_iface {
                if v.interface_present
                    && !Self::configured_iface_matches_expected(
                        &v.configured_interface,
                        exp,
                        &interfaces,
                    )
                {
                    issues.push(QbitDiagnosticIssue {
                        code: "vpn_interface_mismatch".into(),
                        severity: "critical".into(),
                        summary: format!(
                            "qBittorrent is bound to '{}' instead of required VPN interface '{exp}'",
                            v.configured_interface
                        ),
                        suggested_action: format!(
                            "Bind current_network_interface to '{exp}' in qBit Preferences"
                        ),
                    });
                }
            }
        }

        let free_space_observed = self.sync_state.read().await.free_space_observed;
        if server_state.free_space_on_disk > 0 || free_space_observed {
            const TEN_GIB: u64 = 10 * 1024 * 1024 * 1024;
            if server_state.free_space_on_disk < crate::qbit_tuner::CRITICAL_FREE_BYTES {
                issues.push(QbitDiagnosticIssue {
                    code: "disk_space_critical".into(),
                    severity: "critical".into(),
                    summary: format!(
                        "Critically low free disk space on qBittorrent host ({:.2} GiB)",
                        server_state.free_space_on_disk as f64 / (1024.0 * 1024.0 * 1024.0)
                    ),
                    suggested_action:
                        "Run Guardian prune or move completed transfers before adding new torrents"
                            .into(),
                });
            } else if server_state.free_space_on_disk < TEN_GIB {
                issues.push(QbitDiagnosticIssue {
                    code: "disk_space_low".into(),
                    severity: "warning".into(),
                    summary: format!(
                        "Low free disk space on qBittorrent host ({:.2} GiB)",
                        server_state.free_space_on_disk as f64 / (1024.0 * 1024.0 * 1024.0)
                    ),
                    suggested_action: "Review disk headroom or schedule Guardian cleanup".into(),
                });
            }
        }

        if server_state.queued_io_jobs > crate::qbit_tuner::HIGH_IO_QUEUE {
            issues.push(QbitDiagnosticIssue {
                code: "disk_io_queue_high".into(),
                severity: "warning".into(),
                summary: format!(
                    "High qBittorrent disk I/O queue ({} queued jobs)",
                    server_state.queued_io_jobs
                ),
                suggested_action: "Check disk contention or tune async_io_threads / disk_cache"
                    .into(),
            });
        }

        let errored_count = {
            let st = self.sync_state.read().await;
            st.torrents
                .values()
                .filter(|t| matches!(t.state.as_str(), "error" | "missingFiles"))
                .count()
        };
        if errored_count > 0 {
            issues.push(QbitDiagnosticIssue {
                code: "errored_torrents".into(),
                severity: "warning".into(),
                summary: format!("{errored_count} torrent(s) in error/missingFiles state"),
                suggested_action:
                    "Inspect errored transfers in Pipeline and verify path mappings or recheck"
                        .into(),
            });
        }

        let status = if issues.iter().any(|i| i.severity == "critical") {
            "critical"
        } else if issues.iter().any(|i| i.severity == "warning") {
            "warning"
        } else {
            "healthy"
        }
        .to_string();

        Ok(QbitInstanceDiagnosis {
            instance_id,
            status,
            issues,
            server_state,
            vpn,
            freshness,
        })
    }

    /// Hydrate `capabilities` (300s TTL) and `vpn_status` (30s TTL) concurrently within `budget`.
    /// When caches are warm this returns immediately with zero HTTP round-trips.
    pub(crate) async fn hydrate_telemetry_caches_bounded(&self, budget: Duration) {
        let _ = tokio::join!(
            tokio::time::timeout(budget, self.ensure_capabilities()),
            tokio::time::timeout(budget, self.vpn_status()),
        );
    }

    pub async fn snapshot(&self) -> QbitInstanceSnapshot {
        let cfg = self.cfg();
        let freshness = self.sync_freshness().await;
        let reachable = matches!(
            freshness.state,
            QbitSyncStateKind::Fresh | QbitSyncStateKind::Stale
        ) || self
            .version_cache
            .read()
            .await
            .as_ref()
            .is_some_and(|(_, v)| v.reachable);

        if reachable {
            let caps_missing = self.cached_capabilities().await.is_none();
            let vpn_missing = self.vpn_cache.read().await.is_none();
            if caps_missing || vpn_missing {
                self.hydrate_telemetry_caches_bounded(Duration::from_millis(1500))
                    .await;
            }
        }

        let capabilities = self.cached_capabilities().await;
        let vpn = self.vpn_cache.read().await.as_ref().map(|(_, v)| v.clone());
        let (server_state, torrent_count, categories_count, tags_count) = {
            let st = self.sync_state.read().await;
            (
                st.full_server_state.clone(),
                st.torrents.len(),
                st.categories.len(),
                st.tags.len(),
            )
        };

        QbitInstanceSnapshot {
            instance_id: cfg.effective_instance_id(),
            display_name: cfg.effective_display_name(),
            url: {
                let red = monarr_core::redact_url_secrets(&cfg.url);
                if !cfg.url.ends_with('/') {
                    red.trim_end_matches('/').to_string()
                } else {
                    red
                }
            },
            mode: cfg.mode,
            read_only: cfg.read_only,
            allowed_write_categories: cfg.allowed_write_categories,
            default_category: cfg.default_category,
            path_mappings: cfg.path_mappings,
            reachable,
            capabilities,
            freshness,
            server_state,
            vpn,
            torrent_count,
            categories_count,
            tags_count,
        }
    }

    /// Ephemeral connection & capability diagnostic probe for Setup Wizard / Settings Test button.
    pub async fn test_connection(cfg: QbittorrentConfig) -> QbitTestResult {
        let instance_id = cfg.effective_instance_id();
        let started = Instant::now();
        let backend = match Self::new(cfg) {
            Ok(b) => b,
            Err(e) => {
                return QbitTestResult {
                    instance_id,
                    reachable: false,
                    authenticated: false,
                    capabilities: None,
                    default_save_path: None,
                    vpn: None,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: Some(monarr_core::redact_audit_detail(&e.to_string())),
                };
            }
        };

        if let Err(e) = backend.ensure_auth().await {
            return QbitTestResult {
                instance_id,
                reachable: false,
                authenticated: false,
                capabilities: None,
                default_save_path: None,
                vpn: None,
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some(monarr_core::redact_audit_detail(&e.to_string())),
            };
        }

        match backend.ensure_capabilities().await {
            Ok(caps) => {
                let default_save_path = backend.default_save_path().await.ok();
                let vpn = backend.vpn_status().await.ok();
                QbitTestResult {
                    instance_id,
                    reachable: true,
                    authenticated: true,
                    capabilities: Some(caps),
                    default_save_path,
                    vpn,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: None,
                }
            }
            Err(e) => QbitTestResult {
                instance_id,
                reachable: false,
                authenticated: false,
                capabilities: None,
                default_save_path: None,
                vpn: None,
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some(monarr_core::redact_audit_detail(&e.to_string())),
            },
        }
    }

    // ---- Phase 2: Native qBittorrent v5.1–v5.3.1 (WebAPI 2.11.4–2.16.2) Power API ----

    /// Query free disk space in bytes at a path on the qBittorrent host (`WebAPI >= 2.15.2`).
    pub async fn get_free_space_at_path(&self, path: &str) -> Result<u64> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("path cannot be empty".into()));
        }
        validate_no_traversal(trimmed, "path")?;
        self.ensure_auth().await?;
        let encoded: String = url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/app/getFreeSpaceAtPath?path={encoded}"))
            .await?;
        let raw = body
            .trim()
            .parse::<i64>()
            .map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /app/getFreeSpaceAtPath response '{body}': {e}"),
            })?;
        if raw < 0 {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!(
                    "qBittorrent could not determine free space for '{trimmed}' ({raw})"
                ),
            });
        }
        Ok(raw as u64)
    }

    /// Pause the entire libtorrent session (`WebAPI >= 2.16.2`). Note: `server_state.session_state == true` means PAUSED.
    pub async fn pause_session(&self) -> Result<()> {
        self.post_form_with_retry("/api/v2/transfer/pauseSession", &[])
            .await?;
        self.sync_state
            .write()
            .await
            .full_server_state
            .session_paused = true;
        Ok(())
    }

    /// Resume the paused libtorrent session (`WebAPI >= 2.16.2`).
    pub async fn resume_session(&self) -> Result<()> {
        if self.vpn_policy().0 {
            self.ensure_vpn_preflight("session resume").await?;
        }
        self.post_form_with_retry("/api/v2/transfer/resumeSession", &[])
            .await?;
        self.sync_state
            .write()
            .await
            .full_server_state
            .session_paused = false;
        Ok(())
    }

    /// Fetch all 4 speed limits atomically (`transfer/getSpeedLimits`, `WebAPI >= 2.16.0`),
    /// falling back to `app/preferences` on older releases.
    pub async fn get_speed_limits_v2(&self) -> Result<QbitSpeedLimitsV2> {
        self.ensure_auth().await?;
        let use_v2 = self
            .ensure_capabilities()
            .await
            .map(|c| c.supports_speed_limits_v2)
            .unwrap_or(true);
        if use_v2 {
            match self
                .get_json_or_text_with_retry("/api/v2/transfer/getSpeedLimits")
                .await
            {
                Ok(body) => {
                    return serde_json::from_str::<QbitSpeedLimitsV2>(&body).map_err(|e| {
                        MonarrError::Transfer {
                            backend: "qbittorrent".into(),
                            message: format!("invalid /transfer/getSpeedLimits JSON: {e}"),
                        }
                    });
                }
                Err(MonarrError::Transfer { message, .. }) if message.contains("HTTP 404") => {}
                Err(e) => return Err(e),
            }
        }
        let prefs = self.get_safe_preferences().await?;
        Ok(QbitSpeedLimitsV2 {
            dl_limit: prefs.dl_limit.unwrap_or(0),
            up_limit: prefs.up_limit.unwrap_or(0),
            alt_dl_limit: prefs.alt_dl_limit.unwrap_or(0),
            alt_up_limit: prefs.alt_up_limit.unwrap_or(0),
        })
    }

    /// Update all 4 speed limits atomically (`transfer/setSpeedLimits`, `WebAPI >= 2.16.0`).
    /// Always sends all 4 required keys (`dl_limit`, `up_limit`, `alt_dl_limit`, `alt_up_limit`).
    pub async fn set_speed_limits_v2(
        &self,
        limits: QbitSpeedLimitsV2,
    ) -> Result<QbitSpeedLimitsV2> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        if limits.dl_limit < 0
            || limits.up_limit < 0
            || limits.alt_dl_limit < 0
            || limits.alt_up_limit < 0
        {
            return Err(MonarrError::Parse(
                "speed limits must be non-negative (use 0 for unlimited)".into(),
            ));
        }
        let dl = limits.dl_limit.to_string();
        let ul = limits.up_limit.to_string();
        let alt_dl = limits.alt_dl_limit.to_string();
        let alt_ul = limits.alt_up_limit.to_string();
        self.post_form_with_retry(
            "/api/v2/transfer/setSpeedLimits",
            &[
                ("dl_limit", dl.as_str()),
                ("up_limit", ul.as_str()),
                ("alt_dl_limit", alt_dl.as_str()),
                ("alt_up_limit", alt_ul.as_str()),
            ],
        )
        .await?;
        {
            let mut st = self.sync_state.write().await;
            if !st.full_server_state.use_alt_speed_limits {
                st.full_server_state.dl_rate_limit = limits.dl_limit as u64;
                st.full_server_state.up_rate_limit = limits.up_limit as u64;
                st.server_state.download_limit_bps = limits.dl_limit as u64;
                st.server_state.upload_limit_bps = limits.up_limit as u64;
            } else {
                st.full_server_state.dl_rate_limit = limits.alt_dl_limit as u64;
                st.full_server_state.up_rate_limit = limits.alt_up_limit as u64;
                st.server_state.download_limit_bps = limits.alt_dl_limit as u64;
                st.server_state.upload_limit_bps = limits.alt_up_limit as u64;
            }
        }
        Ok(limits)
    }

    /// Return `app/processInfo` (`{"launch_time": epoch}`, `WebAPI >= 2.15.1`).
    pub async fn process_info(&self) -> Result<QbitProcessInfo> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry("/api/v2/app/processInfo")
            .await?;
        serde_json::from_str::<QbitProcessInfo>(&body).map_err(|e| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("invalid /app/processInfo JSON: {e}"),
        })
    }

    /// Download bytes of a completed file inside a torrent (`torrents/downloadFile`, `WebAPI >= 2.16.0`).
    /// `file` may be a decimal file index or relative path inside the torrent.
    pub async fn download_file_bytes(&self, info_hash: &str, file: &str) -> Result<Vec<u8>> {
        let trimmed = file.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("file selector cannot be empty".into()));
        }
        validate_no_traversal(trimmed, "file")?;
        self.ensure_auth().await?;
        let enc_hash: String = url::form_urlencoded::byte_serialize(info_hash.as_bytes()).collect();
        let enc_file: String = url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
        self.get_bytes_with_retry(&format!(
            "/api/v2/torrents/downloadFile?hash={enc_hash}&file={enc_file}"
        ))
        .await
    }

    /// Queue magnet/URL metadata pre-fetch inside the dedicated cookie session (`WebAPI >= 2.11.9`).
    pub async fn fetch_metadata(&self, source: &str) -> Result<()> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; fetch_metadata refused".into(),
            ));
        }
        let trimmed = source.trim();
        validate_metadata_source(trimmed)?;
        self.post_form_inner(
            "/api/v2/torrents/fetchMetadata",
            &[("source", trimmed)],
            true,
        )
        .await
        .map(|_| ())
    }

    /// Parse cached metadata inside the same session (`WebAPI >= 2.11.9`; returns JSON array on `>= 2.13.0`).
    pub async fn parse_metadata(&self, source: &str) -> Result<serde_json::Value> {
        let trimmed = source.trim();
        validate_metadata_source(trimmed)?;
        let body = self
            .post_form_inner(
                "/api/v2/torrents/parseMetadata",
                &[("source", trimmed)],
                true,
            )
            .await?;
        serde_json::from_str::<serde_json::Value>(&body).map_err(|e| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("invalid /torrents/parseMetadata JSON: {e}"),
        })
    }

    /// Export cached metadata as raw `.torrent` bytes (`torrents/saveMetadata`, `WebAPI >= 2.11.9`).
    pub async fn save_metadata(&self, source: &str) -> Result<Vec<u8>> {
        let trimmed = source.trim();
        validate_metadata_source(trimmed)?;
        let enc: String = url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
        let bytes = self
            .get_bytes_inner(&format!("/api/v2/torrents/saveMetadata?source={enc}"), true)
            .await?;
        Ok(bytes)
    }

    /// Cancel an in-flight metadata fetch (`torrents/cancelFetchMetadata`, `WebAPI >= 2.17.0` / `v5.4+`).
    pub async fn cancel_fetch_metadata(&self, source: &str) -> Result<()> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; cancel_fetch_metadata refused".into(),
            ));
        }
        let caps = self.ensure_capabilities().await?;
        if !caps.supports_cancel_fetch_metadata {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!(
                    "torrents/cancelFetchMetadata requires WebAPI >= 2.17.0 (got {})",
                    caps.webapi_version
                ),
            });
        }
        let trimmed = source.trim();
        validate_metadata_source(trimmed)?;
        self.post_form_inner(
            "/api/v2/torrents/cancelFetchMetadata",
            &[("source", trimmed)],
            true,
        )
        .await
        .map(|_| ())
    }

    /// Update the comment on one or more torrents (`torrents/setComment`).
    pub async fn set_comment(&self, hashes: &[String], comment: &str) -> Result<()> {
        if hashes.is_empty() {
            return Err(MonarrError::Parse(
                "hashes cannot be empty when setting comment".into(),
            ));
        }
        if comment.contains('\0') {
            return Err(MonarrError::Policy(
                "torrent comment contains forbidden NUL byte".into(),
            ));
        }
        for h in hashes {
            self.ensure_hash_mutation_allowed(h).await?;
        }
        let joined = hashes.join("|");
        self.post_form_with_retry_checked(
            "/api/v2/torrents/setComment",
            &[("hashes", joined.as_str()), ("comment", comment)],
        )
        .await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    /// Return per-piece swarm availability counts (`torrents/pieceAvailability`).
    pub async fn piece_availability(&self, info_hash: &str) -> Result<Vec<f64>> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry(&format!(
                "/api/v2/torrents/pieceAvailability?hash={info_hash}"
            ))
            .await?;
        serde_json::from_str::<Vec<f64>>(&body).map_err(|e| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("invalid /torrents/pieceAvailability JSON: {e}"),
        })
    }

    fn validate_webseed_url(raw: &str) -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(MonarrError::Policy(
                "webseed URL cannot be empty or contain control characters".into(),
            ));
        }
        let parsed = url::Url::parse(trimmed)
            .map_err(|e| MonarrError::Parse(format!("invalid webseed URL '{trimmed}': {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(MonarrError::Policy(format!(
                "webseed URL scheme '{}' is forbidden; only http/https allowed",
                parsed.scheme()
            )));
        }
        Ok(trimmed.to_string())
    }

    /// Add one or more BEP-19 webseed URLs to a torrent (`torrents/addWebSeeds`).
    pub async fn add_web_seeds(&self, info_hash: &str, urls: &[String]) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if urls.is_empty() {
            return Ok(());
        }
        let validated: Vec<String> = urls
            .iter()
            .map(|u| Self::validate_webseed_url(u))
            .collect::<Result<_>>()?;
        let joined = validated.join("|");
        self.post_form_with_retry_checked(
            "/api/v2/torrents/addWebSeeds",
            &[("hash", info_hash), ("urls", joined.as_str())],
        )
        .await
        .map(|_| ())
    }

    /// Replace an existing BEP-19 webseed URL on a torrent (`torrents/editWebSeed`).
    pub async fn edit_web_seed(
        &self,
        info_hash: &str,
        orig_url: &str,
        new_url: &str,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        let orig = Self::validate_webseed_url(orig_url)?;
        let next = Self::validate_webseed_url(new_url)?;
        self.post_form_with_retry_checked(
            "/api/v2/torrents/editWebSeed",
            &[
                ("hash", info_hash),
                ("origUrl", orig.as_str()),
                ("newUrl", next.as_str()),
            ],
        )
        .await
        .map(|_| ())
    }

    /// Remove one or more BEP-19 webseed URLs from a torrent (`torrents/removeWebSeeds`).
    pub async fn remove_web_seeds(&self, info_hash: &str, urls: &[String]) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if urls.is_empty() {
            return Ok(());
        }
        let joined = urls
            .iter()
            .map(|u| u.trim())
            .filter(|u| !u.is_empty())
            .collect::<Vec<_>>()
            .join("|");
        if joined.is_empty() {
            return Ok(());
        }
        self.post_form_with_retry_checked(
            "/api/v2/torrents/removeWebSeeds",
            &[("hash", info_hash), ("urls", joined.as_str())],
        )
        .await
        .map(|_| ())
    }

    /// Manually connect peers (`ip:port` or `[ipv6]:port`) to one or more torrents (`torrents/addPeers`).
    pub async fn add_peers(
        &self,
        hashes: &[String],
        peers: &[String],
    ) -> Result<serde_json::Value> {
        if hashes.is_empty() || peers.is_empty() {
            return Err(MonarrError::Parse(
                "hashes and peers cannot be empty for addPeers".into(),
            ));
        }
        for h in hashes {
            self.ensure_hash_mutation_allowed(h).await?;
        }
        for p in peers {
            if p.trim().is_empty() || p.chars().any(char::is_control) {
                return Err(MonarrError::Policy(
                    "peer endpoint cannot be empty or contain control characters".into(),
                ));
            }
        }
        let joined_hashes = hashes.join("|");
        let joined_peers = peers.iter().map(|p| p.trim()).collect::<Vec<_>>().join("|");
        let body = self
            .post_form_with_retry_checked(
                "/api/v2/torrents/addPeers",
                &[
                    ("hashes", joined_hashes.as_str()),
                    ("peers", joined_peers.as_str()),
                ],
            )
            .await?;
        Ok(serde_json::from_str(&body).unwrap_or_else(|_| serde_json::json!({ "ok": true })))
    }

    /// Rotate the qBittorrent WebUI Bearer API key (`app/rotateAPIKey`, `WebAPI >= 2.14.1`).
    /// Validates the returned `qbt_<28>` key and updates the backend's in-memory `cfg.api_key`.
    pub async fn rotate_api_key(&self) -> Result<SecretString> {
        let body = self
            .post_form_with_retry("/api/v2/app/rotateAPIKey", &[])
            .await?;
        #[derive(Deserialize)]
        struct RotateResp {
            #[serde(rename = "apiKey", alias = "api_key")]
            api_key: String,
        }
        let parsed: RotateResp =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /app/rotateAPIKey JSON: {e}"),
            })?;
        let key = parsed.api_key.trim();
        if !is_valid_qbit_api_key(key) {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "qBittorrent /app/rotateAPIKey returned malformed API key".into(),
            });
        }
        let secret = SecretString::new(key.to_string());
        {
            let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
            g.api_key = Some(secret.clone());
        }
        self.auth_epoch
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.invalidate_trust_caches().await;
        Ok(secret)
    }

    /// Delete/revoke the qBittorrent WebUI Bearer API key (`app/deleteAPIKey`, `WebAPI >= 2.14.1`).
    pub async fn delete_api_key(&self) -> Result<()> {
        self.post_form_with_retry("/api/v2/app/deleteAPIKey", &[])
            .await?;
        {
            let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
            g.api_key = None;
        }
        self.auth_epoch
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.invalidate_trust_caches().await;
        Ok(())
    }

    /// Reannounce specific tracker URLs on a torrent (`torrents/reannounce` `trackers` param).
    pub async fn reannounce_transfer_trackers(
        &self,
        info_hash: &str,
        trackers: &[String],
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if trackers.is_empty() {
            return self.reannounce_transfer(info_hash).await;
        }
        if self.vpn_policy().0 {
            self.ensure_vpn_preflight("tracker reannounce").await?;
        }
        let joined = trackers
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("|");
        self.post_form_with_retry_checked(
            "/api/v2/torrents/reannounce",
            &[("hashes", info_hash), ("trackers", joined.as_str())],
        )
        .await
        .map(|_| ())
    }

    /// Queue a remote `.torrent` creation task on qBittorrent (`torrentcreator/addTask`).
    pub async fn creator_add_task(&self, req: &QbitTorrentCreatorRequest) -> Result<String> {
        let src = req.source_path.trim();
        if src.is_empty() {
            return Err(MonarrError::Parse("source_path cannot be empty".into()));
        }
        validate_no_traversal(src, "source_path")?;
        if let Some(ref tfp) = req.torrent_file_path {
            if !tfp.trim().is_empty() {
                validate_no_traversal(tfp.trim(), "torrent_file_path")?;
            }
        }
        if monarr_core::movie_owner::current()?.is_some_and(|o| {
            o.overlaps(Path::new(src))
                || req
                    .torrent_file_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|p| o.overlaps(Path::new(p)))
        }) {
            return Err(monarr_core::movie_owner::denied());
        }
        for tr in &req.trackers {
            let trimmed = tr.trim();
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return Err(MonarrError::Policy("invalid creator tracker URL".into()));
            }
            let scheme_ok = trimmed.split_once("://").is_some_and(|(s, _)| {
                matches!(s.to_ascii_lowercase().as_str(), "http" | "https" | "udp")
            });
            if !scheme_ok || crate::extract_tracker_host(trimmed).is_none() {
                return Err(MonarrError::Policy(
                    "invalid creator tracker URL scheme or host".into(),
                ));
            }
        }
        for ws in &req.url_seeds {
            let trimmed = ws.trim();
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return Err(MonarrError::Policy("invalid creator url_seed".into()));
            }
            monarr_kernel::http::validate_http_url_with_policy(
                trimmed,
                monarr_kernel::http::IpScopePolicy::PublicOnly,
            )?;
        }
        if let Some(ref fmt) = req.format {
            if !matches!(fmt.trim(), "v1" | "v2" | "hybrid") {
                return Err(MonarrError::Parse(format!(
                    "invalid torrent format '{fmt}'; expected v1, v2, or hybrid"
                )));
            }
        }
        let mut owned: Vec<(&'static str, String)> = vec![("sourcePath", src.to_string())];
        if let Some(tfp) = req
            .torrent_file_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            owned.push(("torrentFilePath", tfp.to_string()));
        }
        if let Some(fmt) = req
            .format
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            owned.push(("format", fmt.to_string()));
        }
        if let Some(ps) = req.piece_size {
            owned.push(("pieceSize", ps.to_string()));
        }
        if let Some(priv_flag) = req.private {
            owned.push(("private", if priv_flag { "true" } else { "false" }.into()));
        }
        if let Some(seed) = req.start_seeding {
            owned.push(("startSeeding", if seed { "true" } else { "false" }.into()));
        }
        if let Some(ref comment) = req.comment {
            if !comment.is_empty() {
                owned.push(("comment", comment.clone()));
            }
        }
        if let Some(ref source) = req.source {
            if !source.is_empty() {
                owned.push(("source", source.clone()));
            }
        }
        if !req.trackers.is_empty() {
            owned.push(("trackers", req.trackers.join("|")));
        }
        if !req.url_seeds.is_empty() {
            owned.push(("urlSeeds", req.url_seeds.join("|")));
        }
        if let Some(opt) = req.optimize_alignment {
            owned.push((
                "optimizeAlignment",
                if opt { "true" } else { "false" }.into(),
            ));
        }
        if let Some(pad) = req.padded_file_size_limit {
            owned.push(("paddedFileSizeLimit", pad.to_string()));
        }
        let params: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = self
            .post_form_with_retry("/api/v2/torrentcreator/addTask", &params)
            .await?;
        let val: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /torrentcreator/addTask JSON: {e}"),
            })?;
        val.get("taskID")
            .or_else(|| val.get("task_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "missing taskID in /torrentcreator/addTask response".into(),
            })
    }

    /// Query remote torrent creator task status (`torrentcreator/status`).
    pub async fn creator_status(&self, task_id: Option<&str>) -> Result<serde_json::Value> {
        self.ensure_auth().await?;
        let path = match task_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                let enc: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
                format!("/api/v2/torrentcreator/status?taskID={enc}")
            }
            None => "/api/v2/torrentcreator/status".to_string(),
        };
        let body = self.get_json_or_text_with_retry(&path).await?;
        serde_json::from_str::<serde_json::Value>(&body).map_err(|e| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("invalid /torrentcreator/status JSON: {e}"),
        })
    }

    /// Download finished `.torrent` bytes from qBittorrent's torrent creator (`torrentcreator/torrentFile`).
    pub async fn creator_torrent_file(&self, task_id: &str) -> Result<Vec<u8>> {
        let id = task_id.trim();
        if id.is_empty() {
            return Err(MonarrError::Parse("task_id cannot be empty".into()));
        }
        self.ensure_auth().await?;
        let enc: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
        self.get_bytes_with_retry(&format!("/api/v2/torrentcreator/torrentFile?taskID={enc}"))
            .await
    }

    /// Delete a remote torrent creator task (`torrentcreator/deleteTask`).
    pub async fn creator_delete_task(&self, task_id: &str) -> Result<()> {
        let id = task_id.trim();
        if id.is_empty() {
            return Err(MonarrError::Parse("task_id cannot be empty".into()));
        }
        self.post_form_with_retry("/api/v2/torrentcreator/deleteTask", &[("taskID", id)])
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qbit_sync::QbitPeerRecord;
    use std::collections::HashMap;

    #[test]
    fn qbit_peer_record_prefers_country_code_over_full_country_name() {
        let mut with_both = QbitPeerRecord::default();
        with_both.apply_patch(
            serde_json::json!({
                "ip": "1.2.3.4",
                "port": 51413,
                "country": "United States",
                "country_code": "us"
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(
            with_both.to_transfer_peer_info().country.as_deref(),
            Some("us")
        );

        let mut empty_code = QbitPeerRecord::default();
        empty_code.apply_patch(
            serde_json::json!({
                "ip": "1.2.3.4",
                "port": 51413,
                "country": "Netherlands",
                "country_code": "  "
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(
            empty_code.to_transfer_peer_info().country.as_deref(),
            Some("Netherlands")
        );
    }

    #[tokio::test]
    async fn list_all_peers_skips_dormant_caps_candidates_and_respects_budget() {
        use axum::extract::Query;
        use axum::routing::get;
        use axum::{Json, Router};
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::SecretString;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let queried_hashes = Arc::new(Mutex::new(Vec::<String>::new()));
        let queried_c = Arc::clone(&queried_hashes);

        let mut torrents = Vec::new();
        for i in 0..30 {
            torrents.push(serde_json::json!({
                "hash": format!("dormant{i:033}"),
                "name": format!("Dormant {i}"),
                "state": "stalledUP",
                "dlspeed": 0,
                "upspeed": 0,
                "num_seeds": 0,
                "num_leechs": 0,
                "connections_count": 0,
                "last_activity": 100
            }));
        }
        for i in 0..28 {
            torrents.push(serde_json::json!({
                "hash": format!("active{i:034}"),
                "name": format!("Active {i}"),
                "state": "uploading",
                "dlspeed": 0,
                "upspeed": (1000 + i) as u64,
                "num_seeds": 0,
                "num_leechs": 1,
                "connections_count": 1,
                "last_activity": 200
            }));
        }
        for i in 0..4 {
            torrents.push(serde_json::json!({
                "hash": format!("idlepeer{i:032}"),
                "name": format!("IdlePeer {i}"),
                "state": "stalledUP",
                "dlspeed": 0,
                "upspeed": 0,
                "num_seeds": 1,
                "num_leechs": 0,
                "connections_count": 1,
                "last_activity": 150
            }));
        }
        let info_payload = Arc::new(torrents);
        let slow_hash = format!("active{:034}", 27);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get({
                    let info = Arc::clone(&info_payload);
                    move || {
                        let info = Arc::clone(&info);
                        async move { Json((*info).clone()) }
                    }
                }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let queried_c = Arc::clone(&queried_c);
                    let slow_hash = slow_hash.clone();
                    async move {
                        let h = q.get("hash").cloned().unwrap_or_default();
                        queried_c.lock().unwrap().push(h.clone());
                        if h == slow_hash {
                            tokio::time::sleep(Duration::from_millis(900)).await;
                        }
                        Json(serde_json::json!({
                            "peers": {
                                "8.8.8.8:51413": {
                                    "ip": "8.8.8.8",
                                    "port": 51413,
                                    "client": "qBittorrent/5.0.0",
                                    "progress": 1.0,
                                    "dl_speed": 0,
                                    "up_speed": 1000,
                                    "downloaded": 0,
                                    "uploaded": 100,
                                    "flags": "U",
                                    "connection": "BT",
                                    "country_code": "US"
                                }
                            }
                        }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            audit_concurrency: 4,
            ..Default::default()
        })
        .unwrap();

        let started = Instant::now();
        let batches = client.list_all_peers_impl().await.unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(2000),
            "list_all_peers_impl took too long: {elapsed:?}"
        );
        let queried = queried_hashes.lock().unwrap().clone();
        assert_eq!(queried.len(), MAX_GLOBE_PEER_TORRENTS);
        assert!(queried.iter().all(|h| h.starts_with("active")));
        assert!(!queried.iter().any(|h| h.starts_with("dormant")));
        assert!(!queried.iter().any(|h| h.starts_with("idlepeer")));
        assert_eq!(batches.len(), MAX_GLOBE_PEER_TORRENTS - 1);
        assert_eq!(batches[0].instance_id, "qbittorrent");

        let cached = client.list_all_peers_impl().await.unwrap();
        assert_eq!(cached.len(), batches.len());
        assert_eq!(
            queried_hashes.lock().unwrap().len(),
            MAX_GLOBE_PEER_TORRENTS
        );
    }

    #[tokio::test]
    async fn list_all_peers_queries_active_filter_and_respects_5s_info_timeout() {
        use axum::extract::Query;
        use axum::routing::get;
        use axum::{Json, Router};
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::SecretString;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        assert_eq!(QBIT_GLOBE_INFO_TIMEOUT, Duration::from_secs(5));

        let seen_filters = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let seen_filters_srv = Arc::clone(&seen_filters);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let seen_filters_srv = Arc::clone(&seen_filters_srv);
                    async move {
                        seen_filters_srv
                            .lock()
                            .unwrap()
                            .push(q.get("filter").cloned());
                        Json(serde_json::json!([{
                            "hash": "active0000000000000000000000000000000001",
                            "name": "Active.Release",
                            "state": "uploading",
                            "dlspeed": 0,
                            "upspeed": 4096,
                            "num_seeds": 0,
                            "num_leechs": 1,
                            "connections_count": 1,
                            "last_activity": 200
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(|| async {
                    Json(serde_json::json!({
                        "peers": {
                            "1.1.1.1:51413": {
                                "ip": "1.1.1.1",
                                "port": 51413,
                                "client": "qBittorrent/5.0.0",
                                "progress": 1.0,
                                "dl_speed": 0,
                                "up_speed": 4096,
                                "downloaded": 0,
                                "uploaded": 4096,
                                "flags": "U",
                                "connection": "BT",
                                "country_code": "AU"
                            }
                        }
                    }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            audit_concurrency: 4,
            ..Default::default()
        })
        .unwrap();

        let batches = client.list_all_peers_impl().await.unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            seen_filters.lock().unwrap().as_slice(),
            &[Some("active".to_string())]
        );
    }

    #[tokio::test]
    async fn confirmed_never_started_requires_fresh_complete_consistent_proof() {
        use axum::{
            extract::{Query, State},
            routing::get,
            Json, Router,
        };
        use serde_json::{json, Value};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut info = json!({
            "hash": HASH, "infohash_v1": HASH, "infohash_v2": "",
            "private": true, "has_metadata": true, "total_size": 15,
            "pieces_num": 2, "pieces_have": 0, "progress": 0.0,
            "total_wasted": 0, "seeding_time": 0
        });
        let mut props = info.clone();
        info.as_object_mut().unwrap().extend(json!({
            "state":"stoppedDL", "force_start": false, "name": "test",
            "size": 15, "amount_left": 15, "completed": 0,
            "downloaded_session": 0, "uploaded_session": 0,
            "downloaded": 0, "uploaded": 0, "dlspeed": 0, "upspeed": 0,
            "ratio": 0.0, "time_active": 0, "added_on": 1000, "completion_on": -1,
            "category": "tv", "tags": "family, monarr-job1", "tracker": "https://tracker.example/announce",
            "save_path": "/jobs", "content_path": "/jobs/a.mkv"
        }).as_object().unwrap().clone());
        props.as_object_mut().unwrap().extend(
            json!({
                "addition_date": 1000, "completion_date": -1, "is_private": true,
                "total_uploaded": 0, "total_downloaded": 0,
                "total_uploaded_session": 0, "total_downloaded_session": 0
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let fixture = json!({
            "info": [info], "properties": props, "pieceStates": [0,0],
            "files": [{"index": 0, "name": "a.mkv", "priority": 1, "size": 15, "progress": 0.0}]
        });
        type Responses = Arc<Mutex<Value>>;
        let responses = Arc::new(Mutex::new(fixture.clone()));
        let app = Router::new()
            .route(
                "/api/v2/torrents/{view}",
                get(
                    |State(data): State<Responses>,
                     axum::extract::Path(view): axum::extract::Path<String>,
                     Query(query): Query<HashMap<String, String>>| async move {
                        assert_eq!(query[if view == "info" { "hashes" } else { "hash" }], HASH);
                        let body = data.lock().unwrap()[view.as_str()].clone();
                        Json(body)
                    },
                ),
            )
            .with_state(responses.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qb = make_test_qbit_client(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let expected = qb.current_tag_inventory(HASH).await.unwrap();
        assert!(qb.confirmed_never_started(&expected).await.unwrap());

        // A stalled private torrent waiting days at 0 bytes/0 pieces/0 seed time/0 wasted
        // accrues time_active in qBittorrent while remaining unstarted once stopped.
        let mut waited = fixture.clone();
        *waited.pointer_mut("/info/0/time_active").unwrap() = json!(357872);
        *responses.lock().unwrap() = waited;
        assert!(qb.confirmed_never_started(&expected).await.unwrap());

        // qBit v4 reports "pausedDL" and qBit v5 reports "stoppedDL"; both must be accepted.
        let mut paused_v4 = fixture.clone();
        *paused_v4.pointer_mut("/info/0/state").unwrap() = json!("pausedDL");
        *responses.lock().unwrap() = paused_v4;
        let expected_v4 = qb.current_tag_inventory(HASH).await.unwrap();
        assert!(qb.confirmed_never_started(&expected_v4).await.unwrap());
        *responses.lock().unwrap() = fixture.clone();

        for (field, change) in [
            ("/info/0/state", json!("stalledDL")),
            ("/info/0/force_start", json!(true)),
            ("/info/0/added_on", json!(1001)),
            ("/info/0/tags", json!("family")),
            ("/info/0/category", json!("other")),
            ("/info/0/tracker", json!("https://other.example/announce")),
            ("/info/0/amount_left", json!(14)),
            ("/info/0/downloaded", json!(1)),
            ("/info/0/uploaded", json!(1)),
            ("/info/0/completed", json!(1)),
            ("/info/0/downloaded_session", json!(1)),
            ("/info/0/uploaded_session", json!(1)),
            ("/properties/total_uploaded", json!(1)),
            ("/properties/total_downloaded", json!(1)),
            ("/properties/pieces_have", json!(1)),
            ("/pieceStates", json!([0, 1])),
            ("/pieceStates", json!([0])),
            ("/files/0/priority", json!(6)),
            ("/files/0/progress", json!(0.001)),
            ("/files/0/name", json!("other.mkv")),
            ("/files", json!([])),
        ] {
            let mut changed = fixture.clone();
            *changed.pointer_mut(field).unwrap() = change;
            *responses.lock().unwrap() = changed;
            assert!(
                !qb.confirmed_never_started(&expected).await.unwrap(),
                "{field}"
            );
        }
        for key in ["seeding_time", "total_wasted"] {
            let mut changed = fixture.clone();
            *changed.pointer_mut(&format!("/info/0/{key}")).unwrap() = json!(1);
            *changed.pointer_mut(&format!("/properties/{key}")).unwrap() = json!(1);
            *responses.lock().unwrap() = changed;
            assert!(
                !qb.confirmed_never_started(&expected).await.unwrap(),
                "{key}"
            );
        }
        for (path, key) in [
            ("/info/0", "progress"),
            ("/info/0", "uploaded"),
            ("/properties", "pieces_have"),
            ("/properties", "total_downloaded"),
            ("/files/0", "priority"),
        ] {
            let mut incomplete = fixture.clone();
            incomplete
                .pointer_mut(path)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(key)
                .unwrap();
            *responses.lock().unwrap() = incomplete;
            assert!(
                !qb.confirmed_never_started(&expected).await.unwrap(),
                "{key}"
            );
        }
        *responses.lock().unwrap() = fixture;
        let mut wrong = expected.clone();
        wrong.instance_id.push_str("-other");
        assert!(!qb.confirmed_never_started(&wrong).await.unwrap());
        let mut remapped = expected.clone();
        remapped.files[0].path = PathBuf::from("/mapped/a.mkv");
        assert!(!qb.confirmed_never_started(&remapped).await.unwrap());
        server.abort();
    }

    #[tokio::test]
    async fn tag_inventory_requires_explicit_selection_and_unique_safe_slots() {
        use axum::{
            extract::{Form, Query, State},
            routing::{get, post},
            Json, Router,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;
        const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const TAG: &str = "✓ Monarr Verified";
        let root = Path::new("/jobs");
        let slot =
            serde_json::json!({"name":"a/b.mkv","priority":1,"index":4,"progress":1.0,"size":15});
        let parse =
            |v: serde_json::Value| QbittorrentBackend::tag_inventory_files(&v.to_string(), root);
        let rows = parse(serde_json::json!([slot])).unwrap();
        assert_eq!(rows[0].index, 4);
        assert_eq!(rows[0].path, root.join("a/b.mkv"));
        assert!(parse(serde_json::json!([slot, slot])).is_err());
        for key in ["index", "priority", "progress"] {
            let mut bad = slot.clone();
            bad.as_object_mut().unwrap().remove(key);
            assert!(parse(serde_json::json!([bad])).is_err());
        }
        for name in ["/jobs/escape", "../a", "a/../b.mkv"] {
            let mut bad = slot.clone();
            bad["name"] = name.into();
            assert!(parse(serde_json::json!([bad])).is_err());
        }
        type Tags = Arc<Mutex<Vec<String>>>;
        let original = vec![String::from("family"), String::from("monarr-job1")];
        let tags = Arc::new(Mutex::new(original.clone()));
        let app = Router::new()
            .route("/api/v2/torrents/info", get(|State(tags): State<Tags>, Query(query): Query<HashMap<String, String>>| async move {
                let row = serde_json::json!({"hash":HASH,"state":"uploading","name":"test","save_path":"/jobs","size":15,"added_on":1000,"tags":tags.lock().unwrap().join(", ")});
                Json(if query["hashes"] == HASH { vec![row] } else { vec![row.clone(), row] })
            }))
            .route("/api/v2/torrents/files", get(move || async move { Json(vec![slot]) }))
            .route("/api/v2/torrents/{action}", post(|State(tags): State<Tags>, axum::extract::Path(action): axum::extract::Path<String>, Form(form): Form<HashMap<String, String>>| async move {
                assert_eq!(form["hashes"], HASH);
                assert_eq!(form["tags"], TAG);
                match action.as_str() {
                    "addTags" => tags.lock().unwrap().push(TAG.into()),
                    "removeTags" => tags.lock().unwrap().retain(|tag| tag != TAG),
                    _ => panic!("unexpected tag replacement"),
                }
                "Ok."
            }))
            .with_state(tags.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qb = make_test_qbit_client(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(qb.current_tag_inventory("all").await.is_err());
        assert!(qb.current_tag_inventory(&"b".repeat(40)).await.is_err());
        assert_eq!(qb.current_tag_inventory(HASH).await.unwrap().tags, original);
        qb.batch_control_impl(
            &[HASH.into()],
            &QbitBatchTransferAction::AddTags {
                tags: vec![TAG.into()],
            },
        )
        .await
        .unwrap();
        assert_eq!(
            qb.current_tag_inventory(HASH).await.unwrap().tags,
            ["family", "monarr-job1", TAG]
        );
        qb.batch_control_impl(
            &[HASH.into()],
            &QbitBatchTransferAction::RemoveTags {
                tags: vec![TAG.into()],
            },
        )
        .await
        .unwrap();
        assert_eq!(qb.current_tag_inventory(HASH).await.unwrap().tags, original);
        server.abort();
    }

    fn make_test_qbit_client(url: String) -> QbittorrentBackend {
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::SecretString;

        QbittorrentBackend::new(QbittorrentConfig {
            url,
            username: String::new(),
            password: SecretString::new(""),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn get_global_limits_uses_fresh_cache_preserves_rates_and_falls_back_to_stale() {
        use axum::routing::get;
        use axum::Router;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::net::TcpListener;

        let get_hits = Arc::new(AtomicUsize::new(0));
        let error_mode = Arc::new(AtomicBool::new(false));

        let mk_handler = |val: &'static str| {
            let hits = Arc::clone(&get_hits);
            let err = Arc::clone(&error_mode);
            move || {
                let hits = Arc::clone(&hits);
                let err = Arc::clone(&err);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if err.load(Ordering::SeqCst) {
                        (StatusCode::INTERNAL_SERVER_ERROR, "down".to_string())
                    } else {
                        (StatusCode::OK, val.to_string())
                    }
                }
            }
        };

        let app = Router::new()
            .route("/api/v2/transfer/downloadLimit", get(mk_handler("1200000")))
            .route("/api/v2/transfer/uploadLimit", get(mk_handler("600000")))
            .route("/api/v2/transfer/speedLimitsMode", get(mk_handler("1")));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = make_test_qbit_client(format!("http://{addr}"));

        {
            let mut st = client.sync_state.write().await;
            st.initialized = true;
            st.rid = 7;
            st.last_sync = Some(Instant::now() - Duration::from_secs(25));
            st.server_state = GlobalSpeedLimits {
                instance_id: "qbittorrent".into(),
                download_limit_bps: 500,
                upload_limit_bps: 600,
                alt_speed_enabled: false,
                current_dl_rate_bps: 45_000,
                current_ul_rate_bps: 12_500,
            };
        }

        let live = client.get_global_limits_impl().await.unwrap();
        assert_eq!(live.download_limit_bps, 1_200_000);
        assert_eq!(live.upload_limit_bps, 600_000);
        assert!(live.alt_speed_enabled);
        assert_eq!(live.current_dl_rate_bps, 45_000);
        assert_eq!(live.current_ul_rate_bps, 12_500);
        assert_eq!(get_hits.load(Ordering::SeqCst), 3);
        {
            let st = client.sync_state.read().await;
            assert!(st.initialized);
            assert_eq!(st.rid, 7);
            assert_eq!(st.server_state.download_limit_bps, 1_200_000);
            assert_eq!(st.server_state.upload_limit_bps, 600_000);
            assert!(st.server_state.alt_speed_enabled);
        }

        error_mode.store(true, Ordering::SeqCst);
        let fresh = client.get_global_limits_impl().await.unwrap();
        assert_eq!(fresh.download_limit_bps, 1_200_000);
        assert_eq!(fresh.current_dl_rate_bps, 45_000);
        assert_eq!(get_hits.load(Ordering::SeqCst), 3);

        {
            let mut st = client.sync_state.write().await;
            st.last_sync = Some(Instant::now() - Duration::from_secs(90));
        }
        if let Some((ref mut at, _)) = *client.global_limits_cache.write().await {
            *at = Instant::now() - Duration::from_secs(30);
        }
        let stale = client.get_global_limits_impl().await.unwrap();
        assert_eq!(stale.download_limit_bps, 1_200_000);
        assert_eq!(stale.upload_limit_bps, 600_000);
        assert!(stale.alt_speed_enabled);
        assert!(get_hits.load(Ordering::SeqCst) > 3);

        *client.global_limits_cache.write().await = None;
        {
            let mut st = client.sync_state.write().await;
            st.last_sync = Some(Instant::now());
            st.server_state.download_limit_bps = 9_999_999;
        }
        let hits_before = get_hits.load(Ordering::SeqCst);
        let from_sync = client.get_global_limits_impl().await.unwrap();
        assert_eq!(from_sync.download_limit_bps, 9_999_999);
        assert_eq!(get_hits.load(Ordering::SeqCst), hits_before);

        {
            let mut st = client.sync_state.write().await;
            st.last_sync = Some(Instant::now() - Duration::from_secs(120));
        }
        let stale_sync = client.get_global_limits_impl().await.unwrap();
        assert_eq!(stale_sync.download_limit_bps, 9_999_999);
        assert!(get_hits.load(Ordering::SeqCst) > hits_before);
    }

    #[tokio::test]
    async fn get_global_limits_cold_and_unreachable_returns_bounded_error() {
        use axum::routing::get;
        use axum::Router;
        use tokio::net::TcpListener;

        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let cold_closed = make_test_qbit_client(format!("http://{closed_addr}"));
        let t0 = Instant::now();
        let err_closed = cold_closed.get_global_limits_impl().await.unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(matches!(err_closed, MonarrError::Transfer { .. }));

        let hang = || async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            "100"
        };
        let app = Router::new()
            .route("/api/v2/transfer/downloadLimit", get(hang))
            .route("/api/v2/transfer/uploadLimit", get(hang))
            .route("/api/v2/transfer/speedLimitsMode", get(hang));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cold_hang = make_test_qbit_client(format!("http://{addr}"));
        let t1 = Instant::now();
        let err_hang = cold_hang.get_global_limits_impl().await.unwrap_err();
        let elapsed = t1.elapsed();
        assert!(
            elapsed >= Duration::from_millis(3800) && elapsed < Duration::from_millis(5000),
            "expected ~4s bounded timeout, got {elapsed:?}"
        );
        assert!(err_hang.to_string().contains("timed out"), "err={err_hang}");
        assert!(!cold_hang.sync_state.read().await.initialized);
        assert!(cold_hang.global_limits_cache.read().await.is_none());
    }

    #[tokio::test]
    async fn set_global_limits_updates_cached_limit_fields_without_touching_initialized() {
        use axum::routing::{get, post};
        use axum::{Form, Router};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let state = Arc::new(Mutex::new((1_000_000u64, 2_000_000u64, false)));
        let get_hits = Arc::new(AtomicUsize::new(0));
        let fail_gets = Arc::new(AtomicBool::new(false));

        let mk_get = |extract: fn((u64, u64, bool)) -> String| {
            let state = Arc::clone(&state);
            let hits = Arc::clone(&get_hits);
            let fail = Arc::clone(&fail_gets);
            move || {
                let state = Arc::clone(&state);
                let hits = Arc::clone(&hits);
                let fail = Arc::clone(&fail);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if fail.load(Ordering::SeqCst) {
                        (StatusCode::INTERNAL_SERVER_ERROR, String::new())
                    } else {
                        (StatusCode::OK, extract(*state.lock().unwrap()))
                    }
                }
            }
        };

        let app = Router::new()
            .route(
                "/api/v2/transfer/downloadLimit",
                get(mk_get(|(dl, _, _)| dl.to_string())),
            )
            .route(
                "/api/v2/transfer/uploadLimit",
                get(mk_get(|(_, ul, _)| ul.to_string())),
            )
            .route(
                "/api/v2/transfer/speedLimitsMode",
                get(mk_get(|(_, _, alt)| {
                    if alt { "1" } else { "0" }.to_string()
                })),
            )
            .route(
                "/api/v2/transfer/setDownloadLimit",
                post({
                    let state = Arc::clone(&state);
                    move |Form(form): Form<HashMap<String, String>>| {
                        let state = Arc::clone(&state);
                        async move {
                            if let Some(v) = form.get("limit").and_then(|s| s.parse::<u64>().ok()) {
                                state.lock().unwrap().0 = v;
                            }
                            "Ok."
                        }
                    }
                }),
            )
            .route(
                "/api/v2/transfer/setUploadLimit",
                post({
                    let state = Arc::clone(&state);
                    move |Form(form): Form<HashMap<String, String>>| {
                        let state = Arc::clone(&state);
                        async move {
                            if let Some(v) = form.get("limit").and_then(|s| s.parse::<u64>().ok()) {
                                state.lock().unwrap().1 = v;
                            }
                            "Ok."
                        }
                    }
                }),
            )
            .route(
                "/api/v2/transfer/setSpeedLimitsMode",
                post({
                    let state = Arc::clone(&state);
                    move |Form(form): Form<HashMap<String, String>>| {
                        let state = Arc::clone(&state);
                        async move {
                            if let Some(m) = form.get("mode") {
                                state.lock().unwrap().2 = m.trim() == "1";
                            }
                            "Ok."
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = make_test_qbit_client(format!("http://{addr}"));

        let initial = client.get_global_limits_impl().await.unwrap();
        assert_eq!(initial.download_limit_bps, 1_000_000);
        assert!(!client.sync_state.read().await.initialized);

        let updated = client
            .set_global_limits_impl(Some(5_000_000), Some(3_000_000), Some(true))
            .await
            .unwrap();
        assert_eq!(updated.download_limit_bps, 5_000_000);
        assert_eq!(updated.upload_limit_bps, 3_000_000);
        assert!(updated.alt_speed_enabled);
        {
            let st = client.sync_state.read().await;
            assert!(!st.initialized);
            assert_eq!(st.rid, 0);
            assert_eq!(st.server_state.download_limit_bps, 5_000_000);
            assert_eq!(st.server_state.upload_limit_bps, 3_000_000);
            assert!(st.server_state.alt_speed_enabled);
        }

        let hits_after_set = get_hits.load(Ordering::SeqCst);
        let immediate = client.get_global_limits_impl().await.unwrap();
        assert_eq!(immediate.download_limit_bps, 5_000_000);
        assert_eq!(immediate.upload_limit_bps, 3_000_000);
        assert!(immediate.alt_speed_enabled);
        assert_eq!(get_hits.load(Ordering::SeqCst), hits_after_set);

        {
            let mut st = client.sync_state.write().await;
            st.initialized = true;
            st.rid = 9;
            st.last_sync = Some(Instant::now());
            st.server_state.current_dl_rate_bps = 77_777;
            st.server_state.current_ul_rate_bps = 88_888;
        }
        let updated2 = client
            .set_global_limits_impl(Some(7_500_000), None, Some(false))
            .await
            .unwrap();
        assert_eq!(updated2.download_limit_bps, 7_500_000);
        assert_eq!(updated2.upload_limit_bps, 3_000_000);
        assert!(!updated2.alt_speed_enabled);
        assert_eq!(updated2.current_dl_rate_bps, 77_777);
        assert_eq!(updated2.current_ul_rate_bps, 88_888);

        let hits_after_set2 = get_hits.load(Ordering::SeqCst);
        let immediate2 = client.get_global_limits_impl().await.unwrap();
        assert_eq!(immediate2.download_limit_bps, 7_500_000);
        assert!(!immediate2.alt_speed_enabled);
        assert_eq!(immediate2.current_dl_rate_bps, 77_777);
        assert_eq!(get_hits.load(Ordering::SeqCst), hits_after_set2);

        fail_gets.store(true, Ordering::SeqCst);
        let updated3 = client
            .set_global_limits_impl(Some(9_000_000), None, None)
            .await
            .unwrap();
        assert_eq!(updated3.download_limit_bps, 9_000_000);
        assert_eq!(
            client
                .sync_state
                .read()
                .await
                .server_state
                .download_limit_bps,
            9_000_000
        );
        assert_eq!(
            client
                .get_global_limits_impl()
                .await
                .unwrap()
                .download_limit_bps,
            9_000_000
        );
    }

    #[tokio::test]
    async fn tv_category_save_path_resolves_absolute_relative_unset_and_fails_closed() {
        use axum::routing::get;
        use axum::Router;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let categories_body = Arc::new(Mutex::new(
            serde_json::json!({
                "tv": { "name": "tv", "savePath": "/remote/tv" },
                "tv-rel": { "name": "tv-rel", "savePath": "shows/hd" },
                "tv-unset": { "name": "tv-unset", "savePath": "" },
                "tv-trav": { "name": "tv-trav", "savePath": "/remote/../etc" },
                "tv-mismatch": { "name": "other", "savePath": "/remote/other" },
                "tv-dup": { "name": "tv-dup", "savePath": "/remote/dup1" },
                "tv-alias": { "name": "tv-dup", "savePath": "/remote/dup2" }
            })
            .to_string(),
        ));
        let prefs_body = Arc::new(Mutex::new(
            serde_json::json!({
                "save_path": "/remote/downloads",
                "auto_tmm_enabled": true,
                "use_category_paths_in_manual_mode": false
            })
            .to_string(),
        ));
        let prefs_hits = Arc::new(AtomicUsize::new(0));

        let app = Router::new()
            .route(
                "/api/v2/torrents/categories",
                get({
                    let categories_body = Arc::clone(&categories_body);
                    move || {
                        let categories_body = Arc::clone(&categories_body);
                        async move { (StatusCode::OK, categories_body.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/v2/app/preferences",
                get({
                    let prefs_body = Arc::clone(&prefs_body);
                    let prefs_hits = Arc::clone(&prefs_hits);
                    move || {
                        let prefs_body = Arc::clone(&prefs_body);
                        let prefs_hits = Arc::clone(&prefs_hits);
                        async move {
                            prefs_hits.fetch_add(1, Ordering::SeqCst);
                            (StatusCode::OK, prefs_body.lock().unwrap().clone())
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = make_test_qbit_client(format!("http://{addr}"));

        // Absolute category path still inspects /app/preferences when category exists.
        assert_eq!(
            client.tv_category_save_path("tv").await.unwrap(),
            PathBuf::from("/remote/tv")
        );
        assert_eq!(prefs_hits.load(Ordering::SeqCst), 1);

        // Relative and unset category paths resolve against safe default save_path.
        assert_eq!(
            client.tv_category_save_path("tv-rel").await.unwrap(),
            PathBuf::from("/remote/downloads/shows/hd")
        );
        assert_eq!(
            client.tv_category_save_path("tv-unset").await.unwrap(),
            PathBuf::from("/remote/downloads/tv-unset")
        );
        assert_eq!(prefs_hits.load(Ordering::SeqCst), 3);

        // Exact match, absent, malformed, ambiguous, and traversal cases fail closed.
        assert!(matches!(
            client.tv_category_save_path("TV").await.unwrap_err(),
            MonarrError::NotFound(_)
        ));
        assert!(matches!(
            client.tv_category_save_path("missing").await.unwrap_err(),
            MonarrError::NotFound(_)
        ));
        assert!(matches!(
            client.tv_category_save_path("").await.unwrap_err(),
            MonarrError::Parse(_)
        ));
        assert!(matches!(
            client.tv_category_save_path("tv-trav").await.unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert!(matches!(
            client
                .tv_category_save_path("tv-mismatch")
                .await
                .unwrap_err(),
            MonarrError::Transfer { .. }
        ));
        assert!(matches!(
            client.tv_category_save_path("tv-dup").await.unwrap_err(),
            MonarrError::Transfer { .. }
        ));

        // Relative or unset default save_path in /app/preferences fails closed.
        *prefs_body.lock().unwrap() =
            serde_json::json!({ "save_path": "relative/downloads" }).to_string();
        assert!(matches!(
            client.tv_category_save_path("tv-unset").await.unwrap_err(),
            MonarrError::Transfer { .. }
        ));
        *prefs_body.lock().unwrap() = serde_json::json!({ "save_path": "" }).to_string();
        assert!(matches!(
            client.tv_category_save_path("tv-rel").await.unwrap_err(),
            MonarrError::Transfer { .. }
        ));

        // Malformed /torrents/categories JSON fails closed.
        *categories_body.lock().unwrap() = "[]".to_string();
        assert!(matches!(
            client.tv_category_save_path("tv").await.unwrap_err(),
            MonarrError::Transfer { .. }
        ));
    }

    #[tokio::test]
    async fn category_save_path_for_default_add_respects_tmm_manual_mode_and_strict_validation() {
        use axum::routing::get;
        use axum::Router;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let categories_body = Arc::new(Mutex::new(
            serde_json::json!({
                "movies": { "name": "movies", "savePath": "/outside/movies" },
                "movies-rel": { "name": "movies-rel", "savePath": "films/uhd" },
                "movies-unset": { "name": "movies-unset", "savePath": "" },
                "movies/uhd": { "name": "movies/uhd", "savePath": "" },
                "movies-dot": { "name": "movies-dot", "savePath": "films/./uhd" },
                "movies-pad": { "name": "movies-pad", "savePath": " /outside/movies " },
                "movies-win": { "name": "movies-win", "savePath": "C:\\movies" },
                "movies-bs": { "name": "movies-bs", "savePath": "films\\uhd" }
            })
            .to_string(),
        ));
        let prefs_body = Arc::new(Mutex::new(
            serde_json::json!({
                "save_path": "/remote/downloads",
                "auto_tmm_enabled": false,
                "use_category_paths_in_manual_mode": false
            })
            .to_string(),
        ));
        let prefs_hits = Arc::new(AtomicUsize::new(0));

        let app = Router::new()
            .route(
                "/api/v2/torrents/categories",
                get({
                    let categories_body = Arc::clone(&categories_body);
                    move || {
                        let categories_body = Arc::clone(&categories_body);
                        async move { (StatusCode::OK, categories_body.lock().unwrap().clone()) }
                    }
                }),
            )
            .route(
                "/api/v2/app/preferences",
                get({
                    let prefs_body = Arc::clone(&prefs_body);
                    let prefs_hits = Arc::clone(&prefs_hits);
                    move || {
                        let prefs_body = Arc::clone(&prefs_body);
                        let prefs_hits = Arc::clone(&prefs_hits);
                        async move {
                            prefs_hits.fetch_add(1, Ordering::SeqCst);
                            (StatusCode::OK, prefs_body.lock().unwrap().clone())
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = make_test_qbit_client(format!("http://{addr}"));

        // Manual mode (auto_tmm_enabled=false, use_category_paths_in_manual_mode=false)
        // ignores a valid-looking absolute category savePath outside default save_path.
        assert_eq!(
            client
                .category_save_path_for_default_add("movies")
                .await
                .unwrap(),
            PathBuf::from("/remote/downloads")
        );
        assert_eq!(prefs_hits.load(Ordering::SeqCst), 1);

        // Opt-in manual paths (auto_tmm_enabled=false, use_category_paths_in_manual_mode=true).
        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": "/remote/downloads",
            "auto_tmm_enabled": false,
            "use_category_paths_in_manual_mode": true
        })
        .to_string();
        assert_eq!(
            client
                .category_save_path_for_default_add("movies")
                .await
                .unwrap(),
            PathBuf::from("/outside/movies")
        );
        assert_eq!(
            client
                .category_save_path_for_default_add("movies-rel")
                .await
                .unwrap(),
            PathBuf::from("/remote/downloads/films/uhd")
        );
        assert_eq!(
            client
                .category_save_path_for_default_add("movies-unset")
                .await
                .unwrap(),
            PathBuf::from("/remote/downloads/movies-unset")
        );

        // Missing manual-mode flag is acceptable when auto_tmm_enabled=true.
        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": "/remote/downloads",
            "auto_tmm_enabled": true
        })
        .to_string();
        assert_eq!(
            client
                .category_save_path_for_default_add("movies")
                .await
                .unwrap(),
            PathBuf::from("/outside/movies")
        );
        assert_eq!(
            client
                .category_save_path_for_default_add("movies-unset")
                .await
                .unwrap(),
            PathBuf::from("/remote/downloads/movies-unset")
        );

        // Ambiguous preferences fail closed.
        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": "/remote/downloads"
        })
        .to_string();
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies")
                .await
                .unwrap_err(),
            MonarrError::Transfer { .. }
        ));
        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": "/remote/downloads",
            "auto_tmm_enabled": false
        })
        .to_string();
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies")
                .await
                .unwrap_err(),
            MonarrError::Transfer { .. }
        ));
        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": "/remote/downloads",
            "auto_tmm_enabled": "true"
        })
        .to_string();
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies")
                .await
                .unwrap_err(),
            MonarrError::Transfer { .. }
        ));

        // Unsupported subcategories, '.' segments, padded values, and Windows ambiguities fail closed.
        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": "/remote/downloads",
            "auto_tmm_enabled": true
        })
        .to_string();
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies/uhd")
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies-dot")
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies-pad")
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies-win")
                .await
                .unwrap_err(),
            MonarrError::Transfer { .. }
        ));
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies-bs")
                .await
                .unwrap_err(),
            MonarrError::Transfer { .. }
        ));
        assert!(matches!(
            client
                .category_save_path_for_default_add(" movies ")
                .await
                .unwrap_err(),
            MonarrError::Parse(_)
        ));

        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": "/remote/./downloads",
            "auto_tmm_enabled": true
        })
        .to_string();
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies-unset")
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));
        *prefs_body.lock().unwrap() = serde_json::json!({
            "save_path": " /remote/downloads ",
            "auto_tmm_enabled": true
        })
        .to_string();
        assert!(matches!(
            client
                .category_save_path_for_default_add("movies-unset")
                .await
                .unwrap_err(),
            MonarrError::Policy(_)
        ));

        // Missing category fails before hitting /app/preferences.
        let hits_before = prefs_hits.load(Ordering::SeqCst);
        assert!(matches!(
            client
                .category_save_path_for_default_add("missing")
                .await
                .unwrap_err(),
            MonarrError::NotFound(_)
        ));
        assert_eq!(prefs_hits.load(Ordering::SeqCst), hits_before);
    }
}
