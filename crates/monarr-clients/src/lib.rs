pub mod migrate;
mod qbit_control;
pub mod qbit_db_guard;
pub mod qbit_hook;
mod qbit_library;
pub use qbit_library::LibraryManifest;
pub mod qbit_provision;
pub mod qbit_supervisor;
mod qbit_sync;
pub mod qbit_tuner;
pub mod retained;
mod safe_remove;
mod submission;
pub mod transfer_check;
mod transmission_controls;
mod transmission_rpc;
mod transmission_sync;
#[cfg(test)]
mod transmission_tests;
mod verified_output;
pub use verified_output::{recheck_verified_output, verified_output_fingerprint};
#[cfg(feature = "protocol-fixture")]
mod usenet_queue;
/// Legacy SABnzbd/NZBGet protocol fixture for isolated test clients only.
#[cfg(feature = "protocol-fixture")]
#[doc(hidden)]
pub use usenet_queue::UsenetQueueBackend;

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use monarr_core::config::{ExternalClientsConfig, QbittorrentConfig, TransmissionConfig};
use monarr_core::traits::TransferSubmissionError;
use monarr_core::{
    is_immutable_btn_tracker_domain, is_immutable_ptp_tracker_domain, is_prerelease_version,
    is_ptp_qbittorrent_version_whitelisted, is_valid_qbit_api_key, is_valid_share_limits_mode,
    parse_semver_triple, translate_local_to_remote, translate_remote_to_local, AddTransferRequest,
    ClientVersionInfo, DeletePolicy, EventBus, GlobalSpeedLimits, Module, ModuleId, MonarrError,
    MonarrEvent, QbitAddOptions, QbitAddResponse, QbitBatchTransferAction, QbitCapabilities,
    QbitCategory, QbitFleetIpAudit, QbitInstanceIpEntry, QbitInstanceSnapshot, QbitPathVerifyItem,
    QbitPathVerifyReport, QbitQueuePriorityAction, QbitSyncStateKind, QbitVpnHealth, QbitVpnStatus,
    RemotePathMapping, Result, SecretString, TorrentPeerBatch, TransferAction, TransferBackend,
    TransferBackendKind, TransferDeltaCompletion, TransferDetailView, TransferFile,
    TransferFilePriority, TransferInfo, TransferMigrationReport, TransferMigrationRequest,
    TransferSource, TransferState, TransferTuningPatch,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use submission::{Binding, Submission};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

pub use migrate::migrate_transfers;
pub use qbit_sync::SyncMaindataOutput;
pub use safe_remove::{
    FleetPayloadBlocker, FleetPayloadSnapshot, PayloadCheckFailure, RemovalReport,
};

const VERSION_CACHE_TTL: Duration = Duration::from_secs(300);
const QBIT_TRANSFERS_FRESH_TTL: Duration = Duration::from_secs(15);
const QBIT_STALE_MAX_AGE: Duration = Duration::from_secs(300);
const QBIT_FAILURE_COOLDOWN: Duration = Duration::from_secs(15);
const QBIT_FAILURE_COOLDOWN_MAX: Duration = Duration::from_secs(120);
const QBIT_TRANSFERS_FETCH_TIMEOUT: Duration = Duration::from_millis(3000);
const QBIT_VERSION_FETCH_TIMEOUT: Duration = Duration::from_millis(3000);
const QBIT_CONNECT_TIMEOUT: Duration = Duration::from_millis(1200);
const QBIT_GET_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const QBIT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(4);
pub(crate) const QBIT_MAX_JSON_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const QBIT_MAX_CONTROL_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const QBIT_MAX_SMALL_RESPONSE_BYTES: usize = 1024 * 1024;
pub(crate) const QBIT_MAX_BINARY_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const TRANSMISSION_MAX_RPC_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

pub(crate) enum BoundedBodyError {
    Oversized(String),
    Transport(reqwest::Error),
}

pub(crate) fn redirect_error_if_3xx(
    backend: &str,
    endpoint: &str,
    resp: &reqwest::Response,
) -> Result<()> {
    if resp.status().is_redirection() {
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(monarr_core::redact_url_secrets)
            .filter(|s| !s.is_empty());
        let hint = match location {
            Some(loc) => format!(
                "; redirects are refused to prevent credential/cookie leakage — update the configured URL to the canonical endpoint '{loc}'"
            ),
            None => "; redirects are refused to prevent credential/cookie leakage — configure the canonical endpoint URL directly".to_string(),
        };
        return Err(MonarrError::Transfer {
            backend: backend.to_string(),
            message: format!("{endpoint} received redirect HTTP {}{hint}", resp.status()),
        });
    }
    Ok(())
}

pub(crate) async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> std::result::Result<Vec<u8>, BoundedBodyError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(BoundedBodyError::Oversized(format!(
                "{label} Content-Length ({len} bytes) exceeds {max_bytes} byte cap"
            )));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes).min(64 * 1024))
        .unwrap_or_else(|| max_bytes.min(16 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(BoundedBodyError::Transport)? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BoundedBodyError::Oversized(format!(
                "{label} response body exceeded {max_bytes} byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) async fn read_bounded_response_text(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> std::result::Result<String, BoundedBodyError> {
    let bytes = read_bounded_response_bytes(resp, max_bytes, label).await?;
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

fn qbit_backoff_cooldown(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(4);
    let secs = QBIT_FAILURE_COOLDOWN
        .as_secs()
        .saturating_mul(1u64 << shift)
        .min(QBIT_FAILURE_COOLDOWN_MAX.as_secs());
    Duration::from_secs(secs)
}

fn qbit_login_backoff_cooldown(consecutive_failures: u32) -> Duration {
    const SCHEDULE_SECS: &[u64] = &[5, 15, 30, 60, 120];
    let idx = consecutive_failures
        .saturating_sub(1)
        .min((SCHEDULE_SECS.len() - 1) as u32) as usize;
    Duration::from_secs(SCHEDULE_SECS[idx])
}

/// Canonical strict-whitelist private tracker domains and domain-boundary helper re-exported
/// from `monarr-core` (single source of truth).
pub use monarr_core::{
    host_matches_domain, is_strict_whitelist_tracker_domain, STRICT_WHITELIST_TRACKER_DOMAINS,
};

pub fn domain_matches_allowlist(domain: &str, allowlist: &[String]) -> bool {
    allowlist
        .iter()
        .any(|entry| host_matches_domain(domain, entry))
}

fn decode_percent_host_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let decoded = ((hi << 4) | lo) as u8;
            if decoded.is_ascii_control()
                || decoded.is_ascii_whitespace()
                || matches!(decoded, b'%' | b'/' | b'\\' | b'?' | b'#' | b'@')
            {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn extract_tracker_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let authority = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if scheme.is_empty()
            || !scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return None;
        }
        rest.split(['/', '\\', '?', '#']).next().unwrap_or("")
    } else {
        let without_scheme_prefix = trimmed.strip_prefix("//").unwrap_or(trimmed);
        let host_part = without_scheme_prefix
            .split(['/', '\\', '?', '#'])
            .next()
            .unwrap_or("")
            .trim();
        if host_part.is_empty() {
            return None;
        }
        let host_check = host_part.rsplit('@').next().unwrap_or(host_part);
        if !host_check.starts_with('[') {
            if let Some((_, port)) = host_check.rsplit_once(':') {
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
            }
        }
        host_part
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority).trim();
    if host_port.is_empty() || host_port.contains('\\') {
        return None;
    }
    let decoded = if host_port.contains('%') {
        decode_percent_host_component(host_port)?
    } else {
        host_port.to_string()
    };
    if decoded.contains('%')
        || decoded.contains('\\')
        || decoded.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let parsed = url::Url::parse(&format!("http://{decoded}/")).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let norm = parsed
        .host_str()?
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if norm.is_empty() || norm.contains('%') {
        return None;
    }
    Some(norm)
}

fn tracker_hosts_same_family(a: &str, b: &str) -> bool {
    host_matches_domain(a, b)
        || host_matches_domain(b, a)
        || (is_immutable_btn_tracker_domain(a) && is_immutable_btn_tracker_domain(b))
        || (is_immutable_ptp_tracker_domain(a) && is_immutable_ptp_tracker_domain(b))
}

fn canonicalize_external_ip(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches(['[', ']']).trim();
    if trimmed.is_empty() {
        return None;
    }
    let addr: std::net::IpAddr = trimmed.parse().ok()?;
    let canonical = match addr {
        std::net::IpAddr::V4(v4) => std::net::IpAddr::V4(v4),
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(v6)),
    };
    Some(canonical.to_string())
}

fn count_distinct_egress_hosts(endpoints: &[(Option<String>, Option<String>)]) -> usize {
    let mut groups: Vec<std::collections::BTreeSet<String>> = Vec::new();
    let mut unknown_hosts = 0usize;
    for (v4, v6) in endpoints {
        let mut ips = Vec::new();
        if let Some(ip) = v4 {
            ips.push(ip.clone());
        }
        if let Some(ip) = v6 {
            ips.push(ip.clone());
        }
        if ips.is_empty() {
            // Fail closed: an active strict-tracker instance whose external IP is unknown
            // (e.g. Unbound qBittorrent with no BEP-24 report yet, or Transmission) counts
            // conservatively as a distinct host so `known_distinct + unknown_instances > 3` fails closed.
            unknown_hosts += 1;
            continue;
        }
        let mut matched: Vec<usize> = groups
            .iter()
            .enumerate()
            .filter_map(|(idx, g)| ips.iter().any(|ip| g.contains(ip)).then_some(idx))
            .collect();
        if matched.is_empty() {
            groups.push(ips.into_iter().collect());
        } else {
            let primary = matched.remove(0);
            for ip in ips {
                groups[primary].insert(ip);
            }
            for idx in matched.into_iter().rev() {
                let other = groups.remove(idx);
                groups[primary].extend(other);
            }
        }
    }
    groups.len() + unknown_hosts
}

fn push_unique_strict_domain(out: &mut Vec<String>, host: String) {
    if is_strict_whitelist_tracker_domain(&host)
        && !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&host))
    {
        out.push(host);
    }
}

const SWARM_MANIFEST_SCHEME: &str = "monarr-swarm+https://";
const SWARM_INFO_SOURCE_PREFIX: &str = "MONARR-SWARM:";

fn is_swarm_manifest_uri(raw: &str) -> bool {
    raw.trim()
        .get(..SWARM_MANIFEST_SCHEME.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SWARM_MANIFEST_SCHEME))
}

fn is_swarm_metainfo(meta: &TorrentMetainfo) -> bool {
    // Even a malformed, case-changed or non-private copy must not leak to an external client.
    meta.source
        .as_deref()
        .and_then(|s| s.trim_start().get(..SWARM_INFO_SOURCE_PREFIX.len()))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SWARM_INFO_SOURCE_PREFIX))
        || meta
            .all_announce_urls()
            .iter()
            .chain(meta.url_list.iter())
            .any(|s| is_swarm_manifest_uri(s))
}

fn valid_swarm_endpoint(raw: &str) -> bool {
    raw.is_ascii()
        && !raw.contains(['\\', '@'])
        && extract_tracker_host(raw).is_some_and(|host| {
            !is_strict_whitelist_tracker_domain(&host) && !matches!(host.as_str(), "btn" | "ptp")
        })
}

fn validate_swarm_route(req: &AddTransferRequest) -> Result<()> {
    if req.tags.iter().any(|tag| {
        matches!(
            tag.trim().to_ascii_lowercase().as_str(),
            "btn" | "ptp" | "exclusive" | "no-swarm" | "no-mycelium"
        )
    }) || req
        .tracker_hint
        .as_deref()
        .is_some_and(|hint| !hint.trim().is_empty() && !valid_swarm_endpoint(hint))
    {
        return Err(MonarrError::Policy(
            "invalid or excluded private swarm source".into(),
        ));
    }
    let valid = match &req.source {
        TransferSource::Magnet(raw) => {
            let manifest = is_swarm_manifest_uri(raw);
            let parsed = url::Url::parse(raw.trim())
                .map_err(|_| MonarrError::Policy("invalid private swarm URI".into()))?;
            let mut has_manifest = manifest && valid_swarm_endpoint(raw);
            for (key, value) in parsed.query_pairs() {
                if key.eq_ignore_ascii_case("tr") {
                    if manifest || !is_swarm_manifest_uri(&value) || !valid_swarm_endpoint(&value) {
                        return Err(MonarrError::Policy(
                            "mixed or invalid private swarm tracker".into(),
                        ));
                    }
                    has_manifest = true;
                }
            }
            has_manifest && (manifest || parsed.scheme() == "magnet")
        }
        TransferSource::TorrentBytes(raw) => {
            let meta = TorrentMetainfo::from_bytes(raw)?;
            meta.is_private
                && meta
                    .source
                    .as_deref()
                    .is_some_and(|s| s.starts_with(SWARM_INFO_SOURCE_PREFIX))
                && meta.all_announce_urls().is_empty()
                && meta.url_list.is_empty()
        }
        TransferSource::NzbBytes(_) => false,
    };
    if !valid {
        return Err(MonarrError::Policy("invalid private swarm transfer".into()));
    }
    Ok(())
}

fn is_swarm_request(req: &AddTransferRequest) -> bool {
    if req
        .tracker_hint
        .as_deref()
        .is_some_and(is_swarm_manifest_uri)
    {
        return true;
    }
    match &req.source {
        TransferSource::Magnet(uri) => {
            if is_swarm_manifest_uri(uri) {
                return true;
            }
            url::Url::parse(uri.trim()).is_ok_and(|parsed| {
                parsed
                    .query_pairs()
                    .any(|(k, v)| k.eq_ignore_ascii_case("tr") && is_swarm_manifest_uri(&v))
            })
        }
        TransferSource::TorrentBytes(raw) => {
            TorrentMetainfo::from_bytes(raw).is_ok_and(|meta| is_swarm_metainfo(&meta))
        }
        TransferSource::NzbBytes(_) => false,
    }
}

fn strict_whitelist_domains_for_request(
    req: &AddTransferRequest,
    parsed_meta: Option<&TorrentMetainfo>,
) -> Vec<String> {
    let mut domains = Vec::new();
    if let Some(host) = req.tracker_hint.as_deref().and_then(extract_tracker_host) {
        push_unique_strict_domain(&mut domains, host);
    }
    if let Some(meta) = parsed_meta {
        for url in meta.all_announce_urls() {
            if let Some(host) = extract_tracker_host(&url) {
                push_unique_strict_domain(&mut domains, host);
            }
        }
    } else if let TransferSource::TorrentBytes(raw) = &req.source {
        if let Ok(meta) = TorrentMetainfo::from_bytes(raw) {
            for url in meta.all_announce_urls() {
                if let Some(host) = extract_tracker_host(&url) {
                    push_unique_strict_domain(&mut domains, host);
                }
            }
        }
    }
    if let TransferSource::Magnet(uri) = &req.source {
        let trimmed = uri.trim();
        if is_swarm_manifest_uri(trimmed) {
            if let Some(host) = extract_tracker_host(trimmed) {
                push_unique_strict_domain(&mut domains, host);
            }
        }
        if let Ok(parsed_magnet) = url::Url::parse(trimmed) {
            for (k, v) in parsed_magnet.query_pairs() {
                if !k.eq_ignore_ascii_case("tr") {
                    continue;
                }
                if let Some(host) = extract_tracker_host(&v) {
                    push_unique_strict_domain(&mut domains, host);
                }
            }
        }
    }
    domains
}

fn strict_whitelist_domain_for_request(
    req: &AddTransferRequest,
    parsed_meta: Option<&TorrentMetainfo>,
) -> Option<String> {
    strict_whitelist_domains_for_request(req, parsed_meta)
        .into_iter()
        .next()
}

fn secret_fingerprint_tag(parts: &[&str]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    hex::encode(ctx.finish().as_ref())
}

fn validate_strict_private_request_and_metadata(
    req: &AddTransferRequest,
    parsed_meta: Option<&TorrentMetainfo>,
) -> Result<()> {
    let owned_meta = match (parsed_meta, &req.source) {
        (Some(_), _) => None,
        (None, TransferSource::TorrentBytes(raw)) => Some(TorrentMetainfo::from_bytes(raw)?),
        (None, _) => None,
    };
    let meta_ref = parsed_meta.or(owned_meta.as_ref());
    if meta_ref.is_some_and(is_swarm_metainfo)
        || req
            .tracker_hint
            .as_deref()
            .is_some_and(is_swarm_manifest_uri)
        || (meta_ref.is_none() && is_swarm_request(req))
    {
        return Err(MonarrError::Policy(
            "private swarm payload refused by external client".into(),
        ));
    }
    let strict_domains = strict_whitelist_domains_for_request(req, meta_ref);
    let primary_strict = strict_domains.first();

    if let Some(domain) = primary_strict {
        match &req.source {
            TransferSource::Magnet(_) => {
                return Err(MonarrError::Policy(format!(
                    "holding magnet submit on strict private route '{domain}': torrent privacy metadata is unverified prior to swarm contact; provide verified private .torrent metainfo"
                )));
            }
            TransferSource::TorrentBytes(_) => {
                let meta = meta_ref.ok_or_else(|| {
                    MonarrError::Policy(format!(
                        "refusing strict private transfer ({domain}): unable to verify .torrent metainfo"
                    ))
                })?;
                if !meta.is_private {
                    return Err(MonarrError::Policy(format!(
                        "refusing non-private torrent on strict private route '{domain}': metainfo must set private=1"
                    )));
                }
                let announces = meta.all_announce_urls();
                if announces.is_empty() {
                    return Err(MonarrError::Policy(format!(
                        "refusing strict private transfer ({domain}): .torrent metainfo contains no announce URL"
                    )));
                }
                // Every announce URL in a strict private torrent must resolve cleanly and belong
                // to the same strict tracker family (blocks `[landof.tv, passthepopcorn.me]` and
                // `[landof.tv, evil.org]` bypasses).
                for ann in &announces {
                    let ann_host = extract_tracker_host(ann).ok_or_else(|| {
                        MonarrError::Policy(format!(
                            "refusing strict private transfer ({domain}): malformed announce URL"
                        ))
                    })?;
                    if !tracker_hosts_same_family(&ann_host, domain) {
                        return Err(MonarrError::Policy(format!(
                            "refusing mixed/rogue tracker '{ann_host}' on strict private route '{domain}'"
                        )));
                    }
                }
            }
            TransferSource::NzbBytes(_) => {}
        }
    }

    if let Some(meta) = meta_ref {
        if (meta.is_private || primary_strict.is_some()) && req.tracker_hint.is_some() {
            let raw_hint = req.tracker_hint.as_deref().unwrap_or_default().trim();
            if !raw_hint.is_empty() {
                let hint_host = extract_tracker_host(raw_hint).ok_or_else(|| {
                    MonarrError::Policy(format!(
                        "refusing transfer: malformed tracker_hint '{raw_hint}' on private/strict route"
                    ))
                })?;
                let announces = meta.all_announce_urls();
                if announces.is_empty() {
                    return Err(MonarrError::Policy(format!(
                        "mismatched torrent metadata: tracker_hint '{hint_host}' supplied for private torrent without announce URLs"
                    )));
                }
                let matches_hint = if is_strict_whitelist_tracker_domain(&hint_host) {
                    announces.iter().all(|u| {
                        extract_tracker_host(u).is_some_and(|ann_host| {
                            tracker_hosts_same_family(&ann_host, &hint_host)
                        })
                    })
                } else {
                    announces.iter().any(|u| {
                        extract_tracker_host(u).is_some_and(|ann_host| {
                            tracker_hosts_same_family(&ann_host, &hint_host)
                        })
                    })
                };
                if !matches_hint {
                    return Err(MonarrError::Policy(format!(
                        "mismatched torrent metadata: tracker_hint '{hint_host}' disagrees with metainfo announce URLs"
                    )));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct ClientPrivacyAudit {
    pub backend: TransferBackendKind,
    pub client_name: String,
    pub dht_enabled: Option<bool>,
    pub pex_enabled: Option<bool>,
    pub lsd_enabled: Option<bool>,
    pub connectable: Option<bool>,
    pub warnings: Vec<String>,
}

const DENIED_PRIVATE_TRACKER_CLIENTS: &[&str] = &[
    "anacrolix",
    "aria2",
    "atorrent",
    "azureus",
    "vuze",
    "bitspirit",
    "cutetorrent",
    "jstorrent",
    "tixati",
    "transmission-qt",
];

pub(crate) fn is_strict_prerelease_version(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    if [
        "alpha", "beta", "rc", "dev", "git", "pre", "nightly", "snapshot", "canary",
    ]
    .iter()
    .any(|kw| low.contains(kw))
    {
        return true;
    }
    // Real Transmission releases report `"4.0.6 (38c164933e)"` (trailing hex commit hash).
    // Permit ONLY a trailing `" (<7..=40 hex digits>)"` suffix after the numeric version;
    // reject all other whitespace/parenthesized annotations (e.g. `"5.3.1 (beta)"`, `"5.3.1 rc1"`).
    let version_part = if let Some((head, tail)) = trimmed.split_once(' ') {
        let Some(hex_tag) = tail.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
            return true;
        };
        if !(7..=40).contains(&hex_tag.len()) || !hex_tag.bytes().all(|b| b.is_ascii_hexdigit()) {
            return true;
        }
        head
    } else {
        trimmed
    };
    if is_prerelease_version(version_part) {
        return true;
    }
    let core = version_part
        .strip_prefix(['v', 'V'])
        .unwrap_or(version_part)
        .to_ascii_lowercase();
    if core
        .chars()
        .any(|c| c.is_whitespace() || c == '(' || c == ')' || c == '+')
    {
        return true;
    }
    if let Some((_, suffix)) = core.split_once('-') {
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    core.bytes().any(|b| b.is_ascii_alphabetic())
}

fn parse_stable_client_version(
    client_name: &str,
    version: &str,
    tracker_label: &str,
) -> Result<(u32, u32, u32)> {
    let trimmed = version.trim();
    let head = trimmed.split_once(' ').map(|(h, _)| h).unwrap_or(trimmed);
    let stripped = head
        .strip_prefix(['v', 'V'])
        .unwrap_or(head)
        .to_ascii_lowercase();

    if stripped.is_empty() || stripped == "unknown" {
        return Err(MonarrError::Policy(format!(
            "cannot verify external client '{client_name}' version (got '{version}'); strict-whitelist tracker ({tracker_label}) fails closed until '{client_name}' is reachable and reports a whitelisted stable version"
        )));
    }

    // CRITICAL: Scan the ENTIRE version string (never blindly truncate at space/'(') to reject
    // prereleases (`5.3.1 (beta)`, `5.3.1 rc1`, `v5.3.0beta1`, `5.3.1 git`) *before* parsing.
    if is_strict_prerelease_version(trimmed) {
        return Err(MonarrError::Policy(format!(
            "prerelease/dev client '{client_name} {version}' is strictly forbidden on {tracker_label} whitelist"
        )));
    }

    let base = stripped
        .split_once('-')
        .map(|(b, _)| b)
        .unwrap_or(&stripped);
    let parts: Vec<&str> = base.split('.').collect();
    if !(2..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(MonarrError::Policy(format!(
            "unrecognized client version '{client_name} {version}' for {tracker_label} whitelist"
        )));
    }
    let maj = parts[0].parse::<u32>().map_err(|_| {
        MonarrError::Policy(format!(
            "unrecognized client version '{client_name} {version}' for {tracker_label} whitelist"
        ))
    })?;
    let min = parts[1].parse::<u32>().map_err(|_| {
        MonarrError::Policy(format!(
            "unrecognized client version '{client_name} {version}' for {tracker_label} whitelist"
        ))
    })?;
    let patch = match parts.get(2) {
        Some(p) => p.parse::<u32>().map_err(|_| {
            MonarrError::Policy(format!(
                "unrecognized client version '{client_name} {version}' for {tracker_label} whitelist"
            ))
        })?,
        None => 0,
    };
    Ok((maj, min, patch))
}

/// Validate an external BitTorrent client + version against BTN's published Client Whitelist
/// (`rules.php?p=clients`) and explicitly denied client list (`threadid=19520`).
pub fn validate_btn_external_client(client_name: &str, version: &str) -> Result<()> {
    let name_low = client_name.trim().to_ascii_lowercase();

    for denied in DENIED_PRIVATE_TRACKER_CLIENTS {
        if name_low.contains(denied) {
            return Err(MonarrError::Policy(format!(
                "client '{client_name}' is explicitly denied on BTN whitelist (threadid=19520)"
            )));
        }
    }

    let (maj, min, patch) = parse_stable_client_version(client_name, version, "BTN")?;

    let allowed = if name_low.contains("qbittorrent") {
        matches!(
            (maj, min),
            (2, 3..=9) | (3, 0..=3) | (4, 0..=4) | (4, 6) | (5, 0..=3)
        ) || (maj == 4 && min == 5 && (2..=5).contains(&patch))
    } else if name_low.contains("transmission") {
        (maj == 1
            && ((min == 5 && patch == 4)
                || (6..=8).contains(&min)
                || (min == 9 && (patch == 2 || patch == 3))))
            || matches!(maj, 2 | 3)
            || (maj == 4 && min == 0)
            || (maj == 4 && min == 1 && patch <= 4)
    } else if name_low.contains("deluge") {
        (maj == 1 && (min == 21 || min == 22 || min == 3 || (min == 2 && patch == 3)))
            || (maj == 2 && min <= 2)
    } else if name_low.contains("rtorrent") || name_low.contains("libtorrent") {
        maj == 0 && (10..=16).contains(&min)
    } else {
        false
    };

    if !allowed {
        return Err(MonarrError::Policy(format!(
            "client '{client_name} {version}' is NOT on BTN's approved client whitelist (rules.php?p=clients)"
        )));
    }
    Ok(())
}

/// Validate an external BitTorrent client + version against PassThePopcorn's (PTP) exact Client Whitelist:
/// - qBittorrent `4.0–4.3.x, 4.4.0–4.4.5, 4.5.2–4.5.5, 4.6.0–4.6.7, 5.0.0–5.0.5, 5.1.0–5.1.4, 5.2.0–5.2.4, 5.3.x`
/// - Deluge `1.3–2.2.x`
/// - rTorrent `0.13–0.16.x`
/// - Transmission `2.7–2.94, 3.0x, 4.0.0–4.0.5, 4.1.x`
/// - PicoTorrent `0.2.5`
/// - Synapse `1.0`
pub fn validate_ptp_external_client(client_name: &str, version: &str) -> Result<()> {
    let name_low = client_name.trim().to_ascii_lowercase();

    for denied in DENIED_PRIVATE_TRACKER_CLIENTS {
        if name_low.contains(denied) {
            return Err(MonarrError::Policy(format!(
                "client '{client_name}' is explicitly denied on PTP whitelist"
            )));
        }
    }

    let (maj, min, patch) = parse_stable_client_version(client_name, version, "PTP")?;

    let allowed = if name_low.contains("qbittorrent") {
        is_ptp_qbittorrent_version_whitelisted(version)
    } else if name_low.contains("deluge") {
        (maj == 1 && min == 3) || (maj == 2 && min <= 2)
    } else if name_low.contains("rtorrent") {
        maj == 0 && (13..=16).contains(&min)
    } else if name_low.contains("transmission") {
        (maj == 2 && (matches!(min, 7..=9) || (70..=94).contains(&min)))
            || (maj == 3 && min == 0)
            || (maj == 4 && min == 0 && patch <= 5)
            || (maj == 4 && min == 1)
    } else if name_low.contains("picotorrent") {
        (maj, min, patch) == (0, 2, 5)
    } else if name_low.contains("synapse") {
        maj == 1 && min == 0
    } else {
        false
    };

    if !allowed {
        return Err(MonarrError::Policy(format!(
            "client '{client_name} {version}' is NOT on PTP's approved client whitelist"
        )));
    }
    Ok(())
}

/// Dispatch strict-whitelist client validation to the exact per-tracker ruleset
/// (PTP vs BTN). Non-strict trackers return `Ok(())`.
pub fn validate_strict_whitelist_client_for_tracker(
    tracker_host: &str,
    client_name: &str,
    version: &str,
) -> Result<()> {
    if is_immutable_ptp_tracker_domain(tracker_host) {
        validate_ptp_external_client(client_name, version)
    } else if is_immutable_btn_tracker_domain(tracker_host) {
        validate_btn_external_client(client_name, version)
    } else {
        Ok(())
    }
}

type QbitFileCache = Arc<RwLock<HashMap<(String, PathBuf), Vec<TransferFile>>>>;
type QbitVersionCache = Arc<RwLock<Option<(Instant, ClientVersionInfo)>>>;
type QbitCapabilitiesCache = Arc<RwLock<Option<(Instant, QbitCapabilities)>>>;
type QbitVpnCache = Arc<RwLock<Option<(Instant, QbitVpnStatus)>>>;
type QbitPeersCache = Arc<tokio::sync::Mutex<Option<(Instant, Vec<TorrentPeerBatch>)>>>;
type RouterVersionCache = Arc<RwLock<Option<(Instant, Vec<ClientVersionInfo>)>>>;
type QbitTransferSnapshotCache = Arc<RwLock<Option<(Instant, Vec<TransferInfo>)>>>;
type QbitGlobalLimitsCache = Arc<RwLock<Option<(Instant, GlobalSpeedLimits)>>>;

struct ResetBoolOnDrop(Arc<AtomicBool>);

impl Drop for ResetBoolOnDrop {
    fn drop(&mut self) {
        self.0.store(false, AtomicOrdering::SeqCst);
    }
}

/// A move, queued verification or loading fast-resume data can all be
/// displayed as checking. None proves that a piece recheck actually ran.
pub fn observed_piece_recheck(t: &TransferInfo) -> bool {
    t.state == TransferState::Checking
        && matches!(
            (t.backend, t.client_state.as_deref()),
            (
                TransferBackendKind::Qbittorrent,
                Some("checkingDL" | "checkingUP")
            ) | (TransferBackendKind::Transmission, Some("2"))
        )
}

fn qbit_has_forbidden_path_syntax(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().contains(&b'\0')
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
}

fn qbit_trimmed_nonempty_path(path: &Path) -> Option<&Path> {
    if let Some(s) = path.to_str() {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| Path::new(trimmed))
    } else {
        (!path.as_os_str().is_empty()).then_some(path)
    }
}

fn qbit_completion_path_for_transfer(transfer: &TransferInfo) -> Option<PathBuf> {
    let sp_path = qbit_trimmed_nonempty_path(&transfer.save_path);
    if let Some(cp) = transfer.content_path.as_ref() {
        let cp_path = qbit_trimmed_nonempty_path(cp)?;
        if qbit_has_forbidden_path_syntax(cp_path) || cp_path.file_name().is_none() {
            return None;
        }
        if sp_path.is_some_and(|sp| cp_path == sp) {
            return None;
        }
        return Some(cp_path.to_path_buf());
    }

    if sp_path.is_some_and(qbit_has_forbidden_path_syntax) {
        return None;
    }
    if let Some(file) = transfer.files.iter().find(|f| {
        f.priority != TransferFilePriority::DoNotDownload
            && f.progress >= 1.0
            && qbit_trimmed_nonempty_path(&f.path).is_some_and(|p| {
                !qbit_has_forbidden_path_syntax(p)
                    && p.file_name().is_some()
                    && sp_path.is_none_or(|sp| p != sp)
            })
    }) {
        return qbit_trimmed_nonempty_path(&file.path).map(Path::to_path_buf);
    }

    let sp = sp_path?;
    let name = transfer.name.trim();
    if name.is_empty() || name.contains('\0') {
        return None;
    }
    let name_path = Path::new(name);
    name_path
        .file_name()
        .filter(|n| *n == name_path.as_os_str())
        .map(|n| sp.join(n))
}

/// Return a transfer-scoped path, never a shared download directory. NZB
/// subjects aren't filenames, so their finalized file list is authoritative.
pub fn completion_path_for_transfer(transfer: &TransferInfo) -> Option<PathBuf> {
    if transfer.backend == TransferBackendKind::Qbittorrent {
        return qbit_completion_path_for_transfer(transfer);
    }
    let root = &transfer.save_path;
    let scoped = |path: &PathBuf| {
        !path.as_os_str().is_empty()
            && path != root
            && path.file_name().is_some()
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
    };
    if let Some(path) = transfer.content_path.as_ref().filter(|p| scoped(p)) {
        return Some(path.clone());
    }
    if let Some(file) = transfer.files.iter().find(|f| {
        f.priority != TransferFilePriority::DoNotDownload && f.progress >= 1.0 && scoped(&f.path)
    }) {
        return Some(file.path.clone());
    }
    if transfer.backend == TransferBackendKind::Usenet || root.as_os_str().is_empty() {
        return None;
    }
    let name = Path::new(&transfer.name);
    name.file_name()
        .filter(|n| *n == name.as_os_str())
        .map(|n| root.join(n))
}

// ---- qBittorrent WebUI API v2 Adapter ----

#[derive(Clone)]
pub struct QbittorrentBackend {
    backend_name: String,
    cfg: Arc<StdRwLock<QbittorrentConfig>>,
    /// Monotonic authentication epoch (`0` = unauthenticated, `>0` = logged-in session generation).
    auth_epoch: Arc<AtomicU64>,
    login_mutex: Arc<tokio::sync::Mutex<()>>,
    /// Dedicated cookie-jar clients `(pooled, fresh)`; rotated on URL/credential change.
    cookie_clients: Arc<StdRwLock<(Client, Client)>>,
    http_stateless: Client,
    http_stateless_fresh: Client,
    /// Bumped on URL/credential/mapping changes so contended async caches always flush before read.
    config_gen: Arc<AtomicU64>,
    caches_cleared_gen: Arc<AtomicU64>,
    file_cache: QbitFileCache,
    library_inventory: qbit_library::Inventory,
    /// Looked-up `private` flags by hash, for clients that do not report the field.
    /// Privacy is part of the hash, so an entry never goes stale.
    privacy_cache: Arc<StdRwLock<HashMap<String, bool>>>,
    version_cache: QbitVersionCache,
    capabilities_cache: QbitCapabilitiesCache,
    vpn_cache: QbitVpnCache,
    version_refresh_cooldown: Arc<RwLock<Option<Instant>>>,
    version_consecutive_failures: Arc<AtomicU32>,
    version_refresh_inflight: Arc<AtomicBool>,
    last_known_transfers: QbitTransferSnapshotCache,
    transfer_refresh_cooldown: Arc<RwLock<Option<Instant>>>,
    transfer_consecutive_failures: Arc<AtomicU32>,
    transfer_refresh_inflight: Arc<AtomicBool>,
    globe_peers_cache: QbitPeersCache,
    global_limits_cache: QbitGlobalLimitsCache,
    sync_state: Arc<RwLock<qbit_sync::QbitSyncState>>,
    completion_events: Arc<StdRwLock<Option<EventBus>>>,
    sync_mutex: Arc<tokio::sync::Mutex<()>>,
    peer_sync_locks: Arc<StdRwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    sync_reset_pending: Arc<AtomicBool>,
    login_backoff: Arc<RwLock<Option<(Instant, u32)>>>,
    route_caps_tag: Arc<StdRwLock<Option<String>>>,
    vpn_policy: Arc<StdRwLock<(bool, Option<String>)>>,
    egress_router: Arc<StdRwLock<Option<WeakTransferRouter>>>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub(crate) struct QbitTorrentJson {
    pub(crate) hash: String,
    pub(crate) name: String,
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) category: String,
    #[serde(default)]
    pub(crate) tags: String,
    #[serde(default)]
    pub(crate) save_path: String,
    #[serde(default)]
    pub(crate) content_path: String,
    #[serde(default)]
    pub(crate) size: u64,
    #[serde(default)]
    pub(crate) downloaded: u64,
    #[serde(default)]
    pub(crate) uploaded: u64,
    #[serde(default)]
    pub(crate) dlspeed: u64,
    #[serde(default)]
    pub(crate) upspeed: u64,
    #[serde(default)]
    pub(crate) progress: f64,
    #[serde(default)]
    pub(crate) ratio: f64,
    #[serde(default)]
    pub(crate) seeding_time: u64,
    #[serde(default)]
    pub(crate) added_on: i64,
    #[serde(default)]
    pub(crate) completion_on: i64,
    #[serde(default)]
    pub(crate) tracker: String,
    #[serde(default, rename = "private")]
    pub(crate) is_private: Option<bool>,
    #[serde(default)]
    pub(crate) last_activity: i64,
    #[serde(default)]
    pub(crate) ratio_limit: Option<f64>,
    #[serde(default)]
    pub(crate) seeding_time_limit: Option<i64>,
    #[serde(default)]
    pub(crate) inactive_seeding_time_limit: Option<i64>,
    #[serde(default)]
    pub(crate) infohash_v2: Option<String>,
    #[serde(default)]
    pub(crate) eta: Option<i64>,
    #[serde(default)]
    pub(crate) num_seeds: Option<i64>,
    #[serde(default)]
    pub(crate) num_leechs: Option<i64>,
    #[serde(default)]
    pub(crate) num_complete: Option<i64>,
    #[serde(default)]
    pub(crate) num_incomplete: Option<i64>,
    #[serde(default)]
    pub(crate) priority: Option<i64>,
    #[serde(default)]
    pub(crate) availability: Option<f64>,
    #[serde(default)]
    pub(crate) amount_left: Option<u64>,
    #[serde(default)]
    pub(crate) auto_tmm: Option<bool>,
    #[serde(default)]
    pub(crate) dl_limit: Option<i64>,
    #[serde(default)]
    pub(crate) up_limit: Option<i64>,
    #[serde(default)]
    pub(crate) force_start: Option<bool>,
    #[serde(default)]
    pub(crate) seq_dl: Option<bool>,
    #[serde(default)]
    pub(crate) f_l_piece_prio: Option<bool>,
    #[serde(default)]
    pub(crate) super_seeding: Option<bool>,
    #[serde(default)]
    pub(crate) time_active: Option<u64>,
    #[serde(default)]
    pub(crate) root_path: Option<String>,
    #[serde(default)]
    pub(crate) download_path: Option<String>,
    #[serde(default)]
    pub(crate) comment: Option<String>,
    #[serde(default)]
    pub(crate) popularity: Option<f64>,
    #[serde(default)]
    pub(crate) has_metadata: Option<bool>,
    #[serde(default)]
    pub(crate) reannounce: Option<i64>,
    #[serde(default)]
    pub(crate) share_limit_action: Option<String>,
    #[serde(default)]
    pub(crate) share_limits_mode: Option<String>,
    #[serde(default)]
    pub(crate) has_tracker_warning: Option<bool>,
    #[serde(default)]
    pub(crate) has_tracker_error: Option<bool>,
    #[serde(default)]
    pub(crate) has_other_announce_error: Option<bool>,
    #[serde(default)]
    pub(crate) created_by: Option<String>,
    #[serde(default)]
    pub(crate) creation_date: Option<i64>,
    #[serde(default)]
    pub(crate) piece_size: Option<u64>,
    #[serde(default)]
    pub(crate) pieces_have: Option<u64>,
    #[serde(default)]
    pub(crate) pieces_num: Option<u64>,
    #[serde(default)]
    pub(crate) total_wasted: Option<u64>,
    #[serde(default)]
    pub(crate) error: Option<String>,
    #[serde(default)]
    pub(crate) connections_count: Option<i64>,
    /// Inline trackers returned by `torrents/info?includeTrackers=true` (`WebAPI >= 2.11.4`).
    #[serde(default)]
    pub(crate) trackers: Option<Vec<QbitTrackerJson>>,
    /// Inline files returned by `torrents/info?includeFiles=true` (`WebAPI >= 2.11.8`).
    #[serde(default)]
    pub(crate) files: Option<Vec<QbitFileJson>>,
}

fn default_file_prio() -> u8 {
    1
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct QbitFileJson {
    #[serde(default)]
    pub(crate) index: Option<usize>,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) size: u64,
    #[serde(default)]
    pub(crate) progress: f64,
    #[serde(default = "default_file_prio")]
    pub(crate) priority: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct QbitTrackerJson {
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) status: i64,
    #[serde(default)]
    pub(crate) tier: serde_json::Value,
    #[serde(default)]
    pub(crate) num_peers: Option<i64>,
    #[serde(default)]
    pub(crate) num_seeds: Option<i64>,
    #[serde(default)]
    pub(crate) num_leeches: Option<i64>,
    #[serde(default)]
    pub(crate) msg: String,
    #[serde(default)]
    pub(crate) next_announce: Option<i64>,
    #[serde(default)]
    pub(crate) min_announce: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct QbitBuildInfoJson {
    #[serde(default)]
    libtorrent: Option<String>,
}

pub(crate) fn parse_tracker_tier(val: &serde_json::Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        Some(n)
    } else if let Some(s) = val.as_str() {
        s.trim().parse::<i64>().ok()
    } else {
        None
    }
}

fn reset_sync_path_rid(path: &str) -> Option<(String, Option<String>)> {
    if path.starts_with("/api/v2/sync/maindata?rid=") && path != "/api/v2/sync/maindata?rid=0" {
        return Some(("/api/v2/sync/maindata?rid=0".to_string(), None));
    }
    if let Some(rest) = path.strip_prefix("/api/v2/sync/torrentPeers?hash=") {
        if let Some((hash, rid_str)) = rest.split_once("&rid=") {
            if rid_str != "0" && !hash.is_empty() {
                return Some((
                    format!("/api/v2/sync/torrentPeers?hash={hash}&rid=0"),
                    Some(hash.to_ascii_lowercase()),
                ));
            }
        }
    }
    None
}

fn is_transient_qbit_transport_error(err: &reqwest::Error) -> bool {
    err.is_request() || err.is_connect() || err.is_body() || err.is_timeout()
}

fn format_qbit_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error as _;
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let detail = cause.to_string();
        if !detail.is_empty() && !msg.contains(&detail) {
            msg.push_str(": ");
            msg.push_str(&detail);
        }
        source = cause.source();
    }
    msg
}

impl QbittorrentBackend {
    fn build_cookie_clients(audit_concurrency: usize) -> Result<(Client, Client)> {
        let cookie_jar = Arc::new(reqwest::cookie::Jar::default());
        let resolver =
            Arc::new(monarr_kernel::http::SsrfValidatingResolver::allow_private_block_metadata());
        let http = Client::builder()
            .no_proxy()
            .cookie_provider(Arc::clone(&cookie_jar))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::clone(&resolver))
            .pool_max_idle_per_host(audit_concurrency.clamp(1, 8))
            .pool_idle_timeout(Some(QBIT_POOL_IDLE_TIMEOUT))
            .connect_timeout(QBIT_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        let http_fresh = Client::builder()
            .no_proxy()
            .cookie_provider(cookie_jar)
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .pool_max_idle_per_host(0)
            .connect_timeout(QBIT_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        Ok((http, http_fresh))
    }

    pub(crate) fn cookie_client(&self, fresh: bool) -> Client {
        let guard = self
            .cookie_clients
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if fresh {
            guard.1.clone()
        } else {
            guard.0.clone()
        }
    }

    pub(crate) async fn flush_stale_config_caches(&self) {
        let target = self.config_gen.load(AtomicOrdering::Acquire);
        if self.caches_cleared_gen.load(AtomicOrdering::Acquire) >= target {
            return;
        }
        *self.login_backoff.write().await = None;
        *self.version_cache.write().await = None;
        *self.capabilities_cache.write().await = None;
        *self.vpn_cache.write().await = None;
        *self.version_refresh_cooldown.write().await = None;
        *self.global_limits_cache.write().await = None;
        *self.globe_peers_cache.lock().await = None;
        self.sync_state.write().await.reset();
        self.sync_reset_pending.store(false, AtomicOrdering::SeqCst);
        self.file_cache.write().await.clear();
        self.peer_sync_locks
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self
            .route_caps_tag
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self.last_known_transfers.write().await = None;
        *self.transfer_refresh_cooldown.write().await = None;
        self.caches_cleared_gen
            .fetch_max(target, AtomicOrdering::Release);
    }

    pub fn new(cfg: QbittorrentConfig) -> Result<Self> {
        let _ = monarr_core::validate_qbit_instance_url(&cfg.url)?;
        let cookie_clients = Self::build_cookie_clients(cfg.audit_concurrency)?;
        let resolver =
            Arc::new(monarr_kernel::http::SsrfValidatingResolver::allow_private_block_metadata());
        let http_stateless = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::clone(&resolver))
            .pool_max_idle_per_host(cfg.audit_concurrency.clamp(1, 8))
            .pool_idle_timeout(Some(QBIT_POOL_IDLE_TIMEOUT))
            .connect_timeout(QBIT_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        let http_stateless_fresh = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .pool_max_idle_per_host(0)
            .connect_timeout(QBIT_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        let backend_name = cfg.effective_instance_id();
        let init_req_vpn = cfg.require_vpn_bound;
        let init_exp_iface = cfg.require_vpn_interface.clone();
        let backend = Self {
            backend_name,
            cfg: Arc::new(StdRwLock::new(cfg)),
            auth_epoch: Arc::new(AtomicU64::new(0)),
            login_mutex: Arc::new(tokio::sync::Mutex::new(())),
            cookie_clients: Arc::new(StdRwLock::new(cookie_clients)),
            http_stateless,
            http_stateless_fresh,
            config_gen: Arc::new(AtomicU64::new(0)),
            caches_cleared_gen: Arc::new(AtomicU64::new(0)),
            file_cache: Arc::new(RwLock::new(HashMap::new())),
            library_inventory: Default::default(),
            privacy_cache: Default::default(),
            version_cache: Arc::new(RwLock::new(None)),
            capabilities_cache: Arc::new(RwLock::new(None)),
            vpn_cache: Arc::new(RwLock::new(None)),
            version_refresh_cooldown: Arc::new(RwLock::new(None)),
            version_consecutive_failures: Arc::new(AtomicU32::new(0)),
            version_refresh_inflight: Arc::new(AtomicBool::new(false)),
            last_known_transfers: Arc::new(RwLock::new(None)),
            transfer_refresh_cooldown: Arc::new(RwLock::new(None)),
            transfer_consecutive_failures: Arc::new(AtomicU32::new(0)),
            transfer_refresh_inflight: Arc::new(AtomicBool::new(false)),
            globe_peers_cache: Arc::new(tokio::sync::Mutex::new(None)),
            global_limits_cache: Arc::new(RwLock::new(None)),
            sync_state: Arc::new(RwLock::new(qbit_sync::QbitSyncState::default())),
            completion_events: Arc::new(StdRwLock::new(None)),
            sync_mutex: Arc::new(tokio::sync::Mutex::new(())),
            peer_sync_locks: Arc::new(StdRwLock::new(HashMap::new())),
            sync_reset_pending: Arc::new(AtomicBool::new(false)),
            login_backoff: Arc::new(RwLock::new(None)),
            route_caps_tag: Arc::new(StdRwLock::new(None)),
            vpn_policy: Arc::new(StdRwLock::new((false, None))),
            egress_router: Arc::new(StdRwLock::new(None)),
        };
        backend.set_vpn_policy(init_req_vpn, init_exp_iface);
        Ok(backend)
    }

    /// Configure mandatory VPN interface binding policy for this qBittorrent instance.
    /// When `require_vpn_bound` is `true` or `expected_interface` is `Some(...)`,
    /// transfer submissions and resumes fail closed if qBittorrent is `Unbound`,
    /// `Unknown`, bound to a different interface, or unreachable on VPN preflight.
    pub fn with_vpn_policy(
        self,
        require_vpn_bound: bool,
        expected_interface: Option<String>,
    ) -> Self {
        self.set_vpn_policy(require_vpn_bound, expected_interface);
        self
    }

    pub fn set_vpn_policy(&self, require_vpn_bound: bool, expected_interface: Option<String>) {
        // An explicitly configured wildcard cannot disable a binding check.
        let clean_iface = expected_interface.map(|s| s.trim().to_string());
        let require = require_vpn_bound || clean_iface.is_some();
        *self.vpn_policy.write().unwrap_or_else(|e| e.into_inner()) = (require, clean_iface);
        if let Ok(mut vc) = self.vpn_cache.try_write() {
            *vc = None;
        }
    }

    pub fn vpn_policy(&self) -> (bool, Option<String>) {
        self.vpn_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_route_caps_tag(&self, caps: &QbitCapabilities) {
        let lt = caps.libtorrent_version.as_deref().unwrap_or("");
        *self
            .route_caps_tag
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(format!(
            "{}|{}|{}|{}",
            caps.app_version, caps.webapi_version, lt, caps.supports_bearer_api_key
        ));
    }

    pub(crate) async fn invalidate_trust_caches(&self) {
        self.library_inventory.clear();
        *self.version_cache.write().await = None;
        *self.capabilities_cache.write().await = None;
        *self.vpn_cache.write().await = None;
        *self.version_refresh_cooldown.write().await = None;
        *self
            .route_caps_tag
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn cfg(&self) -> QbittorrentConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn try_update_config(&self, next: QbittorrentConfig) -> Result<()> {
        monarr_core::validate_qbit_instance_url(&next.url)?;
        self.apply_validated_config(next);
        Ok(())
    }

    fn apply_validated_config(&self, next: QbittorrentConfig) {
        let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        let connection_changed = g.url != next.url
            || g.username != next.username
            || g.password.expose_secret() != next.password.expose_secret()
            || g.api_key.as_ref().map(|s| s.expose_secret())
                != next.api_key.as_ref().map(|s| s.expose_secret());
        let mappings_changed = g.path_mappings != next.path_mappings;
        if connection_changed || mappings_changed {
            self.library_inventory.clear();
            let new_gen = self.config_gen.fetch_add(1, AtomicOrdering::AcqRel) + 1;
            let mut all_cleared = true;
            if connection_changed {
                if let Ok(fresh_clients) = Self::build_cookie_clients(next.audit_concurrency) {
                    *self
                        .cookie_clients
                        .write()
                        .unwrap_or_else(|e| e.into_inner()) = fresh_clients;
                }
                self.auth_epoch.store(0, AtomicOrdering::SeqCst);
                if let Ok(mut lb) = self.login_backoff.try_write() {
                    *lb = None;
                } else {
                    all_cleared = false;
                }
                if let Ok(mut vc) = self.version_cache.try_write() {
                    *vc = None;
                } else {
                    all_cleared = false;
                }
                if let Ok(mut cc) = self.capabilities_cache.try_write() {
                    *cc = None;
                } else {
                    all_cleared = false;
                }
                if let Ok(mut vpc) = self.vpn_cache.try_write() {
                    *vpc = None;
                } else {
                    all_cleared = false;
                }
                if let Ok(mut cd) = self.version_refresh_cooldown.try_write() {
                    *cd = None;
                } else {
                    all_cleared = false;
                }
                self.version_consecutive_failures
                    .store(0, AtomicOrdering::Relaxed);
                if let Ok(mut glc) = self.global_limits_cache.try_write() {
                    *glc = None;
                } else {
                    all_cleared = false;
                }
                if let Ok(mut gp) = self.globe_peers_cache.try_lock() {
                    *gp = None;
                } else {
                    all_cleared = false;
                }
                self.sync_reset_pending.store(true, AtomicOrdering::SeqCst);
                if let Ok(mut st) = self.sync_state.try_write() {
                    st.reset();
                    self.sync_reset_pending.store(false, AtomicOrdering::SeqCst);
                } else {
                    all_cleared = false;
                }
                if let Ok(mut fc) = self.file_cache.try_write() {
                    fc.clear();
                } else {
                    all_cleared = false;
                }
                if let Ok(mut locks) = self.peer_sync_locks.try_write() {
                    locks.clear();
                } else {
                    all_cleared = false;
                }
                if let Ok(mut rct) = self.route_caps_tag.try_write() {
                    *rct = None;
                } else {
                    all_cleared = false;
                }
            }
            if let Ok(mut snap) = self.last_known_transfers.try_write() {
                *snap = None;
            } else {
                all_cleared = false;
            }
            if let Ok(mut cd) = self.transfer_refresh_cooldown.try_write() {
                *cd = None;
            } else {
                all_cleared = false;
            }
            if all_cleared {
                self.caches_cleared_gen
                    .fetch_max(new_gen, AtomicOrdering::Release);
            }
            self.transfer_consecutive_failures
                .store(0, AtomicOrdering::Relaxed);
        }
        let next_req_vpn = next.require_vpn_bound;
        let next_exp_iface = next.require_vpn_interface.clone();
        *g = next;
        drop(g);
        self.set_vpn_policy(next_req_vpn, next_exp_iface);
    }

    pub fn update_config(&self, next: QbittorrentConfig) {
        if let Err(err) = self.try_update_config(next) {
            warn!(backend = %self.backend_name, error = %err, "refusing invalid qBittorrent config update");
        }
    }

    pub(crate) async fn fetch_transfer_by_hash_live(
        &self,
        info_hash: &str,
    ) -> Result<Option<TransferInfo>> {
        let needle = info_hash.trim().to_ascii_lowercase();
        if !matches!(needle.len(), 40 | 64) || !needle.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(MonarrError::Parse(format!(
                "invalid torrent hash '{info_hash}' for live lookup"
            )));
        }
        self.ensure_auth().await?;
        let path = format!("/api/v2/torrents/info?hashes={needle}");
        let body = self
            .get_json_or_text_with_retry_timeout(&path, QBIT_TRANSFERS_FETCH_TIMEOUT)
            .await?;
        let rows: Vec<QbitTorrentJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from {path}: {e}"),
            })?;
        Ok(rows
            .into_iter()
            .find(|r| r.hash.eq_ignore_ascii_case(&needle))
            .map(|r| Self::to_transfer_info(r, self.instance_id())))
    }

    pub(crate) async fn ensure_hash_mutation_allowed(&self, info_hash: &str) -> Result<()> {
        retained::check_write(info_hash)?;
        let cfg = self.cfg();
        if let Some(o) = monarr_core::movie_owner::current()? {
            if self.instance_id() == o.instance_id {
                // Never let a batch alias or a category edit remove the ownership marker.
                if !matches!(info_hash.len(), 40 | 64)
                    || !info_hash.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(monarr_core::movie_owner::denied());
                }
                let row = self
                    .fetch_transfer_by_hash_live(info_hash)
                    .await?
                    .ok_or_else(monarr_core::movie_owner::denied)?;
                if row.category.as_deref().is_some_and(|c| o.reserved(c))
                    || row.save_path.starts_with(&o.save_path)
                {
                    return Err(monarr_core::movie_owner::denied());
                }
            }
        }
        if !cfg.read_only {
            return Ok(());
        }
        if cfg.allowed_write_categories.is_empty() {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        if let Ok(Some(t)) =
            Ok::<_, MonarrError>(match self.fetch_transfer_by_hash_live(info_hash).await {
                Ok(row) => row,
                Err(MonarrError::Parse(_)) => None,
                Err(e) => return Err(e),
            })
        {
            if t.category.as_deref().is_some_and(|cat| {
                cfg.allowed_write_categories
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(cat))
            }) {
                return Ok(());
            }
        }
        Err(MonarrError::Policy(
            "backend is configured read_only; mutation refused".into(),
        ))
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.cfg().url.trim_end_matches('/'))
    }

    pub(crate) fn has_cookie_credentials(&self) -> bool {
        let cfg = self.cfg();
        !cfg.username.is_empty() || !cfg.password.is_empty()
    }

    /// Return the validated `qbt_<28>` API key if configured; fails closed only when an
    /// invalid key is provided without cookie fallback credentials.
    pub(crate) fn configured_api_key(&self) -> Result<Option<String>> {
        let cfg = self.cfg();
        let Some(ref secret) = cfg.api_key else {
            return Ok(None);
        };
        let key = secret.expose_secret().trim();
        if key.is_empty() {
            return Ok(None);
        }
        if is_valid_qbit_api_key(key) {
            return Ok(Some(key.to_string()));
        }
        if !cfg.username.is_empty() || !cfg.password.is_empty() {
            warn!(
                backend = %self.backend_name,
                "ignoring malformed qBittorrent api_key (expected 'qbt_' + 28 alphanumeric chars = 32 chars); falling back to username/password cookie session"
            );
            return Ok(None);
        }
        Err(MonarrError::Config(
            "invalid qBittorrent api_key format: must be 'qbt_' followed by 28 ASCII alphanumeric characters (32 total)".into(),
        ))
    }

    pub(crate) async fn should_use_bearer_for_stateless(&self) -> Result<Option<String>> {
        let Some(key) = self.configured_api_key()? else {
            return Ok(None);
        };
        let caps = self.cached_capabilities().await;
        if let Some(c) = caps {
            if !c.supports_bearer_api_key && self.has_cookie_credentials() {
                return Ok(None);
            }
        }
        Ok(Some(key))
    }

    pub(crate) async fn supports_x_api_key_fallback(&self) -> bool {
        self.cached_capabilities()
            .await
            .is_none_or(|c| c.supports_x_api_key_header)
    }

    pub(crate) fn apply_api_key_header(
        req: reqwest::RequestBuilder,
        key: &str,
        use_x_api_key: bool,
    ) -> reqwest::RequestBuilder {
        if use_x_api_key {
            req.header("X-API-Key", key)
        } else {
            req.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
        }
    }

    pub(crate) async fn ensure_auth(&self) -> Result<()> {
        self.ensure_auth_with_timeout(QBIT_GET_REQUEST_TIMEOUT)
            .await
    }

    pub(crate) async fn ensure_auth_with_timeout(&self, request_timeout: Duration) -> Result<()> {
        if self.should_use_bearer_for_stateless().await?.is_some() {
            return Ok(());
        }
        self.ensure_cookie_auth_with_timeout(request_timeout).await
    }

    /// Authenticate the dedicated cookie session used for stateful `sync/maindata`,
    /// `sync/torrentPeers`, and metadata caches so external Bearer callers never clobber
    /// qBittorrent's single shared `APIKeyBasedWebSession` `rid`.
    /// When no username/password is configured and only a valid `api_key` is present,
    /// returns `Ok(())` so callers fall back to serialized `Bearer` auth.
    pub(crate) async fn ensure_cookie_auth_with_timeout(
        &self,
        request_timeout: Duration,
    ) -> Result<()> {
        self.flush_stale_config_caches().await;
        let cfg = self.cfg();
        if cfg.username.is_empty() && cfg.password.is_empty() {
            // Still validate API key format when api_key-only.
            let _ = self.configured_api_key()?;
            return Ok(());
        }
        if self.auth_epoch.load(AtomicOrdering::SeqCst) > 0 {
            return Ok(());
        }
        self.login_with_timeout(request_timeout).await
    }

    pub(crate) async fn get_json_or_text_with_retry(&self, path: &str) -> Result<String> {
        self.get_json_or_text_with_retry_timeout(path, QBIT_GET_REQUEST_TIMEOUT)
            .await
    }

    pub(crate) async fn get_json_or_text_with_retry_timeout(
        &self,
        path: &str,
        request_timeout: Duration,
    ) -> Result<String> {
        let is_sync_path = path.starts_with("/api/v2/sync/");
        self.get_json_or_text_inner(path, request_timeout, is_sync_path)
            .await
    }

    /// Perform a GET request either via stateless Bearer API key (`>= 2.14.1`, with optional
    /// `X-API-Key` fallback on `>= 2.17.0` and cookie fallback if credentials exist) or via
    /// the dedicated cookie session (`prefer_cookie_session = true` for `sync/*`).
    pub(crate) async fn get_json_or_text_inner(
        &self,
        path: &str,
        request_timeout: Duration,
        prefer_cookie_session: bool,
    ) -> Result<String> {
        let mut effective_path = path.to_string();
        let mut auth_retried = false;
        let mut x_api_key_tried = false;
        let mut transport_retried = false;
        let has_creds = self.has_cookie_credentials();
        let api_key = if prefer_cookie_session && has_creds {
            None
        } else {
            self.should_use_bearer_for_stateless().await?
        };
        let mut using_api_key = api_key.is_some();

        loop {
            self.flush_stale_config_caches().await;
            let url = self.endpoint(&effective_path);
            let failed_epoch = self.auth_epoch.load(AtomicOrdering::SeqCst);
            let cookie_client = if !using_api_key {
                Some(self.cookie_client(transport_retried))
            } else {
                None
            };
            let client = match (&cookie_client, transport_retried) {
                (Some(c), _) => c,
                (None, false) => &self.http_stateless,
                (None, true) => &self.http_stateless_fresh,
            };
            let mut req = client.get(&url).timeout(request_timeout);
            if using_api_key {
                if let Some(ref key) = api_key {
                    req = Self::apply_api_key_header(req, key, x_api_key_tried);
                }
            }
            if transport_retried {
                req = req.header(reqwest::header::CONNECTION, "close");
            }

            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(e) => {
                    if !transport_retried && is_transient_qbit_transport_error(&e) {
                        transport_retried = true;
                        debug!(
                            backend = %self.backend_name,
                            path = %effective_path,
                            error = %format_qbit_reqwest_error(&e),
                            "qBittorrent GET transient transport error; retrying once on fresh connection"
                        );
                        continue;
                    }
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format_qbit_reqwest_error(&e),
                    });
                }
            };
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
                    let relogged = self.relogin_if_stale(failed_epoch, request_timeout).await?;
                    if relogged {
                        if let Some((reset_path, peer_hash)) = reset_sync_path_rid(&effective_path)
                        {
                            let mut st = self.sync_state.write().await;
                            match peer_hash {
                                None => st.rid = 0,
                                Some(h) => {
                                    if let Some(entry) = st.peer_sync.get_mut(&h) {
                                        entry.rid = 0;
                                    }
                                }
                            }
                            effective_path = reset_path;
                        }
                    }
                    continue;
                }
                if !using_api_key && !auth_retried && has_creds {
                    auth_retried = true;
                    let relogged = self.relogin_if_stale(failed_epoch, request_timeout).await?;
                    if relogged {
                        if let Some((reset_path, peer_hash)) = reset_sync_path_rid(&effective_path)
                        {
                            let mut st = self.sync_state.write().await;
                            match peer_hash {
                                None => st.rid = 0,
                                Some(h) => {
                                    if let Some(entry) = st.peer_sync.get_mut(&h) {
                                        entry.rid = 0;
                                    }
                                }
                            }
                            effective_path = reset_path;
                        }
                    }
                    continue;
                }
                if using_api_key && !has_creds {
                    return Err(MonarrError::Policy(format!(
                        "{effective_path} rejected API key credentials (HTTP {status}); rotate or reconfigure credentials"
                    )));
                }
            }
            redirect_error_if_3xx("qbittorrent", &effective_path, &resp)?;
            if !status.is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{effective_path} HTTP {status}"),
                });
            }
            match read_bounded_response_text(resp, QBIT_MAX_JSON_RESPONSE_BYTES, &effective_path)
                .await
            {
                Ok(text) => return Ok(text),
                Err(BoundedBodyError::Oversized(msg)) => return Err(MonarrError::Policy(msg)),
                Err(BoundedBodyError::Transport(e)) => {
                    if !transport_retried && is_transient_qbit_transport_error(&e) {
                        transport_retried = true;
                        debug!(
                            backend = %self.backend_name,
                            path = %effective_path,
                            error = %format_qbit_reqwest_error(&e),
                            "qBittorrent GET body read failed; retrying once on fresh connection"
                        );
                        continue;
                    }
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "{effective_path} body read failed: {}",
                            format_qbit_reqwest_error(&e)
                        ),
                    });
                }
            }
        }
    }

    async fn fetch_client_version(&self) -> Result<ClientVersionInfo> {
        self.ensure_auth_with_timeout(QBIT_VERSION_FETCH_TIMEOUT)
            .await?;
        let app_version = self
            .get_json_or_text_with_retry_timeout("/api/v2/app/version", QBIT_VERSION_FETCH_TIMEOUT)
            .await?
            .trim()
            .to_string();
        let api_version = self
            .get_json_or_text_with_retry_timeout(
                "/api/v2/app/webapiVersion",
                QBIT_VERSION_FETCH_TIMEOUT,
            )
            .await
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let engine_version = match self
            .get_json_or_text_with_retry_timeout(
                "/api/v2/app/buildInfo",
                QBIT_VERSION_FETCH_TIMEOUT,
            )
            .await
        {
            Ok(body) => serde_json::from_str::<QbitBuildInfoJson>(&body)
                .ok()
                .and_then(|b| b.libtorrent)
                .map(|lt| lt.trim().to_string())
                .filter(|lt| !lt.is_empty())
                .map(|lt| format!("libtorrent {lt}")),
            Err(_) => None,
        };
        let cfg = self.cfg();
        let client_name = match &cfg.id {
            Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
            _ => "qBittorrent".to_string(),
        };
        Ok(ClientVersionInfo {
            backend: TransferBackendKind::Qbittorrent,
            instance_id: self.instance_id().to_string(),
            client_name,
            app_version: if app_version.is_empty() {
                "unknown".into()
            } else {
                app_version
            },
            api_version,
            engine_version,
            read_only: cfg.read_only,
            reachable: true,
            error: None,
        })
    }

    async fn record_login_auth_failure(&self) -> Duration {
        let mut guard = self.login_backoff.write().await;
        let fails = guard.as_ref().map_or(0, |(_, n)| *n).saturating_add(1);
        *guard = Some((Instant::now(), fails));
        qbit_login_backoff_cooldown(fails)
    }

    async fn login_with_timeout(&self, request_timeout: Duration) -> Result<()> {
        let _ = self.relogin_if_stale_inner(None, request_timeout).await?;
        Ok(())
    }

    pub(crate) async fn relogin_if_stale(
        &self,
        failed_epoch: u64,
        request_timeout: Duration,
    ) -> Result<bool> {
        self.relogin_if_stale_inner(Some(failed_epoch), request_timeout)
            .await
    }

    async fn relogin_if_stale_inner(
        &self,
        failed_epoch: Option<u64>,
        request_timeout: Duration,
    ) -> Result<bool> {
        // All clones share the cookie jar. Single-flight login by epoch prevents concurrent
        // 403s from double-logging in and clobbering the fresh SID or sync/maindata cursor.
        let _login = self.login_mutex.lock().await;
        let cur_epoch = self.auth_epoch.load(AtomicOrdering::SeqCst);
        match failed_epoch {
            None if cur_epoch > 0 => return Ok(false),
            Some(fe) if cur_epoch > 0 && cur_epoch != fe => return Ok(false),
            _ => {}
        }
        {
            let guard = self.login_backoff.read().await;
            if let Some((last_fail, fails)) = *guard {
                let cooldown = qbit_login_backoff_cooldown(fails);
                if last_fail.elapsed() < cooldown {
                    let remaining = cooldown
                        .saturating_sub(last_fail.elapsed())
                        .as_secs()
                        .max(1);
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "qBittorrent login in backoff cooldown ({remaining}s remaining) to prevent WebUI IP ban; check credentials or update config"
                        ),
                    });
                }
            }
        }
        let cfg = self.cfg();
        for attempt in 0..2 {
            let client = self.cookie_client(attempt > 0);
            let mut req = client
                .post(self.endpoint("/api/v2/auth/login"))
                .timeout(request_timeout)
                .form(&[
                    ("username", cfg.username.as_str()),
                    ("password", cfg.password.expose_secret()),
                ]);
            if attempt > 0 {
                req = req.header(reqwest::header::CONNECTION, "close");
            }
            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(e) if attempt == 0 && is_transient_qbit_transport_error(&e) => {
                    debug!(
                        backend = %self.backend_name,
                        error = %format_qbit_reqwest_error(&e),
                        "qBittorrent login transient transport error; retrying once on fresh connection"
                    );
                    continue;
                }
                Err(e) => {
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!("login request failed: {}", format_qbit_reqwest_error(&e)),
                    });
                }
            };
            if matches!(
                resp.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ) {
                let status = resp.status();
                let cd = self.record_login_auth_failure().await;
                let detail = if status == StatusCode::UNAUTHORIZED {
                    "invalid qBittorrent credentials (HTTP 401 Unauthorized"
                } else {
                    "login HTTP 403 Forbidden (WebUI IP ban or rejected login"
                };
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!(
                        "{detail}; backing off {}s to prevent WebUI IP ban)",
                        cd.as_secs()
                    ),
                });
            }
            redirect_error_if_3xx("qbittorrent", "/api/v2/auth/login", &resp)?;
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("login HTTP {}", resp.status()),
                });
            }
            let body = match read_bounded_response_text(
                resp,
                QBIT_MAX_SMALL_RESPONSE_BYTES,
                "/api/v2/auth/login",
            )
            .await
            {
                Ok(text) => text,
                Err(BoundedBodyError::Oversized(msg)) => return Err(MonarrError::Policy(msg)),
                Err(BoundedBodyError::Transport(e)) => {
                    if attempt == 0 && is_transient_qbit_transport_error(&e) {
                        continue;
                    }
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "login response body read failed: {}",
                            format_qbit_reqwest_error(&e)
                        ),
                    });
                }
            };
            let trimmed_body = body.trim();
            if trimmed_body.eq_ignore_ascii_case("Fails.") {
                let cd = self.record_login_auth_failure().await;
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!(
                        "invalid qBittorrent credentials (backing off {}s to prevent WebUI IP ban)",
                        cd.as_secs()
                    ),
                });
            }
            if !trimmed_body.eq_ignore_ascii_case("Ok.") {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: "unexpected qBittorrent login response body (expected 'Ok.')".into(),
                });
            }
            *self.login_backoff.write().await = None;
            let next_epoch = cur_epoch.wrapping_add(1).max(1);
            self.auth_epoch.store(next_epoch, AtomicOrdering::SeqCst);
            return Ok(true);
        }
        Err(MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: "login failed after transient transport retry".into(),
        })
    }

    pub(crate) fn map_state(s: &str) -> TransferState {
        match s {
            "downloading" | "metaDL" | "forcedMetaDL" | "forcedDL" | "stalledDL" => {
                TransferState::Downloading
            }
            "uploading" | "forcedUP" | "stalledUP" => TransferState::Seeding,
            "pausedDL" | "pausedUP" | "stoppedDL" | "stoppedUP" => TransferState::Paused,
            "checkingDL" | "checkingUP" | "checkingResumeData" | "moving" => {
                TransferState::Checking
            }
            "error" | "missingFiles" => TransferState::Error,
            _ => TransferState::Queued,
        }
    }

    pub(crate) fn map_qbit_files(rows: Vec<QbitFileJson>, save_path: &Path) -> Vec<TransferFile> {
        rows.into_iter()
            .enumerate()
            .map(|(i, f)| TransferFile {
                index: f.index.unwrap_or(i),
                path: save_path.join(&f.name),
                size_bytes: f.size,
                verified_bytes: ((f.size as f64) * f.progress.clamp(0.0, 1.0)).round() as u64,
                progress: f.progress,
                priority: TransferFilePriority::from_u8(f.priority)
                    .unwrap_or(TransferFilePriority::Normal),
            })
            .collect()
    }

    pub(crate) fn summarize_qbit_trackers(
        rows: &[QbitTrackerJson],
    ) -> (Option<String>, Option<String>) {
        let mut fallback_domain: Option<String> = None;
        let mut non_working_msg: Option<String> = None;
        let mut any_msg: Option<String> = None;
        for tr in rows {
            if tr.url.starts_with("**[")
                || parse_tracker_tier(&tr.tier).is_some_and(|tier| tier < 0)
            {
                continue;
            }
            if fallback_domain.is_none() {
                fallback_domain = extract_tracker_host(&tr.url);
            }
            let msg = tr.msg.trim();
            if !msg.is_empty() {
                if tr.status != 2 && non_working_msg.is_none() {
                    non_working_msg = Some(monarr_core::redact_embedded_urls(msg));
                }
                if any_msg.is_none() {
                    any_msg = Some(monarr_core::redact_embedded_urls(msg));
                }
            }
        }
        (fallback_domain, non_working_msg.or(any_msg))
    }

    pub(crate) fn to_transfer_info(q: QbitTorrentJson, instance_id: &str) -> TransferInfo {
        let tracker_domain = url::Url::parse(&q.tracker)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
        let tags = q
            .tags
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let save_path_buf = PathBuf::from(&q.save_path);
        let inline_tracker_summary = q
            .trackers
            .as_deref()
            .map(Self::summarize_qbit_trackers)
            .unwrap_or((None, None));
        let tracker_domain = tracker_domain.or(inline_tracker_summary.0);
        let tracker_status = inline_tracker_summary.1;
        let files = if let Some(inline_files) = q.files.filter(|v| !v.is_empty()) {
            Self::map_qbit_files(inline_files, &save_path_buf)
        } else if q.content_path.is_empty() {
            Vec::new()
        } else {
            vec![TransferFile {
                path: PathBuf::from(&q.content_path),
                size_bytes: q.size,
                verified_bytes: ((q.size as f64) * q.progress.clamp(0.0, 1.0)).round() as u64,
                progress: q.progress,
                ..Default::default()
            }]
        };
        let content_path = (!q.content_path.is_empty()).then(|| PathBuf::from(&q.content_path));
        let root_path = q
            .root_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let download_path = q
            .download_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        TransferInfo {
            id: q.hash.to_ascii_lowercase(),
            info_hash: q.hash.to_ascii_lowercase(),
            name: q.name,
            backend: TransferBackendKind::Qbittorrent,
            instance_id: instance_id.to_string(),
            state: Self::map_state(&q.state),
            is_private: q.is_private.unwrap_or_else(|| {
                tracker_domain
                    .as_deref()
                    .is_some_and(is_strict_whitelist_tracker_domain)
            }),
            tracker_domain,
            tracker_status,
            category: if q.category.is_empty() {
                None
            } else {
                Some(q.category)
            },
            tags,
            save_path: save_path_buf,
            total_bytes: q.size,
            downloaded_bytes: q.downloaded,
            uploaded_bytes: q.uploaded,
            download_rate_bps: q.dlspeed,
            upload_rate_bps: q.upspeed,
            progress: q.progress,
            ratio: q.ratio,
            seed_time_secs: q.seeding_time,
            added_at: DateTime::from_timestamp(q.added_on, 0).unwrap_or_else(Utc::now),
            completed_at: if q.completion_on > 0 {
                DateTime::from_timestamp(q.completion_on, 0)
            } else {
                None
            },
            files,
            last_activity_at: (q.last_activity > 0)
                .then(|| DateTime::from_timestamp(q.last_activity, 0))
                .flatten(),
            ratio_limit: q.ratio_limit.filter(|&v| v >= -1.0),
            seeding_time_limit_mins: q.seeding_time_limit.filter(|&v| v >= -1),
            inactive_seeding_time_limit_mins: q.inactive_seeding_time_limit.filter(|&v| v >= -1),
            client_state: Some(q.state),
            eta_secs: q.eta,
            num_seeds: q.num_seeds,
            num_leechs: q.num_leechs,
            num_complete: q.num_complete,
            num_incomplete: q.num_incomplete,
            availability: q.availability,
            amount_left: q.amount_left,
            auto_tmm: q.auto_tmm,
            dl_limit_bps: q.dl_limit,
            up_limit_bps: q.up_limit,
            force_start: q.force_start,
            sequential_download: q.seq_dl,
            first_last_piece_prio: q.f_l_piece_prio,
            super_seeding: q.super_seeding,
            time_active_secs: q.time_active,
            root_path,
            content_path,
            download_path,
            comment: q
                .comment
                .filter(|s| !s.trim().is_empty())
                .map(|c| monarr_core::redact_embedded_urls(&c)),
            popularity: q.popularity,
            has_metadata: q.has_metadata,
            reannounce_secs: q.reannounce,
            share_limit_action: q.share_limit_action,
            share_limits_mode: q.share_limits_mode,
            has_tracker_warning: q.has_tracker_warning,
            has_tracker_error: q.has_tracker_error,
            has_other_announce_error: q.has_other_announce_error,
            created_by: q.created_by.filter(|s| !s.trim().is_empty()),
            creation_date: q.creation_date.filter(|&d| d > 0),
            piece_size: q.piece_size.filter(|&n| n > 0),
            pieces_have: q.pieces_have,
            pieces_num: q.pieces_num.filter(|&n| n > 0),
            total_wasted: q.total_wasted,
            error_message: q
                .error
                .filter(|s| !s.trim().is_empty())
                .map(|s| monarr_core::redact_embedded_urls(&s)),
            queue_position: q.priority.filter(|&p| p > 0),
            // qBittorrent 5.0.4 reports "" on v1-only torrents. Keep any
            // nonempty signal, including malformed data, for the handoff guard.
            monarr_verified: None,
            monarr_import_pending: false,
            monarr_verify_progress: None,
            info_hash_v2: q.infohash_v2.filter(|hash| !hash.is_empty()),
        }
    }

    /// Get real file manifests for read-only library matching. Never fan out
    /// into one call per torrent on clients that omit inline files.
    pub async fn library_manifests(&self, hashes: &[String]) -> Result<Vec<TransferInfo>> {
        self.ensure_auth().await?;
        let mut url = String::from("/api/v2/torrents/info?includeFiles=true");
        if !hashes.is_empty() {
            if hashes
                .iter()
                .any(|h| !matches!(h.len(), 40 | 64) || !h.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(MonarrError::Parse("Invalid torrent hash".into()));
            }
            url.push_str("&hashes=");
            url.push_str(&hashes.join("%7C"));
        }
        let body = self.get_json_or_text_with_retry(&url).await?;
        let rows: Vec<QbitTorrentJson> = serde_json::from_str(&body)
            .map_err(|_| MonarrError::Network("Invalid torrent inventory".into()))?;
        // Ambiguity must be detected before filtering metadata-only rows.
        let mut unique = HashSet::new();
        let mut duplicates = HashSet::new();
        for row in &rows {
            let hash = row.hash.to_ascii_lowercase();
            if !unique.insert(hash.clone()) {
                duplicates.insert(hash);
            }
        }
        Ok(rows
            .into_iter()
            .filter(|r| !duplicates.contains(&r.hash.to_ascii_lowercase()))
            .filter(|r| r.files.as_ref().is_some_and(|f| !f.is_empty()))
            .map(|r| Self::to_transfer_info(r, self.instance_id()))
            .collect())
    }

    async fn fetch_and_cache_files(
        &self,
        info_hash: &str,
        save_path: &std::path::Path,
        progress: f64,
    ) -> Result<Vec<TransferFile>> {
        let path = format!("/api/v2/torrents/files?hash={info_hash}");
        let body = self.get_json_or_text_with_retry(&path).await?;
        let rows: Vec<QbitFileJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from {path}: {e}"),
            })?;
        let files: Vec<TransferFile> = rows
            .into_iter()
            .enumerate()
            .map(|(i, f)| TransferFile {
                index: f.index.unwrap_or(i),
                path: save_path.join(&f.name),
                size_bytes: f.size,
                verified_bytes: ((f.size as f64) * f.progress.clamp(0.0, 1.0)).round() as u64,
                progress: f.progress,
                priority: TransferFilePriority::from_u8(f.priority)
                    .unwrap_or(TransferFilePriority::Normal),
            })
            .collect();
        if progress >= 1.0 && !files.is_empty() {
            self.file_cache.write().await.insert(
                (info_hash.to_string(), save_path.to_path_buf()),
                files.clone(),
            );
        }
        Ok(files)
    }

    async fn fetch_tracker_details(
        &self,
        info_hash: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let path = format!("/api/v2/torrents/trackers?hash={info_hash}");
        let body = self.get_json_or_text_with_retry(&path).await?;
        let rows: Vec<QbitTrackerJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from {path}: {e}"),
            })?;

        Ok(Self::summarize_qbit_trackers(&rows))
    }

    async fn fetch_transfers_live(&self) -> Result<Vec<TransferInfo>> {
        self.ensure_cookie_auth_with_timeout(QBIT_TRANSFERS_FETCH_TIMEOUT)
            .await?;
        let sync_result = {
            let _sync_guard = self.sync_mutex.lock().await;
            if self.sync_reset_pending.swap(false, AtomicOrdering::SeqCst) {
                self.sync_state.write().await.reset();
            }
            let rid = self.sync_state.read().await.rid;
            let sync_path = format!("/api/v2/sync/maindata?rid={rid}");
            match self
                .get_json_or_text_inner(&sync_path, QBIT_TRANSFERS_FETCH_TIMEOUT, true)
                .await
            {
                Ok(body) => {
                    if self.apply_maindata_body(&body).await.is_ok() {
                        self.cached_transfers(QBIT_TRANSFERS_FRESH_TTL)
                            .await
                            .map(Ok)
                    } else {
                        None
                    }
                }
                Err(MonarrError::Transfer { message, .. })
                    if message.contains("HTTP 404") || message.contains("HTTP 405") =>
                {
                    None
                }
                Err(e) => Some(Err(e)),
            }
        };
        if let Some(res) = sync_result {
            return res;
        }

        self.ensure_auth_with_timeout(QBIT_TRANSFERS_FETCH_TIMEOUT)
            .await?;
        let body = self
            .get_json_or_text_with_retry_timeout(
                "/api/v2/torrents/info",
                QBIT_TRANSFERS_FETCH_TIMEOUT,
            )
            .await?;
        let rows: Vec<QbitTorrentJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from qBittorrent: {e}"),
            })?;
        let instance_id = self.instance_id();
        Ok(rows
            .into_iter()
            .map(|q| Self::to_transfer_info(self.with_known_privacy(q), instance_id))
            .collect())
    }

    /// Fetch transfer list with optional inline trackers (`includeTrackers=true`, `>= 2.11.4`)
    /// and files (`includeFiles=true`, `>= 2.11.8`), automatically falling back to bounded
    /// per-torrent hydration on older WebAPI releases or when qBit omits inline collections.
    pub async fn list_transfers_hydrated(
        &self,
        include_trackers: bool,
        include_files: bool,
    ) -> Result<Vec<TransferInfo>> {
        self.list_transfers_hydrated_with_strictness(include_trackers, include_files, false)
            .await
    }

    async fn list_transfers_hydrated_with_strictness(
        &self,
        include_trackers: bool,
        include_files: bool,
        require_complete: bool,
    ) -> Result<Vec<TransferInfo>> {
        self.list_transfers_hydrated_scoped(include_trackers, include_files, require_complete, None)
            .await
    }

    async fn list_transfers_hydrated_scoped(
        &self,
        include_trackers: bool,
        include_files: bool,
        require_complete: bool,
        hashes_filter: Option<&[String]>,
    ) -> Result<Vec<TransferInfo>> {
        self.ensure_auth().await?;
        let caps = self.ensure_capabilities().await.ok();
        let req_trackers =
            include_trackers && caps.as_ref().is_some_and(|c| c.supports_include_trackers);
        let req_files = include_files && caps.as_ref().is_some_and(|c| c.supports_include_files);

        let mut query = Vec::new();
        if req_trackers {
            query.push("includeTrackers=true".to_string());
        }
        if req_files {
            query.push("includeFiles=true".to_string());
        }
        let post_filter: Option<HashSet<String>> = if let Some(raw_hashes) = hashes_filter {
            let mut seen = HashSet::new();
            let mut unique = Vec::new();
            for raw in raw_hashes {
                let norm = raw.trim().to_ascii_lowercase();
                if !norm.is_empty() && seen.insert(norm.clone()) {
                    unique.push(norm);
                }
            }
            if unique.is_empty() {
                return Ok(Vec::new());
            }
            let valid_hex = unique.len() <= 32
                && unique.iter().all(|h| {
                    (1..=64).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit())
                });
            if valid_hex {
                query.push(format!("hashes={}", unique.join("%7C")));
            }
            Some(seen)
        } else {
            None
        };
        let path = if query.is_empty() {
            "/api/v2/torrents/info".to_string()
        } else {
            format!("/api/v2/torrents/info?{}", query.join("&"))
        };
        let body = self.get_json_or_text_with_retry(&path).await?;
        let mut rows: Vec<QbitTorrentJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from {path}: {e}"),
            })?;
        if let Some(ref wanted) = post_filter {
            rows.retain(|r| wanted.contains(&r.hash.trim().to_ascii_lowercase()));
        }
        if require_complete {
            self.resolve_missing_privacy(&mut rows).await;
        }

        let instance_id = self.instance_id().to_string();
        let mut out = Vec::with_capacity(rows.len());
        let mut need_files_idx = Vec::new();
        let mut need_trackers_idx = Vec::new();

        for (idx, q) in rows.into_iter().enumerate() {
            let has_inline_files = q.files.as_ref().is_some_and(|f| !f.is_empty());
            let has_inline_trackers = q.trackers.is_some();
            let has_metadata = q.has_metadata.unwrap_or(true);
            let info = Self::to_transfer_info(q, &instance_id);
            if include_files && has_inline_files && info.progress >= 1.0 {
                self.file_cache.write().await.insert(
                    (info.info_hash.clone(), info.save_path.clone()),
                    info.files.clone(),
                );
            }
            if include_files && !has_inline_files && has_metadata {
                need_files_idx.push(idx);
            }
            if include_trackers && !has_inline_trackers {
                need_trackers_idx.push(idx);
            }
            out.push(info);
        }

        if !need_files_idx.is_empty() || !need_trackers_idx.is_empty() {
            let need_files_set: HashSet<usize> = need_files_idx.into_iter().collect();
            let need_trackers_set: HashSet<usize> = need_trackers_idx.into_iter().collect();
            let items: Vec<(usize, String, PathBuf, f64, bool, bool)> = out
                .iter()
                .enumerate()
                .filter(|(i, _)| need_files_set.contains(i) || need_trackers_set.contains(i))
                .map(|(i, t)| {
                    (
                        i,
                        t.info_hash.clone(),
                        t.save_path.clone(),
                        t.progress,
                        need_files_set.contains(&i),
                        need_trackers_set.contains(&i),
                    )
                })
                .collect();
            let concurrency = self.cfg().audit_concurrency.clamp(1, 4);
            let hydrated = stream::iter(items)
                .map(
                    |(idx, hash, save_path, progress, want_f, want_t)| async move {
                        let files_res = if want_f {
                            // A rename within the same save root keeps both cache keys.
                            // Removal must re-fetch when inline files were unavailable.
                            if progress >= 1.0 && !require_complete {
                                let key = (hash.clone(), save_path.clone());
                                let cached = self.file_cache.read().await.get(&key).cloned();
                                if let Some(cached) = cached {
                                    Some(Ok(cached))
                                } else {
                                    Some(
                                        match tokio::time::timeout(
                                            Duration::from_secs(3),
                                            self.fetch_and_cache_files(&hash, &save_path, progress),
                                        )
                                        .await
                                        {
                                            Ok(res) => res,
                                            Err(_) => Err(MonarrError::Transfer {
                                                backend: "qbittorrent".into(),
                                                message: format!(
                                                    "incomplete inventory: /torrents/files timed out for '{hash}'"
                                                ),
                                            }),
                                        },
                                    )
                                }
                            } else {
                                Some(
                                    match tokio::time::timeout(
                                        Duration::from_secs(3),
                                        self.fetch_and_cache_files(&hash, &save_path, progress),
                                    )
                                    .await
                                    {
                                        Ok(res) => res,
                                        Err(_) => Err(MonarrError::Transfer {
                                            backend: "qbittorrent".into(),
                                            message: format!(
                                                "incomplete inventory: /torrents/files timed out for '{hash}'"
                                            ),
                                        }),
                                    },
                                )
                            }
                        } else {
                            None
                        };
                        let tracker_res = if want_t {
                            Some(
                                match tokio::time::timeout(
                                    Duration::from_secs(3),
                                    self.fetch_tracker_details(&hash),
                                )
                                .await
                                {
                                    Ok(res) => res,
                                    Err(_) => Err(MonarrError::Transfer {
                                        backend: "qbittorrent".into(),
                                        message: format!(
                                            "incomplete inventory: /torrents/trackers timed out for '{hash}'"
                                        ),
                                    }),
                                },
                            )
                        } else {
                            None
                        };
                        (idx, hash, files_res, tracker_res)
                    },
                )
                .buffer_unordered(concurrency)
                .collect::<Vec<_>>()
                .await;
            for (idx, hash, files_res, tracker_res) in hydrated {
                let t = &mut out[idx];
                if let Some(res) = files_res {
                    match res {
                        Ok(files) => {
                            if require_complete
                                && files.is_empty()
                                && t.total_bytes > 0
                                && t.has_metadata != Some(false)
                            {
                                return Err(MonarrError::Transfer {
                                    backend: "qbittorrent".into(),
                                    message: format!(
                                        "incomplete inventory: /torrents/files returned 0 files for '{hash}'"
                                    ),
                                });
                            }
                            if !files.is_empty() {
                                t.files = files;
                            }
                        }
                        Err(e) => {
                            if require_complete {
                                return Err(MonarrError::Transfer {
                                    backend: "qbittorrent".into(),
                                    message: format!(
                                        "incomplete inventory: /torrents/files failed for '{hash}': {e}"
                                    ),
                                });
                            }
                            warn!(hash = %hash, error = %e, "qBittorrent /torrents/files failed (isolated)");
                        }
                    }
                }
                if let Some(res) = tracker_res {
                    match res {
                        Ok((dom, status)) => {
                            if t.tracker_domain.is_none() {
                                if let Some(d) = dom {
                                    t.tracker_domain = Some(d);
                                }
                            }
                            if let Some(s) = status {
                                t.tracker_status = Some(s);
                            }
                        }
                        Err(e) => {
                            if require_complete {
                                return Err(MonarrError::Transfer {
                                    backend: "qbittorrent".into(),
                                    message: format!(
                                        "incomplete inventory: /torrents/trackers failed for '{hash}': {e}"
                                    ),
                                });
                            }
                            warn!(hash = %hash, error = %e, "qBittorrent /torrents/trackers failed (isolated)");
                        }
                    }
                }
            }
        }

        Ok(out)
    }

    fn spawn_transfer_refresh(&self) {
        if self
            .transfer_refresh_inflight
            .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _reset = ResetBoolOnDrop(Arc::clone(&this.transfer_refresh_inflight));
            match tokio::time::timeout(QBIT_TRANSFERS_FETCH_TIMEOUT, this.fetch_transfers_live())
                .await
            {
                Ok(Ok(items)) => {
                    *this.last_known_transfers.write().await = Some((Instant::now(), items));
                    *this.transfer_refresh_cooldown.write().await = None;
                    this.transfer_consecutive_failures
                        .store(0, AtomicOrdering::Relaxed);
                }
                Ok(Err(e)) => {
                    let fails = this
                        .transfer_consecutive_failures
                        .fetch_add(1, AtomicOrdering::Relaxed)
                        .saturating_add(1);
                    let cd = qbit_backoff_cooldown(fails);
                    warn!(backend = %this.backend_name, error = %e, cooldown_secs = cd.as_secs(), "qBittorrent background list_transfers failed; tripping cooldown");
                    *this.transfer_refresh_cooldown.write().await = Some(Instant::now());
                }
                Err(_) => {
                    let fails = this
                        .transfer_consecutive_failures
                        .fetch_add(1, AtomicOrdering::Relaxed)
                        .saturating_add(1);
                    let cd = qbit_backoff_cooldown(fails);
                    warn!(backend = %this.backend_name, cooldown_secs = cd.as_secs(), "qBittorrent background list_transfers timed out; tripping cooldown");
                    *this.transfer_refresh_cooldown.write().await = Some(Instant::now());
                }
            }
        });
    }

    fn unreachable_version_info(&self, err_msg: String) -> ClientVersionInfo {
        let cfg = self.cfg();
        let client_name = match &cfg.id {
            Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
            _ => "qBittorrent".to_string(),
        };
        ClientVersionInfo {
            backend: TransferBackendKind::Qbittorrent,
            instance_id: self.instance_id().to_string(),
            client_name,
            app_version: "unknown".into(),
            api_version: None,
            engine_version: None,
            read_only: cfg.read_only,
            reachable: false,
            error: Some(err_msg),
        }
    }

    async fn fetch_client_version_bounded(&self) -> ClientVersionInfo {
        match tokio::time::timeout(QBIT_VERSION_FETCH_TIMEOUT, self.fetch_client_version()).await {
            Ok(Ok(info)) => {
                *self.version_cache.write().await = Some((Instant::now(), info.clone()));
                *self.version_refresh_cooldown.write().await = None;
                self.version_consecutive_failures
                    .store(0, AtomicOrdering::Relaxed);
                info
            }
            Ok(Err(e)) => {
                let info = self.unreachable_version_info(e.to_string());
                *self.version_cache.write().await = Some((Instant::now(), info.clone()));
                *self.version_refresh_cooldown.write().await = Some(Instant::now());
                self.version_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                info
            }
            Err(_) => {
                let info =
                    self.unreachable_version_info("qBittorrent client_version timed out".into());
                *self.version_cache.write().await = Some((Instant::now(), info.clone()));
                *self.version_refresh_cooldown.write().await = Some(Instant::now());
                self.version_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                info
            }
        }
    }

    fn spawn_version_refresh(&self) {
        if self
            .version_refresh_inflight
            .compare_exchange(false, true, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
            .is_err()
        {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let _reset = ResetBoolOnDrop(Arc::clone(&this.version_refresh_inflight));
            let _ = this.fetch_client_version_bounded().await;
        });
    }

    async fn invalidate_transfer_caches(&self) {
        self.library_inventory.clear();
        self.sync_state.write().await.last_sync = None;
        *self.last_known_transfers.write().await = None;
        *self.transfer_refresh_cooldown.write().await = None;
    }

    async fn check_vpn_kill_switch_admission(&self, strict: bool) -> Result<()> {
        self.flush_stale_config_caches().await;
        match self.vpn_status().await {
            Ok(vpn) => {
                if matches!(
                    vpn.health,
                    QbitVpnHealth::InterfaceMissing | QbitVpnHealth::BoundDisconnected
                ) {
                    return Err(MonarrError::Policy(format!(
                        "refusing transfer add on '{}': bound VPN interface '{}' is unavailable (health={:?}, connection_status='{}')",
                        self.instance_id(),
                        vpn.configured_interface,
                        vpn.health,
                        vpn.connection_status
                    )));
                }
                Ok(())
            }
            Err(e) => {
                if strict {
                    return Err(MonarrError::Policy(format!(
                        "refusing strict-whitelist torrent add on '{}': failed to verify VPN/preferences status ({e})",
                        self.instance_id()
                    )));
                }
                if let Some((_, vpn)) = self.vpn_cache.read().await.as_ref() {
                    if matches!(
                        vpn.health,
                        QbitVpnHealth::InterfaceMissing | QbitVpnHealth::BoundDisconnected
                    ) {
                        return Err(MonarrError::Policy(format!(
                            "refusing transfer add on '{}': cached bound VPN interface '{}' is {:?}",
                            self.instance_id(),
                            vpn.configured_interface,
                            vpn.health
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    async fn check_anonymous_mode_disabled_for_strict(&self, strict_domain: &str) -> Result<()> {
        self.check_vpn_kill_switch_admission(true).await?;
        self.flush_stale_config_caches().await;
        if let Some((cached_at, vpn)) = self.vpn_cache.read().await.as_ref() {
            if cached_at.elapsed() < Duration::from_secs(60) {
                if vpn.anonymous_mode == Some(true) {
                    return Err(MonarrError::Policy(format!(
                        "refusing strict-whitelist torrent add ({strict_domain}): qBittorrent anonymous_mode=true strips User-Agent / randomizes peer ID and violates private-tracker rules"
                    )));
                }
                if vpn.anonymous_mode == Some(false) {
                    return Ok(());
                }
            }
        }
        let prefs = self.get_safe_preferences().await.map_err(|e| {
            MonarrError::Policy(format!(
                "refusing strict-whitelist torrent add ({strict_domain}): unavailable preferences verification ({e})"
            ))
        })?;
        match prefs.anonymous_mode {
            Some(false) => Ok(()),
            Some(true) => Err(MonarrError::Policy(format!(
                "refusing strict-whitelist torrent add ({strict_domain}): qBittorrent anonymous_mode=true strips User-Agent / randomizes peer ID and violates private-tracker rules"
            ))),
            None => Err(MonarrError::Policy(format!(
                "refusing strict-whitelist torrent add ({strict_domain}): qBittorrent /app/preferences did not report anonymous_mode; failing closed"
            ))),
        }
    }

    async fn ensure_strict_whitelist_client_verified(&self, strict_domain: &str) -> Result<()> {
        self.flush_stale_config_caches().await;
        let cached_ok = {
            let guard = self.version_cache.read().await;
            guard.as_ref().is_some_and(|(cached_at, info)| {
                cached_at.elapsed() < VERSION_CACHE_TTL
                    && info.reachable
                    && validate_strict_whitelist_client_for_tracker(
                        strict_domain,
                        "qBittorrent",
                        &info.app_version,
                    )
                    .is_ok()
            })
        };
        if cached_ok {
            return self
                .check_anonymous_mode_disabled_for_strict(strict_domain)
                .await;
        }

        let ver = self.fetch_client_version().await.map_err(|e| {
            MonarrError::Policy(format!(
                "refusing strict-whitelist torrent add ({strict_domain}): failed to verify qBittorrent version ({e}); ensure qBittorrent is reachable and runs a whitelisted stable version"
            ))
        })?;
        if !ver.reachable {
            return Err(MonarrError::Policy(format!(
                "refusing strict-whitelist torrent add ({strict_domain}): qBittorrent is unreachable ({}); verify connectivity and ensure a whitelisted stable version",
                ver.error.as_deref().unwrap_or("unknown error")
            )));
        }
        validate_strict_whitelist_client_for_tracker(
            strict_domain,
            "qBittorrent",
            &ver.app_version,
        )?;
        self.check_anonymous_mode_disabled_for_strict(strict_domain)
            .await?;

        *self.version_cache.write().await = Some((Instant::now(), ver));
        *self.version_refresh_cooldown.write().await = None;
        self.version_consecutive_failures
            .store(0, AtomicOrdering::Relaxed);
        Ok(())
    }
    /// Add a transfer to qBittorrent with optional `v5.3+` extra options (`shareLimitsMode`,
    /// `forced`, `downloader`). Capability-gates `seedMode=true` (`>= 2.16.0`) vs
    /// `skip_checking=true` (`< 2.16.0`), `shareLimitsMode` (`>= 2.15.3`), parses `v5.2+` JSON
    /// `{success_count, failure_count, pending_count, added_torrent_ids}` + `202`/`409`, and
    /// retries once on `403`/`401` auth failure.
    pub async fn add_transfer_with_options(
        &self,
        req: AddTransferRequest,
        opts: QbitAddOptions,
    ) -> Result<TransferInfo> {
        self.submit_qbit(req, opts, None)
            .await
            .map_err(TransferSubmissionError::into_inner)
    }

    /// A caller with an existing durable reservation supplies the final
    /// marker tag. Custom qBittorrent options keep the same strict receipt.
    pub async fn add_reserved_with_options(
        &self,
        req: AddTransferRequest,
        opts: QbitAddOptions,
    ) -> std::result::Result<TransferInfo, TransferSubmissionError> {
        let binding = Binding::new(&req, self)?;
        self.submit_qbit(req, opts, Some(binding)).await
    }

    async fn submit_qbit(
        &self,
        req: AddTransferRequest,
        opts: QbitAddOptions,
        binding: Option<Binding>,
    ) -> Submission<TransferInfo> {
        use TransferSubmissionError::Rejected;
        let cfg = self.cfg();
        let effective_category = req
            .category
            .clone()
            .or_else(|| cfg.default_category.clone());
        let owner = monarr_core::movie_owner::current().map_err(Rejected)?;
        let pilot = owner.filter(|o| effective_category.as_deref().is_some_and(|c| o.reserved(c)));
        if let Some(o) = owner {
            if pilot.is_some() {
                let permitted = req
                    .tags
                    .last()
                    .and_then(|t| t.strip_prefix("monarr-"))
                    .is_some_and(monarr_core::movie_owner::permitted);
                if !permitted
                    || binding.is_none()
                    || self.instance_id() != o.instance_id
                    || !cfg.path_mappings.is_empty()
                    || req.category.as_ref() != Some(&o.category)
                    || req.save_path.as_ref() != Some(&o.save_path)
                    || req.auto_tmm != Some(false)
                    || req.use_download_path != Some(false)
                    || req.download_path.is_some()
                {
                    return Err(Rejected(monarr_core::movie_owner::denied()));
                }
                self.check_movie_destination(o).await.map_err(Rejected)?;
            } else if req
                .save_path
                .iter()
                .chain(req.download_path.iter())
                .any(|path| o.overlaps(path))
            {
                return Err(Rejected(monarr_core::movie_owner::denied()));
            }
        }
        if cfg.read_only {
            let category_allowed = !cfg.allowed_write_categories.is_empty()
                && effective_category.as_deref().is_some_and(|cat| {
                    cfg.allowed_write_categories
                        .iter()
                        .any(|allowed| allowed.eq_ignore_ascii_case(cat))
                });
            if !category_allowed {
                return Err(Rejected(MonarrError::Policy(
                    "backend is configured read_only; mutation refused".into(),
                )));
            }
        }
        if let Some(ref mode) = opts.share_limits_mode {
            let trimmed = mode.trim();
            if !trimmed.is_empty() && !is_valid_share_limits_mode(trimmed) {
                return Err(Rejected(MonarrError::Parse(format!(
                    "invalid share_limits_mode '{trimmed}'; expected Default, MatchAny, or MatchAll"
                ))));
            }
        }
        qbit_control::require_safe_share_limit_action(req.share_limit_action.as_deref())
            .map_err(Rejected)?;
        self.ensure_auth().await.map_err(Rejected)?;
        let strict_domains_verified: Vec<String>;
        let (expected_hash, name_hint, is_private, tracker_domain, total_size, raw_source) =
            match &req.source {
                TransferSource::TorrentBytes(raw) => {
                    let meta = TorrentMetainfo::from_bytes(raw).map_err(Rejected)?;
                    validate_strict_private_request_and_metadata(&req, Some(&meta))
                        .map_err(Rejected)?;
                    if let Ok(Some(_)) = self
                        .fetch_transfer_by_hash_live(&meta.info_hash_v1_hex)
                        .await
                    {
                        return Err(Rejected(MonarrError::Policy(format!(
                            "info_hash '{}' already exists in qBittorrent; refusing add to prevent duplicate seeding or tracker-merging",
                            meta.info_hash_v1_hex
                        ))));
                    }
                    let strict_domains = strict_whitelist_domains_for_request(&req, Some(&meta));
                    for strict_domain in &strict_domains {
                        self.ensure_strict_whitelist_client_verified(strict_domain)
                            .await
                            .map_err(Rejected)?;
                    }
                    strict_domains_verified = strict_domains;
                    self.remember_privacy(&meta.info_hash_v1_hex, meta.is_private);
                    (
                        meta.info_hash_v1_hex.clone(),
                        meta.name.clone(),
                        meta.is_private,
                        meta.tracker_domain(),
                        meta.total_size,
                        Ok::<(String, Vec<u8>), String>((
                            format!("{}.torrent", meta.info_hash_v1_hex),
                            raw.clone(),
                        )),
                    )
                }
                TransferSource::Magnet(uri) => {
                    validate_strict_private_request_and_metadata(&req, None).map_err(Rejected)?;
                    let strict_domains = strict_whitelist_domains_for_request(&req, None);
                    for strict_domain in &strict_domains {
                        self.ensure_strict_whitelist_client_verified(strict_domain)
                            .await
                            .map_err(Rejected)?;
                    }
                    strict_domains_verified = strict_domains;
                    (
                        TransferRouter::extract_info_hash_from_request(&req)
                            .unwrap_or_else(|| "pending-magnet".to_string()),
                        uri.clone(),
                        false,
                        None,
                        0,
                        Err(uri.clone()),
                    )
                }
                TransferSource::NzbBytes(_) => {
                    return Err(Rejected(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: "qBittorrent cannot accept NZB files".into(),
                    }));
                }
            };

        self.ensure_vpn_preflight("transfer submission")
            .await
            .map_err(Rejected)?;
        retained::check_write(&expected_hash).map_err(Rejected)?;
        if strict_domains_verified.is_empty() {
            self.check_vpn_kill_switch_admission(false)
                .await
                .map_err(Rejected)?;
        }
        if !strict_domains_verified.is_empty() {
            let router_opt = self
                .egress_router
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(WeakTransferRouter::upgrade);
            if let Some(router) = router_opt {
                router
                    .ensure_strict_tracker_egress_budget(
                        &req,
                        TransferBackendKind::Qbittorrent,
                        self.instance_id(),
                    )
                    .await
                    .map_err(Rejected)?;
            }
        }
        let caps = self.ensure_capabilities().await.ok();

        if req.sequential_download == Some(true) && is_private {
            return Err(Rejected(MonarrError::Policy(
                "refusing to add private torrent with sequential_download=true".into(),
            )));
        }

        let mapped_save = match &req.save_path {
            Some(save) => Some(
                cfg.translate_local_to_remote(save)
                    .map_err(Rejected)?
                    .to_string_lossy()
                    .to_string(),
            ),
            None => None,
        };
        let mapped_save_path = mapped_save.as_deref().map(PathBuf::from);
        let mapped_dl_path = match &req.download_path {
            Some(dl_path) => Some(
                cfg.translate_local_to_remote(dl_path)
                    .map_err(Rejected)?
                    .to_string_lossy()
                    .to_string(),
            ),
            None => None,
        };

        let mut text_fields: Vec<(&'static str, String)> = Vec::new();
        if let Some(sp) = mapped_save {
            text_fields.push(("savepath", sp));
        }
        if let Some(dp) = mapped_dl_path {
            text_fields.push(("downloadPath", dp));
            let use_dp = req.use_download_path.unwrap_or(true);
            text_fields.push((
                "useDownloadPath",
                if use_dp { "true" } else { "false" }.into(),
            ));
        } else if let Some(use_dp) = req.use_download_path {
            text_fields.push((
                "useDownloadPath",
                if use_dp { "true" } else { "false" }.into(),
            ));
        }
        if let Some(cat) = effective_category.as_ref() {
            text_fields.push(("category", cat.clone()));
        }
        if !req.tags.is_empty() {
            text_fields.push(("tags", req.tags.join(",")));
        }
        if req.paused {
            match caps.as_ref() {
                Some(c) if c.supports_stop_start => {
                    text_fields.push(("stopped", "true".into()));
                }
                Some(_) => {
                    text_fields.push(("paused", "true".into()));
                }
                None => {
                    text_fields.push(("paused", "true".into()));
                    text_fields.push(("stopped", "true".into()));
                }
            }
        }
        if req.skip_hash_check {
            match caps.as_ref() {
                Some(c) if c.add_uses_seed_mode => {
                    text_fields.push(("seedMode", "true".into()));
                }
                Some(_) => {
                    text_fields.push(("skip_checking", "true".into()));
                }
                None => {
                    text_fields.push(("skip_checking", "true".into()));
                    text_fields.push(("seedMode", "true".into()));
                }
            }
        }
        if let Some(forced) = opts.forced {
            text_fields.push(("forced", if forced { "true" } else { "false" }.into()));
        }
        if let Some(dl) = opts
            .downloader
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            text_fields.push(("downloader", dl.to_string()));
        }
        if let Some(auto_tmm) = req.auto_tmm {
            text_fields.push(("autoTMM", if auto_tmm { "true" } else { "false" }.into()));
        } else if req.save_path.is_some() {
            text_fields.push(("autoTMM", "false".into()));
        }
        if let Some(layout) = req.content_layout {
            text_fields.push(("contentLayout", layout.as_qbit_str().to_string()));
        }
        if let Some(ref stop_cond) = req.stop_condition {
            let trimmed = stop_cond.trim();
            if !trimmed.is_empty() {
                text_fields.push(("stopCondition", trimmed.to_string()));
            }
        }
        if let Some(seq) = req.sequential_download {
            text_fields.push((
                "sequentialDownload",
                if seq { "true" } else { "false" }.into(),
            ));
        }
        if let Some(flp) = req.first_last_piece_prio {
            text_fields.push((
                "firstLastPiecePrio",
                if flp { "true" } else { "false" }.into(),
            ));
        }
        if let Some(ratio) = req.ratio_limit {
            text_fields.push(("ratioLimit", ratio.to_string()));
        }
        if let Some(seed_mins) = req.seeding_time_limit_mins {
            text_fields.push(("seedingTimeLimit", seed_mins.to_string()));
        }
        if let Some(inact_mins) = req.inactive_seeding_time_limit_mins {
            text_fields.push(("inactiveSeedingTimeLimit", inact_mins.to_string()));
        }
        if let Some(ref act) = req.share_limit_action {
            let trimmed = act.trim();
            if !trimmed.is_empty() && caps.as_ref().is_none_or(|c| c.supports_share_limit_action) {
                text_fields.push(("shareLimitAction", trimmed.to_string()));
            }
        }
        let has_any_share_limit = req.ratio_limit.is_some()
            || req.seeding_time_limit_mins.is_some()
            || req.inactive_seeding_time_limit_mins.is_some()
            || req.share_limit_action.is_some();
        if caps.as_ref().is_some_and(|c| c.requires_share_limits_mode) {
            if let Some(mode) = opts
                .share_limits_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                text_fields.push(("shareLimitsMode", mode.to_string()));
            } else if has_any_share_limit {
                text_fields.push(("shareLimitsMode", "Default".into()));
            }
        }
        if let Some(dl_bps) = req.dl_limit_bps {
            if dl_bps > 0 {
                text_fields.push(("dlLimit", dl_bps.to_string()));
            }
        }
        if let Some(ul_bps) = req.up_limit_bps {
            if ul_bps > 0 {
                text_fields.push(("upLimit", ul_bps.to_string()));
            }
        }
        if let Some(ref rename) = req.rename {
            let trimmed = rename.trim();
            if !trimmed.is_empty() {
                text_fields.push(("rename", trimmed.to_string()));
            }
        }
        if let Some(top) = req.add_to_top_of_queue {
            text_fields.push(("addToTopOfQueue", if top { "true" } else { "false" }.into()));
        }

        let build_form = || -> Result<reqwest::multipart::Form> {
            let mut form = reqwest::multipart::Form::new();
            match &raw_source {
                Ok((file_name, bytes)) => {
                    let part = reqwest::multipart::Part::bytes(bytes.clone())
                        .file_name(file_name.clone())
                        .mime_str("application/x-bittorrent")
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    form = form.part("torrents", part);
                }
                Err(uri) => {
                    form = form.text("urls", uri.clone());
                }
            }
            for (k, v) in &text_fields {
                form = form.text(*k, v.clone());
            }
            Ok(form)
        };

        let has_creds = self.has_cookie_credentials();
        let api_key = self
            .should_use_bearer_for_stateless()
            .await
            .map_err(Rejected)?;
        let mut using_api_key = api_key.is_some();
        let mut x_api_key_tried = false;
        let mut auth_retried = false;

        let (resp_status, resp_body) = loop {
            self.flush_stale_config_caches().await;
            let form = build_form().map_err(Rejected)?;
            let failed_epoch = self.auth_epoch.load(AtomicOrdering::SeqCst);
            let cookie_client = if !using_api_key {
                Some(self.cookie_client(false))
            } else {
                None
            };
            let client = cookie_client.as_ref().unwrap_or(&self.http_stateless);
            let mut req_builder = client
                .post(self.endpoint("/api/v2/torrents/add"))
                .multipart(form);
            if using_api_key {
                if let Some(ref key) = api_key {
                    req_builder = Self::apply_api_key_header(req_builder, key, x_api_key_tried);
                }
            }
            let resp = req_builder
                .send()
                .await
                .map_err(|e| MonarrError::Transfer {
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
                        .relogin_if_stale(failed_epoch, QBIT_GET_REQUEST_TIMEOUT)
                        .await?;
                    for sd in &strict_domains_verified {
                        self.ensure_strict_whitelist_client_verified(sd)
                            .await
                            .map_err(Rejected)?;
                    }
                    continue;
                }
                if !using_api_key && !auth_retried && has_creds {
                    auth_retried = true;
                    let _ = self
                        .relogin_if_stale(failed_epoch, QBIT_GET_REQUEST_TIMEOUT)
                        .await?;
                    for sd in &strict_domains_verified {
                        self.ensure_strict_whitelist_client_verified(sd)
                            .await
                            .map_err(Rejected)?;
                    }
                    continue;
                }
                if using_api_key && !has_creds {
                    return Err(MonarrError::Policy(format!(
                        "torrents/add rejected API key credentials (HTTP {status}); rotate or reconfigure credentials"
                    ))
                    .into());
                }
            }
            redirect_error_if_3xx("qbittorrent", "/api/v2/torrents/add", &resp)?;
            if !status.is_success() && status != StatusCode::CONFLICT {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("torrents/add HTTP {status}"),
                }
                .into());
            }
            let body = match read_bounded_response_text(
                resp,
                QBIT_MAX_CONTROL_RESPONSE_BYTES,
                "/api/v2/torrents/add",
            )
            .await
            {
                Ok(text) => text,
                Err(BoundedBodyError::Oversized(msg)) => {
                    return Err(MonarrError::Policy(msg).into())
                }
                Err(BoundedBodyError::Transport(e)) => {
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "torrents/add body read failed: {}",
                            format_qbit_reqwest_error(&e)
                        ),
                    }
                    .into());
                }
            };
            break (status, body);
        };

        if let Some(binding) = binding {
            self.invalidate_transfer_caches().await;
            binding.confirm_qbit(self, resp_status, &resp_body).await?;
            if let Some(o) = pilot {
                // Verify the actual row. The generic fallback below constructs its
                // path and category from the request, which is insufficient here.
                let mut live = self
                    .movie_inventory()
                    .await?
                    .into_iter()
                    .filter(|t| t.info_hash.eq_ignore_ascii_case(&expected_hash));
                if let Some(row) = live.next() {
                    if live.next().is_none()
                        && row.save_path == o.save_path
                        && row.category.as_ref() == Some(&o.category)
                        && req.tags.last().is_some_and(|m| row.tags.contains(m))
                    {
                        return Ok(row);
                    }
                }
                return Err(TransferSubmissionError::Unknown(
                    monarr_core::movie_owner::denied(),
                ));
            }
        }
        if resp_status == StatusCode::CONFLICT {
            let detail = serde_json::from_str::<QbitAddResponse>(resp_body.trim())
                .ok()
                .map(|r| {
                    format!(
                        " (success={}, failure={}, pending={})",
                        r.success_count, r.failure_count, r.pending_count
                    )
                })
                .unwrap_or_default();
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("torrents/add HTTP 409 Conflict: all torrents failed{detail}"),
            }
            .into());
        }
        if !resp_status.is_success() {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("torrents/add HTTP {resp_status}"),
            }
            .into());
        }

        let trimmed_body = resp_body.trim();
        if trimmed_body.eq_ignore_ascii_case("Fails.") {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "torrents/add returned 'Fails.'".into(),
            }
            .into());
        }

        let mut resolved_hash = expected_hash;
        let mut is_pending = resp_status == StatusCode::ACCEPTED;
        if trimmed_body.starts_with('{') {
            let parsed = serde_json::from_str::<QbitAddResponse>(trimmed_body).map_err(|e| {
                MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("torrents/add returned malformed JSON response: {e}"),
                }
            })?;
            if parsed.pending_count > 0 {
                is_pending = true;
            }
            if parsed.success_count == 0 && parsed.pending_count == 0 {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!(
                        "torrents/add failed (success_count=0, pending_count=0, failure_count={})",
                        parsed.failure_count
                    ),
                }
                .into());
            }
            if let Some(first_id) = parsed
                .added_torrent_ids
                .iter()
                .map(|s| s.trim())
                .find(|s| !s.is_empty())
            {
                resolved_hash = first_id.to_ascii_lowercase();
            }
        } else if !trimmed_body.eq_ignore_ascii_case("Ok.") && !is_pending {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "torrents/add returned unexpected response body (expected 'Ok.' or JSON receipt)".into(),
            }
            .into());
        }

        self.invalidate_transfer_caches().await;

        // Apply post-add per-file priorities (e.g. Cross-Seed partial match deselection)
        // grouped by priority level with bounded retry while qBit finishes registering the hash.
        if let Some(ref prios) = req.initial_file_priorities {
            if !prios.is_empty() && resolved_hash != "pending-magnet" {
                let mut by_prio: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
                for (&file_idx, &prio) in prios {
                    by_prio.entry(prio.as_u8()).or_default().push(file_idx);
                }
                for (prio_u8, file_ids) in by_prio {
                    let Some(prio) = TransferFilePriority::from_u8(prio_u8) else {
                        continue;
                    };
                    let mut last_err = None;
                    for attempt in 0..3 {
                        match self
                            .set_file_priority_impl(&resolved_hash, &file_ids, prio)
                            .await
                        {
                            Ok(()) => {
                                last_err = None;
                                break;
                            }
                            Err(e @ MonarrError::Policy(_)) => return Err(e.into()),
                            Err(e) => {
                                last_err = Some(e);
                                if attempt < 2 {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                }
                            }
                        }
                    }
                    if let Some(e) = last_err {
                        warn!(
                            instance_id = %self.instance_id(),
                            hash = %resolved_hash,
                            error = %e,
                            "post-add initial_file_priorities failed after retries"
                        );
                    }
                }
            }
        }

        Ok(TransferInfo {
            id: resolved_hash.clone(),
            info_hash: resolved_hash,
            name: req.rename.unwrap_or(name_hint),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: self.instance_id().to_string(),
            state: if req.paused {
                TransferState::Paused
            } else if is_pending {
                TransferState::FetchingMetadata
            } else {
                TransferState::Queued
            },
            is_private,
            tracker_domain,
            tracker_status: None,
            category: effective_category,
            tags: req.tags,
            save_path: mapped_save_path.unwrap_or_default(),
            total_bytes: total_size,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: req.ratio_limit,
            seeding_time_limit_mins: req.seeding_time_limit_mins,
            inactive_seeding_time_limit_mins: req.inactive_seeding_time_limit_mins,
            client_state: None,
            auto_tmm: req.auto_tmm,
            dl_limit_bps: req.dl_limit_bps,
            up_limit_bps: req.up_limit_bps,
            sequential_download: req.sequential_download,
            first_last_piece_prio: req.first_last_piece_prio,
            download_path: req.download_path,
            share_limit_action: req.share_limit_action,
            share_limits_mode: opts.share_limits_mode,
            ..Default::default()
        })
    }
}

#[async_trait]
impl TransferBackend for QbittorrentBackend {
    async fn prepare_handoff_route(&self) -> Result<()> {
        self.ensure_capabilities().await.map(|_| ())
    }

    fn handoff_route(&self, category: Option<&str>) -> Option<([u8; 32], bool)> {
        let cfg = self.cfg();
        let allowed = !cfg.read_only
            || category.is_some_and(|c| {
                cfg.allowed_write_categories
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(c))
            });
        let cred_tag = secret_fingerprint_tag(&[
            cfg.password.expose_secret(),
            cfg.api_key.as_ref().map_or("", |s| s.expose_secret()),
        ]);
        let caps_tag = self
            .route_caps_tag
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        migrate::route_identity(
            &(
                self.kind(),
                self.instance_id(),
                &cfg.url,
                &cfg.username,
                &cfg.path_mappings,
                &cfg.default_category,
                cfg.api_key.is_some(),
                cred_tag,
                caps_tag,
            ),
            allowed,
        )
    }

    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        &self.backend_name
    }

    fn instance_id(&self) -> &str {
        &self.backend_name
    }

    async fn removal_inventory(&self, with_files: bool) -> Result<Vec<TransferInfo>> {
        self.list_transfers_hydrated_with_strictness(false, with_files, true)
            .await
    }

    async fn removal_inventory_for_hashes(
        &self,
        hashes: &[String],
        with_files: bool,
    ) -> Result<Vec<TransferInfo>> {
        self.list_transfers_hydrated_scoped(false, with_files, true, Some(hashes))
            .await
    }

    async fn confirmed_never_started(&self, expected: &TransferInfo) -> Result<bool> {
        self.confirmed_never_started_impl(expected).await
    }

    fn validate_removal(&self, transfer: &TransferInfo) -> Result<()> {
        retained::check_write(&transfer.info_hash)?;
        let cfg = self.cfg();
        if cfg.read_only
            && !transfer.category.as_deref().is_some_and(|category| {
                cfg.allowed_write_categories
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(category))
            })
        {
            return Err(MonarrError::Policy(
                "backend is configured read_only; removal refused".into(),
            ));
        }
        Ok(())
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.flush_stale_config_caches().await;
        if let Some(cached) = self.cached_transfers(QBIT_TRANSFERS_FRESH_TTL).await {
            return Ok(cached);
        }

        let cooldown_window = qbit_backoff_cooldown(
            self.transfer_consecutive_failures
                .load(AtomicOrdering::Relaxed)
                .max(1),
        );
        let cooldown_at = *self.transfer_refresh_cooldown.read().await;
        let cooldown_active = cooldown_at.is_some_and(|at| at.elapsed() < cooldown_window);

        let stale_snapshot = {
            let guard = self.last_known_transfers.read().await;
            guard
                .as_ref()
                .and_then(|(at, items)| (at.elapsed() < QBIT_STALE_MAX_AGE).then(|| items.clone()))
        };

        if let Some(items) = stale_snapshot {
            if !cooldown_active {
                self.spawn_transfer_refresh();
            }
            return Ok(items);
        }

        if cooldown_active {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "qBittorrent list_transfers unavailable (in failure cooldown)".into(),
            });
        }

        // If a previous cold probe already tripped cooldown and has now expired, refresh
        // asynchronously in the background without returning a fake empty snapshot.
        if cooldown_at.is_some() {
            self.spawn_transfer_refresh();
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "qBittorrent list_transfers refreshing after prior failure".into(),
            });
        }

        match tokio::time::timeout(QBIT_TRANSFERS_FETCH_TIMEOUT, self.fetch_transfers_live()).await
        {
            Ok(Ok(items)) => {
                *self.last_known_transfers.write().await = Some((Instant::now(), items.clone()));
                *self.transfer_refresh_cooldown.write().await = None;
                self.transfer_consecutive_failures
                    .store(0, AtomicOrdering::Relaxed);
                Ok(items)
            }
            Ok(Err(e)) => {
                self.transfer_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                *self.transfer_refresh_cooldown.write().await = Some(Instant::now());
                let fresh_enough =
                    self.last_known_transfers
                        .read()
                        .await
                        .as_ref()
                        .and_then(|(at, prev)| {
                            (at.elapsed() < QBIT_STALE_MAX_AGE).then(|| prev.clone())
                        });
                match fresh_enough {
                    Some(prev) => Ok(prev),
                    None => Err(e),
                }
            }
            Err(_) => {
                self.transfer_consecutive_failures
                    .fetch_add(1, AtomicOrdering::Relaxed);
                *self.transfer_refresh_cooldown.write().await = Some(Instant::now());
                let fresh_enough =
                    self.last_known_transfers
                        .read()
                        .await
                        .as_ref()
                        .and_then(|(at, prev)| {
                            (at.elapsed() < QBIT_STALE_MAX_AGE).then(|| prev.clone())
                        });
                match fresh_enough {
                    Some(prev) => Ok(prev),
                    None => Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: "qBittorrent list_transfers timed out".into(),
                    }),
                }
            }
        }
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let all = self.list_transfers().await?;
        let needle = info_hash.to_ascii_lowercase();
        Ok(all.into_iter().find(|t| t.info_hash == needle))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.add_transfer_with_options(req, QbitAddOptions::default())
            .await
    }

    async fn add_bound_transfer(&self, req: AddTransferRequest) -> Submission<TransferInfo> {
        self.add_reserved_with_options(req, QbitAddOptions::default())
            .await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        self.ensure_auth().await?;
        match action {
            TransferAction::Pause => {
                let (primary, fallback) = self.pause_endpoints().await;
                self.post_form_with_404_fallback_checked(
                    primary,
                    fallback,
                    &[("hashes", info_hash)],
                )
                .await?;
            }
            TransferAction::Resume => {
                self.ensure_vpn_preflight("transfer resume").await?;
                let (primary, fallback) = self.resume_endpoints().await;
                self.post_form_with_404_fallback_checked(
                    primary,
                    fallback,
                    &[("hashes", info_hash)],
                )
                .await?;
            }
            TransferAction::Recheck => {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/recheck",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
            TransferAction::Remove => {
                safe_remove::require_detach_only(delete_policy)?;
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/delete",
                    &[("hashes", info_hash), ("deleteFiles", "false")],
                )
                .await?;
            }
        }
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if self.vpn_policy().0 {
            self.ensure_vpn_preflight("transfer reannounce").await?;
        }
        self.post_form_with_retry_checked("/api/v2/torrents/reannounce", &[("hashes", info_hash)])
            .await
            .map(|_| ())
    }

    async fn health_check(&self) -> Result<()> {
        self.ensure_auth().await?;
        self.get_json_or_text_with_retry("/api/v2/app/version")
            .await
            .map(|_| ())
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        let failure_cd = qbit_backoff_cooldown(
            self.version_consecutive_failures
                .load(AtomicOrdering::Relaxed)
                .max(1),
        );
        let stale_info = {
            let guard = self.version_cache.read().await;
            if let Some((cached_at, info)) = guard.as_ref() {
                let ttl = if info.reachable {
                    VERSION_CACHE_TTL
                } else {
                    failure_cd
                };
                if cached_at.elapsed() < ttl {
                    return Some(info.clone());
                }
                Some(info.clone())
            } else {
                None
            }
        };

        let cooldown_active = self
            .version_refresh_cooldown
            .read()
            .await
            .is_some_and(|at| at.elapsed() < failure_cd);

        if let Some(info) = stale_info {
            if !cooldown_active {
                self.spawn_version_refresh();
            }
            return Some(info);
        }

        if cooldown_active {
            return Some(
                self.unreachable_version_info("qBittorrent client_version in cooldown".into()),
            );
        }

        Some(self.fetch_client_version_bounded().await)
    }

    async fn hydrate_transfer_details(&self, transfers: &mut [TransferInfo]) -> Result<()> {
        let items: Vec<(usize, String, PathBuf, f64)> = transfers
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.backend == TransferBackendKind::Qbittorrent
                    && (t.instance_id.is_empty()
                        || t.instance_id.eq_ignore_ascii_case(self.instance_id()))
            })
            .map(|(idx, t)| (idx, t.info_hash.clone(), t.save_path.clone(), t.progress))
            .collect();
        if items.is_empty() {
            return Ok(());
        }

        self.ensure_auth().await?;

        // Fast zero-N+1 path on WebAPI >= 2.11.4 (`includeTrackers`) / >= 2.11.8 (`includeFiles`).
        let caps = self.cached_capabilities().await;
        let can_inline_trackers = caps.as_ref().is_some_and(|c| c.supports_include_trackers);
        let can_inline_files = caps.as_ref().is_some_and(|c| c.supports_include_files);
        let mut hydrated_files: HashSet<usize> = HashSet::new();
        let mut hydrated_trackers: HashSet<usize> = HashSet::new();

        if can_inline_trackers || can_inline_files {
            let mut q = Vec::new();
            if can_inline_trackers {
                q.push("includeTrackers=true");
            }
            if can_inline_files {
                q.push("includeFiles=true");
            }
            let batch_path = format!("/api/v2/torrents/info?{}", q.join("&"));
            if let Ok(body) = self.get_json_or_text_with_retry(&batch_path).await {
                if let Ok(rows) = serde_json::from_str::<Vec<QbitTorrentJson>>(&body) {
                    let mut by_hash: HashMap<String, QbitTorrentJson> = rows
                        .into_iter()
                        .map(|r| (r.hash.to_ascii_lowercase(), r))
                        .collect();
                    for &(idx, ref hash, ref save_path, progress) in &items {
                        if let Some(row) = by_hash.remove(hash) {
                            let t = &mut transfers[idx];
                            if let Some(raw_files) = row.files.filter(|f| !f.is_empty()) {
                                let mapped = Self::map_qbit_files(raw_files, save_path);
                                if progress >= 1.0 {
                                    self.file_cache
                                        .write()
                                        .await
                                        .insert((hash.clone(), save_path.clone()), mapped.clone());
                                }
                                t.files = mapped;
                                hydrated_files.insert(idx);
                            }
                            if let Some(raw_trackers) = row.trackers {
                                let (dom, status) = Self::summarize_qbit_trackers(&raw_trackers);
                                if t.tracker_domain.is_none() {
                                    if let Some(d) = dom {
                                        t.tracker_domain = Some(d);
                                    }
                                }
                                if let Some(s) = status {
                                    t.tracker_status = Some(s);
                                }
                                hydrated_trackers.insert(idx);
                            }
                        }
                    }
                }
            }
        }

        let remaining: Vec<(usize, String, PathBuf, f64, bool, bool)> = items
            .into_iter()
            .filter_map(|(idx, hash, save_path, progress)| {
                let want_f = !hydrated_files.contains(&idx);
                let want_t = !hydrated_trackers.contains(&idx);
                (want_f || want_t).then_some((idx, hash, save_path, progress, want_f, want_t))
            })
            .collect();

        let concurrency = self.cfg().audit_concurrency.clamp(1, 4);
        let results = stream::iter(remaining)
            .map(
                |(idx, info_hash, save_path, progress, want_f, want_t)| async move {
                    let files_res = if want_f {
                        if progress >= 1.0 {
                            let cache_key = (info_hash.clone(), save_path.clone());
                            let cached = self.file_cache.read().await.get(&cache_key).cloned();
                            if let Some(files) = cached {
                                Some(Ok(files))
                            } else {
                                Some(
                                    match tokio::time::timeout(
                                        Duration::from_secs(3),
                                        self.fetch_and_cache_files(&info_hash, &save_path, progress),
                                    )
                                    .await
                                    {
                                        Ok(res) => res,
                                        Err(_) => Err(MonarrError::Transfer {
                                            backend: "qbittorrent".into(),
                                            message: format!(
                                                "incomplete inventory: /torrents/files timed out for '{info_hash}'"
                                            ),
                                        }),
                                    },
                                )
                            }
                        } else {
                            Some(
                                match tokio::time::timeout(
                                    Duration::from_secs(3),
                                    self.fetch_and_cache_files(&info_hash, &save_path, progress),
                                )
                                .await
                                {
                                    Ok(res) => res,
                                    Err(_) => Err(MonarrError::Transfer {
                                        backend: "qbittorrent".into(),
                                        message: format!(
                                            "incomplete inventory: /torrents/files timed out for '{info_hash}'"
                                        ),
                                    }),
                                },
                            )
                        }
                    } else {
                        None
                    };
                    let (fallback_domain, tracker_status) = if want_t {
                        tokio::time::timeout(
                            Duration::from_secs(3),
                            self.fetch_tracker_details(&info_hash),
                        )
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .unwrap_or((None, None))
                    } else {
                        (None, None)
                    };
                    (idx, info_hash, files_res, fallback_domain, tracker_status)
                },
            )
            .buffer_unordered(concurrency)
            .collect::<Vec<_>>()
            .await;

        for (idx, info_hash, files_res, fallback_domain, tracker_status) in results {
            let t = &mut transfers[idx];
            if let Some(res) = files_res {
                let files = res.map_err(|e| MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!(
                        "incomplete inventory: /torrents/files failed for '{info_hash}': {e}"
                    ),
                })?;
                if files.is_empty() && t.total_bytes > 0 && t.has_metadata != Some(false) {
                    return Err(MonarrError::Transfer {
                        backend: "qbittorrent".into(),
                        message: format!(
                            "incomplete inventory: /torrents/files returned 0 files for '{info_hash}'"
                        ),
                    });
                }
                t.files = files;
            }
            if t.tracker_domain.is_none() {
                if let Some(domain) = fallback_domain {
                    t.tracker_domain = Some(domain);
                }
            }
            if let Some(status) = tracker_status {
                t.tracker_status = Some(status);
            }
        }
        let active_hashes: HashSet<&str> = transfers
            .iter()
            .filter(|t| t.backend == TransferBackendKind::Qbittorrent)
            .map(|t| t.info_hash.as_str())
            .collect();
        self.file_cache
            .write()
            .await
            .retain(|(h, _), _| active_hashes.contains(h.as_str()));
        Ok(())
    }

    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.export_torrent_impl(info_hash).await
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<TransferDetailView> {
        self.inspect_transfer_impl(info_hash).await
    }

    async fn disable_default_share_limits(&self) -> Result<()> {
        self.disable_default_share_limits_impl().await
    }

    async fn tune_transfer(&self, info_hash: &str, patch: &TransferTuningPatch) -> Result<()> {
        self.tune_transfer_impl(info_hash, patch).await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    async fn set_location(&self, info_hash: &str, new_path: &Path) -> Result<()> {
        self.set_location_impl(info_hash, new_path).await?;
        self.invalidate_transfer_caches().await;
        Ok(())
    }

    async fn set_file_priority(
        &self,
        info_hash: &str,
        file_ids: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        self.set_file_priority_impl(info_hash, file_ids, priority)
            .await
    }

    async fn edit_trackers(
        &self,
        info_hash: &str,
        add: &[String],
        remove: &[String],
        replace: Option<(&str, &str)>,
    ) -> Result<()> {
        self.edit_trackers_impl(info_hash, add, remove, replace)
            .await
    }

    async fn ban_peers(&self, peers: &[String]) -> Result<()> {
        self.ban_peers_impl(peers).await
    }

    async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
        self.get_global_limits_impl().await
    }

    async fn set_global_limits(
        &self,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        self.set_global_limits_impl(dl_bps, ul_bps, toggle_alt)
            .await
    }

    async fn poll_delta_completions(&self) -> Result<Vec<TransferDeltaCompletion>> {
        self.sync_maindata().await
    }

    async fn list_all_peers(&self) -> Result<Vec<TorrentPeerBatch>> {
        self.list_all_peers_impl().await
    }

    async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.piece_states_impl(info_hash).await
    }

    async fn webseeds(&self, info_hash: &str) -> Result<Vec<String>> {
        self.webseeds_impl(info_hash).await
    }

    async fn rename_transfer(&self, info_hash: &str, new_name: &str) -> Result<()> {
        self.rename_transfer_impl(info_hash, new_name).await
    }

    async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.rename_file_impl(info_hash, old_path, new_path).await
    }

    async fn rename_folder(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.rename_folder_impl(info_hash, old_path, new_path).await
    }

    async fn set_queue_priority(
        &self,
        hashes: &[String],
        op: QbitQueuePriorityAction,
    ) -> Result<()> {
        self.set_queue_priority_hashes_impl(hashes, op).await
    }

    async fn list_categories(&self) -> Result<Vec<QbitCategory>> {
        self.list_categories_impl().await
    }

    async fn upsert_category(
        &self,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<()> {
        self.upsert_category_impl(name, save_path, download_path)
            .await
    }

    async fn remove_categories(&self, names: &[String]) -> Result<()> {
        self.remove_categories_impl(names).await
    }

    async fn list_tags(&self) -> Result<Vec<String>> {
        self.list_tags_impl().await
    }

    async fn create_tags(&self, tags: &[String]) -> Result<()> {
        self.create_tags_impl(tags).await
    }

    async fn delete_tags(&self, tags: &[String]) -> Result<()> {
        self.delete_tags_impl(tags).await
    }

    async fn batch_control(
        &self,
        hashes: &[String],
        action: &QbitBatchTransferAction,
    ) -> Result<()> {
        self.batch_control_impl(hashes, action).await
    }

    fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
        self.cfg().translate_remote_to_local(remote)
    }

    fn translate_local_to_remote(&self, local: &Path) -> Result<PathBuf> {
        self.cfg().translate_local_to_remote(local)
    }
}

impl QbittorrentBackend {
    pub async fn audit_client_privacy(&self) -> Result<ClientPrivacyAudit> {
        self.ensure_auth().await?;
        let prefs_body = self
            .get_json_or_text_with_retry("/api/v2/app/preferences")
            .await?;
        let prefs: serde_json::Value =
            serde_json::from_str(&prefs_body).unwrap_or(serde_json::Value::Null);
        let dht = prefs.get("dht").and_then(|v| v.as_bool());
        let pex = prefs.get("pex").and_then(|v| v.as_bool());
        let lsd = prefs.get("lsd").and_then(|v| v.as_bool());
        let anonymous_mode = prefs.get("anonymous_mode").and_then(|v| v.as_bool());

        let connectable = match self
            .get_json_or_text_with_retry("/api/v2/transfer/info")
            .await
        {
            Ok(body) => {
                let info: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                match info.get("connection_status").and_then(|v| v.as_str()) {
                    Some("connected") => Some(true),
                    Some("firewalled") | Some("disconnected") => Some(false),
                    _ => None,
                }
            }
            Err(_) => None,
        };

        let mut warnings = Vec::new();
        if dht == Some(true) {
            warnings.push(
                "qBittorrent global dht=true (private torrents honor BEP-27, but verify per-torrent)"
                    .into(),
            );
        }
        if pex == Some(true) {
            warnings.push("qBittorrent global pex=true".into());
        }
        if lsd == Some(true) {
            warnings.push("qBittorrent global lsd=true".into());
        }
        if anonymous_mode == Some(true) {
            warnings.push(
                "CRITICAL: qBittorrent anonymous_mode=true strips User-Agent / randomizes peer ID — MUST be false for BTN/PTP strict-whitelist trackers"
                    .into(),
            );
        }
        if connectable == Some(false) {
            warnings.push(
                "qBittorrent connection_status is not 'connected' (firewalled/disconnected; may stall BTN seed time)"
                    .into(),
            );
        }
        let client_name = match &self.cfg().id {
            Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
            _ => "qBittorrent".to_string(),
        };
        Ok(ClientPrivacyAudit {
            backend: TransferBackendKind::Qbittorrent,
            client_name,
            dht_enabled: dht,
            pex_enabled: pex,
            lsd_enabled: lsd,
            connectable,
            warnings,
        })
    }
}

// ---- Transmission JSON-RPC Adapter ----

// Transmission has labels but no category field. Keep categories in a
// reserved, reversible label, leaving every job marker exactly as submitted.
const TRANSMISSION_CATEGORY: &str = "monarr.category.";

fn transmission_labels(category: Option<&str>, tags: &[String]) -> Result<Vec<String>> {
    if tags.iter().any(|tag| {
        tag.starts_with(TRANSMISSION_CATEGORY)
            || tag.trim() != tag
            || tag.is_empty()
            || tag.chars().any(char::is_control)
    }) {
        return Err(MonarrError::Policy(
            "invalid or reserved Transmission label".into(),
        ));
    }
    let mut labels = tags.to_vec();
    if let Some(category) = category.filter(|cat| !cat.is_empty()) {
        if category.trim() != category || category.chars().any(char::is_control) {
            return Err(MonarrError::Policy("invalid Transmission category".into()));
        }
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(category);
        labels.push(format!("{TRANSMISSION_CATEGORY}{encoded}"));
    }
    Ok(labels)
}

fn transmission_category(labels: Vec<String>) -> Result<(Option<String>, Vec<String>)> {
    let mut category = None;
    let mut tags = Vec::new();
    for label in labels {
        if let Some(encoded) = label.strip_prefix(TRANSMISSION_CATEGORY) {
            let value = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(encoded)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .filter(|value| {
                    !value.is_empty()
                        && value.trim() == value
                        && !value.chars().any(char::is_control)
                })
                .ok_or_else(|| MonarrError::Policy("invalid Transmission category label".into()))?;
            if category.replace(value).is_some() {
                return Err(MonarrError::Policy(
                    "ambiguous Transmission category".into(),
                ));
            }
        } else {
            tags.push(label);
        }
    }
    Ok((category, tags))
}

fn transmission_state(status: i64, error: i64) -> TransferState {
    if error == 3 {
        return TransferState::Error;
    }
    match status {
        0 => TransferState::Paused,
        1 | 2 => TransferState::Checking,
        3 => TransferState::Queued,
        4 => TransferState::Downloading,
        5 | 6 => TransferState::Seeding,
        _ => TransferState::Queued,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransmissionCapabilities {
    pub app_version: String,
    pub api_version: Option<String>,
    pub rpc_version: Option<u64>,
    pub supports_json_rpc_2: bool,
    pub supports_v2_torrents: bool,
    pub supports_sequential_download: bool,
    pub supports_labels: bool,
    pub download_dir: Option<String>,
}

impl TransmissionCapabilities {
    fn from_session_args(args: &serde_json::Value, json_rpc_2: bool) -> Self {
        let app_version = args
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let api_version = transmission_rpc::api_version(args);
        let rpc_version = args.get("rpc-version").and_then(|v| v.as_u64());
        let parsed = parse_semver_triple(&app_version);
        let supports_v2_torrents = parsed.is_some_and(|v| v >= (4, 0, 0));
        let supports_sequential_download =
            parsed.is_some_and(|v| v >= (4, 1, 0)) || rpc_version.is_some_and(|r| r >= 18);
        let supports_labels =
            parsed.is_some_and(|v| v >= (3, 0, 0)) || rpc_version.is_some_and(|r| r >= 16);
        let download_dir = args
            .get("download-dir")
            .or_else(|| args.get("downloadDir"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self {
            app_version,
            api_version,
            rpc_version,
            supports_json_rpc_2: json_rpc_2,
            supports_v2_torrents,
            supports_sequential_download,
            supports_labels,
            download_dir,
        }
    }
}

#[derive(Clone)]
pub struct TransmissionBackend {
    instance_id: String,
    cfg: Arc<StdRwLock<TransmissionConfig>>,
    path_mappings: Arc<StdRwLock<Vec<RemotePathMapping>>>,
    external_ips: Arc<StdRwLock<(Option<String>, Option<String>)>>,
    last_observed_transfers: Arc<RwLock<Option<Vec<TransferInfo>>>>,
    http: Client,
    rpc_session: Arc<RwLock<transmission_rpc::Session>>,
    version_cache: QbitVersionCache,
    capabilities_cache: Arc<RwLock<Option<(Instant, TransmissionCapabilities)>>>,
    route_caps_tag: Arc<StdRwLock<Option<String>>>,
    sync_ctrl: transmission_sync::TransmissionSyncController,
    egress_router: Arc<StdRwLock<Option<WeakTransferRouter>>>,
}

impl TransmissionBackend {
    pub fn new(cfg: TransmissionConfig) -> Result<Self> {
        Self::new_named("transmission", cfg)
    }

    pub fn new_named(id: &str, cfg: TransmissionConfig) -> Result<Self> {
        if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) {
            return Err(MonarrError::Config(
                "invalid Transmission instance id".into(),
            ));
        }
        Self::validate_url(&cfg.url)?;
        let resolver =
            Arc::new(monarr_kernel::http::SsrfValidatingResolver::allow_private_block_metadata());
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .connect_timeout(QBIT_CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        let initial_mappings = cfg.path_mappings.clone();
        Ok(Self {
            instance_id: id.to_owned(),
            cfg: Arc::new(StdRwLock::new(cfg)),
            path_mappings: Arc::new(StdRwLock::new(initial_mappings)),
            external_ips: Arc::new(StdRwLock::new((None, None))),
            last_observed_transfers: Arc::new(RwLock::new(None)),
            http,
            rpc_session: Arc::new(RwLock::new(Default::default())),
            version_cache: Arc::new(RwLock::new(None)),
            capabilities_cache: Arc::new(RwLock::new(None)),
            route_caps_tag: Arc::new(StdRwLock::new(None)),
            sync_ctrl: transmission_sync::TransmissionSyncController::default(),
            egress_router: Arc::new(StdRwLock::new(None)),
        })
    }

    pub fn with_external_ips(self, ipv4: Option<String>, ipv6: Option<String>) -> Self {
        self.set_external_ips(ipv4, ipv6);
        self
    }

    pub fn set_external_ips(&self, ipv4: Option<String>, ipv6: Option<String>) {
        let v4 = ipv4.as_deref().and_then(canonicalize_external_ip);
        let v6 = ipv6.as_deref().and_then(canonicalize_external_ip);
        *self.external_ips.write().unwrap_or_else(|e| e.into_inner()) = (v4, v6);
    }

    pub fn external_ips(&self) -> (Option<String>, Option<String>) {
        self.external_ips
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn parse_transmission_tracker_infos(
        t: &serde_json::Value,
    ) -> Vec<monarr_core::TransferTrackerInfo> {
        if let Some(stats) = t["trackerStats"].as_array().filter(|s| !s.is_empty()) {
            let mut out = Vec::with_capacity(stats.len());
            for r in stats {
                let Some(url) = r["announce"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let has_announced = r["hasAnnounced"].as_bool().unwrap_or(false);
                let last_succeeded = r["lastAnnounceSucceeded"].as_bool().unwrap_or(false);
                let announce_state = r["announceState"].as_i64().unwrap_or(0);
                let status = if last_succeeded {
                    "working"
                } else if announce_state == 3 {
                    "updating"
                } else if !has_announced && announce_state == 0 {
                    "not_contacted"
                } else {
                    "not_working"
                };
                let raw_msg = r["lastAnnounceResult"].as_str().unwrap_or_default().trim();
                out.push(monarr_core::TransferTrackerInfo {
                    url: monarr_core::redact_url_secrets(url),
                    tier: r["tier"].as_i64(),
                    status: status.to_string(),
                    num_peers: None,
                    num_seeds: r["seederCount"].as_i64().filter(|&n| n >= 0),
                    num_leeches: r["leecherCount"].as_i64().filter(|&n| n >= 0),
                    msg: monarr_core::redact_embedded_urls(raw_msg),
                    next_announce: r["nextAnnounceTime"].as_i64().filter(|&ts| ts > 0),
                    min_announce: None,
                });
            }
            return out;
        }
        if let Some(rows) = t["trackers"].as_array() {
            return rows
                .iter()
                .filter_map(|r| {
                    let url = r["announce"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    Some(monarr_core::TransferTrackerInfo {
                        url: monarr_core::redact_url_secrets(url),
                        tier: r["tier"].as_i64(),
                        status: "not_contacted".into(),
                        ..Default::default()
                    })
                })
                .collect();
        }
        Vec::new()
    }

    pub async fn seed_listing(&self, with_files: bool) -> Result<Vec<TransferDetailView>> {
        let (mut rows, mut trackers_by_hash) = self.list_transfers_with_trackers().await?;
        if with_files {
            self.hydrate_transfer_details(&mut rows).await?;
            for t in &rows {
                if t.has_metadata != Some(false) && t.total_bytes > 0 && t.files.is_empty() {
                    return Err(MonarrError::Transfer {
                        backend: self.name().into(),
                        message: format!(
                            "incomplete inventory: missing Transmission file list for '{}'",
                            t.info_hash
                        ),
                    });
                }
            }
        }
        Ok(rows
            .into_iter()
            .map(|info| {
                let trackers = trackers_by_hash
                    .remove(&info.info_hash.to_ascii_lowercase())
                    .unwrap_or_default();
                TransferDetailView {
                    info,
                    trackers,
                    ..Default::default()
                }
            })
            .collect())
    }

    fn validate_url(raw: &str) -> Result<()> {
        let trimmed = raw.trim();
        if trimmed.chars().any(char::is_control) {
            return Err(MonarrError::Policy(
                "Transmission url contains forbidden control characters".into(),
            ));
        }
        let parsed = monarr_kernel::http::validate_http_url_with_policy(
            trimmed,
            monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(MonarrError::Policy(
                "Transmission url must not embed credentials; configure username/password separately"
                    .into(),
            ));
        }
        Ok(())
    }

    pub fn cfg(&self) -> TransmissionConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn with_path_mappings(self, mappings: Vec<RemotePathMapping>) -> Self {
        self.update_path_mappings(mappings);
        self
    }

    pub fn update_path_mappings(&self, mappings: Vec<RemotePathMapping>) {
        *self
            .path_mappings
            .write()
            .unwrap_or_else(|e| e.into_inner()) = mappings;
    }

    pub fn path_mappings(&self) -> Vec<RemotePathMapping> {
        self.path_mappings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn invalidate_trust_caches(&self) {
        *self.version_cache.write().await = None;
        *self.capabilities_cache.write().await = None;
        *self
            .route_caps_tag
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub async fn update_config(&self, next: TransmissionConfig) -> Result<()> {
        Self::validate_url(&next.url)?;
        let next_mappings = next.path_mappings.clone();
        let changed = {
            let mut g = self.cfg.write().unwrap_or_else(|e| e.into_inner());
            let changed = g.url != next.url
                || g.username != next.username
                || g.password.as_ref().map(|p| p.expose_secret())
                    != next.password.as_ref().map(|p| p.expose_secret());
            *g = next;
            changed
        };
        self.update_path_mappings(next_mappings);
        if changed {
            *self.rpc_session.write().await = Default::default();
            self.invalidate_trust_caches().await;
        }
        Ok(())
    }

    fn record_route_caps_tag(&self, caps: &TransmissionCapabilities) {
        *self
            .route_caps_tag
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(format!(
            "{}|{}|{}|{}",
            caps.app_version,
            caps.api_version.as_deref().unwrap_or(""),
            caps.rpc_version.unwrap_or(0),
            caps.supports_v2_torrents
        ));
    }

    pub async fn ensure_capabilities(&self) -> Result<TransmissionCapabilities> {
        {
            let guard = self.capabilities_cache.read().await;
            if let Some((at, caps)) = guard.as_ref() {
                if at.elapsed() < VERSION_CACHE_TTL {
                    return Ok(caps.clone());
                }
            }
        }
        let args = self.rpc_call("session-get", serde_json::json!({})).await?;
        let is_modern = self.rpc_session.read().await.is_modern();
        let caps = TransmissionCapabilities::from_session_args(&args, is_modern);
        self.record_route_caps_tag(&caps);
        *self.capabilities_cache.write().await = Some((Instant::now(), caps.clone()));
        Ok(caps)
    }

    pub async fn verify_paths(&self, media_roots: &[PathBuf]) -> Result<QbitPathVerifyReport> {
        let caps = self.ensure_capabilities().await?;
        let mappings = self.path_mappings();
        let mut targets: Vec<(String, String)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        if let Some(ref dd) = caps.download_dir {
            if seen.insert(dd.clone()) {
                targets.push(("download_dir".into(), dd.clone()));
            }
        }
        for (idx, m) in mappings.iter().enumerate() {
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
        let mut items = Vec::with_capacity(targets.len());
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();

        for (idx, (label, remote_path)) in targets.into_iter().enumerate() {
            let mapped = match translate_remote_to_local(&mappings, Path::new(&remote_path)) {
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
            let src_probe = mapped.join(format!(".monarr-tr-probe-{pid}-{nonce}-{idx}.tmp"));
            let mut writable = false;
            let mut err_msg: Option<String> = None;
            let mut hardlink_ok: Option<bool> = None;
            let mut same_device_as_media: Option<bool> = None;
            if std::fs::write(&src_probe, b"monarr-path-probe").is_ok() {
                writable = true;
            } else {
                err_msg = Some("directory not writable".into());
            }
            if !existing_media_roots.is_empty() {
                let mut all_same_fs = true;
                let mut any_checked = false;
                let mut hl_ok = true;
                let mut hl_tested = false;
                for (m_idx, media_root) in existing_media_roots.iter().enumerate() {
                    if !media_root.exists() {
                        continue;
                    }
                    any_checked = true;
                    if let Ok(same) =
                        monarr_storage::StorageEngine::same_filesystem(&mapped, media_root)
                    {
                        if !same {
                            all_same_fs = false;
                            if err_msg.is_none() {
                                err_msg = Some(format!(
                                    "EXDEV cross-filesystem boundary between '{}' and '{}'",
                                    mapped.display(),
                                    media_root.display()
                                ));
                            }
                        }
                    } else {
                        all_same_fs = false;
                    }
                    if writable {
                        hl_tested = true;
                        let dst_probe = media_root.join(format!(
                            ".monarr-tr-hl-probe-{pid}-{nonce}-{idx}-{m_idx}.tmp"
                        ));
                        match std::fs::hard_link(&src_probe, &dst_probe) {
                            Ok(()) => {
                                let _ = std::fs::remove_file(&dst_probe);
                            }
                            Err(e) => {
                                hl_ok = false;
                                if err_msg.is_none() {
                                    err_msg = Some(format!("hardlink probe failed: {e}"));
                                }
                            }
                        }
                    }
                }
                if any_checked {
                    same_device_as_media = Some(all_same_fs);
                }
                if hl_tested {
                    hardlink_ok = Some(hl_ok);
                }
            }
            let _ = std::fs::remove_file(&src_probe);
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
            instance_id: self.instance_id.clone(),
            default_save_path: caps.download_dir,
            media_roots_checked: existing_media_roots,
            items,
            all_ok,
        })
    }

    pub fn attach_checkpoint_db(&self, db: monarr_db::Database) {
        self.sync_ctrl.attach_checkpoint_db(db);
    }

    pub fn attach_completion_events(&self, events: EventBus) {
        self.sync_ctrl.attach_completion_events(events);
    }

    pub async fn handle_completion_webhook(&self) -> Result<Vec<TransferDeltaCompletion>> {
        self.sync_ctrl.handle_completion_webhook(self).await
    }

    async fn fetch_client_version(&self) -> Result<ClientVersionInfo> {
        let args = self.rpc_call("session-get", serde_json::json!({})).await?;
        let is_modern = self.rpc_session.read().await.is_modern();
        let caps = TransmissionCapabilities::from_session_args(&args, is_modern);
        self.record_route_caps_tag(&caps);
        *self.capabilities_cache.write().await = Some((Instant::now(), caps.clone()));
        let cfg = self.cfg();
        Ok(ClientVersionInfo {
            backend: TransferBackendKind::Transmission,
            instance_id: self.instance_id.clone(),
            client_name: "Transmission".to_string(),
            app_version: caps.app_version,
            api_version: caps.api_version,
            engine_version: None,
            read_only: cfg.read_only,
            reachable: true,
            error: None,
        })
    }

    async fn ensure_strict_whitelist_client_verified(&self, strict_domain: &str) -> Result<()> {
        {
            let guard = self.version_cache.read().await;
            if let Some((cached_at, info)) = guard.as_ref() {
                if cached_at.elapsed() < VERSION_CACHE_TTL
                    && info.reachable
                    && validate_strict_whitelist_client_for_tracker(
                        strict_domain,
                        "Transmission",
                        &info.app_version,
                    )
                    .is_ok()
                {
                    return Ok(());
                }
            }
        }

        let ver = self.fetch_client_version().await.map_err(|e| {
            MonarrError::Policy(format!(
                "refusing strict-whitelist torrent add ({strict_domain}): failed to verify Transmission version ({e}); ensure Transmission is reachable and runs a whitelisted stable version"
            ))
        })?;
        if !ver.reachable {
            return Err(MonarrError::Policy(format!(
                "refusing strict-whitelist torrent add ({strict_domain}): Transmission is unreachable ({}); verify connectivity and ensure a whitelisted stable version",
                ver.error.as_deref().unwrap_or("unknown error")
            )));
        }
        validate_strict_whitelist_client_for_tracker(
            strict_domain,
            "Transmission",
            &ver.app_version,
        )?;

        *self.version_cache.write().await = Some((Instant::now(), ver));
        Ok(())
    }

    async fn submit_transmission(
        &self,
        req: AddTransferRequest,
        binding: Option<Binding>,
    ) -> Submission<TransferInfo> {
        use TransferSubmissionError::Rejected;
        if self.cfg().read_only {
            return Err(Rejected(MonarrError::Policy(
                "transmission backend is configured read_only; mutation refused".into(),
            )));
        }
        let mut args = serde_json::Map::new();
        args.insert("paused".into(), serde_json::Value::Bool(req.paused));
        let strict_domains_verified: Vec<String>;
        let parsed_meta = match &req.source {
            TransferSource::TorrentBytes(raw) => {
                let meta = TorrentMetainfo::from_bytes(raw).map_err(Rejected)?;
                retained::check_write(&meta.info_hash_v1_hex).map_err(Rejected)?;
                validate_strict_private_request_and_metadata(&req, Some(&meta))
                    .map_err(Rejected)?;
                let strict_domains = strict_whitelist_domains_for_request(&req, Some(&meta));
                for strict_domain in &strict_domains {
                    self.ensure_strict_whitelist_client_verified(strict_domain)
                        .await
                        .map_err(Rejected)?;
                }
                strict_domains_verified = strict_domains;
                args.insert(
                    "metainfo".into(),
                    serde_json::Value::String(
                        base64::engine::general_purpose::STANDARD.encode(raw),
                    ),
                );
                Some(meta)
            }
            TransferSource::Magnet(uri) => {
                if let Some(hash) = TransferRouter::extract_info_hash_from_request(&req) {
                    retained::check_write(&hash).map_err(Rejected)?;
                }
                validate_strict_private_request_and_metadata(&req, None).map_err(Rejected)?;
                let strict_domains = strict_whitelist_domains_for_request(&req, None);
                for strict_domain in &strict_domains {
                    self.ensure_strict_whitelist_client_verified(strict_domain)
                        .await
                        .map_err(Rejected)?;
                }
                strict_domains_verified = strict_domains;
                args.insert("filename".into(), serde_json::Value::String(uri.clone()));
                None
            }
            TransferSource::NzbBytes(_) => {
                return Err(Rejected(MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: "Transmission cannot accept NZB files".into(),
                }));
            }
        };
        if !strict_domains_verified.is_empty() {
            let router_opt = self
                .egress_router
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(WeakTransferRouter::upgrade);
            if let Some(router) = router_opt {
                router
                    .ensure_strict_tracker_egress_budget(
                        &req,
                        TransferBackendKind::Transmission,
                        self.instance_id(),
                    )
                    .await
                    .map_err(Rejected)?;
            }
        }
        if req.sequential_download == Some(true)
            && parsed_meta.as_ref().is_some_and(|m| m.is_private)
        {
            return Err(Rejected(MonarrError::Policy(
                "refusing to add private torrent with sequential_download=true".into(),
            )));
        }
        let mapped_save_path = match &req.save_path {
            Some(save) => {
                let remote = self.translate_local_to_remote(save).map_err(Rejected)?;
                args.insert(
                    "download-dir".into(),
                    serde_json::Value::String(remote.to_string_lossy().to_string()),
                );
                Some(remote)
            }
            None => None,
        };
        // Send selection and labels atomically on the first add. A follow-up
        // torrent-set could mutate someone else's duplicate.
        let labels = transmission_labels(req.category.as_deref(), &req.tags).map_err(Rejected)?;
        if !labels.is_empty() {
            args.insert("labels".into(), serde_json::json!(labels));
        }
        if let Some(priorities) = &req.initial_file_priorities {
            let mut selected: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for (&index, &priority) in priorities {
                if parsed_meta
                    .as_ref()
                    .is_none_or(|meta| index >= meta.files.len())
                {
                    return Err(Rejected(MonarrError::Policy(
                        "Transmission selection requires known file slots".into(),
                    )));
                }
                if priority == TransferFilePriority::DoNotDownload {
                    selected.entry("files-unwanted").or_default().push(index);
                } else {
                    selected.entry("files-wanted").or_default().push(index);
                    selected
                        .entry(if priority == TransferFilePriority::Normal {
                            "priority-normal"
                        } else {
                            "priority-high"
                        })
                        .or_default()
                        .push(index);
                }
            }
            for (field, indices) in selected {
                args.insert(field.into(), serde_json::json!(indices));
            }
        }
        let args_val = serde_json::Value::Object(args);
        let reply = match if !strict_domains_verified.is_empty() {
            self.rpc_payload_stop_on_live_rotation("torrent-add", args_val.clone())
                .await?
        } else {
            Some(self.rpc_payload("torrent-add", args_val.clone()).await?)
        } {
            Some(reply) => reply,
            None => {
                for sd in &strict_domains_verified {
                    self.ensure_strict_whitelist_client_verified(sd)
                        .await
                        .map_err(Rejected)?;
                }
                self.rpc_payload("torrent-add", args_val).await?
            }
        };
        let (hash, name) = if let Some(binding) = binding {
            binding.transmission_receipt(reply)?
        } else {
            let res = reply.result()?;
            if res.get("torrent-duplicate").is_some() {
                return Err(Rejected(MonarrError::Policy(
                    "torrent already exists in Transmission (torrent-duplicate); refusing duplicate add".into(),
                )));
            }
            let added = res
                .get("torrent-added")
                .cloned()
                .ok_or_else(|| MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: "torrent-add response missing torrent-added object".into(),
                })?;
            (
                added["hashString"]
                    .as_str()
                    .unwrap_or("pending")
                    .to_ascii_lowercase(),
                added["name"].as_str().map(ToOwned::to_owned),
            )
        };
        let name = name
            .or_else(|| parsed_meta.as_ref().map(|m| m.name.clone()))
            .unwrap_or_else(|| "unknown".to_string());
        *self.last_observed_transfers.write().await = None;
        Ok(TransferInfo {
            id: hash.clone(),
            info_hash: hash,
            name,
            backend: TransferBackendKind::Transmission,
            instance_id: self.instance_id.clone(),
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private: parsed_meta.as_ref().is_some_and(|m| m.is_private),
            tracker_domain: parsed_meta.as_ref().and_then(|m| m.tracker_domain()),
            tracker_status: None,
            category: req.category,
            tags: req.tags,
            save_path: mapped_save_path.unwrap_or_default(),
            total_bytes: parsed_meta.as_ref().map_or(0, |m| m.total_size),
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
            last_activity_at: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            client_state: None,
            ..Default::default()
        })
    }
}

#[async_trait]
impl TransferBackend for TransmissionBackend {
    async fn prepare_handoff_route(&self) -> Result<()> {
        self.ensure_capabilities().await.map(|_| ())
    }

    fn handoff_route(&self, _: Option<&str>) -> Option<([u8; 32], bool)> {
        let cfg = self.cfg();
        let mappings = self.path_mappings();
        let cred_tag =
            secret_fingerprint_tag(&[cfg.password.as_ref().map_or("", |s| s.expose_secret())]);
        let caps_tag = self
            .route_caps_tag
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        migrate::route_identity(
            &(
                self.kind(),
                self.instance_id(),
                &cfg.url,
                &cfg.username,
                cfg.password.is_some(),
                &mappings,
                cred_tag,
                caps_tag,
            ),
            !cfg.read_only,
        )
    }

    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Transmission
    }

    fn name(&self) -> &str {
        &self.instance_id
    }

    fn translate_remote_to_local(&self, remote: &Path) -> Result<PathBuf> {
        translate_remote_to_local(&self.path_mappings(), remote)
    }

    fn translate_local_to_remote(&self, local: &Path) -> Result<PathBuf> {
        translate_local_to_remote(&self.path_mappings(), local)
    }

    async fn removal_inventory(&self, with_files: bool) -> Result<Vec<TransferInfo>> {
        let mut rows = self.list_transfers().await?;
        if with_files {
            self.hydrate_transfer_details(&mut rows).await?;
            for t in &rows {
                if t.has_metadata != Some(false) && t.total_bytes > 0 && t.files.is_empty() {
                    return Err(MonarrError::Transfer {
                        backend: self.name().into(),
                        message: format!(
                            "incomplete inventory: missing Transmission file list for '{}'",
                            t.info_hash
                        ),
                    });
                }
            }
        }
        Ok(rows)
    }

    fn validate_removal(&self, transfer: &TransferInfo) -> Result<()> {
        retained::check_write(&transfer.info_hash)?;
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "transmission is configured read_only; removal refused".into(),
            ));
        }
        Ok(())
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.list_transfers_with_trackers().await?.0)
    }

    async fn hydrate_transfer_details(&self, transfers: &mut [TransferInfo]) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct File {
            name: PathBuf,
            length: u64,
            bytes_completed: u64,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Stats {
            bytes_completed: u64,
            wanted: bool,
            priority: i64,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Torrent {
            hash_string: String,
            download_dir: PathBuf,
            files: Vec<File>,
            file_stats: Vec<Stats>,
            status: i64,
            error: i64,
            #[serde(default)]
            labels: Vec<String>,
            total_size: u64,
            metadata_percent_complete: f64,
            have_unchecked: u64,
            have_valid: u64,
            left_until_done: u64,
            percent_done: f64,
            added_date: i64,
        }

        let mut selected: Vec<_> = transfers
            .iter_mut()
            .filter(|t| {
                t.backend == self.kind()
                    && (t.instance_id.is_empty()
                        || t.instance_id.eq_ignore_ascii_case(self.instance_id()))
                    && t.files.is_empty()
            })
            .collect();
        // Keep normal polling light and bound the size of each file-list response.
        for batch in selected.chunks_mut(64) {
            let ids: Vec<_> = batch.iter().map(|t| t.info_hash.as_str()).collect();
            let mut args = self
                .rpc_call(
                    "torrent-get",
                    serde_json::json!({
                        "ids": ids,
                        "fields": ["hashString", "downloadDir", "files", "fileStats", "status", "error",
                        "labels","totalSize","metadataPercentComplete","haveUnchecked","haveValid",
                        "leftUntilDone","percentDone","addedDate"],
                    }),
                )
                .await?;
            let rows: Vec<Torrent> =
                serde_json::from_value(args["torrents"].take()).map_err(|e| {
                    MonarrError::Transfer {
                        backend: self.name().into(),
                        message: format!("invalid Transmission file list: {e}"),
                    }
                })?;
            if rows.len() != batch.len() {
                return Err(MonarrError::Policy(
                    "ambiguous Transmission file inventory".into(),
                ));
            }
            let mut by_hash: HashMap<_, _> = rows
                .into_iter()
                .map(|t| (t.hash_string.to_ascii_lowercase(), t))
                .collect();
            for transfer in batch {
                let row = by_hash
                    .remove(&transfer.info_hash.to_ascii_lowercase())
                    .ok_or_else(|| {
                        MonarrError::NotFound(format!(
                            "Transmission omitted '{}'",
                            transfer.info_hash
                        ))
                    })?;
                let (category, tags) = transmission_category(row.labels)?;
                if row.download_dir != transfer.save_path
                    || !row.download_dir.is_absolute()
                    || row
                        .download_dir
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                    || tags != transfer.tags
                    || category != transfer.category
                    || row.added_date != transfer.added_at.timestamp()
                    || row.total_size != transfer.total_bytes
                    || row.files.len() != row.file_stats.len()
                    || (row.metadata_percent_complete == 1.0 && row.files.is_empty())
                {
                    return Err(MonarrError::Policy(
                        "Transmission metadata, labels, path or slots changed".into(),
                    ));
                }
                let mut files = Vec::with_capacity(row.files.len());
                let mut unique = HashSet::new();
                let mut size = 0u64;
                let mut wanted = 0u64;
                for (index, (file, stats)) in row.files.into_iter().zip(row.file_stats).enumerate()
                {
                    if file.name.as_os_str().is_empty()
                        || file
                            .name
                            .components()
                            .any(|c| !matches!(c, std::path::Component::Normal(_)))
                    {
                        return Err(MonarrError::Policy("invalid Transmission file path".into()));
                    }
                    if !unique.insert(file.name.clone())
                        || stats.bytes_completed != file.bytes_completed
                        || file.bytes_completed > file.length
                        || !(-1..=1).contains(&stats.priority)
                    {
                        return Err(MonarrError::Policy(
                            "inconsistent Transmission file statistics".into(),
                        ));
                    }
                    size = size.checked_add(file.length).ok_or_else(|| {
                        MonarrError::Policy("Transmission payload too large".into())
                    })?;
                    if stats.wanted {
                        wanted += file.length;
                    }
                    let verified_bytes = if row.have_unchecked == 0 {
                        file.bytes_completed
                    } else {
                        0
                    };
                    files.push(TransferFile {
                        index,
                        path: row.download_dir.join(file.name),
                        size_bytes: file.length,
                        verified_bytes,
                        progress: if file.length == 0 {
                            1.0
                        } else {
                            file.bytes_completed as f64 / file.length as f64
                        },
                        priority: if !stats.wanted {
                            TransferFilePriority::DoNotDownload
                        } else if stats.priority == 1 {
                            TransferFilePriority::High
                        } else {
                            TransferFilePriority::Normal
                        },
                    });
                }
                if row.metadata_percent_complete == 1.0 && size != row.total_size {
                    return Err(MonarrError::Policy(
                        "Transmission files disagree with total length".into(),
                    ));
                }
                transfer.state = transmission_state(row.status, row.error);
                transfer.client_state = Some(row.status.to_string());
                transfer.has_metadata = Some(row.metadata_percent_complete == 1.0);
                transfer.amount_left = Some(row.left_until_done);
                transfer.progress = row.percent_done;
                if row.percent_done == 1.0
                    && (row.have_unchecked != 0
                        || row.have_valid < wanted
                        || row.left_until_done != 0
                        || row.metadata_percent_complete != 1.0
                        || files.iter().any(|f| {
                            f.priority != TransferFilePriority::DoNotDownload
                                && f.verified_bytes != f.size_bytes
                        }))
                {
                    transfer.state = TransferState::Checking;
                }
                transfer.files = files;
            }
        }
        Ok(())
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<TransferDetailView> {
        let needle = info_hash.to_ascii_lowercase();
        let (all, mut trackers_by_hash) = self.list_transfers_with_trackers().await?;
        let mut info = all
            .into_iter()
            .find(|t| t.info_hash == needle)
            .ok_or_else(|| {
                MonarrError::NotFound(format!("Transmission transfer '{info_hash}' not found"))
            })?;
        self.hydrate_transfer_details(std::slice::from_mut(&mut info))
            .await?;
        let trackers = trackers_by_hash.remove(&needle).unwrap_or_default();
        Ok(TransferDetailView {
            info,
            trackers,
            ..Default::default()
        })
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let all = self.list_transfers().await?;
        let needle = info_hash.to_ascii_lowercase();
        Ok(all.into_iter().find(|t| t.info_hash == needle))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.submit_transmission(req, None)
            .await
            .map_err(TransferSubmissionError::into_inner)
    }

    async fn add_bound_transfer(&self, req: AddTransferRequest) -> Submission<TransferInfo> {
        let binding = Binding::new(&req, self)?;
        self.submit_transmission(req, Some(binding)).await
    }

    async fn set_file_priority(
        &self,
        info_hash: &str,
        indices: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        self.update_file_selection(info_hash, indices, priority)
            .await
    }

    async fn tune_transfer(&self, info_hash: &str, patch: &TransferTuningPatch) -> Result<()> {
        self.update_labels(info_hash, patch).await
    }

    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        self.check_writer(info_hash)?;
        let hash = info_hash.to_ascii_lowercase();
        self.rpc_call("torrent-reannounce", serde_json::json!({"ids":[hash]}))
            .await?;
        Ok(())
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.check_writer(info_hash)?;
        let hash = info_hash.to_ascii_lowercase();
        let method = match action {
            TransferAction::Pause => "torrent-stop",
            TransferAction::Resume => "torrent-start",
            TransferAction::Recheck => "torrent-verify",
            TransferAction::Remove => "torrent-remove",
        };
        let mut args = serde_json::json!({ "ids": [hash] });
        if action == TransferAction::Remove {
            safe_remove::require_detach_only(delete_policy)?;
            args["delete-local-data"] = serde_json::Value::Bool(false);
        }
        let _ = self.rpc_call(method, args).await?;
        if action == TransferAction::Remove {
            *self.last_observed_transfers.write().await = None;
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        let _ = self.rpc_call("session-get", serde_json::json!({})).await?;
        Ok(())
    }

    async fn poll_delta_completions(&self) -> Result<Vec<TransferDeltaCompletion>> {
        self.sync_ctrl.poll_delta_completions(self).await
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        let client_name = "Transmission".to_string();
        match self.fetch_client_version().await {
            Ok(info) => Some(info),
            Err(e) => Some(ClientVersionInfo {
                backend: TransferBackendKind::Transmission,
                instance_id: self.instance_id.clone(),
                client_name,
                app_version: "unknown".into(),
                api_version: None,
                engine_version: None,
                read_only: self.cfg().read_only,
                reachable: false,
                error: Some(e.to_string()),
            }),
        }
    }
}

impl TransmissionBackend {
    async fn list_transfers_with_trackers(
        &self,
    ) -> Result<(
        Vec<TransferInfo>,
        HashMap<String, Vec<monarr_core::TransferTrackerInfo>>,
    )> {
        let args = self
            .rpc_call(
                "torrent-get",
                serde_json::json!({
                    "fields": [
                        "hashString", "name", "status", "downloadDir", "totalSize",
                        "downloadedEver", "uploadedEver", "rateDownload", "rateUpload",
                        "percentDone", "uploadRatio", "secondsSeeding", "addedDate",
                        "doneDate", "isPrivate", "labels", "error", "metadataPercentComplete", "leftUntilDone", "trackers", "trackerStats", "activityDate"
                    ]
                }),
            )
            .await?;
        let mut out = Vec::new();
        let mut trackers_by_hash = HashMap::new();
        let list = args
            .get("torrents")
            .and_then(|t| t.as_array())
            .ok_or_else(|| MonarrError::Policy("missing Transmission inventory".into()))?;
        let mut seen = HashSet::new();
        for t in list {
            let hash = t["hashString"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if hash.len() != 40
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || !seen.insert(hash.clone())
            {
                return Err(MonarrError::Policy(
                    "invalid or duplicate Transmission transfer identity".into(),
                ));
            }
            let status_code = t["status"].as_i64().unwrap_or(-1);
            let state = transmission_state(status_code, t["error"].as_i64().unwrap_or(0));
            let labels = if t["labels"].is_null() {
                Vec::new()
            } else {
                serde_json::from_value(t["labels"].clone())
                    .map_err(|_| MonarrError::Policy("invalid Transmission labels".into()))?
            };
            let (category, tags) = transmission_category(labels)?;
            let parsed_trackers = Self::parse_transmission_tracker_infos(t);
            let tracker_domain = t["trackers"]
                .as_array()
                .and_then(|rows| {
                    rows.iter()
                        .find_map(|r| r["announce"].as_str().and_then(extract_tracker_host))
                })
                .or_else(|| {
                    parsed_trackers
                        .iter()
                        .find_map(|tr| extract_tracker_host(&tr.url))
                });
            let tracker_status = t["trackerStats"]
                .as_array()
                .and_then(|rows| {
                    rows.iter().find_map(|r| {
                        r["lastAnnounceResult"]
                            .as_str()
                            .filter(|v| !v.trim().is_empty())
                    })
                })
                .map(monarr_core::redact_embedded_urls);
            trackers_by_hash.insert(hash.clone(), parsed_trackers);
            out.push(TransferInfo {
                id: hash.clone(),
                info_hash: hash,
                name: t["name"].as_str().unwrap_or_default().to_string(),
                backend: TransferBackendKind::Transmission,
                instance_id: self.instance_id.clone(),
                state,
                is_private: t["isPrivate"].as_bool().unwrap_or(false),
                tracker_domain,
                tracker_status,
                category,
                tags,
                amount_left: t["leftUntilDone"].as_u64(),
                has_metadata: t["metadataPercentComplete"].as_f64().map(|v| v == 1.0),
                save_path: PathBuf::from(t["downloadDir"].as_str().unwrap_or_default()),
                total_bytes: t["totalSize"].as_u64().unwrap_or(0),
                downloaded_bytes: t["downloadedEver"].as_u64().unwrap_or(0),
                uploaded_bytes: t["uploadedEver"].as_u64().unwrap_or(0),
                download_rate_bps: t["rateDownload"].as_u64().unwrap_or(0),
                upload_rate_bps: t["rateUpload"].as_u64().unwrap_or(0),
                progress: t["percentDone"].as_f64().unwrap_or(0.0),
                ratio: t["uploadRatio"].as_f64().unwrap_or(0.0),
                seed_time_secs: t["secondsSeeding"].as_u64().unwrap_or(0),
                added_at: DateTime::from_timestamp(t["addedDate"].as_i64().unwrap_or(0), 0)
                    .unwrap_or_else(Utc::now),
                completed_at: t["doneDate"]
                    .as_i64()
                    .filter(|&v| v > 0)
                    .and_then(|v| DateTime::from_timestamp(v, 0)),
                files: Vec::new(),
                last_activity_at: t["activityDate"]
                    .as_i64()
                    .filter(|&v| v > 0)
                    .and_then(|v| DateTime::from_timestamp(v, 0)),
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: Some(status_code.to_string()),
                ..Default::default()
            });
        }
        *self.last_observed_transfers.write().await = Some(out.clone());
        Ok((out, trackers_by_hash))
    }

    pub async fn audit_client_privacy(&self) -> Result<ClientPrivacyAudit> {
        let args = self.rpc_call("session-get", serde_json::json!({})).await?;
        let dht = args.get("dht-enabled").and_then(|v| v.as_bool());
        let pex = args.get("pex-enabled").and_then(|v| v.as_bool());
        let lsd = args.get("lpd-enabled").and_then(|v| v.as_bool());
        let port_open = match self.rpc_call("port-test", serde_json::json!({})).await {
            Ok(res) => res.get("port-is-open").and_then(|v| v.as_bool()),
            Err(_) => None,
        };
        let mut warnings = Vec::new();
        if dht == Some(true) {
            warnings.push("Transmission global dht-enabled=true (private torrents honor BEP-27, but verify per-torrent)".into());
        }
        if pex == Some(true) {
            warnings.push("Transmission global pex-enabled=true".into());
        }
        if port_open == Some(false) {
            warnings.push("Transmission port-test reports port closed (not connectable; may stall BTN seed time)".into());
        }
        Ok(ClientPrivacyAudit {
            backend: TransferBackendKind::Transmission,
            client_name: "Transmission".into(),
            dht_enabled: dht,
            pex_enabled: pex,
            lsd_enabled: lsd,
            connectable: port_open,
            warnings,
        })
    }
}

// ---- Unified TransferRouter (Multi-Instance qBittorrent + Transmission + Usenet) ----

const ROUTER_VERSION_CACHE_TTL: Duration = Duration::from_secs(5);
const ROUTER_VERSION_TIMEOUT: Duration = Duration::from_secs(2);

type BackendEnabledPredicate = Arc<dyn Fn(TransferBackendKind) -> bool + Send + Sync>;

/// Resolve a qBittorrent instance password from the Vault in canonical priority order:
/// `clients.qbittorrent.<id>.password` -> `clients.qbittorrent.password` -> `qbit.password`,
/// falling back to `cfg.password` when present.
pub fn resolve_qbit_vault_password<F>(cfg: &QbittorrentConfig, mut lookup_vault: F) -> SecretString
where
    F: FnMut(&str) -> Option<SecretString>,
{
    for key in cfg.vault_password_keys() {
        if let Some(secret) = lookup_vault(&key) {
            if !secret.is_empty() {
                return secret;
            }
        }
    }
    cfg.password.clone()
}

/// Resolve a qBittorrent instance WebUI Bearer API key (`v5.2+`) from the Vault in canonical priority order:
/// `clients.qbittorrent.<id>.api_key` -> `clients.qbittorrent.api_key` -> `qbit.api_key`,
/// falling back to `cfg.api_key` when present.
pub fn resolve_qbit_vault_api_key<F>(
    cfg: &QbittorrentConfig,
    mut lookup_vault: F,
) -> Option<SecretString>
where
    F: FnMut(&str) -> Option<SecretString>,
{
    for key in cfg.vault_api_key_keys() {
        if let Some(secret) = lookup_vault(&key) {
            if !secret.is_empty() {
                return Some(secret);
            }
        }
    }
    cfg.api_key.clone().filter(|s| !s.is_empty())
}

#[derive(Clone, Copy)]
enum InstanceMatchMode {
    ExactId,
    IdOrDisplayName,
}

impl InstanceMatchMode {
    fn matches(self, backend: &dyn TransferBackend, needle: &str) -> bool {
        match self {
            Self::ExactId => backend.instance_id().eq_ignore_ascii_case(needle),
            Self::IdOrDisplayName => {
                backend.instance_id().eq_ignore_ascii_case(needle)
                    || backend.name().eq_ignore_ascii_case(needle)
            }
        }
    }
}

type WeakBackendList = std::sync::Weak<RwLock<Vec<Arc<dyn TransferBackend>>>>;
type WeakQbitBackendList = std::sync::Weak<RwLock<Vec<Arc<QbittorrentBackend>>>>;
type WeakTransmissionBackendList = std::sync::Weak<RwLock<Vec<Arc<TransmissionBackend>>>>;
type WeakEnabledPredicate = std::sync::Weak<StdRwLock<Option<BackendEnabledPredicate>>>;
type WeakRouterVersionCache = std::sync::Weak<RwLock<Option<(Instant, Vec<ClientVersionInfo>)>>>;

#[derive(Clone)]
struct WeakTransferRouter {
    cfg: std::sync::Weak<StdRwLock<ExternalClientsConfig>>,
    usenet_default: std::sync::Weak<StdRwLock<Option<String>>>,
    backends: WeakBackendList,
    qbit_backends: WeakQbitBackendList,
    transmission_backends: WeakTransmissionBackendList,
    completion_events: std::sync::Weak<StdRwLock<Option<EventBus>>>,
    backend_enabled_predicate: WeakEnabledPredicate,
    version_cache: WeakRouterVersionCache,
}

impl WeakTransferRouter {
    fn upgrade(&self) -> Option<TransferRouter> {
        Some(TransferRouter {
            cfg: self.cfg.upgrade()?,
            usenet_default: self.usenet_default.upgrade()?,
            backends: self.backends.upgrade()?,
            qbit_backends: self.qbit_backends.upgrade()?,
            transmission_backends: self.transmission_backends.upgrade()?,
            completion_events: self.completion_events.upgrade()?,
            backend_enabled_predicate: self.backend_enabled_predicate.upgrade()?,
            version_cache: self.version_cache.upgrade()?,
            review_store: Default::default(),
        })
    }
}

/// Prepared clients are private until their settings transaction commits.
/// In particular a reused client must keep its old paths and VPN policy if
/// another entry in the same batch fails validation.
pub struct PreparedQbitInstances {
    clients: Vec<Arc<QbittorrentBackend>>,
    updates: Vec<(Arc<QbittorrentBackend>, QbittorrentConfig)>,
}

#[derive(Clone)]
pub struct TransferRouter {
    cfg: Arc<StdRwLock<ExternalClientsConfig>>,
    usenet_default: Arc<StdRwLock<Option<String>>>,
    backends: Arc<RwLock<Vec<Arc<dyn TransferBackend>>>>,
    qbit_backends: Arc<RwLock<Vec<Arc<QbittorrentBackend>>>>,
    transmission_backends: Arc<RwLock<Vec<Arc<TransmissionBackend>>>>,
    completion_events: Arc<StdRwLock<Option<EventBus>>>,
    backend_enabled_predicate: Arc<StdRwLock<Option<BackendEnabledPredicate>>>,
    version_cache: RouterVersionCache,
    pub review_store: monarr_core::ReviewReceiptStore,
}

impl TransferRouter {
    pub fn new(cfg: ExternalClientsConfig) -> Self {
        Self {
            cfg: Arc::new(StdRwLock::new(cfg)),
            usenet_default: Arc::new(StdRwLock::new(None)),
            backends: Arc::new(RwLock::new(Vec::new())),
            qbit_backends: Arc::new(RwLock::new(Vec::new())),
            transmission_backends: Arc::new(RwLock::new(Vec::new())),
            completion_events: Arc::new(StdRwLock::new(None)),
            backend_enabled_predicate: Arc::new(StdRwLock::new(None)),
            version_cache: Arc::new(RwLock::new(None)),
            review_store: Default::default(),
        }
    }

    pub fn module_id_for_backend_kind(kind: TransferBackendKind) -> ModuleId {
        match kind {
            TransferBackendKind::Usenet => ModuleId::Usenet,
            TransferBackendKind::MonarrSwarm => ModuleId::Swarm,
            TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission => {
                ModuleId::BtExternal
            }
        }
    }

    pub fn set_usenet_default(&self, instance_id: Option<String>) {
        *self
            .usenet_default
            .write()
            .unwrap_or_else(|e| e.into_inner()) = instance_id;
    }

    /// Resolve before recording submission intent. The order clients start in
    /// must never decide which endpoint receives an NZB.
    async fn usenet_backend(&self, req: &AddTransferRequest) -> Result<Arc<dyn TransferBackend>> {
        if !self.is_backend_enabled(TransferBackendKind::Usenet) {
            return Err(MonarrError::ModuleDisabled(ModuleId::Usenet));
        }
        if !matches!(req.source, TransferSource::NzbBytes(_))
            || req
                .preferred_backend
                .is_some_and(|kind| kind != TransferBackendKind::Usenet)
            || req.skip_hash_check
            || req.auto_tmm.is_some()
            || req.content_layout.is_some()
            || req.initial_file_priorities.is_some()
            || req.ratio_limit.is_some()
            || req.seeding_time_limit_mins.is_some()
            || req.download_path.is_some()
            || req.use_download_path.is_some()
            || req.stop_condition.is_some()
            || req.sequential_download.is_some()
            || req.first_last_piece_prio.is_some()
            || req.inactive_seeding_time_limit_mins.is_some()
            || req.share_limit_action.is_some()
            || req.dl_limit_bps.is_some()
            || req.up_limit_bps.is_some()
            || req.rename.is_some()
            || req.add_to_top_of_queue.is_some()
        {
            return Err(MonarrError::Policy(
                "invalid NZB source or unsupported transfer options".into(),
            ));
        }
        let requested = req.effective_instance_id();
        let default = self
            .usenet_default
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let name = requested.or(default.as_deref()).map(str::trim);
        let guard = self.backends.read().await;
        let mut matches = guard.iter().filter(|b| match name {
            Some(id) => {
                b.instance_id().eq_ignore_ascii_case(id) || b.name().eq_ignore_ascii_case(id)
            }
            None => b.kind() == TransferBackendKind::Usenet,
        });
        match (matches.next(), matches.next()) {
            (Some(b), None) if b.kind() == TransferBackendKind::Usenet => Ok(Arc::clone(b)),
            (Some(_), Some(_)) => Err(MonarrError::Policy(
                "ambiguous NZB route, configure a unique Usenet instance".into(),
            )),
            _ => Err(MonarrError::Policy(
                "NZB route requires a registered Usenet instance".into(),
            )),
        }
    }

    pub async fn usenet_instance(&self, req: &AddTransferRequest) -> Result<String> {
        Ok(self.usenet_backend(req).await?.instance_id().to_string())
    }

    pub fn set_backend_enabled_predicate(
        &self,
        predicate: Arc<dyn Fn(TransferBackendKind) -> bool + Send + Sync>,
    ) {
        let mut guard = self
            .backend_enabled_predicate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(predicate);
    }

    pub fn is_backend_enabled(&self, kind: TransferBackendKind) -> bool {
        let guard = self
            .backend_enabled_predicate
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_none_or(|pred| pred(kind))
    }

    async fn active_backends(&self) -> Vec<Arc<dyn TransferBackend>> {
        let guard = self.backends.read().await;
        guard
            .iter()
            .filter(|b| self.is_backend_enabled(b.kind()))
            .cloned()
            .collect()
    }

    async fn active_backends_default_first(&self) -> Vec<Arc<dyn TransferBackend>> {
        let default_kind = self.kind();
        let backends = self.active_backends().await;
        let (mut ordered, rest): (Vec<_>, Vec<_>) =
            backends.into_iter().partition(|b| b.kind() == default_kind);
        ordered.extend(rest);
        ordered
    }

    pub fn cfg_snapshot(&self) -> ExternalClientsConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update_cfg(&self, next: ExternalClientsConfig) {
        let mut guard = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        *guard = next;
    }

    pub fn routing_snapshot(&self) -> (TransferBackendKind, BTreeMap<String, TransferBackendKind>) {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        (cfg.default_backend, cfg.tracker_routes.clone())
    }

    pub fn set_tracker_route(&self, domain: String, kind: TransferBackendKind) {
        if let Err(err) = self.try_set_tracker_route(domain, kind) {
            warn!(error = %err, "refused invalid tracker route update");
        }
    }

    pub fn try_set_tracker_route(&self, domain: String, kind: TransferBackendKind) -> Result<()> {
        let key = domain.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Ok(());
        }
        if (kind == TransferBackendKind::MonarrSwarm && !valid_swarm_endpoint(&key))
            || (kind == TransferBackendKind::Usenet
                && extract_tracker_host(&key)
                    .is_some_and(|h| is_strict_whitelist_tracker_domain(&h)))
        {
            return Err(MonarrError::Policy(format!(
                "refusing to route invalid or restricted BitTorrent tracker to {kind} backend"
            )));
        }
        if kind != TransferBackendKind::MonarrSwarm && is_swarm_manifest_uri(&key) {
            return Err(MonarrError::Policy(format!(
                "refusing to route MonarrSwarm manifest to {kind} backend"
            )));
        }
        let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        cfg.tracker_routes.insert(key, kind);
        Ok(())
    }

    pub fn remove_tracker_route(&self, domain: &str) -> bool {
        let key = domain.trim().to_ascii_lowercase();
        let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        cfg.tracker_routes.remove(&key).is_some()
    }

    pub fn set_default_backend(&self, kind: TransferBackendKind) {
        let mut cfg = self.cfg.write().unwrap_or_else(|e| e.into_inner());
        cfg.default_backend = kind;
    }

    fn downgrade(&self) -> WeakTransferRouter {
        WeakTransferRouter {
            cfg: Arc::downgrade(&self.cfg),
            usenet_default: Arc::downgrade(&self.usenet_default),
            backends: Arc::downgrade(&self.backends),
            qbit_backends: Arc::downgrade(&self.qbit_backends),
            transmission_backends: Arc::downgrade(&self.transmission_backends),
            completion_events: Arc::downgrade(&self.completion_events),
            backend_enabled_predicate: Arc::downgrade(&self.backend_enabled_predicate),
            version_cache: Arc::downgrade(&self.version_cache),
        }
    }

    fn attach_completion_events(&self, backend: &QbittorrentBackend) {
        let events = self
            .completion_events
            .read()
            .unwrap_or_else(|e| e.into_inner());
        *backend
            .completion_events
            .write()
            .unwrap_or_else(|e| e.into_inner()) = events.clone();
        *backend
            .egress_router
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(self.downgrade());
    }

    fn attach_transmission_completion_events(&self, backend: &TransmissionBackend) {
        if let Some(bus) = self
            .completion_events
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            backend.attach_completion_events(bus);
        }
        *backend
            .egress_router
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(self.downgrade());
    }

    pub async fn register_qbit_backend(&self, backend: Arc<QbittorrentBackend>) {
        self.attach_completion_events(&backend);
        let id = backend.instance_id().to_string();
        {
            let mut qg = self.qbit_backends.write().await;
            if let Some(slot) = qg
                .iter_mut()
                .find(|b| b.instance_id().eq_ignore_ascii_case(&id))
            {
                *slot = Arc::clone(&backend);
            } else {
                qg.push(Arc::clone(&backend));
            }
        }
        let dyn_backend: Arc<dyn TransferBackend> = backend;
        self.register_backend(dyn_backend).await;
    }

    pub async fn qbit_backends(&self) -> Vec<Arc<QbittorrentBackend>> {
        if !self.is_backend_enabled(TransferBackendKind::Qbittorrent) {
            return Vec::new();
        }
        self.qbit_backends.read().await.clone()
    }

    pub async fn transmission_backends(&self) -> Vec<Arc<TransmissionBackend>> {
        if !self.is_backend_enabled(TransferBackendKind::Transmission) {
            return Vec::new();
        }
        self.transmission_backends.read().await.clone()
    }

    /// Return all active external BitTorrent backends (`qBittorrent` + `Transmission`).
    pub async fn bt_backends(&self) -> Vec<Arc<dyn TransferBackend>> {
        self.active_backends()
            .await
            .into_iter()
            .filter(|b| {
                matches!(
                    b.kind(),
                    TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
                )
            })
            .collect()
    }

    pub async fn register_transmission_backend(&self, backend: Arc<TransmissionBackend>) {
        self.attach_transmission_completion_events(&backend);
        let id = backend.instance_id().to_string();
        {
            let mut tg = self.transmission_backends.write().await;
            if let Some(slot) = tg
                .iter_mut()
                .find(|b| b.instance_id().eq_ignore_ascii_case(&id))
            {
                *slot = Arc::clone(&backend);
            } else {
                tg.push(Arc::clone(&backend));
            }
        }
        let dyn_backend: Arc<dyn TransferBackend> = backend;
        self.register_backend(dyn_backend).await;
    }
    pub async fn qbit_backend(&self, instance_id: Option<&str>) -> Result<Arc<QbittorrentBackend>> {
        if !self.is_backend_enabled(TransferBackendKind::Qbittorrent) {
            return Err(MonarrError::ModuleDisabled(ModuleId::BtExternal));
        }
        let guard = self.qbit_backends.read().await;
        if let Some(id) = instance_id.map(str::trim).filter(|s| !s.is_empty()) {
            guard
                .iter()
                .find(|b| b.instance_id().eq_ignore_ascii_case(id))
                .cloned()
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("qBittorrent instance '{id}' not found"))
                })
        } else {
            guard.first().cloned().ok_or_else(|| {
                MonarrError::NotFound("no qBittorrent instance is configured".into())
            })
        }
    }

    pub async fn qbit_instances_snapshot(&self) -> Vec<QbitInstanceSnapshot> {
        let backends = self.qbit_backends.read().await.clone();
        let mut out = Vec::with_capacity(backends.len());
        for b in backends {
            out.push(b.snapshot().await);
        }
        out
    }

    /// Audit distinct external egress IPs across all registered BitTorrent instances
    /// (`qBittorrent` and `Transmission`) against BTN/PTP's simultaneous 3-IP seeding ceiling.
    ///
    /// - Non-strict instances (`strict_tracker_torrents == 0`) are excluded from IP limit counts.
    /// - Active strict-tracker instances with `(None, None)` external IP are never skipped:
    ///   each counts as a distinct unmergeable egress host and emits an unverified-egress warning.
    /// - BTN and PTP are audited independently per tracker (never merged across trackers).
    /// - IPv4 and IPv6 addresses are canonicalized via `std::net::IpAddr`.
    /// - Dual-stack hosts reporting both IPv4 and IPv6 count as a single egress host so
    ///   2–3 dual-stack seedboxes do not trigger false `4 > 3` IP ban alerts.
    pub async fn audit_fleet_egress_ips(&self) -> QbitFleetIpAudit {
        self.audit_fleet_egress_ips_with_transfers(None).await
    }

    /// Audit distinct external egress IPs across all registered qBittorrent and Transmission
    /// instances against BTN/PTP's simultaneous 3-IP seeding ceiling, optionally reusing a
    /// pre-fetched `TransferInfo` snapshot so Guardian audits incur zero duplicate RPCs.
    pub async fn audit_fleet_egress_ips_with_transfers(
        &self,
        prefetched_transfers: Option<&[TransferInfo]>,
    ) -> QbitFleetIpAudit {
        const MAX_ALLOWED_IPS: usize = 3;
        let qbits = self.qbit_backends.read().await.clone();
        let transmissions = self.transmission_backends.read().await.clone();
        let all_backends = self.backends.read().await.clone();
        let mut distinct: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut btn_endpoints: Vec<(Option<String>, Option<String>)> = Vec::new();
        let mut ptp_endpoints: Vec<(Option<String>, Option<String>)> = Vec::new();
        let mut per_instance = Vec::with_capacity(all_backends.len());
        let mut warnings = Vec::new();

        for qb in &qbits {
            let cfg = qb.cfg();
            let srv = qb.cached_server_state().await;
            let vpn_cached = qb.vpn_cache.read().await.as_ref().map(|(_, v)| v.clone());
            let ext_v4 = srv
                .last_external_address_v4
                .or_else(|| vpn_cached.as_ref().and_then(|v| v.external_ipv4.clone()))
                .as_deref()
                .and_then(canonicalize_external_ip);
            let ext_v6 = srv
                .last_external_address_v6
                .or_else(|| vpn_cached.as_ref().and_then(|v| v.external_ipv6.clone()))
                .as_deref()
                .and_then(canonicalize_external_ip);

            let (strict_count, strict_trackers, has_btn, has_ptp) = {
                let st = qb.sync_state.read().await;
                let mut count = 0usize;
                let mut has_btn = false;
                let mut has_ptp = false;
                let mut domains: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                if !st.torrents.is_empty() || st.rid > 0 {
                    for t in st.torrents.values() {
                        if let Some(host) = extract_tracker_host(&t.tracker) {
                            if is_immutable_btn_tracker_domain(&host) {
                                has_btn = true;
                                count += 1;
                                domains.insert(host);
                            } else if is_immutable_ptp_tracker_domain(&host) {
                                has_ptp = true;
                                count += 1;
                                domains.insert(host);
                            } else if is_strict_whitelist_tracker_domain(&host) {
                                count += 1;
                                domains.insert(host);
                            }
                        }
                    }
                } else if let Some((_, ref cached_items)) = *qb.last_known_transfers.read().await {
                    for t in cached_items {
                        if let Some(ref host) = t.tracker_domain {
                            if is_immutable_btn_tracker_domain(host) {
                                has_btn = true;
                                count += 1;
                                domains.insert(host.clone());
                            } else if is_immutable_ptp_tracker_domain(host) {
                                has_ptp = true;
                                count += 1;
                                domains.insert(host.clone());
                            } else if is_strict_whitelist_tracker_domain(host) {
                                count += 1;
                                domains.insert(host.clone());
                            }
                        }
                    }
                }
                (
                    count,
                    domains.into_iter().collect::<Vec<_>>(),
                    has_btn,
                    has_ptp,
                )
            };

            let instance_id = cfg.effective_instance_id();
            if strict_count > 0 {
                if let Some(ref ip) = ext_v4 {
                    distinct.insert(ip.clone());
                }
                if let Some(ref ip) = ext_v6 {
                    distinct.insert(ip.clone());
                }
                if ext_v4.is_none() && ext_v6.is_none() && (has_btn || has_ptp) {
                    warnings.push(format!(
                        "unverified_egress: qBittorrent instance '{instance_id}' is seeding strict tracker(s) ({}) with None external IP; counted as a distinct unmergeable egress host",
                        strict_trackers.join(", ")
                    ));
                }
                if has_btn {
                    btn_endpoints.push((ext_v4.clone(), ext_v6.clone()));
                }
                if has_ptp {
                    ptp_endpoints.push((ext_v4.clone(), ext_v6.clone()));
                }
            }

            per_instance.push(QbitInstanceIpEntry {
                instance_id,
                display_name: cfg.effective_display_name(),
                external_ipv4: ext_v4,
                external_ipv6: ext_v6,
                strict_tracker_torrents: strict_count,
                strict_trackers,
            });
        }

        // Also include all non-qBit external BT backends (Transmission instances, whether registered via
        // `replace_transmission_instances`, `register_transmission_backend`, or `register_backend`).
        // MonarrSwarm is strictly quarantined from BTN/PTP fleet egress pools (Wall 2).
        for b in &all_backends {
            if matches!(
                b.kind(),
                TransferBackendKind::Usenet
                    | TransferBackendKind::MonarrSwarm
                    | TransferBackendKind::Qbittorrent
            ) || !self.is_backend_enabled(b.kind())
            {
                continue;
            }
            let instance_id = b.instance_id().to_string();
            let tr_typed = transmissions
                .iter()
                .find(|tr| tr.instance_id().eq_ignore_ascii_case(&instance_id));
            let (ext_v4, ext_v6) = tr_typed.map(|tr| tr.external_ips()).unwrap_or((None, None));
            let fetched_rows: Option<Vec<TransferInfo>>;
            let transfers_opt: Option<Vec<&TransferInfo>> = if let Some(prefetched) =
                prefetched_transfers
            {
                Some(
                    prefetched
                        .iter()
                        .filter(|t| {
                            t.backend == b.kind()
                                && t.instance_id.eq_ignore_ascii_case(&instance_id)
                        })
                        .collect(),
                )
            } else {
                fetched_rows = if let Some(tr) = tr_typed {
                    let cached = tr.last_observed_transfers.read().await.clone();
                    match cached {
                        Some(rows) => Some(rows),
                        None => tokio::time::timeout(Duration::from_secs(2), tr.list_transfers())
                            .await
                            .ok()
                            .and_then(|r| r.ok()),
                    }
                } else {
                    tokio::time::timeout(Duration::from_secs(2), b.list_transfers())
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                };
                fetched_rows.as_ref().map(|rows| rows.iter().collect())
            };

            let mut strict_count = 0usize;
            let mut has_btn = false;
            let mut has_ptp = false;
            let mut domains: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            if let Some(rows) = transfers_opt {
                for t in rows {
                    if let Some(host) = t.tracker_domain.as_deref().and_then(extract_tracker_host) {
                        if is_immutable_btn_tracker_domain(&host) {
                            has_btn = true;
                            strict_count += 1;
                            domains.insert(host);
                        } else if is_immutable_ptp_tracker_domain(&host) {
                            has_ptp = true;
                            strict_count += 1;
                            domains.insert(host);
                        } else if is_strict_whitelist_tracker_domain(&host) {
                            strict_count += 1;
                            domains.insert(host);
                        }
                    }
                }
            }
            let strict_trackers: Vec<String> = domains.into_iter().collect();
            if strict_count > 0 {
                if let Some(ref ip) = ext_v4 {
                    distinct.insert(ip.clone());
                }
                if let Some(ref ip) = ext_v6 {
                    distinct.insert(ip.clone());
                }
                if ext_v4.is_none() && ext_v6.is_none() && (has_btn || has_ptp) {
                    warnings.push(format!(
                        "unverified_egress: {} instance '{instance_id}' is seeding strict tracker(s) ({}) with None external IP; counted as a distinct unmergeable egress host",
                        b.kind(),
                        strict_trackers.join(", ")
                    ));
                }
                if has_btn {
                    btn_endpoints.push((ext_v4.clone(), ext_v6.clone()));
                }
                if has_ptp {
                    ptp_endpoints.push((ext_v4.clone(), ext_v6.clone()));
                }
            }

            per_instance.push(QbitInstanceIpEntry {
                instance_id: instance_id.clone(),
                display_name: b.name().to_string(),
                external_ipv4: ext_v4,
                external_ipv6: ext_v6,
                strict_tracker_torrents: strict_count,
                strict_trackers,
            });
        }

        let btn_host_count = count_distinct_egress_hosts(&btn_endpoints);
        let ptp_host_count = count_distinct_egress_hosts(&ptp_endpoints);
        let btn_exceeded = btn_host_count > MAX_ALLOWED_IPS;
        let ptp_exceeded = ptp_host_count > MAX_ALLOWED_IPS;
        let exceeded = btn_exceeded || ptp_exceeded;

        if btn_exceeded {
            warnings.push(format!(
                "BTN fleet reports {btn_host_count} distinct external egress hosts/IPs (max {MAX_ALLOWED_IPS} allowed simultaneously on BTN across {} active instance(s))",
                btn_endpoints.len()
            ));
        }
        if ptp_exceeded {
            warnings.push(format!(
                "PTP fleet reports {ptp_host_count} distinct external egress hosts/IPs (max {MAX_ALLOWED_IPS} allowed simultaneously on PTP across {} active instance(s))",
                ptp_endpoints.len()
            ));
        }

        let distinct_ips: Vec<String> = distinct.into_iter().collect();
        QbitFleetIpAudit {
            distinct_ips,
            max_allowed: MAX_ALLOWED_IPS,
            exceeded,
            per_instance,
            warnings,
        }
    }

    /// Reconcile registered qBittorrent instances live without restarting the daemon.
    /// Existing instances with identical endpoint and credentials update in-place;
    /// any URL, username, password, or API-key change allocates a fresh backend
    /// with an isolated cookie jar so RFC 6265 host-scoped `SID` cookies and sync
    /// caches can never leak to a replaced endpoint or rotated session.
    pub async fn replace_qbit_instances(&self, configs: Vec<QbittorrentConfig>) -> Result<usize> {
        let prepared = self.prepare_qbit_instances(configs).await?;
        Ok(self.publish_instances(prepared, None).await.len())
    }

    pub async fn prepare_qbit_instances(
        &self,
        configs: Vec<QbittorrentConfig>,
    ) -> Result<PreparedQbitInstances> {
        let mut next_qbits: Vec<Arc<QbittorrentBackend>> = Vec::with_capacity(configs.len());
        let mut updates = Vec::new();
        let existing_qbits = self.qbit_backends.read().await.clone();

        for cfg in configs {
            let id = cfg.effective_instance_id();
            let reuse = existing_qbits
                .iter()
                .find(|b| b.instance_id().eq_ignore_ascii_case(&id))
                .filter(|existing| {
                    let cur = existing.cfg();
                    cur.url == cfg.url
                        && cur.username == cfg.username
                        && cur.password.expose_secret() == cfg.password.expose_secret()
                        && cur.api_key.as_ref().map(|s| s.expose_secret())
                            == cfg.api_key.as_ref().map(|s| s.expose_secret())
                });
            if let Some(existing) = reuse {
                monarr_core::validate_qbit_instance_url(&cfg.url)?;
                updates.push((Arc::clone(existing), cfg));
                next_qbits.push(Arc::clone(existing));
            } else {
                let cfg_has_vpn_policy =
                    cfg.require_vpn_bound || cfg.require_vpn_interface.is_some();
                let created = Arc::new(
                    QbittorrentBackend::new(cfg.clone())?
                        .with_vpn_policy(cfg.require_vpn_bound, cfg.require_vpn_interface.clone()),
                );
                if !cfg_has_vpn_policy {
                    if let Some(prev) = existing_qbits
                        .iter()
                        .find(|b| b.instance_id().eq_ignore_ascii_case(&id))
                    {
                        let (req_vpn, exp_iface) = prev.vpn_policy();
                        if req_vpn || exp_iface.is_some() {
                            created.set_vpn_policy(req_vpn, exp_iface);
                        }
                    }
                }
                self.attach_completion_events(&created);
                next_qbits.push(created);
            }
        }

        Ok(PreparedQbitInstances {
            clients: next_qbits,
            updates,
        })
    }

    /// Replace both sets under one route-table guard so a lookup never sees
    /// one half of a changed fleet. None leaves Transmission alone.
    pub async fn publish_instances(
        &self,
        prepared: PreparedQbitInstances,
        transmissions: Option<&[Arc<TransmissionBackend>]>,
    ) -> Vec<Arc<QbittorrentBackend>> {
        let mut qbits = self.qbit_backends.write().await;
        let mut trans = if transmissions.is_some() {
            Some(self.transmission_backends.write().await)
        } else {
            None
        };
        let mut backends = self.backends.write().await;
        for (qb, cfg) in prepared.updates {
            qb.apply_validated_config(cfg);
        }
        *qbits = prepared.clients;
        backends.retain(|b| {
            b.kind() != TransferBackendKind::Qbittorrent
                && (transmissions.is_none() || b.kind() != TransferBackendKind::Transmission)
        });
        for qb in qbits.iter() {
            backends.push(qb.clone());
        }
        if let (Some(tg), Some(next)) = (trans.as_mut(), transmissions) {
            **tg = next.to_vec();
            for client in next {
                self.attach_transmission_completion_events(client);
                backends.push(client.clone());
            }
        }
        let installed = qbits.clone();
        drop(backends);
        drop(trans);
        drop(qbits);
        *self.version_cache.write().await = None;
        installed
    }

    pub async fn backend_for_instance(
        &self,
        instance_id: &str,
    ) -> Option<Arc<dyn TransferBackend>> {
        let needle = instance_id.trim();
        if needle.is_empty() {
            return None;
        }
        let guard = self.backends.read().await;
        guard
            .iter()
            .find(|b| {
                self.is_backend_enabled(b.kind())
                    && (b.instance_id().eq_ignore_ascii_case(needle)
                        || b.name().eq_ignore_ascii_case(needle))
            })
            .cloned()
    }

    pub async fn backend_for_kind(
        &self,
        kind: TransferBackendKind,
    ) -> Option<Arc<dyn TransferBackend>> {
        if !self.is_backend_enabled(kind) {
            return None;
        }
        let guard = self.backends.read().await;
        guard.iter().find(|b| b.kind() == kind).cloned()
    }

    pub async fn backends_for_kind(
        &self,
        kind: TransferBackendKind,
    ) -> Vec<Arc<dyn TransferBackend>> {
        if !self.is_backend_enabled(kind) {
            return Vec::new();
        }
        let guard = self.backends.read().await;
        guard.iter().filter(|b| b.kind() == kind).cloned().collect()
    }

    /// Resolve the live row and its owner in a single pass. Callers that
    /// translate paths must apply them through this same backend handle.
    pub async fn lookup_unique_transfer(
        &self,
        info_hash: &str,
    ) -> Result<Option<(Arc<dyn TransferBackend>, TransferInfo)>> {
        let mut found = None;
        for backend in self.active_backends().await {
            if let Some(info) = backend.get_transfer(info_hash).await? {
                if found.is_some() {
                    return Err(MonarrError::Policy(format!(
                        "ambiguous transfer '{info_hash}', specify a client instance"
                    )));
                }
                found = Some((backend, info));
            }
        }
        Ok(found)
    }

    pub async fn find_backend_for_transfer(
        &self,
        info_hash: &str,
    ) -> Result<Arc<dyn TransferBackend>> {
        self.lookup_unique_transfer(info_hash)
            .await?
            .map(|(backend, _)| backend)
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "transfer '{info_hash}' not found on any active backend"
                ))
            })
    }

    pub async fn find_qbit_backend_for_transfer(
        &self,
        info_hash: &str,
    ) -> Result<Arc<QbittorrentBackend>> {
        let mut found = None;
        for qb in self.qbit_backends().await {
            if qb.get_transfer(info_hash).await?.is_some() && found.replace(qb).is_some() {
                return Err(MonarrError::Policy(format!(
                    "ambiguous transfer '{info_hash}', specify a qBittorrent instance"
                )));
            }
        }
        found.ok_or_else(|| {
            MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found on any active qBittorrent instance"
            ))
        })
    }

    pub async fn get_global_limits_for_instance(
        &self,
        instance_id: Option<&str>,
    ) -> Result<GlobalSpeedLimits> {
        if let Some(id) = instance_id.map(str::trim).filter(|s| !s.is_empty()) {
            let backend = self.backend_for_instance(id).await.ok_or_else(|| {
                MonarrError::NotFound(format!("transfer backend instance '{id}' not found"))
            })?;
            return backend.get_global_limits().await;
        }
        self.get_global_limits().await
    }

    pub async fn set_global_limits_for_instance(
        &self,
        instance_id: Option<&str>,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        if let Some(id) = instance_id.map(str::trim).filter(|s| !s.is_empty()) {
            let backend = self.backend_for_instance(id).await.ok_or_else(|| {
                MonarrError::NotFound(format!("transfer backend instance '{id}' not found"))
            })?;
            return backend.set_global_limits(dl_bps, ul_bps, toggle_alt).await;
        }
        self.set_global_limits(dl_bps, ul_bps, toggle_alt).await
    }

    pub async fn list_categories_for_instance(
        &self,
        instance_id: Option<&str>,
    ) -> Result<Vec<QbitCategory>> {
        let qb = self.qbit_backend(instance_id).await?;
        qb.list_categories_impl().await
    }

    pub async fn upsert_category_for_instance(
        &self,
        instance_id: Option<&str>,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<()> {
        let qb = self.qbit_backend(instance_id).await?;
        qb.upsert_category_impl(name, save_path, download_path)
            .await
    }

    pub async fn remove_categories_for_instance(
        &self,
        instance_id: Option<&str>,
        names: &[String],
    ) -> Result<()> {
        let qb = self.qbit_backend(instance_id).await?;
        qb.remove_categories_impl(names).await
    }

    pub async fn list_tags_for_instance(&self, instance_id: Option<&str>) -> Result<Vec<String>> {
        let qb = self.qbit_backend(instance_id).await?;
        qb.list_tags_impl().await
    }

    pub async fn create_tags_for_instance(
        &self,
        instance_id: Option<&str>,
        tags: &[String],
    ) -> Result<()> {
        let qb = self.qbit_backend(instance_id).await?;
        qb.create_tags_impl(tags).await
    }

    pub async fn delete_tags_for_instance(
        &self,
        instance_id: Option<&str>,
        tags: &[String],
    ) -> Result<()> {
        let qb = self.qbit_backend(instance_id).await?;
        qb.delete_tags_impl(tags).await
    }

    pub async fn translate_remote_to_local_for_instance(
        &self,
        instance_id: Option<&str>,
        remote: &Path,
    ) -> Result<PathBuf> {
        if let Some(id) = instance_id.map(str::trim).filter(|s| !s.is_empty()) {
            let backend = self.backend_for_instance(id).await.ok_or_else(|| {
                MonarrError::NotFound(format!("transfer backend instance '{id}' not found"))
            })?;
            return backend.translate_remote_to_local(remote);
        } else if let Ok(qb) = self.qbit_backend(None).await {
            return qb.translate_remote_to_local(remote);
        }
        Ok(remote.to_path_buf())
    }

    pub async fn translate_local_to_remote_for_instance(
        &self,
        instance_id: Option<&str>,
        local: &Path,
    ) -> Result<PathBuf> {
        if let Some(id) = instance_id.map(str::trim).filter(|s| !s.is_empty()) {
            let backend = self.backend_for_instance(id).await.ok_or_else(|| {
                MonarrError::NotFound(format!("transfer backend instance '{id}' not found"))
            })?;
            return backend.translate_local_to_remote(local);
        } else if let Ok(qb) = self.qbit_backend(None).await {
            return qb.translate_local_to_remote(local);
        }
        Ok(local.to_path_buf())
    }

    pub async fn migrate_transfers(
        &self,
        req: &TransferMigrationRequest,
    ) -> Result<TransferMigrationReport> {
        migrate::migrate_transfers(self, req).await
    }

    /// Publish the complete generation in one write, including removals.
    pub async fn replace_transmission_instances(&self, next: &[Arc<TransmissionBackend>]) {
        {
            let mut tg = self.transmission_backends.write().await;
            *tg = next.to_vec();
        }
        {
            let mut backends = self.backends.write().await;
            backends.retain(|b| b.kind() != TransferBackendKind::Transmission);
            for client in next {
                self.attach_transmission_completion_events(client);
                backends.push(client.clone());
            }
        }
        *self.version_cache.write().await = None;
    }

    pub async fn register_swarm_backend(&self, backend: Arc<dyn TransferBackend>) -> Result<()> {
        if backend.kind() != TransferBackendKind::MonarrSwarm {
            return Err(MonarrError::Policy(format!(
                "expected MonarrSwarm backend, got {}",
                backend.kind()
            )));
        }
        self.register_backend(backend).await;
        Ok(())
    }

    pub async fn register_backend(&self, backend: Arc<dyn TransferBackend>) {
        {
            let mut guard = self.backends.write().await;
            if let Some(slot) = guard
                .iter_mut()
                .find(|b| b.kind() == backend.kind() && b.name() == backend.name())
            {
                *slot = backend;
            } else {
                guard.push(backend);
            }
        }
        *self.version_cache.write().await = None;
    }

    pub async fn unregister_backend_kind(&self, kind: TransferBackendKind) -> usize {
        let removed = {
            let mut guard = self.backends.write().await;
            let before = guard.len();
            guard.retain(|b| b.kind() != kind);
            before.saturating_sub(guard.len())
        };
        if kind == TransferBackendKind::Qbittorrent {
            self.qbit_backends.write().await.clear();
        } else if kind == TransferBackendKind::Transmission {
            self.transmission_backends.write().await.clear();
        }
        *self.version_cache.write().await = None;
        removed
    }

    pub async fn invalidate_version_cache(&self) {
        *self.version_cache.write().await = None;
    }

    pub async fn registered_kinds(&self) -> Vec<TransferBackendKind> {
        let guard = self.backends.read().await;
        let mut kinds = Vec::new();
        for b in guard.iter() {
            let k = b.kind();
            if self.is_backend_enabled(k) && !kinds.contains(&k) {
                kinds.push(k);
            }
        }
        kinds
    }

    pub async fn client_versions(&self) -> Vec<ClientVersionInfo> {
        let backends = self.active_backends().await;
        let prev_cached = {
            let guard = self.version_cache.read().await;
            if let Some((cached_at, versions)) = guard.as_ref() {
                let cache_matches_active = versions.len() == backends.len()
                    && versions.iter().all(|v| self.is_backend_enabled(v.backend))
                    && backends
                        .iter()
                        .all(|b| versions.iter().any(|v| v.backend == b.kind()));
                if cached_at.elapsed() < ROUTER_VERSION_CACHE_TTL && cache_matches_active {
                    return versions.clone();
                }
                versions.clone()
            } else {
                Vec::new()
            }
        };

        let futs = backends.into_iter().map(|b| {
            let prev = prev_cached.clone();
            async move {
                let b_kind = b.kind();
                let b_name = b.name().to_string();
                let b_inst = b.instance_id().to_string();
                match tokio::time::timeout(ROUTER_VERSION_TIMEOUT, b.client_version()).await {
                    Ok(info) => info,
                    Err(_) => {
                        warn!(backend = %b_name, "backend client_version timed out after 2s; using fallback");
                        prev.into_iter()
                            .find(|c| c.backend == b_kind && c.instance_id == b_inst)
                            .or_else(|| {
                                Some(ClientVersionInfo {
                                    backend: b_kind,
                                    instance_id: b_inst,
                                    client_name: b_name,
                                    app_version: "unknown".into(),
                                    api_version: None,
                                    engine_version: None,
                                    read_only: false,
                                    reachable: false,
                                    error: Some("client_version timed out".into()),
                                })
                            })
                    }
                }
            }
        });
        let versions: Vec<ClientVersionInfo> = futures::future::join_all(futs)
            .await
            .into_iter()
            .flatten()
            .collect();
        *self.version_cache.write().await = Some((Instant::now(), versions.clone()));
        versions
    }

    pub async fn hydrate_transfers(&self, transfers: &mut [TransferInfo]) -> Result<()> {
        let backends = self.active_backends().await;
        let mut kind_counts: HashMap<TransferBackendKind, usize> = HashMap::new();
        for b in &backends {
            *kind_counts.entry(b.kind()).or_default() += 1;
        }
        for b in backends {
            let allow_empty_instance = kind_counts.get(&b.kind()).copied().unwrap_or(0) == 1;
            let indices: Vec<usize> = transfers
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    t.backend == b.kind()
                        && if t.instance_id.is_empty() {
                            allow_empty_instance
                        } else {
                            t.instance_id.eq_ignore_ascii_case(b.instance_id())
                        }
                })
                .map(|(i, _)| i)
                .collect();
            if indices.is_empty() {
                continue;
            }
            let mut subset: Vec<TransferInfo> =
                indices.iter().map(|&i| transfers[i].clone()).collect();
            match b.hydrate_transfer_details(&mut subset).await {
                Ok(()) => {
                    for (idx, updated) in indices.into_iter().zip(subset) {
                        transfers[idx] = updated;
                    }
                }
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend hydrate_transfer_details failed (isolated)");
                }
            }
        }
        Ok(())
    }

    pub async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.reannounce_transfer(info_hash).await
    }

    fn select_backend_kind_with_explicit(
        &self,
        req: &AddTransferRequest,
    ) -> (TransferBackendKind, bool) {
        if matches!(req.source, TransferSource::NzbBytes(_)) {
            return (TransferBackendKind::Usenet, true);
        }
        if is_swarm_request(req) {
            return (TransferBackendKind::MonarrSwarm, true);
        }
        if let Some(pref) = req.preferred_backend {
            return (pref, true);
        }
        let mut tracker_domains: Vec<String> = Vec::new();
        if let Some(hint) = req.tracker_hint.as_deref().and_then(extract_tracker_host) {
            tracker_domains.push(hint);
        }
        if let TransferSource::TorrentBytes(raw) = &req.source {
            if let Ok(meta) = TorrentMetainfo::from_bytes(raw) {
                for ann in meta.all_announce_urls() {
                    if let Some(host) = extract_tracker_host(&ann) {
                        if !tracker_domains
                            .iter()
                            .any(|d| d.eq_ignore_ascii_case(&host))
                        {
                            tracker_domains.push(host);
                        }
                    }
                }
            }
        } else if let TransferSource::Magnet(uri) = &req.source {
            if let Ok(parsed) = url::Url::parse(uri.trim()) {
                for (k, v) in parsed.query_pairs() {
                    if k.eq_ignore_ascii_case("tr") {
                        if let Some(host) = extract_tracker_host(&v) {
                            if !tracker_domains
                                .iter()
                                .any(|d| d.eq_ignore_ascii_case(&host))
                            {
                                tracker_domains.push(host);
                            }
                        }
                    }
                }
            }
        }
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        let mut best_match: Option<(usize, TransferBackendKind)> = None;
        for domain in &tracker_domains {
            for (pattern, kind) in &cfg.tracker_routes {
                let pat =
                    extract_tracker_host(pattern).unwrap_or_else(|| pattern.trim().to_string());
                if host_matches_domain(domain, &pat) {
                    let score = pat.len();
                    if best_match.is_none_or(|(best_len, _)| score > best_len) {
                        best_match = Some((score, *kind));
                    }
                }
            }
        }
        if let Some((_, kind)) = best_match {
            return (kind, true);
        }
        (cfg.default_backend, false)
    }

    pub fn select_backend_kind(&self, req: &AddTransferRequest) -> TransferBackendKind {
        self.select_backend_kind_with_explicit(req).0
    }

    pub fn is_strict_whitelist_request(req: &AddTransferRequest) -> Option<String> {
        strict_whitelist_domain_for_request(req, None)
    }

    async fn resolve_named_backend(
        &self,
        guard: &[Arc<dyn TransferBackend>],
        req: &AddTransferRequest,
        target_name: &str,
        match_mode: InstanceMatchMode,
        strict_domain: Option<&str>,
    ) -> Result<Arc<dyn TransferBackend>> {
        let named: Vec<Arc<dyn TransferBackend>> = guard
            .iter()
            .filter(|b| match_mode.matches(b.as_ref(), target_name))
            .cloned()
            .collect();
        let Some(first_kind) = named.first().map(|b| b.kind()) else {
            return Err(MonarrError::Policy(format!(
                "preferred backend instance '{target_name}' is not registered; refusing unsafe fallback"
            )));
        };
        // An explicit driver may narrow a shared instance name. It must
        // never redirect the command to a client of another driver, and
        // registration order must never pick between same-named clients.
        let scoped: Vec<Arc<dyn TransferBackend>> = named
            .into_iter()
            .filter(|b| req.preferred_backend.is_none_or(|kind| b.kind() == kind))
            .collect();
        let candidate = match scoped.as_slice() {
            [only] => Arc::clone(only),
            [] => {
                return Err(MonarrError::Policy(format!(
                    "instance '{target_name}' is a {first_kind} client, not the explicit driver; refusing unsafe fallback"
                )));
            }
            _ => {
                return Err(MonarrError::Policy(format!(
                    "instance '{target_name}' matches several clients; specify its driver"
                )));
            }
        };
        // Both selectors must name the chosen client when both are set.
        if let Some(other) = [
            req.instance_id.as_deref(),
            req.preferred_backend_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|&id| !id.is_empty() && !match_mode.matches(candidate.as_ref(), id))
        {
            return Err(MonarrError::Policy(format!(
                "instance selectors '{target_name}' and '{other}' disagree; refusing unsafe fallback"
            )));
        }
        let chosen_kind = candidate.kind();

        if matches!(req.source, TransferSource::NzbBytes(_))
            != (chosen_kind == TransferBackendKind::Usenet)
        {
            return Err(MonarrError::Policy(format!(
                "transfer protocol does not match named backend '{target_name}'"
            )));
        }

        if chosen_kind == TransferBackendKind::MonarrSwarm {
            validate_swarm_route(req)?;
        } else if is_swarm_request(req) {
            return Err(MonarrError::Policy(format!(
                "MonarrSwarm manifest/torrent cannot route to '{chosen_kind}' backend '{target_name}'"
            )));
        }

        if !self.is_backend_enabled(chosen_kind) {
            return Err(MonarrError::ModuleDisabled(
                Self::module_id_for_backend_kind(chosen_kind),
            ));
        }

        if let Some(domain) = strict_domain {
            if !matches!(req.source, TransferSource::NzbBytes(_))
                && !matches!(
                    chosen_kind,
                    TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
                )
            {
                return Err(MonarrError::Policy(format!(
                    "strict-whitelist tracker '{domain}' requires a whitelisted external BT client (qBittorrent/Transmission), refusing '{chosen_kind}'"
                )));
            }
        }

        Ok(candidate)
    }

    async fn check_duplicate_hash_across_active_bt_clients(
        &self,
        guard: &[Arc<dyn TransferBackend>],
        info_hash: Option<&str>,
    ) -> Result<()> {
        let Some(hash) = info_hash else {
            return Ok(());
        };
        for existing_backend in guard.iter().filter(|b| {
            !matches!(
                b.kind(),
                TransferBackendKind::Usenet | TransferBackendKind::MonarrSwarm
            ) && self.is_backend_enabled(b.kind())
        }) {
            // Query live uncached `removal_inventory(false)` rather than `get_transfer`
            // so a <=300s stale `last_known_transfers` cache or unreachable sibling
            // client can never allow a same-IP duplicate infohash announce on BTN/PTP.
            let live_inventory = existing_backend.removal_inventory(false).await?;
            if let Some(existing) = live_inventory
                .into_iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(hash))
            {
                return Err(MonarrError::Policy(format!(
                    "refusing duplicate transfer '{hash}' already loaded on '{}' (strict trackers prohibit running the same infohash on multiple clients from one IP)",
                    existing.backend
                )));
            }
        }
        Ok(())
    }

    /// Enforce fail-closed `<= 3` simultaneous egress hosts/IPs per strict tracker (BTN / PTP)
    /// across ALL active BitTorrent backends (qBittorrent + Transmission) prior to admission.
    /// Instances with unknown external IP `(None, None)` count conservatively as distinct hosts
    /// (`known_distinct + unknown_instances > 3` fails closed with `0` RPCs to the target client).
    pub async fn ensure_strict_tracker_egress_budget(
        &self,
        req: &AddTransferRequest,
        target_kind: TransferBackendKind,
        target_instance_id: &str,
    ) -> Result<()> {
        const MAX_ALLOWED_IPS: usize = 3;
        if matches!(req.source, TransferSource::NzbBytes(_)) {
            return Ok(());
        }
        let strict_domains = strict_whitelist_domains_for_request(req, None);
        if strict_domains.is_empty() {
            return Ok(());
        }
        let req_has_btn = strict_domains
            .iter()
            .any(|d| is_immutable_btn_tracker_domain(d));
        let req_has_ptp = strict_domains
            .iter()
            .any(|d| is_immutable_ptp_tracker_domain(d));
        if !req_has_btn && !req_has_ptp {
            return Ok(());
        }

        let mut btn_endpoints: Vec<(Option<String>, Option<String>)> = Vec::new();
        let mut ptp_endpoints: Vec<(Option<String>, Option<String>)> = Vec::new();
        let mut target_accounted = false;

        let qbits = self.qbit_backends().await;
        let transmissions = self.transmission_backends.read().await.clone();
        for qb in &qbits {
            let id = qb.instance_id();
            let is_target = target_kind == TransferBackendKind::Qbittorrent
                && id.eq_ignore_ascii_case(target_instance_id);
            if is_target {
                target_accounted = true;
            }
            let srv = qb.cached_server_state().await;
            let vpn_cached = qb.vpn_cache.read().await.as_ref().map(|(_, v)| v.clone());
            let ext_v4 = srv
                .last_external_address_v4
                .or_else(|| vpn_cached.as_ref().and_then(|v| v.external_ipv4.clone()))
                .as_deref()
                .and_then(canonicalize_external_ip);
            let ext_v6 = srv
                .last_external_address_v6
                .or_else(|| vpn_cached.as_ref().and_then(|v| v.external_ipv6.clone()))
                .as_deref()
                .and_then(canonicalize_external_ip);

            let (mut has_btn, mut has_ptp) = {
                let st = qb.sync_state.read().await;
                let mut b = false;
                let mut p = false;
                if !st.torrents.is_empty() || st.rid > 0 {
                    for t in st.torrents.values() {
                        if let Some(host) = extract_tracker_host(&t.tracker) {
                            if is_immutable_btn_tracker_domain(&host) {
                                b = true;
                            } else if is_immutable_ptp_tracker_domain(&host) {
                                p = true;
                            }
                        }
                    }
                } else if let Some((_, ref cached_items)) = *qb.last_known_transfers.read().await {
                    for t in cached_items {
                        if let Some(host) =
                            t.tracker_domain.as_deref().and_then(extract_tracker_host)
                        {
                            if is_immutable_btn_tracker_domain(&host) {
                                b = true;
                            } else if is_immutable_ptp_tracker_domain(&host) {
                                p = true;
                            }
                        }
                    }
                }
                (b, p)
            };
            if is_target {
                has_btn |= req_has_btn;
                has_ptp |= req_has_ptp;
            }
            if has_btn {
                btn_endpoints.push((ext_v4.clone(), ext_v6.clone()));
            }
            if has_ptp {
                ptp_endpoints.push((ext_v4, ext_v6));
            }
        }

        if !target_accounted {
            // Target is a Transmission or non-qBit BT backend; use configured external IPs if set,
            // otherwise `(None, None)` fails closed as a distinct unknown egress host.
            let (target_v4, target_v6) = transmissions
                .iter()
                .find(|tr| {
                    target_kind == TransferBackendKind::Transmission
                        && tr.instance_id().eq_ignore_ascii_case(target_instance_id)
                })
                .map(|tr| tr.external_ips())
                .unwrap_or((None, None));
            if req_has_btn {
                btn_endpoints.push((target_v4.clone(), target_v6.clone()));
            }
            if req_has_ptp {
                ptp_endpoints.push((target_v4, target_v6));
            }
        }

        let check_ceiling = |btn_ep: &[(Option<String>, Option<String>)],
                             ptp_ep: &[(Option<String>, Option<String>)]|
         -> Result<()> {
            if req_has_btn {
                let count = count_distinct_egress_hosts(btn_ep);
                if count > MAX_ALLOWED_IPS {
                    return Err(MonarrError::Policy(format!(
                        "refusing strict-whitelist BTN transfer on '{target_instance_id}': fleet would exceed BTN's {MAX_ALLOWED_IPS}-IP simultaneous egress ceiling ({count} distinct/unknown egress hosts)"
                    )));
                }
            }
            if req_has_ptp {
                let count = count_distinct_egress_hosts(ptp_ep);
                if count > MAX_ALLOWED_IPS {
                    return Err(MonarrError::Policy(format!(
                        "refusing strict-whitelist PTP transfer on '{target_instance_id}': fleet would exceed PTP's {MAX_ALLOWED_IPS}-IP simultaneous egress ceiling ({count} distinct/unknown egress hosts)"
                    )));
                }
            }
            Ok(())
        };

        // Fast fail-closed check before touching any non-target RPC backend (guarantees 0 RPCs
        // when in-memory fleet + target already exceed 3 egress hosts).
        check_ceiling(&btn_endpoints, &ptp_endpoints)?;

        let other_bt: Vec<Arc<dyn TransferBackend>> = self
            .backends
            .read()
            .await
            .iter()
            .filter(|b| {
                b.kind() == TransferBackendKind::Transmission
                    && self.is_backend_enabled(b.kind())
                    && !(target_kind == TransferBackendKind::Transmission
                        && b.instance_id().eq_ignore_ascii_case(target_instance_id))
            })
            .cloned()
            .collect();

        for bt in other_bt {
            let (bt_v4, bt_v6) = transmissions
                .iter()
                .find(|tr| tr.instance_id().eq_ignore_ascii_case(bt.instance_id()))
                .map(|tr| tr.external_ips())
                .unwrap_or((None, None));
            match bt.list_transfers().await {
                Ok(transfers) => {
                    let mut has_btn = false;
                    let mut has_ptp = false;
                    for t in &transfers {
                        if let Some(host) =
                            t.tracker_domain.as_deref().and_then(extract_tracker_host)
                        {
                            if is_immutable_btn_tracker_domain(&host) {
                                has_btn = true;
                            } else if is_immutable_ptp_tracker_domain(&host) {
                                has_ptp = true;
                            }
                        }
                    }
                    if has_btn {
                        btn_endpoints.push((bt_v4.clone(), bt_v6.clone()));
                    }
                    if has_ptp {
                        ptp_endpoints.push((bt_v4, bt_v6));
                    }
                }
                Err(e) => {
                    return Err(MonarrError::Policy(format!(
                        "refusing strict-whitelist transfer: unable to verify egress inventory on '{}' ({e})",
                        bt.instance_id()
                    )));
                }
            }
            check_ceiling(&btn_endpoints, &ptp_endpoints)?;
        }
        Ok(())
    }

    /// Pin an operator-configured exact BT instance ID for automatic TV/movie
    /// grabs, enforcing strict-whitelist eligibility and all-active-BT-client
    /// duplicate hash preflight without display-name or client fallback.
    pub async fn prepare_pinned_transfer(
        &self,
        req: &AddTransferRequest,
    ) -> Result<Arc<dyn TransferBackend>> {
        if matches!(req.source, TransferSource::NzbBytes(_)) {
            return Err(MonarrError::Policy(
                "pinned transfer requires a torrent source".into(),
            ));
        }
        let target_id = req.effective_instance_id().ok_or_else(|| {
            MonarrError::Policy("pinned transfer requires an explicit backend instance_id".into())
        })?;
        let strict_domain = Self::is_strict_whitelist_request(req);
        let info_hash = Self::extract_info_hash_from_request(req);

        let guard = self.backends.read().await;
        let candidate = self
            .resolve_named_backend(
                &guard,
                req,
                target_id,
                InstanceMatchMode::ExactId,
                strict_domain.as_deref(),
            )
            .await?;
        if candidate.kind() == TransferBackendKind::MonarrSwarm {
            return Ok(candidate);
        }
        let active_bt = guard.clone();
        drop(guard);
        validate_strict_private_request_and_metadata(req, None)?;
        self.ensure_strict_tracker_egress_budget(req, candidate.kind(), candidate.instance_id())
            .await?;
        self.check_duplicate_hash_across_active_bt_clients(&active_bt, info_hash.as_deref())
            .await?;
        Ok(candidate)
    }

    /// Pre-fetch route resolution for announcer/IRC callers using placeholder
    /// `TorrentBytes(Vec::new())` or magnet probes without failing strict metainfo checks.
    pub async fn probe_route(&self, req: &AddTransferRequest) -> Result<Arc<dyn TransferBackend>> {
        let (target_kind, explicit_route) = self.select_backend_kind_with_explicit(req);
        if matches!(req.source, TransferSource::NzbBytes(_)) {
            return self.usenet_backend(req).await;
        }
        let strict_domain = Self::is_strict_whitelist_request(req);
        let swarm_req = is_swarm_request(req);
        // Wall 1: never permit mixing MonarrSwarm manifests/torrents with BTN/PTP strict domains.
        if (swarm_req || target_kind == TransferBackendKind::MonarrSwarm) && strict_domain.is_some()
        {
            let domain = strict_domain.unwrap_or_default();
            return Err(MonarrError::Policy(format!(
                "strict-whitelist tracker '{domain}' is immutably blocked from MonarrSwarm; route strictly to qBittorrent/Transmission"
            )));
        }
        let info_hash = Self::extract_info_hash_from_request(req);

        let guard = self.backends.read().await;

        let named_backend = req.effective_instance_id().map(str::to_string);

        if let Some(target_name) = named_backend {
            let candidate = self
                .resolve_named_backend(
                    &guard,
                    req,
                    &target_name,
                    InstanceMatchMode::IdOrDisplayName,
                    strict_domain.as_deref(),
                )
                .await?;
            if candidate.kind() == TransferBackendKind::MonarrSwarm {
                return Ok(candidate);
            }
            let active_bt = guard.clone();
            drop(guard);

            self.ensure_strict_tracker_egress_budget(
                req,
                candidate.kind(),
                candidate.instance_id(),
            )
            .await?;

            // Enforce same-IP cross-client infohash deduplication unconditionally on ALL routes (CLI-04).
            self.check_duplicate_hash_across_active_bt_clients(&active_bt, info_hash.as_deref())
                .await?;

            return Ok(candidate);
        }

        // Explicit route (NZB / preferred_backend / tracker_routes) to a disabled backend MUST fail closed.
        if explicit_route && !self.is_backend_enabled(target_kind) {
            return Err(MonarrError::ModuleDisabled(
                Self::module_id_for_backend_kind(target_kind),
            ));
        }

        // Strict-whitelist BT request MUST fail closed when external BT clients are disabled.
        if strict_domain.is_some()
            && !matches!(req.source, TransferSource::NzbBytes(_))
            && !self.is_backend_enabled(target_kind)
        {
            return Err(MonarrError::ModuleDisabled(
                Self::module_id_for_backend_kind(target_kind),
            ));
        }

        let backend = if explicit_route {
            guard
                .iter()
                .find(|b| b.kind() == target_kind && self.is_backend_enabled(b.kind()))
                .cloned()
        } else {
            guard
                .iter()
                .find(|b| b.kind() == target_kind && self.is_backend_enabled(b.kind()))
                .or_else(|| {
                    guard.iter().find(|b| {
                        self.is_backend_enabled(b.kind())
                            && !matches!(
                                b.kind(),
                                TransferBackendKind::Usenet | TransferBackendKind::MonarrSwarm
                            )
                            && (strict_domain.is_none()
                                || matches!(
                                    b.kind(),
                                    TransferBackendKind::Qbittorrent
                                        | TransferBackendKind::Transmission
                                ))
                    })
                })
                .cloned()
        }
        .ok_or_else(|| {
            if !self.is_backend_enabled(target_kind) {
                MonarrError::ModuleDisabled(Self::module_id_for_backend_kind(target_kind))
            } else if let Some(domain) = strict_domain.as_deref() {
                MonarrError::Policy(format!(
                    "strict-whitelist tracker '{domain}' requires a whitelisted external BT client (qBittorrent/Transmission), but none is registered"
                ))
            } else if explicit_route {
                MonarrError::Policy(format!(
                    "explicit transfer route requires '{target_kind}', which is not registered; refusing unsafe fallback"
                ))
            } else {
                MonarrError::Transfer {
                    backend: "router".into(),
                    message: format!("no transfer backend registered for {target_kind}"),
                }
            }
        })?;
        if backend.kind() == TransferBackendKind::Transmission
            && backend.instance_id() != "transmission"
            && guard
                .iter()
                .filter(|b| b.kind() == TransferBackendKind::Transmission)
                .count()
                > 1
        {
            return Err(MonarrError::Policy(
                "multiple Transmission clients without a primary require an explicit instance"
                    .into(),
            ));
        }
        let active_bt = guard.clone();
        drop(guard);
        if backend.kind() == TransferBackendKind::Usenet {
            return Err(MonarrError::Policy(
                "torrent cannot use a Usenet backend".into(),
            ));
        }
        if backend.kind() == TransferBackendKind::MonarrSwarm {
            validate_swarm_route(req)?;
            if strict_domain.is_some() {
                return Err(MonarrError::Policy(
                    "strict-whitelist tracker is immutably blocked from MonarrSwarm".into(),
                ));
            }
            return Ok(backend);
        }
        self.ensure_strict_tracker_egress_budget(req, backend.kind(), backend.instance_id())
            .await?;
        // Enforce P0 same-IP cross-client infohash deduplication across ALL active backends.
        self.check_duplicate_hash_across_active_bt_clients(&active_bt, info_hash.as_deref())
            .await?;
        Ok(backend)
    }

    /// Pin this exact backend before durably reserving a catalog submission.
    pub async fn prepare_transfer(
        &self,
        req: &AddTransferRequest,
    ) -> Result<Arc<dyn TransferBackend>> {
        let backend = self.probe_route(req).await?;
        if !matches!(req.source, TransferSource::NzbBytes(_))
            && backend.kind() != TransferBackendKind::MonarrSwarm
        {
            validate_strict_private_request_and_metadata(req, None)?;
            self.ensure_strict_tracker_egress_budget(req, backend.kind(), backend.instance_id())
                .await?;
        }
        Ok(backend)
    }

    /// An indexer's advertised hash may constrain a grab, never replace the
    /// identity parsed from the actual magnet or torrent document.
    pub fn verified_release_hash(
        req: &AddTransferRequest,
        expected: Option<&str>,
    ) -> Result<String> {
        let hash = Self::extract_info_hash_from_request(req)
            .ok_or_else(|| MonarrError::Policy("release requires a verified BTIH".into()))?;
        if expected.is_some_and(|hint| !hint.is_empty() && !hint.eq_ignore_ascii_case(&hash)) {
            return Err(MonarrError::Policy(
                "indexer and torrent hashes disagree".into(),
            ));
        }
        Ok(hash)
    }

    pub fn extract_info_hash_from_request(req: &AddTransferRequest) -> Option<String> {
        match &req.source {
            TransferSource::TorrentBytes(raw) => TorrentMetainfo::from_bytes(raw)
                .ok()
                .map(|m| m.info_hash_v1_hex.to_ascii_lowercase()),
            TransferSource::Magnet(uri) => {
                let url = url::Url::parse(uri.trim()).ok()?;
                if url.scheme() != "magnet" {
                    return None;
                }
                let mut selected = None;
                for (key, value) in url.query_pairs() {
                    if !key.eq_ignore_ascii_case("xt") {
                        continue;
                    }
                    let value = value.to_ascii_lowercase();
                    let Some(hash) = value.strip_prefix("urn:btih:") else {
                        continue;
                    };
                    let hash = match hash.len() {
                        40 if hash.bytes().all(|c| c.is_ascii_hexdigit()) => hash.to_owned(),
                        // The alternate BTIH form encodes exactly 160 bits in
                        // 32 RFC 4648 base32 digits, without padding.
                        32 => {
                            let mut bits = 0u32;
                            let mut count = 0;
                            let mut out = Vec::with_capacity(20);
                            for digit in hash.bytes() {
                                let value = match digit {
                                    b'a'..=b'z' => digit - b'a',
                                    b'2'..=b'7' => digit - b'2' + 26,
                                    _ => return None,
                                };
                                bits = (bits << 5) | u32::from(value);
                                count += 5;
                                if count >= 8 {
                                    count -= 8;
                                    out.push((bits >> count) as u8);
                                }
                            }
                            hex::encode(out)
                        }
                        _ => return None,
                    };
                    if selected.as_ref().is_some_and(|old| old != &hash) {
                        return None;
                    }
                    selected = Some(hash);
                }
                selected
            }
            TransferSource::NzbBytes(_) => None,
        }
    }
}

#[async_trait]
impl TransferBackend for TransferRouter {
    fn kind(&self) -> TransferBackendKind {
        self.cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .default_backend
    }

    fn name(&self) -> &str {
        "transfer_router"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let backends = self.active_backends().await;
        let futs = backends.into_iter().map(|b| async move {
            let res = b.list_transfers().await;
            (b, res)
        });
        let results = futures::future::join_all(futs).await;
        let mut all = Vec::new();
        for (b, res) in results {
            match res {
                Ok(mut items) => all.append(&mut items),
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend list_transfers failed (isolated)");
                }
            }
        }
        Ok(all)
    }

    async fn list_all_peers(&self) -> Result<Vec<TorrentPeerBatch>> {
        let backends = self.active_backends().await;
        let futs = backends.into_iter().map(|b| async move {
            let res = b.list_all_peers().await;
            (b, res)
        });
        let results = futures::future::join_all(futs).await;
        let mut all = Vec::new();
        for (b, res) in results {
            match res {
                Ok(mut batches) => all.append(&mut batches),
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend list_all_peers failed (isolated)");
                }
            }
        }
        Ok(all)
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .lookup_unique_transfer(info_hash)
            .await?
            .map(|(_, info)| info))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let backend = self.prepare_transfer(&req).await?;
        backend.add_transfer(req).await
    }

    async fn add_bound_transfer(&self, req: AddTransferRequest) -> Submission<TransferInfo> {
        let backend = self
            .prepare_transfer(&req)
            .await
            .map_err(TransferSubmissionError::Rejected)?;
        backend.add_bound_transfer(req).await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend
            .control_transfer(info_hash, action, delete_policy)
            .await
    }

    async fn health_check(&self) -> Result<()> {
        let backends = self.active_backends().await;
        if backends.is_empty() {
            return Err(MonarrError::Transfer {
                backend: "router".into(),
                message: "no transfer backends registered".into(),
            });
        }
        let futs = backends.into_iter().map(|b| async move {
            let name = b.name().to_string();
            b.health_check().await.map_err(|e| format!("{name}: {e}"))
        });
        let results = futures::future::join_all(futs).await;
        let errors: Vec<String> = results.into_iter().filter_map(|r| r.err()).collect();
        if !errors.is_empty() {
            return Err(MonarrError::Transfer {
                backend: "router".into(),
                message: format!("unhealthy transfer backend(s): {}", errors.join("; ")),
            });
        }
        Ok(())
    }

    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.export_torrent(info_hash).await
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<TransferDetailView> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.inspect_transfer(info_hash).await
    }

    async fn tune_transfer(&self, info_hash: &str, patch: &TransferTuningPatch) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.tune_transfer(info_hash, patch).await
    }

    async fn set_location(&self, info_hash: &str, new_path: &Path) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.set_location(info_hash, new_path).await
    }

    async fn set_file_priority(
        &self,
        info_hash: &str,
        file_ids: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend
            .set_file_priority(info_hash, file_ids, priority)
            .await
    }

    async fn edit_trackers(
        &self,
        info_hash: &str,
        add: &[String],
        remove: &[String],
        replace: Option<(&str, &str)>,
    ) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.edit_trackers(info_hash, add, remove, replace).await
    }

    async fn ban_peers(&self, peers: &[String]) -> Result<()> {
        let backends = self.active_backends().await;
        let mut any_ok = false;
        let mut last_err = None;
        for b in backends {
            match b.ban_peers(peers).await {
                Ok(()) => any_ok = true,
                Err(e) => last_err = Some(e),
            }
        }
        if any_ok {
            Ok(())
        } else {
            Err(last_err.unwrap_or_else(|| MonarrError::Transfer {
                backend: "router".into(),
                message: "no transfer backend supports ban_peers".into(),
            }))
        }
    }

    async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
        for b in self.active_backends_default_first().await {
            if let Ok(limits) = b.get_global_limits().await {
                return Ok(limits);
            }
        }
        Err(MonarrError::Transfer {
            backend: "router".into(),
            message: "no transfer backend supports global speed limits".into(),
        })
    }

    async fn set_global_limits(
        &self,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        for b in self.active_backends_default_first().await {
            match b.set_global_limits(dl_bps, ul_bps, toggle_alt).await {
                Ok(limits) => return Ok(limits),
                Err(e @ MonarrError::Policy(_)) => return Err(e),
                Err(_) => {}
            }
        }
        Err(MonarrError::Transfer {
            backend: "router".into(),
            message: "no transfer backend supports setting global speed limits".into(),
        })
    }

    async fn poll_delta_completions(&self) -> Result<Vec<TransferDeltaCompletion>> {
        let backends = self.active_backends().await;
        let mut out = Vec::new();
        for b in backends {
            match b.poll_delta_completions().await {
                Ok(mut items) => out.append(&mut items),
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend poll_delta_completions failed (isolated)");
                }
            }
        }
        Ok(out)
    }

    async fn disable_default_share_limits(&self) -> Result<()> {
        let backends = self.active_backends().await;
        for b in backends {
            b.disable_default_share_limits().await?;
        }
        Ok(())
    }

    async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.piece_states(info_hash).await
    }

    async fn webseeds(&self, info_hash: &str) -> Result<Vec<String>> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.webseeds(info_hash).await
    }

    async fn rename_transfer(&self, info_hash: &str, new_name: &str) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.rename_transfer(info_hash, new_name).await
    }

    async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.rename_file(info_hash, old_path, new_path).await
    }

    async fn rename_folder(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        let backend = self.find_backend_for_transfer(info_hash).await?;
        backend.rename_folder(info_hash, old_path, new_path).await
    }

    async fn set_queue_priority(
        &self,
        hashes: &[String],
        op: QbitQueuePriorityAction,
    ) -> Result<()> {
        if hashes.is_empty() {
            return Err(MonarrError::Parse("hashes cannot be empty".into()));
        }
        let mut grouped: BTreeMap<String, (Arc<dyn TransferBackend>, Vec<String>)> =
            BTreeMap::new();
        for h in hashes {
            let backend = self.find_backend_for_transfer(h).await?;
            let key = backend.instance_id().to_string();
            grouped
                .entry(key)
                .or_insert_with(|| (backend, Vec::new()))
                .1
                .push(h.clone());
        }
        for (_, (backend, group_hashes)) in grouped {
            backend.set_queue_priority(&group_hashes, op).await?;
        }
        Ok(())
    }

    async fn list_categories(&self) -> Result<Vec<QbitCategory>> {
        self.list_categories_for_instance(None).await
    }

    async fn upsert_category(
        &self,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<()> {
        self.upsert_category_for_instance(None, name, save_path, download_path)
            .await
    }

    async fn remove_categories(&self, names: &[String]) -> Result<()> {
        self.remove_categories_for_instance(None, names).await
    }

    async fn list_tags(&self) -> Result<Vec<String>> {
        self.list_tags_for_instance(None).await
    }

    async fn create_tags(&self, tags: &[String]) -> Result<()> {
        self.create_tags_for_instance(None, tags).await
    }

    async fn delete_tags(&self, tags: &[String]) -> Result<()> {
        self.delete_tags_for_instance(None, tags).await
    }

    async fn batch_control(
        &self,
        hashes: &[String],
        action: &QbitBatchTransferAction,
    ) -> Result<()> {
        if hashes.is_empty() {
            return Err(MonarrError::Parse("hashes cannot be empty".into()));
        }
        let mut grouped: BTreeMap<String, (Arc<dyn TransferBackend>, Vec<String>)> =
            BTreeMap::new();
        for h in hashes {
            let backend = self.find_backend_for_transfer(h).await?;
            let key = backend.instance_id().to_string();
            grouped
                .entry(key)
                .or_insert_with(|| (backend, Vec::new()))
                .1
                .push(h.clone());
        }
        for (_, (backend, group_hashes)) in grouped {
            backend.batch_control(&group_hashes, action).await?;
        }
        Ok(())
    }
}

/// Bounded exponential-backoff state for automatic unregistered-torrent reannounce retries.
#[derive(Debug, Default)]
pub struct ReannounceTracker {
    attempts: HashMap<String, (u32, DateTime<Utc>)>,
}

impl ReannounceTracker {
    const BACKOFF_SECS: &'static [i64] = &[5, 15, 30, 60, 120];
    const MAX_ATTEMPTS: u32 = 5;

    pub fn should_attempt(
        &mut self,
        info_hash: &str,
        added_at: DateTime<Utc>,
        grace_secs: u64,
        now: DateTime<Utc>,
    ) -> bool {
        if (now - added_at).num_seconds() > grace_secs as i64 {
            self.attempts.remove(info_hash);
            return false;
        }
        match self.attempts.get(info_hash) {
            None => true,
            Some(&(count, _)) if count >= Self::MAX_ATTEMPTS => false,
            Some(&(count, last_at)) => {
                let idx = (count as usize)
                    .saturating_sub(1)
                    .min(Self::BACKOFF_SECS.len() - 1);
                (now - last_at).num_seconds() >= Self::BACKOFF_SECS[idx]
            }
        }
    }

    pub fn record_attempt(&mut self, info_hash: &str, now: DateTime<Utc>) {
        let entry = self
            .attempts
            .entry(info_hash.to_string())
            .or_insert((0, now));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = now;
    }

    pub fn prune_stale(&mut self, now: DateTime<Utc>, grace_secs: u64) {
        let cutoff = (grace_secs as i64).saturating_mul(2).max(60);
        self.attempts
            .retain(|_, (_, last_at)| (now - *last_at).num_seconds() <= cutoff);
    }
}

fn looks_temporarily_unregistered(status: &str) -> bool {
    let s = status.to_ascii_lowercase();
    s.contains("unregistered") || s.contains("not found") || s.contains("not registered")
}

/// Module wrapper for external BT client adapters (`ModuleId::BtExternal`).
#[derive(Clone)]
pub struct ExternalClientsModule {
    router: TransferRouter,
    events: Option<EventBus>,
}

impl ExternalClientsModule {
    pub fn new(router: TransferRouter) -> Self {
        Self {
            router,
            events: None,
        }
    }

    pub fn with_events(router: TransferRouter, events: EventBus) -> Self {
        *router
            .completion_events
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(events.clone());
        Self {
            router,
            events: Some(events),
        }
    }
}

#[async_trait]
impl Module for ExternalClientsModule {
    fn id(&self) -> ModuleId {
        ModuleId::BtExternal
    }

    fn display_name(&self) -> &'static str {
        "External BitTorrent Adapters"
    }

    fn description(&self) -> &'static str {
        "qBittorrent WebUI v2 and Transmission JSON-RPC adapters for strict-whitelist private trackers"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let kinds = self.router.registered_kinds().await;
        debug!(backends = ?kinds, "external clients module active");

        let cfg_init = self.router.cfg_snapshot();

        let mut tracker = ReannounceTracker::default();
        let mut last_health: HashMap<String, (QbitSyncStateKind, Option<QbitVpnHealth>)> =
            HashMap::new();
        let sync_secs = cfg_init.sync_interval_secs.max(2);
        let mut delta_ticker = tokio::time::interval(Duration::from_secs(sync_secs));
        delta_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut reannounce_ticker = tokio::time::interval(Duration::from_secs(15));
        reannounce_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = delta_ticker.tick() => {
                    let cfg_now = self.router.cfg_snapshot();
                    if !cfg_now.enable_delta_sync {
                        continue;
                    }
                    let qbits = self.router.qbit_backends().await;
                    let qbit_ids: HashSet<String> = qbits
                        .iter()
                        .map(|q| q.instance_id().to_ascii_lowercase())
                        .collect();

                    for qb in qbits {
                        // Also cover clients registered before this module was constructed.
                        self.router.attach_completion_events(&qb);
                        let inst_id = qb.instance_id().to_string();
                        match qb.sync_maindata_detailed().await {
                            Ok(out) => {
                                if let Some(ref bus) = self.events {
                                    if !out.updated.is_empty() || !out.removed.is_empty() {
                                        bus.publish(MonarrEvent::TransferDelta {
                                            instance_id: out.instance_id,
                                            updated: out.updated,
                                            removed: out.removed,
                                            server_state: Some(out.server_state),
                                            at: Utc::now(),
                                        });
                                    }
                                }
                                qb.hydrate_telemetry_caches_bounded(Duration::from_secs(2))
                                    .await;
                            }
                            Err(e) => {
                                warn!(
                                    instance_id = %inst_id,
                                    error = %e,
                                    "qBittorrent sync/maindata tick failed (isolated)"
                                );
                            }
                        }

                        let freshness = qb.sync_freshness().await;
                        let vpn_health = qb.vpn_cache.read().await.as_ref().map(|(_, v)| v.health);
                        let cur_state = (freshness.state, vpn_health);
                        if last_health.get(&inst_id) != Some(&cur_state) {
                            last_health.insert(inst_id.clone(), cur_state);
                            if let Some(ref bus) = self.events {
                                bus.publish(MonarrEvent::ClientHealthChanged {
                                    instance_id: inst_id,
                                    backend: TransferBackendKind::Qbittorrent,
                                    state: freshness.state,
                                    vpn_health,
                                    detail: freshness.last_error,
                                    at: Utc::now(),
                                });
                            }
                        }
                    }

                    // Usenet and MonarrSwarm have their own lifecycles even when BT sync is disabled.
                    for backend in self.router.active_backends().await {
                        if matches!(
                            backend.kind(),
                            TransferBackendKind::Usenet | TransferBackendKind::MonarrSwarm
                        ) {
                            continue;
                        }
                        if backend.kind() == TransferBackendKind::Qbittorrent
                            && qbit_ids.contains(&backend.instance_id().to_ascii_lowercase())
                        {
                            continue;
                        }
                        if let Ok(completions) = backend.poll_delta_completions().await {
                            if let Some(ref bus) = self.events {
                                for comp in completions {
                                    info!(hash = %comp.info_hash, name = %comp.name, "delta sync detected transfer completion");
                                    bus.publish(MonarrEvent::TransferCompleted {
                                        info_hash: comp.info_hash,
                                        name: comp.name,
                                        backend: comp.backend,
                                        save_path: comp.save_path,
                                        at: Utc::now(),
                                    });
                                }
                            }
                        }
                    }
                }
                _ = reannounce_ticker.tick() => {
                    let cfg_now = self.router.cfg_snapshot();
                    if !cfg_now.auto_reannounce_unregistered {
                        continue;
                    }
                    let Ok(mut transfers) = self.router.list_transfers().await else {
                        continue;
                    };
                    let _ = self.router.hydrate_transfers(&mut transfers).await;
                    let now = Utc::now();
                    let grace = cfg_now.reannounce_grace_secs;
                    for t in transfers {
                        let Some(ref st) = t.tracker_status else {
                            continue;
                        };
                        if !looks_temporarily_unregistered(st) {
                            continue;
                        }
                        if tracker.should_attempt(&t.info_hash, t.added_at, grace, now) {
                            tracker.record_attempt(&t.info_hash, now);
                            match self.router.reannounce_transfer(&t.info_hash).await {
                                Ok(()) => info!(hash = %t.info_hash, "reannounced newly added unregistered torrent"),
                                Err(MonarrError::Policy(_)) => {}
                                Err(e) => warn!(hash = %t.info_hash, error = %e, "auto-reannounce failed"),
                            }
                        }
                    }
                    tracker.prune_stale(now, grace);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json, Router,
    };
    use monarr_core::SecretString;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn qbittorrent_adapter_logs_in_and_lists_torrents() {
        let app = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "0123456789abcdef0123456789abcdef01234567",
                        "name": "Example.Movie.2024.1080p",
                        "state": "uploading",
                        "category": "radarr",
                        "tags": "ptp,hd",
                        "save_path": "/data/downloads",
                        "content_path": "/data/downloads/Example.Movie.2024.1080p.mkv",
                        "size": 1000000,
                        "downloaded": 1000000,
                        "uploaded": 2500000,
                        "progress": 1.0,
                        "ratio": 2.5,
                        "seeding_time": 100000,
                        "tracker": "https://passthepopcorn.me/announce"
                    }]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
            ..Default::default()
        })
        .unwrap();

        let list = client.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].backend, TransferBackendKind::Qbittorrent);
        assert_eq!(list[0].tracker_domain.as_deref(), Some("passthepopcorn.me"));
        assert_eq!(list[0].ratio, 2.5);
        assert_eq!(list[0].files.len(), 1);
        assert_eq!(
            list[0].files[0].path,
            PathBuf::from("/data/downloads/Example.Movie.2024.1080p.mkv")
        );
    }

    #[tokio::test]
    async fn transmission_adapter_handles_409_session_handshake() {
        let app = Router::new().route(
            "/transmission/rpc",
            post(
                |headers: HeaderMap, Json(req): Json<serde_json::Value>| async move {
                    if headers.get("X-Transmission-Session-Id").is_none() {
                        let mut h = HeaderMap::new();
                        h.insert("X-Transmission-Session-Id", "sess-xyz".parse().unwrap());
                        return (StatusCode::CONFLICT, h, Json(serde_json::json!({})));
                    }
                    let files = req["arguments"]["fields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|v| v == "files");
                    if files {
                        assert_eq!(
                            req["arguments"]["ids"],
                            serde_json::json!(["aaaa1111bbbb2222cccc3333dddd4444eeee5555"])
                        );
                    }
                    (
                        StatusCode::OK,
                        HeaderMap::new(),
                        Json(serde_json::json!({
                            "result": "success",
                            "arguments": {
                                "torrents": [{
                                    "hashString": "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                                    "name": "Test.Show.S01",
                                    "status": 6,
                                    "downloadDir": "/downloads",
                                    "totalSize": 5100,"addedDate":1234,"error":0,"metadataPercentComplete":1.0,
                                    "haveUnchecked":0,"haveValid":2500,"leftUntilDone":2500,
                                    "labels":["monarr-owned","monarr.category.dHY"],
                                    "fileStats":[{"bytesCompleted":2500,"wanted":true,"priority":1},
                                                 {"bytesCompleted":0,"wanted":false,"priority":0}],
                                    "downloadedEver": 5000,
                                    "uploadedEver": 10000,
                                    "percentDone": 1.0,
                                    "uploadRatio": 2.0,
                                    "secondsSeeding": 3600,
                                    "isPrivate": true,
                                    "files": files.then(|| serde_json::json!([{
                                        "name": "Test.Show.S01/Test.Show.S01E01.mkv",
                                        "length": 5000,
                                        "bytesCompleted": 2500
                                    },{"name":"Test.Show.S01/skipped.mkv","length":100,"bytesCompleted":0}]))
                                }]
                            }
                        })),
                    )
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{addr}/transmission/rpc"),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        })
        .unwrap();

        let mut list = tr.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].is_private);
        assert_eq!(list[0].state, TransferState::Seeding);
        assert!(list[0].files.is_empty());
        list.push(TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        tr.hydrate_transfer_details(&mut list).await.unwrap();
        assert_eq!(list[0].files.len(), 2);
        assert_eq!(list[0].category.as_deref(), Some("tv"));
        assert_eq!(list[0].tags, ["monarr-owned"]);
        assert_eq!(list[0].state, TransferState::Checking);
        assert_eq!(list[0].files[0].priority, TransferFilePriority::High);
        assert_eq!(list[0].files[1].index, 1);
        assert_eq!(
            list[0].files[1].priority,
            TransferFilePriority::DoNotDownload
        );
        assert_eq!(
            list[0].files[0].path,
            PathBuf::from("/downloads/Test.Show.S01/Test.Show.S01E01.mkv")
        );
        assert_eq!(list[0].files[0].progress, 0.5);
        assert!(list[1].files.is_empty());
        let detail = tr.inspect_transfer(&list[0].info_hash).await.unwrap();
        assert_eq!(detail.info.files[0].verified_bytes, 2500);
    }

    #[tokio::test]
    async fn read_only_qbittorrent_refuses_mutations_without_http_calls() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let app = Router::new().fallback(move || {
            let hits = Arc::clone(&hits_clone);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
            ..Default::default()
        })
        .unwrap();

        let add_err = client
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0000000000000000000000000000000000000000".into(),
                ),
                save_path: None,
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(add_err, MonarrError::Policy(_)));

        let ctrl_err = client
            .control_transfer(
                "0123456789abcdef0123456789abcdef01234567",
                TransferAction::Remove,
                DeletePolicy::ForceDelete,
            )
            .await
            .unwrap_err();
        assert!(matches!(ctrl_err, MonarrError::Policy(_)));

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{addr}/transmission/rpc"),
            username: None,
            password: None,
            read_only: true,
            path_mappings: Vec::new(),
        })
        .unwrap();
        let tr_err = tr
            .control_transfer(
                "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                TransferAction::Pause,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap_err();
        assert!(matches!(tr_err, MonarrError::Policy(_)));

        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn qbittorrent_reports_live_version_and_buildinfo_and_skips_empty_login() {
        let login_calls = Arc::new(AtomicUsize::new(0));
        let version_calls = Arc::new(AtomicUsize::new(0));
        let login_calls_c = Arc::clone(&login_calls);
        let version_calls_c = Arc::clone(&version_calls);

        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(move || {
                    let calls = Arc::clone(&login_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/version",
                get(move || {
                    let calls = Arc::clone(&version_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "v5.2.3\n"
                    }
                }),
            )
            .route("/api/v2/app/webapiVersion", get(|| async { "2.15.1" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async {
                    Json(serde_json::json!({
                        "qt": "6.8.1",
                        "libtorrent": "2.0.14.0",
                        "boost": "1.86.0"
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
            ..Default::default()
        })
        .unwrap();

        let info = client.client_version().await.unwrap();
        assert_eq!(login_calls.load(Ordering::SeqCst), 0);
        assert!(info.reachable);
        assert!(info.read_only);
        assert_eq!(info.client_name, "qBittorrent");
        assert_eq!(info.app_version, "v5.2.3");
        assert_eq!(info.api_version.as_deref(), Some("2.15.1"));
        assert_eq!(info.engine_version.as_deref(), Some("libtorrent 2.0.14.0"));
        assert!(info.error.is_none());

        // Second call within TTL hits version_cache without re-fetching.
        let cached = client.client_version().await.unwrap();
        assert_eq!(cached.app_version, "v5.2.3");
        assert_eq!(version_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn qbittorrent_hydrates_files_with_cache_and_extracts_unregistered_tracker_msg() {
        let files_calls = Arc::new(AtomicUsize::new(0));
        let files_calls_c = Arc::clone(&files_calls);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "0123456789abcdef0123456789abcdef01234567",
                        "name": "Example.Movie.2024.1080p",
                        "state": "stalledUP",
                        "save_path": "/downloads/movies",
                        "size": 1000,
                        "downloaded": 1000,
                        "uploaded": 0,
                        "progress": 1.0,
                        "ratio": 0.0,
                        "seeding_time": 3600,
                        "tracker": ""
                    }]))
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get(move || {
                    let calls = Arc::clone(&files_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!([{
                            "name": "Example.Movie.2024.1080p/movie.mkv",
                            "size": 1000,
                            "progress": 1.0
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/trackers",
                get(|| async {
                    Json(serde_json::json!([
                        { "url": "**[DHT]**", "status": 0, "tier": -1, "msg": "ignored dht" },
                        { "url": "**[PeX]**", "status": 0, "tier": "", "msg": "ignored pex" },
                        { "url": "https://alpha.tracker.org/announce", "status": 2, "tier": 0, "msg": "Working" },
                        { "url": "https://beta.tracker.org/announce", "status": 4, "tier": 1, "msg": "Torrent not registered" }
                    ]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
            ..Default::default()
        })
        .unwrap();

        let mut transfers = client.list_transfers().await.unwrap();
        assert!(transfers[0].tracker_domain.is_none());
        client
            .hydrate_transfer_details(&mut transfers)
            .await
            .unwrap();

        assert_eq!(transfers[0].files.len(), 1);
        assert_eq!(
            transfers[0].files[0].path,
            PathBuf::from("/downloads/movies/Example.Movie.2024.1080p/movie.mkv")
        );
        assert_eq!(
            transfers[0].tracker_domain.as_deref(),
            Some("alpha.tracker.org")
        );
        assert_eq!(
            transfers[0].tracker_status.as_deref(),
            Some("Torrent not registered")
        );
        assert_eq!(files_calls.load(Ordering::SeqCst), 1);

        // Second hydration reuses file_cache for completed torrent (progress >= 1.0).
        let mut transfers_second = client.list_transfers().await.unwrap();
        client
            .hydrate_transfer_details(&mut transfers_second)
            .await
            .unwrap();
        assert_eq!(transfers_second[0].files.len(), 1);
        assert_eq!(files_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn router_selects_external_client_for_strict_private_tracker_domains() {
        let mut routes = BTreeMap::new();
        routes.insert(
            "passthepopcorn.me".to_string(),
            TransferBackendKind::Qbittorrent,
        );
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Transmission,
            tracker_routes: routes,
            ..Default::default()
        });

        let req_ptp = AddTransferRequest {
            tracker_hint: Some("please.passthepopcorn.me".into()),
            ..AddTransferRequest::from_source(TransferSource::Magnet(
                "magnet:?xt=urn:btih:0000000000000000000000000000000000000000".into(),
            ))
        };
        assert_eq!(
            router.select_backend_kind(&req_ptp),
            TransferBackendKind::Qbittorrent
        );

        let req_other = AddTransferRequest {
            tracker_hint: Some("open.tracker.org".into()),
            ..req_ptp
        };
        assert_eq!(
            router.select_backend_kind(&req_other),
            TransferBackendKind::Transmission
        );
    }

    #[tokio::test]
    async fn multi_instance_qbittorrent_aggregates_and_routes_controls() {
        let paused_two = Arc::new(AtomicUsize::new(0));
        let paused_two_c = Arc::clone(&paused_two);

        let app1 = Router::new().route(
            "/api/v2/torrents/info",
            get(|| async {
                Json(serde_json::json!([{
                    "hash": "1111111111111111111111111111111111111111",
                    "name": "Box1.Movie.2024",
                    "state": "uploading",
                    "save_path": "/box1",
                    "size": 100,
                    "downloaded": 100,
                    "uploaded": 200,
                    "progress": 1.0,
                    "ratio": 2.0,
                    "seeding_time": 100,
                    "tracker": "https://one.tracker/announce"
                }]))
            }),
        );
        let app2 = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "2222222222222222222222222222222222222222",
                        "name": "Box2.Show.S01",
                        "state": "uploading",
                        "save_path": "/box2",
                        "size": 200,
                        "downloaded": 200,
                        "uploaded": 400,
                        "progress": 1.0,
                        "ratio": 2.0,
                        "seeding_time": 200,
                        "tracker": "https://two.tracker/announce"
                    }]))
                }),
            )
            .route(
                "/api/v2/torrents/pause",
                post(move || {
                    let c = Arc::clone(&paused_two_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            );

        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l1, app1).await;
        });

        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l2, app2).await;
        });

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let qb1 = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("seedbox-1".into()),
            url: format!("http://{a1}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();
        let qb2 = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("seedbox-2".into()),
            url: format!("http://{a2}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        router.register_backend(Arc::new(qb1)).await;
        router.register_backend(Arc::new(qb2)).await;

        let all = router.list_transfers().await.unwrap();
        assert_eq!(all.len(), 2);

        router
            .control_transfer(
                "2222222222222222222222222222222222222222",
                TransferAction::Pause,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap();
        assert_eq!(paused_two.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn qbittorrent_reannounce_hits_endpoint_and_respects_read_only() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let app = Router::new().route(
            "/api/v2/torrents/reannounce",
            post(move || {
                let c = Arc::clone(&hits_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    "Ok."
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ro = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();
        assert!(matches!(
            ro.reannounce_transfer("deadbeef").await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let rw = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();
        rw.reannounce_transfer("deadbeef").await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reannounce_tracker_enforces_backoff_and_max_attempts() {
        let mut tracker = ReannounceTracker::default();
        let t0 = Utc::now();
        assert!(tracker.should_attempt("h1", t0, 300, t0));
        tracker.record_attempt("h1", t0);

        // Immediately within 5s backoff -> false.
        assert!(!tracker.should_attempt("h1", t0, 300, t0 + chrono::Duration::seconds(2)));
        // At +5s -> true.
        let t1 = t0 + chrono::Duration::seconds(5);
        assert!(tracker.should_attempt("h1", t0, 300, t1));
        tracker.record_attempt("h1", t1);

        // Exhaust remaining attempts (up to MAX_ATTEMPTS = 5).
        let mut cur = t1;
        for step in [15i64, 30, 60] {
            cur += chrono::Duration::seconds(step);
            assert!(tracker.should_attempt("h1", t0, 300, cur));
            tracker.record_attempt("h1", cur);
        }
        // 6th attempt -> capped at MAX_ATTEMPTS.
        assert!(!tracker.should_attempt("h1", t0, 300, cur + chrono::Duration::seconds(130)));
        // Past grace window -> false.
        assert!(!tracker.should_attempt("h2", t0, 300, t0 + chrono::Duration::seconds(301)));
    }

    fn build_valid_torrent(announce: &str, name: &str, payload: &[u8]) -> (Vec<u8>, String) {
        build_fixture_torrent(announce, name, payload, true)
    }

    fn build_fixture_torrent(
        announce: &str,
        name: &str,
        payload: &[u8],
        private: bool,
    ) -> (Vec<u8>, String) {
        use monarr_metainfo::bencode::BencodeValue;
        use sha1::{Digest, Sha1};

        let piece_hash = Sha1::digest(payload);
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(piece_hash.to_vec()));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        (raw, meta.info_hash_v1_hex)
    }

    #[tokio::test]
    async fn qbittorrent_delta_sync_patches_state_and_emits_only_live_completions() {
        use axum::extract::Query;
        let app = Router::new().route(
            "/api/v2/sync/maindata",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let rid: i64 = q.get("rid").and_then(|s| s.parse().ok()).unwrap_or(0);
                if rid == 0 {
                    Json(serde_json::json!({
                        "rid": 1,
                        "full_update": true,
                        "torrents": {
                            "aaaa1111bbbb2222cccc3333dddd4444eeee5555": {
                                "name": "Already.Done.2024",
                                "state": "uploading",
                                "progress": 1.0,
                                "size": 1000,
                                "downloaded": 1000,
                                "uploaded": 500,
                                "save_path": "/dl",
                                "tracker": "https://passthepopcorn.me/announce"
                            },
                            "1111222233334444555566667777888899990000": {
                                "name": "In.Flight.Show.S01E01",
                                "state": "downloading",
                                "progress": 0.5,
                                "size": 2000,
                                "downloaded": 1000,
                                "uploaded": 0,
                                "save_path": "/dl/tv",
                                "tracker": "https://broadcasthe.net/announce"
                            },
                            "9999999999999999999999999999999999999999": {
                                "name": "Will.Be.Removed",
                                "state": "pausedDL",
                                "progress": 0.1,
                                "size": 500,
                                "save_path": "/dl"
                            }
                        },
                        "server_state": {
                            "dl_rate_limit": 1048576,
                            "up_rate_limit": 2097152,
                            "use_alt_speed_limits": false,
                            "dl_info_speed": 50000,
                            "up_info_speed": 10000
                        }
                    }))
                } else if rid == 1 {
                    Json(serde_json::json!({
                        "rid": 2,
                        "full_update": false,
                        "torrents": {
                            "1111222233334444555566667777888899990000": {
                                "state": "uploading",
                                "progress": 1.0,
                                "downloaded": 2000,
                                "content_path": "/dl/tv/In.Flight.Show.S01E01.mkv"
                            }
                        },
                        "torrents_removed": ["9999999999999999999999999999999999999999"]
                    }))
                } else {
                    Json(serde_json::json!({
                        "rid": 3,
                        "full_update": false,
                        "torrents": {
                            "1111222233334444555566667777888899990000": {
                                "uploaded": 3000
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
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let bus = EventBus::default();
        let mut events = bus.subscribe();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let _module = ExternalClientsModule::with_events(router.clone(), bus);
        router.register_qbit_backend(Arc::new(client.clone())).await;

        // Initial full_update must NOT fire spurious TransferCompleted for already-complete torrent.
        let c0 = client.poll_delta_completions().await.unwrap();
        assert!(c0.is_empty());
        assert!(events.try_recv().is_err());

        // The hook consumes this rid before the worker polls again.
        let c1 = client.sync_maindata_detailed().await.unwrap().completions;
        assert_eq!(c1.len(), 1);
        assert!(matches!(
            events.try_recv().unwrap(),
            MonarrEvent::TransferCompleted { info_hash, save_path, .. }
                if info_hash == c1[0].info_hash && save_path == c1[0].save_path
        ));
        assert_eq!(c1[0].info_hash, "1111222233334444555566667777888899990000");
        assert_eq!(
            c1[0].save_path,
            PathBuf::from("/dl/tv/In.Flight.Show.S01E01.mkv")
        );

        let cached = client.list_transfers().await.unwrap();
        assert_eq!(cached.len(), 2);
        let merged = cached
            .iter()
            .find(|t| t.info_hash == "1111222233334444555566667777888899990000")
            .unwrap();
        assert_eq!(merged.name, "In.Flight.Show.S01E01");
        assert_eq!(merged.state, TransferState::Seeding);

        // Third poll deduplicates completion.
        let c2 = client.poll_delta_completions().await.unwrap();
        assert!(c2.is_empty());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn qbittorrent_deep_control_and_v5_stop_start_fallback() {
        use axum::body::Bytes;
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_c = Arc::clone(&calls);
        let (raw_torrent, hash) = build_valid_torrent(
            "https://passthepopcorn.me/announce",
            "Test.Movie.mkv",
            b"hello qbit payload",
        );
        let raw_c = raw_torrent.clone();
        let hash_c = hash.clone();

        let app = Router::new()
            .route(
                "/api/v2/torrents/export",
                get(move || {
                    let b = raw_c.clone();
                    async move { b }
                }),
            )
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let h = hash_c.clone();
                    async move {
                        Json(serde_json::json!([{
                            "hash": h,
                            "name": "Test.Movie.mkv",
                            "infohash_v2": "",
                            "state": "uploading",
                            "save_path": "/downloads",
                            "size": 18,
                            "downloaded": 18,
                            "uploaded": 36,
                            "progress": 1.0,
                            "ratio": 2.0,
                            "seeding_time": 1200,
                            "tracker": "https://passthepopcorn.me/announce",
                            "dl_limit": 0,
                            "up_limit": 500000,
                            "ratio_limit": 2.5,
                            "seeding_time_limit": 10080,
                            "inactive_seeding_time_limit": -1,
                            "force_start": false,
                            "seq_dl": false,
                            "f_l_piece_prio": true,
                            "super_seeding": false,
                            "auto_tmm": true
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/properties",
                get(|| async {
                    Json(serde_json::json!({
                        "is_private": false,
                        "dl_limit": 0,
                        "up_limit": 500000,
                        "share_ratio": 2.0,
                        "seeding_time": 1200
                    }))
                }),
            )
            .route(
                "/api/v2/torrents/trackers",
                get(|| async {
                    Json(serde_json::json!([{
                        "url": "https://passthepopcorn.me/announce",
                        "status": 2,
                        "tier": 0,
                        "num_peers": 10,
                        "num_seeds": 8,
                        "num_leeches": 2,
                        "msg": "Working"
                    }]))
                }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(|| async {
                    Json(serde_json::json!({
                        "peers": {
                            "1.2.3.4:51413": {
                                "ip": "1.2.3.4",
                                "port": 51413,
                                "client": "qBittorrent/5.0.0",
                                "progress": 1.0,
                                "dl_speed": 0,
                                "up_speed": 12000,
                                "downloaded": 0,
                                "uploaded": 18,
                                "flags": "U",
                                "connection": "BT"
                            }
                        }
                    }))
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get(|| async {
                    Json(serde_json::json!([{
                        "name": "Test.Movie.mkv",
                        "size": 18,
                        "progress": 1.0
                    }]))
                }),
            )
            .route(
                "/api/v2/transfer/downloadLimit",
                get(|| async { "1000000" }),
            )
            .route("/api/v2/transfer/uploadLimit", get(|| async { "2000000" }))
            .route("/api/v2/transfer/speedLimitsMode", get(|| async { "0" }))
            .route(
                "/api/v2/torrents/pause",
                post(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/api/v2/torrents/resume",
                post(|| async { StatusCode::NOT_FOUND }),
            )
            .fallback(move |uri: axum::http::Uri, body: Bytes| {
                let c = Arc::clone(&calls_c);
                async move {
                    let b = String::from_utf8_lossy(&body).to_string();
                    c.lock().unwrap().push((uri.path().to_string(), b));
                    "Ok."
                }
            });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        assert_eq!(client.export_torrent(&hash).await.unwrap(), raw_torrent);
        let detail = client.inspect_transfer(&hash).await.unwrap();
        assert_eq!(detail.info_hash_v2, None);
        assert_eq!(detail.info.info_hash_v2, None);
        assert_eq!(detail.peers.len(), 1);
        assert_eq!(detail.trackers.len(), 1);
        assert_eq!(detail.upload_limit_bps, 500000);
        assert!(detail.first_last_piece_prio);

        // v5 /stop and /start 404 fallback
        client
            .control_transfer(&hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        client
            .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();

        // Deep tune (sequential_download false -> true triggers toggle; first_last_piece_prio true -> true does NOT!)
        client
            .tune_transfer(
                &hash,
                &TransferTuningPatch {
                    category: Some("movies".into()),
                    add_tags: vec!["ptp".into()],
                    upload_limit_bps: Some(750000),
                    ratio_limit: Some(3.0),
                    sequential_download: Some(true),
                    first_last_piece_prio: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        client
            .set_location(&hash, Path::new("/data/new"))
            .await
            .unwrap();
        client
            .set_file_priority(&hash, &[0, 1], TransferFilePriority::High)
            .await
            .unwrap();
        client
            .edit_trackers(
                &hash,
                &["https://backup.tracker/announce".into()],
                &[],
                None,
            )
            .await
            .unwrap();
        client.ban_peers(&["1.2.3.4:51413".into()]).await.unwrap();
        let limits = client
            .set_global_limits(Some(5_000_000), None, Some(true))
            .await
            .unwrap();
        assert_eq!(limits.download_limit_bps, 1_000_000);

        let recorded = calls.lock().unwrap().clone();
        let paths: Vec<&str> = recorded.iter().map(|(p, _)| p.as_str()).collect();
        assert!(paths.contains(&"/api/v2/torrents/stop"));
        assert!(paths.contains(&"/api/v2/torrents/start"));
        assert!(paths.contains(&"/api/v2/torrents/setCategory"));
        assert!(paths.contains(&"/api/v2/torrents/addTags"));
        assert!(paths.contains(&"/api/v2/torrents/setUploadLimit"));
        assert!(paths.contains(&"/api/v2/torrents/setShareLimits"));
        assert!(paths.contains(&"/api/v2/torrents/toggleSequentialDownload"));
        assert!(!paths.contains(&"/api/v2/torrents/toggleFirstLastPiecePrio"));
        assert!(paths.contains(&"/api/v2/torrents/setLocation"));
        assert!(paths.contains(&"/api/v2/torrents/filePrio"));
        assert!(paths.contains(&"/api/v2/torrents/addTrackers"));
        assert!(paths.contains(&"/api/v2/transfer/banPeers"));
        assert!(paths.contains(&"/api/v2/transfer/setDownloadLimit"));
        assert!(paths.contains(&"/api/v2/transfer/setSpeedLimitsMode"));

        // Verify read_only refuses mutations with 0 HTTP hits
        let ro = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();
        let before = calls.lock().unwrap().len();
        assert!(matches!(
            ro.tune_transfer(&hash, &TransferTuningPatch::default())
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            ro.ban_peers(&["1.2.3.4:51413".into()]).await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(calls.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn router_fails_closed_when_explicit_private_tracker_backend_missing() {
        let mut routes = BTreeMap::new();
        routes.insert(
            "passthepopcorn.me".to_string(),
            TransferBackendKind::Qbittorrent,
        );
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Transmission,
            tracker_routes: routes,
            ..Default::default()
        });
        router
            .register_backend(Arc::new(StubBackend {
                kind: TransferBackendKind::Transmission,
                name: "transmission".into(),
                existing_hash: None,
                added: Arc::new(AtomicUsize::new(0)),
            }))
            .await;

        let (raw, _) = build_valid_torrent(
            "https://passthepopcorn.me/announce",
            "Private.Movie.mkv",
            b"private data",
        );
        let err = router
            .add_transfer(AddTransferRequest {
                paused: true,
                ..AddTransferRequest::from_source(TransferSource::TorrentBytes(raw))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn lossless_migration_qbit_to_transmission_and_rollback() -> Result<()> {
        use monarr_db::Database;
        use std::sync::Mutex;
        const CHILD_ROOT: &str = "MONARR_TEST_HANDOFF_ROOT";
        const CHILD_EXIT: i32 = 86;

        #[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
        enum Reply {
            SourcePaused,
            PauseConfirmed,
            Lost,
            InterruptedCheck,
            CheckingSeen,
            Verified,
            Replaced,
            Rejected,
            Vanished,
            NoRecheck,
            Private,
            ReadOnlyTarget,
            ReadOnlyOrigin,
        }

        struct Destination {
            driver: TransferBackendKind,
            reply: Reply,
            exit_witness: Option<PathBuf>,
            accepted: tokio::sync::Notify,
            added: AtomicUsize,
            rechecks: AtomicUsize,
            endpoint: AtomicUsize,
            row: Mutex<Option<TransferInfo>>,
        }

        impl Destination {
            fn new(reply: Reply, exit_witness: Option<PathBuf>) -> Self {
                Self {
                    driver: if reply == Reply::Vanished {
                        TransferBackendKind::Qbittorrent
                    } else {
                        TransferBackendKind::Transmission
                    },
                    reply,
                    exit_witness,
                    accepted: tokio::sync::Notify::new(),
                    added: AtomicUsize::new(0),
                    rechecks: AtomicUsize::new(0),
                    endpoint: AtomicUsize::new(0),
                    row: Mutex::new(None),
                }
            }

            fn interrupted(&self) {
                if let Some(path) = &self.exit_witness {
                    // Preserve only simulated remote state. The real receipt
                    // must survive exit without normal SQLite teardown.
                    let witness = (
                        self.row.lock().unwrap().clone(),
                        self.added.load(Ordering::SeqCst),
                        self.rechecks.load(Ordering::SeqCst),
                    );
                    let file = std::fs::File::create_new(path).unwrap();
                    serde_json::to_writer(&file, &witness).unwrap();
                    file.sync_all().unwrap();
                    std::process::exit(CHILD_EXIT);
                }
                self.accepted.notify_one();
            }
        }

        #[async_trait]
        impl TransferBackend for Destination {
            fn kind(&self) -> TransferBackendKind {
                self.driver
            }
            fn name(&self) -> &str {
                "destination"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                let mut row = self.row.lock().unwrap();
                let snapshot = row.clone();
                if let Some(t) = row.as_mut() {
                    if t.state == TransferState::Checking {
                        t.state = TransferState::Paused;
                        t.client_state = Some("0".into());
                    }
                }
                drop(row);
                // The child received the pause reply, confirmed the stopped
                // owner and reinspected its manifest. Exit on the final
                // destination check before reserved can advance to submitting.
                if self.reply == Reply::PauseConfirmed
                    && self
                        .exit_witness
                        .as_ref()
                        .is_some_and(|path| path.with_file_name("pause-confirmed").is_file())
                {
                    self.interrupted();
                }
                // The previous poll observed actual checking. Exit before
                // returning the completed observation to the coordinator.
                if self.reply == Reply::CheckingSeen
                    && self.exit_witness.is_some()
                    && self.rechecks.load(Ordering::SeqCst) == 1
                    && snapshot
                        .as_ref()
                        .is_some_and(|t| t.state == TransferState::Paused)
                {
                    self.interrupted();
                }
                Ok(snapshot.into_iter().collect())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(self.row.lock().unwrap().clone())
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                panic!("unmarked add")
            }
            async fn add_bound_transfer(
                &self,
                req: AddTransferRequest,
            ) -> Submission<TransferInfo> {
                assert!(req.paused && !req.skip_hash_check);
                assert_eq!(req.effective_instance_id(), Some(self.name()));
                assert_eq!(self.added.fetch_add(1, Ordering::SeqCst), 0);
                if self.reply == Reply::Rejected {
                    return Err(TransferSubmissionError::Rejected(MonarrError::Policy(
                        "read_only".into(),
                    )));
                }
                let TransferSource::TorrentBytes(bytes) = req.source else {
                    unreachable!()
                };
                let meta = TorrentMetainfo::from_bytes(&bytes)?;
                let root = req.save_path.unwrap();
                if self.reply != Reply::Vanished {
                    *self.row.lock().unwrap() = Some(TransferInfo {
                        backend: self.driver,
                        instance_id: self.name().into(),
                        id: meta.info_hash_v1_hex.clone(),
                        info_hash: meta.info_hash_v1_hex.clone(),
                        state: TransferState::Paused,
                        is_private: meta.is_private,
                        category: req.category,
                        tags: req.tags,
                        save_path: root.clone(),
                        total_bytes: meta.total_size,
                        progress: 1.0,
                        files: vec![TransferFile {
                            path: root.join(meta.name),
                            size_bytes: meta.total_size,
                            verified_bytes: meta.total_size,
                            progress: 1.0,
                            ..Default::default()
                        }],
                        ..Default::default()
                    });
                }
                if self.reply == Reply::Lost {
                    self.interrupted();
                    return std::future::pending().await;
                }
                Err(TransferSubmissionError::Unknown(MonarrError::Network(
                    "reply lost".into(),
                )))
            }
            async fn control_transfer(
                &self,
                hash: &str,
                action: TransferAction,
                policy: DeletePolicy,
            ) -> Result<()> {
                assert_eq!(action, TransferAction::Recheck);
                assert_eq!(policy, DeletePolicy::TorrentOnly);
                assert_eq!(self.rechecks.fetch_add(1, Ordering::SeqCst), 0);
                {
                    let mut row = self.row.lock().unwrap();
                    let row = row.as_mut().unwrap();
                    assert_eq!(row.info_hash, hash);
                    row.state = TransferState::Checking;
                    // Status 1 is queued verification. It cannot satisfy this gate.
                    row.client_state = Some(
                        if self.reply == Reply::NoRecheck {
                            "1"
                        } else {
                            "2"
                        }
                        .into(),
                    );
                    if self.reply == Reply::Replaced {
                        // A new job retained the hash, labels, destination and remote ID.
                        row.state = TransferState::Paused;
                        row.added_at += chrono::Duration::minutes(1);
                    }
                }
                if self.reply == Reply::InterruptedCheck {
                    self.interrupted();
                    return std::future::pending().await;
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }

            fn handoff_route(&self, _: Option<&str>) -> Option<([u8; 32], bool)> {
                migrate::route_identity(
                    &(
                        self.driver,
                        self.name(),
                        self.endpoint.load(Ordering::SeqCst),
                    ),
                    self.reply != Reply::ReadOnlyTarget,
                )
            }
        }
        let origin = |port: u16, reply: Reply| {
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("origin".into()),
                url: format!("http://127.0.0.1:{port}"),
                read_only: reply == Reply::ReadOnlyOrigin,
                ..Default::default()
            })
        };
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(root);
            let (port, reply, req): (u16, Reply, TransferMigrationRequest) =
                serde_json::from_slice(&std::fs::read(root.join("handoff-fixture.json"))?).unwrap();
            let db_file = root.join("receipts.sqlite");
            assert!(db_file.is_file());
            let db = Database::open(&db_file)?;
            let router = TransferRouter::new(Default::default());
            router
                .register_qbit_backend(Arc::new(origin(port, reply)?))
                .await;
            let target = Arc::new(Destination::new(reply, Some(root.join("target.json"))));
            router.register_backend(target.clone()).await;
            let result = tokio::select! {
                result = router.migrate_transfers_durable(&db, &req) => result?,
                _ = async {
                    let accepted = root.join("source-accepted");
                    while !accepted.is_file() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }, if matches!(reply, Reply::SourcePaused | Reply::Rejected) => {
                    target.interrupted();
                    unreachable!();
                }
            };
            if reply == Reply::Verified && result.migrated == 1 {
                target.interrupted();
            }
            panic!("handoff child missed the interruption point {result:?}");
        }
        for (reply, exit_process) in [
            (Reply::Lost, false),
            (Reply::InterruptedCheck, false),
            (Reply::SourcePaused, true),
            (Reply::PauseConfirmed, true),
            (Reply::Lost, true),
            (Reply::InterruptedCheck, true),
            (Reply::CheckingSeen, true),
            (Reply::Verified, true),
            (Reply::Rejected, true),
            (Reply::Replaced, false),
            (Reply::Rejected, false),
            (Reply::Vanished, false),
            (Reply::NoRecheck, false),
            (Reply::Private, false),
            (Reply::ReadOnlyTarget, false),
            (Reply::ReadOnlyOrigin, false),
        ] {
            let dir = tempfile::tempdir()?;
            let root = dir.path().canonicalize()?;
            let path = root.join("Lossless.Movie.mkv");
            let payload = b"lossless private tracker movie payload";
            std::fs::write(&path, payload)?;
            let announce = "http://127.0.0.1:9999/private-token/announce";
            let (raw, hash) = build_fixture_torrent(
                announce,
                "Lossless.Movie.mkv",
                payload,
                reply == Reply::Private,
            );
            // Real qBittorrent may regenerate this outer field even across
            // two consecutive reads. Keep info and all trackers unchanged.
            let export_time = Arc::new(AtomicUsize::new(1_797_064_016));
            let export_bytes = move || {
                use monarr_metainfo::bencode::{decode_strict, BencodeValue};
                let mut envelope = decode_strict(&raw).unwrap();
                let BencodeValue::Dict(fields) = &mut envelope else {
                    unreachable!()
                };
                fields.insert(
                    b"creation date".to_vec(),
                    BencodeValue::Int(export_time.fetch_add(1, Ordering::SeqCst) as i64),
                );
                async move { envelope.encode() }
            };
            let pauses = Arc::new(AtomicUsize::new(0));
            let resumes = Arc::new(AtomicUsize::new(0));
            let removals = Arc::new(AtomicUsize::new(0));
            let (ph, rh) = (pauses.clone(), resumes.clone());
            // Real qBittorrent 5 can return stoppedUP after acknowledging start.
            let after_resume = Arc::new(AtomicUsize::new(0));
            let inventory_reads = after_resume.clone();
            // The parent owns qBittorrent across restarts. Hold just the
            // selected HTTP reply until the child has exited mid-command.
            let release = Arc::new(tokio::sync::Notify::new());
            let source_command = |counter: Arc<AtomicUsize>, interrupt: bool| {
                let accepted = root.join("source-accepted");
                let release = release.clone();
                move || {
                    let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
                    let accepted = accepted.clone();
                    let release = release.clone();
                    async move {
                        if first && interrupt {
                            std::fs::write(accepted, b"").unwrap();
                            release.notified().await;
                        }
                        "Ok."
                    }
                }
            };
            let h = hash.clone();
            let save = root.clone();
            let pause_confirmed = root.join("pause-confirmed");
            let app=Router::new()
                .route("/api/v2/app/version", get(|| async { "v5.0.4" }))
                .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
                .route(
                    "/api/v2/app/buildInfo",
                    get(|| async { Json(serde_json::json!({"libtorrent": "2.0.10"})) }),
                )
                .route("/api/v2/torrents/info",get(move||{
                    let resumed = rh.load(Ordering::SeqCst);
                    let state = if ph.load(Ordering::SeqCst) > resumed {
                        if reply == Reply::PauseConfirmed && !pause_confirmed.exists() {
                            std::fs::write(&pause_confirmed, b"").unwrap();
                        }
                        "pausedUP"
                    } else if resumed > 0 && reply == Reply::NoRecheck
                        && inventory_reads.fetch_add(1, Ordering::SeqCst) < 2 {
                        "stoppedUP"
                    } else {
                        "uploading"
                    };
                    let value=serde_json::json!([{
                        "hash":h, "name":"Lossless.Movie.mkv", "state":state,"category":"movies","tags":"movies",
                        "save_path":save, "size":payload.len(), "downloaded":payload.len(), "uploaded":152,
                        "progress":1.0,"ratio":4.0,"seeding_time":7200,"added_on":1700000000,
                        "completion_on":1700000100, "tracker":announce
                    }]);
                    async move {Json(value)}
                }))
                .route("/api/v2/torrents/files",get(move||async move{Json(serde_json::json!([{
                    "index":0,"name":"Lossless.Movie.mkv","size":payload.len(),"progress":1.0,"priority":1
                }]))}))
                .route("/api/v2/torrents/export",get(export_bytes))
                .route("/api/v2/torrents/pause", post(source_command(pauses.clone(), reply == Reply::SourcePaused)))
                .route("/api/v2/torrents/resume", post(source_command(resumes.clone(), exit_process && reply == Reply::Rejected)))
                .route("/api/v2/torrents/delete", post(source_command(removals.clone(), false)));
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let source = Arc::new(origin(addr.port(), reply)?);
            let target = Arc::new(Destination::new(reply, None));
            let router = TransferRouter::new(Default::default());
            router.register_qbit_backend(source).await;
            router.register_backend(target.clone()).await;
            let mut req = TransferMigrationRequest {
                source_backend: TransferBackendKind::Qbittorrent,
                target_backend: target.kind(),
                source_instance_id: Some("origin".into()),
                target_instance_id: Some("destination".into()),
                info_hashes: vec![hash.clone()],
                tracker_filter: None,
                dry_run: true,
                remove_source: false,
                skip_hash_check: false,
                start_paused: true,
                flip_tracker_route: false,
                settle_ms: 0,
            };
            let db_file = root.join("receipts.sqlite");
            let db = Database::open(&db_file)?;
            let preview = router.migrate_transfers_durable(&db, &req).await?;
            assert_eq!(pauses.load(Ordering::SeqCst), 0);
            assert_eq!(target.added.load(Ordering::SeqCst), 0);
            req.dry_run = false;
            if reply == Reply::Private {
                assert_eq!(preview.failed, 1);
                assert_eq!(router.migrate_transfers_durable(&db, &req).await?.failed, 1);
                assert_eq!(pauses.load(Ordering::SeqCst), 0);
                assert!(!serde_json::to_string(&preview)
                    .unwrap()
                    .contains("private-token"));
                server.abort();
                continue;
            }
            if matches!(reply, Reply::ReadOnlyTarget | Reply::ReadOnlyOrigin) {
                // Writability is a preflight. A refusal after the pause would
                // strand the seeding origin behind a reservation.
                let report = router.migrate_transfers_durable(&db, &req).await?;
                assert_eq!((report.failed, report.migrated), (1, 0), "{report:?}");
                assert_eq!(
                    report.items[0].detail,
                    "read-only endpoint cannot accept handoff commands"
                );
                assert!(db.get_kv(&format!("bt.handoff.v1.{hash}")).await?.is_none());
                assert_eq!(
                    (
                        pauses.load(Ordering::SeqCst),
                        resumes.load(Ordering::SeqCst),
                        removals.load(Ordering::SeqCst),
                        target.added.load(Ordering::SeqCst),
                        target.rechecks.load(Ordering::SeqCst),
                    ),
                    (0, 0, 0, 0, 0)
                );
                assert_eq!(std::fs::read(&path)?, payload);
                server.abort();
                continue;
            }
            assert_eq!(preview.planned, 1, "{preview:?}");
            assert!(router.migrate_transfers(&req).await.is_err());
            for bad in [
                TransferMigrationRequest {
                    remove_source: true,
                    ..req.clone()
                },
                TransferMigrationRequest {
                    skip_hash_check: true,
                    ..req.clone()
                },
                TransferMigrationRequest {
                    flip_tracker_route: true,
                    ..req.clone()
                },
                TransferMigrationRequest {
                    target_instance_id: None,
                    ..req.clone()
                },
            ] {
                assert!(router.migrate_transfers_durable(&db, &bad).await.is_err());
            }
            std::fs::write(&path, vec![b'X'; payload.len()])?;
            assert_eq!(router.migrate_transfers_durable(&db, &req).await?.failed, 1);
            assert_eq!(pauses.load(Ordering::SeqCst), 0);
            std::fs::write(&path, payload)?;
            let recoverable = matches!(
                reply,
                Reply::SourcePaused
                    | Reply::PauseConfirmed
                    | Reply::Lost
                    | Reply::InterruptedCheck
                    | Reply::CheckingSeen
                    | Reply::Verified
            );
            let db = if exit_process {
                drop(db);
                std::fs::write(
                    root.join("handoff-fixture.json"),
                    serde_json::to_vec(&(addr.port(), reply, &req)).unwrap(),
                )?;
                let test = format!(
                    "{}::lossless_migration_qbit_to_transmission_and_rollback",
                    module_path!().split_once("::").unwrap().1
                );
                let child = tokio::time::timeout(
                    Duration::from_secs(20),
                    tokio::process::Command::new(std::env::current_exe()?)
                        .args(["--exact", &test, "--nocapture"])
                        .env(CHILD_ROOT, &root)
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .expect("handoff child timed out")?;
                release.notify_one();
                assert_eq!(child.status.code(), Some(CHILD_EXIT), "{child:?}");
                let (row, adds, checks): (Option<TransferInfo>, usize, usize) =
                    serde_json::from_slice(&std::fs::read(root.join("target.json"))?).unwrap();
                let expected = match reply {
                    Reply::SourcePaused | Reply::PauseConfirmed => (0, 0, None),
                    Reply::Rejected => (1, 0, None),
                    Reply::Lost => (1, 0, Some(TransferState::Paused)),
                    Reply::InterruptedCheck => (1, 1, Some(TransferState::Checking)),
                    Reply::CheckingSeen | Reply::Verified => (1, 1, Some(TransferState::Paused)),
                    _ => unreachable!(),
                };
                assert_eq!((adds, checks, row.as_ref().map(|r| r.state)), expected);
                if let Some(t) = &row {
                    assert_eq!(t.info_hash, hash);
                }
                assert_eq!(pauses.load(Ordering::SeqCst), 1);
                assert_eq!(
                    resumes.load(Ordering::SeqCst),
                    usize::from(reply == Reply::Rejected)
                );
                assert_eq!(removals.load(Ordering::SeqCst), 0);
                *target.row.lock().unwrap() = row;
                target.added.store(adds, Ordering::SeqCst);
                target.rechecks.store(checks, Ordering::SeqCst);
                Database::open(&db_file)?
            } else {
                db
            };
            if recoverable && !exit_process {
                tokio::select! {
                    result=router.migrate_transfers_durable(&db,&req) => panic!("expected interrupted handoff, got {result:?}"),
                    _=target.accepted.notified()=>{},
                    _=tokio::time::sleep(Duration::from_secs(5))=>panic!("destination never received command"),
                }
            }
            if recoverable || exit_process {
                let pending = db.get_kv(&format!("bt.handoff.v1.{hash}")).await?.unwrap();
                assert_eq!(
                    pending["stage"],
                    match reply {
                        Reply::SourcePaused | Reply::PauseConfirmed => "reserved",
                        Reply::Lost => "submitting",
                        Reply::InterruptedCheck => "rechecking",
                        Reply::CheckingSeen => "checking_seen",
                        Reply::Verified => "verified",
                        Reply::Rejected => "restoring",
                        _ => unreachable!(),
                    }
                );
                assert_eq!(pending["originally_active"], true);
                if let Some(t) = target.row.lock().unwrap().as_ref() {
                    assert!(t.tags.iter().any(|tag| pending["marker"] == *tag));
                    if reply != Reply::Lost {
                        assert_eq!(pending["remote_id"], t.id);
                        assert_eq!(pending["target_added_at"], serde_json::json!(t.added_at));
                    }
                } else {
                    assert!(pending["remote_id"].is_null());
                }
            }
            if reply == Reply::PauseConfirmed {
                // Same instance label, different endpoint. Even with a
                // confirmed pause the new peer must receive no command.
                target.endpoint.store(1, Ordering::SeqCst);
                let changed = router.migrate_transfers_durable(&db, &req).await?;
                assert_eq!(changed.failed, 1);
                assert_eq!(target.added.load(Ordering::SeqCst), 0);
                assert_eq!(target.rechecks.load(Ordering::SeqCst), 0);
                assert_eq!(resumes.load(Ordering::SeqCst), 0);
                assert_eq!(
                    db.get_kv(&format!("bt.handoff.v1.{hash}")).await?.unwrap()["stage"],
                    "reserved"
                );
                target.endpoint.store(0, Ordering::SeqCst);
            }
            drop(db);
            let db = Database::open(&db_file)?;
            let report = router.migrate_transfers_durable(&db, &req).await?;
            assert_eq!(pauses.load(Ordering::SeqCst), 1, "{report:?}");
            assert_eq!(target.added.load(Ordering::SeqCst), 1, "{report:?}");
            assert_eq!(report.migrated, usize::from(recoverable), "{report:?}");
            assert_eq!(report.failed, usize::from(!recoverable));
            assert!(report.flipped_routes.is_empty());
            assert_eq!(
                resumes.load(Ordering::SeqCst),
                usize::from(matches!(reply, Reply::Rejected | Reply::NoRecheck))
            );
            let receipt = db.get_kv(&format!("bt.handoff.v1.{hash}")).await?.unwrap();
            assert_eq!(receipt["uploaded_bytes"], 152);
            assert_eq!(receipt["seed_time_secs"], 7200);
            assert!(!receipt.to_string().contains("private-token"));
            drop(db);
            let db = Database::open(&db_file)?;
            if recoverable {
                assert_eq!(receipt["stage"], "verified");
                assert_eq!(
                    target.get_transfer(&hash).await?.unwrap().state,
                    TransferState::Paused
                );
                assert_eq!(
                    router.migrate_transfers_durable(&db, &req).await?.migrated,
                    1
                );
                target.row.lock().unwrap().as_mut().unwrap().added_at =
                    Utc::now() + chrono::Duration::minutes(1);
                assert_eq!(
                    router.migrate_transfers_durable(&db, &req).await?.failed,
                    1,
                    "a reused target ID is not the staged copy"
                );
                target.row.lock().unwrap().take();
            } else if reply == Reply::Replaced {
                assert_eq!(receipt["stage"], "rechecking");
            } else if reply == Reply::Rejected && exit_process {
                assert_eq!(receipt["stage"], "restoring");
                assert!(target.row.lock().unwrap().is_none());
            } else if matches!(reply, Reply::Rejected | Reply::NoRecheck) {
                assert_eq!(receipt["stage"], "rolled_back");
                if reply == Reply::NoRecheck {
                    assert!(after_resume.load(Ordering::SeqCst) >= 3);
                }
            }
            assert_eq!(router.migrate_transfers_durable(&db, &req).await?.failed, 1);
            assert_eq!(
                db.get_kv(&format!("bt.handoff.v1.{hash}")).await?.unwrap(),
                receipt
            );
            assert_eq!(pauses.load(Ordering::SeqCst), 1);
            assert_eq!(
                resumes.load(Ordering::SeqCst),
                usize::from(matches!(reply, Reply::Rejected | Reply::NoRecheck))
            );
            assert_eq!(target.added.load(Ordering::SeqCst), 1);
            assert_eq!(
                target.rechecks.load(Ordering::SeqCst),
                usize::from(recoverable || matches!(reply, Reply::Replaced | Reply::NoRecheck))
            );
            assert_eq!(removals.load(Ordering::SeqCst), 0);
            assert_eq!(std::fs::read(&path)?, payload);
            server.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn read_only_allows_only_configured_write_categories() {
        let added = Arc::new(AtomicUsize::new(0));
        let added_srv = Arc::clone(&added);
        let app = Router::new().route(
            "/api/v2/torrents/add",
            post(move || {
                let added_srv = Arc::clone(&added_srv);
                async move {
                    added_srv.fetch_add(1, Ordering::SeqCst);
                    "Ok."
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("tv-scoped".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: vec!["tv-sonarr".into()],
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        // Non-allowlisted category and uncategorized adds are refused fail-closed.
        let err_radarr = qb
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
                save_path: None,
                category: Some("radarr".into()),
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: None,
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err_radarr, MonarrError::Policy(_)));

        let err_none = qb
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
                save_path: None,
                category: None,
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: None,
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(err_none, MonarrError::Policy(_)));

        // Control actions remain strictly refused when read_only = true.
        let err_ctrl = qb
            .control_transfer("abc", TransferAction::Remove, DeletePolicy::TorrentOnly)
            .await
            .unwrap_err();
        assert!(matches!(err_ctrl, MonarrError::Policy(_)));

        // Allowlisted category (`tv-sonarr`) is permitted.
        let info = qb
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
                save_path: None,
                category: Some("tv-sonarr".into()),
                tags: Vec::new(),
                paused: false,
                skip_hash_check: false,
                tracker_hint: None,
                preferred_backend: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(info.category.as_deref(), Some("tv-sonarr"));
        assert_eq!(added.load(Ordering::SeqCst), 1);
    }

    struct StubBackend {
        kind: TransferBackendKind,
        name: String,
        existing_hash: Option<String>,
        added: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl TransferBackend for StubBackend {
        fn kind(&self) -> TransferBackendKind {
            self.kind
        }
        fn name(&self) -> &str {
            &self.name
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            match &self.existing_hash {
                Some(h) => Ok(self.get_transfer(h).await?.into_iter().collect()),
                None => Ok(Vec::new()),
            }
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            if self
                .existing_hash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(info_hash))
            {
                Ok(Some(TransferInfo {
                    id: info_hash.to_string(),
                    info_hash: info_hash.to_string(),
                    name: "stub".into(),
                    backend: self.kind,
                    instance_id: self.name.clone(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("landof.tv".into()),
                    save_path: PathBuf::from("/downloads"),
                    total_bytes: 100,
                    downloaded_bytes: 100,
                    progress: 1.0,
                    ratio: 1.0,
                    seed_time_secs: 60,
                    ..Default::default()
                }))
            } else {
                Ok(None)
            }
        }
        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            self.added.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(TransferInfo {
                id: "added".into(),
                info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                name: "added".into(),
                backend: self.kind,
                instance_id: self.name.clone(),
                state: TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("landof.tv".into()),
                save_path: PathBuf::from("/downloads"),
                total_bytes: 100,
                ..Default::default()
            })
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn btn_external_client_whitelist_enforces_exact_rules() {
        assert!(validate_btn_external_client("qBittorrent", "v4.5.2").is_ok());
        assert!(validate_btn_external_client("qBittorrent", "5.1.0").is_ok());
        assert!(validate_btn_external_client("qBittorrent", "4.5.1").is_err());
        assert!(validate_btn_external_client("qBittorrent", "4.5.0").is_err());
        assert!(validate_btn_external_client("Transmission", "4.0.6").is_ok());
        assert!(validate_btn_external_client("aria2", "1.37.0").is_err());
        assert!(validate_btn_external_client("Tixati", "3.19").is_err());
        assert!(validate_btn_external_client("Transmission-QT", "4.0.5").is_err());
    }

    #[test]
    fn router_magnet_identity_requires_one_unambiguous_exact_topic() {
        let parse = |query: &str| {
            TransferRouter::extract_info_hash_from_request(&AddTransferRequest::from_source(
                TransferSource::Magnet(format!("magnet:?{query}")),
            ))
        };
        assert_eq!(
            parse("xt=urn%3Abtih%3AAAAQEAYEAUDAOCAJBIFQYDIOB4IBCEQT"),
            Some("000102030405060708090a0b0c0d0e0f10111213".into())
        );
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        assert_eq!(parse(&format!("dn=xt=urn:btih:{a}")), None);
        assert_eq!(parse(&format!("xt=urn:btih:{a}&xt=urn:btih:{b}")), None);
    }

    #[tokio::test]
    async fn router_enforces_cross_client_duplicates_and_strict_routing() {
        let cfg = ExternalClientsConfig::default();
        let router = TransferRouter::new(cfg);

        router
            .try_set_tracker_route("landof.tv".into(), TransferBackendKind::Qbittorrent)
            .unwrap();

        let tr_added = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let qbit_added = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dup_hash = "0123456789abcdef0123456789abcdef01234567";

        router
            .register_backend(Arc::new(StubBackend {
                kind: TransferBackendKind::Transmission,
                name: "transmission".into(),
                existing_hash: None,
                added: tr_added.clone(),
            }))
            .await;
        router
            .register_backend(Arc::new(StubBackend {
                kind: TransferBackendKind::Qbittorrent,
                name: "qb".into(),
                existing_hash: Some(dup_hash.to_string()),
                added: qbit_added.clone(),
            }))
            .await;

        // Routes landof.tv to registered qBittorrent backend (with verified private metainfo).
        let (btn_raw, _) = build_valid_torrent(
            "https://landof.tv/passkey/announce",
            "Strict.Route.Show.S01E01.mkv",
            b"strict route payload",
        );
        router
            .add_transfer(AddTransferRequest {
                tracker_hint: Some("landof.tv".into()),
                ..AddTransferRequest::from_source(TransferSource::TorrentBytes(btn_raw))
            })
            .await
            .unwrap();
        assert_eq!(qbit_added.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tr_added.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Same-IP cross-client duplicate rejection when infohash already exists on any backend.
        let err = router
            .add_transfer(AddTransferRequest {
                tracker_hint: Some("landof.tv".into()),
                preferred_backend: Some(TransferBackendKind::Transmission),
                ..AddTransferRequest::from_source(TransferSource::Magnet(format!(
                    "magnet:?xt=urn:btih:{dup_hash}"
                )))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        router
            .register_backend(Arc::new(StubBackend {
                kind: TransferBackendKind::Qbittorrent,
                name: "second".into(),
                existing_hash: Some(dup_hash.into()),
                added: qbit_added.clone(),
            }))
            .await;
        assert!(matches!(
            router.get_transfer(dup_hash).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            router
                .control_transfer(dup_hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
                .await,
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn router_refuses_conflicting_driver_and_instance_with_mirrored_hash() {
        use TransferBackendKind::{Qbittorrent, Transmission};
        let mirrored = "0123456789abcdef0123456789abcdef01234567";
        let fresh = "fedcba9876543210fedcba9876543210fedcba98";
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: Qbittorrent,
            ..Default::default()
        });
        // One hash is mirrored on two drivers. "shared" names one client per
        // driver, and the qBittorrent one registers first.
        let mut adds = Vec::new();
        for (kind, name, existing) in [
            (Qbittorrent, "qbit-a", Some(mirrored)),
            (Qbittorrent, "shared", None),
            (Transmission, "shared", Some(mirrored)),
            (Transmission, "tr-b", None),
        ] {
            let added = Arc::new(AtomicUsize::new(0));
            adds.push(Arc::clone(&added));
            router
                .register_backend(Arc::new(StubBackend {
                    kind,
                    name: name.into(),
                    existing_hash: existing.map(str::to_string),
                    added,
                }))
                .await;
        }
        let counts = || {
            adds.iter()
                .map(|a| a.load(Ordering::SeqCst))
                .collect::<Vec<_>>()
        };
        let request = |hash: &str,
                       driver: Option<TransferBackendKind>,
                       instance: Option<&str>,
                       name: Option<&str>| AddTransferRequest {
            preferred_backend: driver,
            instance_id: instance.map(str::to_string),
            preferred_backend_name: name.map(str::to_string),
            ..AddTransferRequest::from_source(TransferSource::Magnet(format!(
                "magnet:?xt=urn:btih:{hash}"
            )))
        };

        for (case, req) in [
            // The driver selects the Transmission "shared" copy of the mirror.
            (
                "mirrored hash on the driver's instance",
                request(mirrored, Some(Transmission), Some("shared"), None),
            ),
            (
                "driver conflicts with instance",
                request(fresh, Some(Transmission), Some("qbit-a"), None),
            ),
            (
                "instance selectors disagree",
                request(fresh, None, Some("tr-b"), Some("qbit-a")),
            ),
            (
                "shared instance without a driver",
                request(fresh, None, Some("shared"), None),
            ),
        ] {
            let err = router.add_transfer(req).await.unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)), "{case}: {err:?}");
            assert_eq!(counts(), [0, 0, 0, 0], "{case}");
        }

        // Unambiguous explicit and legacy name routes still reach one client.
        router
            .add_transfer(request(fresh, Some(Transmission), Some("shared"), None))
            .await
            .unwrap();
        assert_eq!(counts(), [0, 0, 1, 0]);
        router
            .add_transfer(request(fresh, None, None, Some("TR-B")))
            .await
            .unwrap();
        assert_eq!(counts(), [0, 0, 1, 1]);
        router
            .add_transfer(request(
                fresh,
                Some(Qbittorrent),
                Some("qbit-a"),
                Some("QBIT-A"),
            ))
            .await
            .unwrap();
        assert_eq!(counts(), [1, 0, 1, 1]);
    }

    #[tokio::test]
    async fn router_prepare_pinned_transfer_enforces_exact_id_mirrored_hash_and_fail_closed() {
        struct PinnedMockBackend {
            kind: TransferBackendKind,
            instance_id: String,
            display_name: String,
            existing_hash: Option<String>,
            fail_get: bool,
            get_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TransferBackend for PinnedMockBackend {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                &self.display_name
            }
            fn instance_id(&self) -> &str {
                &self.instance_id
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.get_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_get {
                    return Err(MonarrError::Transfer {
                        backend: self.instance_id.clone(),
                        message: "simulated backend probe failure".into(),
                    });
                }
                Ok(self
                    .existing_hash
                    .as_ref()
                    .map(|h| TransferInfo {
                        id: h.clone(),
                        info_hash: h.clone(),
                        name: "mirrored".into(),
                        backend: self.kind,
                        instance_id: self.instance_id.clone(),
                        state: TransferState::Seeding,
                        is_private: true,
                        save_path: PathBuf::from("/downloads"),
                        total_bytes: 100,
                        downloaded_bytes: 100,
                        progress: 1.0,
                        ..Default::default()
                    })
                    .into_iter()
                    .collect())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                self.get_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_get {
                    return Err(MonarrError::Transfer {
                        backend: self.instance_id.clone(),
                        message: "simulated backend probe failure".into(),
                    });
                }
                if self
                    .existing_hash
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(info_hash))
                {
                    Ok(Some(TransferInfo {
                        id: info_hash.to_string(),
                        info_hash: info_hash.to_string(),
                        name: "mirrored".into(),
                        backend: self.kind,
                        instance_id: self.instance_id.clone(),
                        state: TransferState::Seeding,
                        is_private: true,
                        save_path: PathBuf::from("/downloads"),
                        total_bytes: 100,
                        downloaded_bytes: 100,
                        progress: 1.0,
                        ..Default::default()
                    }))
                } else {
                    Ok(None)
                }
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!("prepare_pinned_transfer must not submit transfers")
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                _action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let mirrored = "0123456789abcdef0123456789abcdef01234567";
        let fresh = "fedcba9876543210fedcba9876543210fedcba98";
        let qb_calls = Arc::new(AtomicUsize::new(0));
        let tr_calls = Arc::new(AtomicUsize::new(0));

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(PinnedMockBackend {
                kind: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-a".into(),
                display_name: "qBit Alpha".into(),
                existing_hash: Some(mirrored.into()),
                fail_get: false,
                get_calls: Arc::clone(&qb_calls),
            }))
            .await;
        router
            .register_backend(Arc::new(PinnedMockBackend {
                kind: TransferBackendKind::Transmission,
                instance_id: "tr-b".into(),
                display_name: "Transmission Beta".into(),
                existing_hash: None,
                fail_get: false,
                get_calls: Arc::clone(&tr_calls),
            }))
            .await;

        let magnet_req = |hash: &str, instance_id: Option<&str>| AddTransferRequest {
            instance_id: instance_id.map(str::to_string),
            ..AddTransferRequest::from_source(TransferSource::Magnet(format!(
                "magnet:?xt=urn:btih:{hash}"
            )))
        };

        // CLI-04: Named-backend prepare_transfer/probe_route MUST still reject cross-client duplicates.
        let manual_err = router
            .prepare_transfer(&magnet_req(mirrored, Some("tr-b")))
            .await
            .err()
            .expect("mirrored hash must be rejected on named route too");
        assert!(matches!(manual_err, MonarrError::Policy(_)));
        let manual = router
            .prepare_transfer(&magnet_req(fresh, Some("tr-b")))
            .await
            .unwrap();
        assert_eq!(manual.instance_id(), "tr-b");

        // Pinned transfer rejects mirrored hash across active BT clients, failing fast on qbit-a before tr-b.
        qb_calls.store(0, Ordering::SeqCst);
        tr_calls.store(0, Ordering::SeqCst);
        let mirrored_err = router
            .prepare_pinned_transfer(&magnet_req(mirrored, Some("tr-b")))
            .await
            .err()
            .expect("mirrored hash must be rejected");
        assert!(matches!(mirrored_err, MonarrError::Policy(_)));
        assert_eq!(qb_calls.load(Ordering::SeqCst), 1);
        assert_eq!(tr_calls.load(Ordering::SeqCst), 0);

        // Display name fallback is allowed for manual prepare_transfer, refused for prepare_pinned_transfer.
        let manual_display = router
            .prepare_transfer(&magnet_req(fresh, Some("qBit Alpha")))
            .await
            .unwrap();
        assert_eq!(manual_display.instance_id(), "qbit-a");
        let display_err = router
            .prepare_pinned_transfer(&magnet_req(fresh, Some("qBit Alpha")))
            .await
            .err()
            .expect("display name fallback must be refused");
        assert!(matches!(display_err, MonarrError::Policy(_)));

        // Exact ID resolves enabled backend for fresh torrent hash after probing all active BT clients once.
        qb_calls.store(0, Ordering::SeqCst);
        tr_calls.store(0, Ordering::SeqCst);
        let pinned = router
            .prepare_pinned_transfer(&magnet_req(fresh, Some("QBIT-A")))
            .await
            .unwrap();
        assert_eq!(pinned.instance_id(), "qbit-a");
        assert_eq!(qb_calls.load(Ordering::SeqCst), 1);
        assert_eq!(tr_calls.load(Ordering::SeqCst), 1);

        // Requires torrent source and explicit instance ID.
        let nzb_err = router
            .prepare_pinned_transfer(&AddTransferRequest {
                instance_id: Some("qbit-a".into()),
                ..AddTransferRequest::from_source(TransferSource::NzbBytes(vec![1, 2, 3]))
            })
            .await
            .err()
            .expect("NZB source must be refused");
        assert!(matches!(nzb_err, MonarrError::Policy(_)));

        let unnamed_err = router
            .prepare_pinned_transfer(&magnet_req(fresh, None))
            .await
            .err()
            .expect("missing instance_id must be refused");
        assert!(matches!(unnamed_err, MonarrError::Policy(_)));

        // Disabled target backend fails closed without falling back.
        let disabled_router = TransferRouter::new(ExternalClientsConfig::default());
        disabled_router
            .set_backend_enabled_predicate(Arc::new(|k| k != TransferBackendKind::Transmission));
        disabled_router
            .register_backend(Arc::new(PinnedMockBackend {
                kind: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-a".into(),
                display_name: "qBit Alpha".into(),
                existing_hash: None,
                fail_get: false,
                get_calls: Arc::new(AtomicUsize::new(0)),
            }))
            .await;
        disabled_router
            .register_backend(Arc::new(PinnedMockBackend {
                kind: TransferBackendKind::Transmission,
                instance_id: "tr-b".into(),
                display_name: "Transmission Beta".into(),
                existing_hash: None,
                fail_get: false,
                get_calls: Arc::new(AtomicUsize::new(0)),
            }))
            .await;
        let disabled_err = disabled_router
            .prepare_pinned_transfer(&magnet_req(fresh, Some("tr-b")))
            .await
            .err()
            .expect("disabled pinned backend must fail closed");
        assert!(matches!(
            disabled_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal)
        ));

        // Active BT client probe error fails closed without falling back.
        let err_router = TransferRouter::new(ExternalClientsConfig::default());
        err_router
            .register_backend(Arc::new(PinnedMockBackend {
                kind: TransferBackendKind::Qbittorrent,
                instance_id: "qbit-a".into(),
                display_name: "qBit Alpha".into(),
                existing_hash: None,
                fail_get: true,
                get_calls: Arc::new(AtomicUsize::new(0)),
            }))
            .await;
        err_router
            .register_backend(Arc::new(PinnedMockBackend {
                kind: TransferBackendKind::Transmission,
                instance_id: "tr-b".into(),
                display_name: "Transmission Beta".into(),
                existing_hash: None,
                fail_get: false,
                get_calls: Arc::new(AtomicUsize::new(0)),
            }))
            .await;
        let probe_err = err_router
            .prepare_pinned_transfer(&magnet_req(fresh, Some("tr-b")))
            .await
            .err()
            .expect("active BT preflight error must fail closed");
        assert!(matches!(probe_err, MonarrError::Transfer { .. }));
    }

    #[tokio::test]
    async fn read_only_category_allows_control_and_tune_and_blocks_other_categories() {
        let info_rows = serde_json::json!([
            {
                "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "name": "Allowed.Show.S01E01",
                "state": "stalledUP",
                "category": "tv",
                "progress": 1.0,
                "save_path": "/downloads/tv"
            },
            {
                "hash": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "name": "Blocked.Movie.2024",
                "state": "stalledUP",
                "category": "movies",
                "progress": 1.0,
                "save_path": "/downloads/movies"
            }
        ]);
        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let body = info_rows.to_string();
                    async move { body }
                }),
            )
            .route("/api/v2/torrents/pause", post(|| async { "Ok." }))
            .route("/api/v2/torrents/reannounce", post(|| async { "Ok." }))
            .route("/api/v2/torrents/addTags", post(|| async { "Ok." }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("tv-cat".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            allowed_write_categories: vec!["tv".into()],
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        qb.control_transfer(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            TransferAction::Pause,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
        qb.reannounce_transfer("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .await
            .unwrap();
        qb.tune_transfer_impl(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &TransferTuningPatch {
                add_tags: vec!["monarr".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let err = qb
            .control_transfer(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn ensure_auth_caches_session_and_relogs_on_403() {
        let login_hits = Arc::new(AtomicUsize::new(0));
        let force_403 = Arc::new(AtomicBool::new(false));
        let login_hits_srv = Arc::clone(&login_hits);
        let force_403_srv = Arc::clone(&force_403);
        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(move || {
                    let login_hits_srv = Arc::clone(&login_hits_srv);
                    async move {
                        login_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/version",
                get(move || {
                    let force_403_srv = Arc::clone(&force_403_srv);
                    async move {
                        if force_403_srv.swap(false, std::sync::atomic::Ordering::SeqCst) {
                            (axum::http::StatusCode::FORBIDDEN, "Forbidden")
                        } else {
                            (axum::http::StatusCode::OK, "v5.0.0")
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("auth-cache".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        qb.health_check().await.unwrap();
        qb.health_check().await.unwrap();
        assert_eq!(login_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        force_403.store(true, std::sync::atomic::Ordering::SeqCst);
        qb.health_check().await.unwrap();
        assert_eq!(login_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn qbit_sync_skips_checking_and_moving_states_until_ready() {
        let step = Arc::new(AtomicUsize::new(0));
        let step_srv = Arc::clone(&step);
        let app = Router::new().route(
            "/api/v2/sync/maindata",
            get(move || {
                let n = step_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = match n {
                    0 => serde_json::json!({
                        "rid": 1,
                        "full_update": true,
                        "torrents": {
                            "deadbeef01": {
                                "name": "Test.Show.S01E01",
                                "state": "downloading",
                                "progress": 0.5,
                                "save_path": "/downloads/tv"
                            }
                        }
                    }),
                    1 => serde_json::json!({
                        "rid": 2,
                        "torrents": {
                            "deadbeef01": {
                                "state": "checkingDL",
                                "progress": 1.0
                            }
                        }
                    }),
                    _ => serde_json::json!({
                        "rid": 3,
                        "torrents": {
                            "deadbeef01": {
                                "state": "uploading",
                                "progress": 1.0
                            }
                        }
                    }),
                };
                async move { body.to_string() }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("sync-state".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let d0 = qb.sync_maindata().await.unwrap();
        assert!(d0.is_empty());
        // checkingDL at 1.0 must NOT emit completion prematurely
        let d1 = qb.sync_maindata().await.unwrap();
        assert!(d1.is_empty());
        // Transition to uploading at 1.0 DOES emit completion
        let d2 = qb.sync_maindata().await.unwrap();
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].info_hash, "deadbeef01");
    }

    #[tokio::test]
    async fn router_client_versions_times_out_at_2s_and_uses_5s_cache() {
        struct SlowBackend {
            delay: Duration,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TransferBackend for SlowBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                "slow-qbit"
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
            async fn client_version(&self) -> Option<ClientVersionInfo> {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                tokio::time::sleep(self.delay).await;
                Some(ClientVersionInfo {
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "slow-qbit".into(),
                    client_name: "qBittorrent".into(),
                    app_version: "5.2.3".into(),
                    api_version: None,
                    engine_version: None,
                    read_only: false,
                    reachable: true,
                    error: None,
                })
            }
        }

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let calls = Arc::new(AtomicUsize::new(0));
        router
            .register_backend(Arc::new(SlowBackend {
                delay: Duration::from_secs(4),
                calls: Arc::clone(&calls),
            }))
            .await;

        let t0 = Instant::now();
        let v1 = router.client_versions().await;
        assert!(t0.elapsed() < Duration::from_secs(3), "must not stall 4s");
        assert_eq!(v1.len(), 1);
        assert!(!v1[0].reachable);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        // Within 5s TTL, second call hits router version_cache immediately.
        let v2 = router.client_versions().await;
        assert_eq!(v2.len(), 1);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn transfer_router_list_transfers_runs_concurrently() {
        use std::time::{Duration, Instant};

        struct TimedListBackend {
            name: &'static str,
            delay: Duration,
            hash: &'static str,
        }
        #[async_trait]
        impl TransferBackend for TimedListBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                tokio::time::sleep(self.delay).await;
                Ok(vec![TransferInfo {
                    id: self.hash.into(),
                    info_hash: self.hash.into(),
                    name: self.name.into(),
                    backend: TransferBackendKind::Qbittorrent,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: None,
                    tracker_status: None,
                    category: None,
                    tags: Vec::new(),
                    save_path: PathBuf::from("/downloads"),
                    total_bytes: 100,
                    downloaded_bytes: 100,
                    uploaded_bytes: 0,
                    ratio: 0.0,
                    seed_time_secs: 0,
                    progress: 1.0,
                    download_rate_bps: 0,
                    upload_rate_bps: 0,
                    added_at: Utc::now(),
                    completed_at: None,
                    files: Vec::new(),
                    last_activity_at: None,
                    ratio_limit: None,
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    client_state: None,
                    ..Default::default()
                }])
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let router = TransferRouter::new(ExternalClientsConfig::default());
        for (i, h) in ["h1", "h2", "h3", "h4"].into_iter().enumerate() {
            router
                .register_backend(Arc::new(TimedListBackend {
                    name: Box::leak(format!("b{i}").into_boxed_str()),
                    delay: Duration::from_millis(120),
                    hash: h,
                }))
                .await;
        }
        let t0 = Instant::now();
        let items = router.list_transfers().await.unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(items.len(), 4);
        assert!(
            elapsed < Duration::from_millis(320),
            "expected concurrent join_all (~120ms), got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn qbittorrent_slow_server_trips_cooldown_and_returns_under_50ms() {
        use axum::{routing::get, Json, Router};
        use tokio::net::TcpListener;

        let hang_mode = Arc::new(AtomicBool::new(true));
        let hang_mode_ver = Arc::clone(&hang_mode);
        let hang_mode_list = Arc::clone(&hang_mode);
        let ver_calls = Arc::new(AtomicUsize::new(0));
        let ver_calls_c = Arc::clone(&ver_calls);
        let list_calls = Arc::new(AtomicUsize::new(0));
        let list_calls_c = Arc::clone(&list_calls);

        let app = Router::new()
            .route(
                "/api/v2/app/version",
                get(move || {
                    let hang = Arc::clone(&hang_mode_ver);
                    let calls = Arc::clone(&ver_calls_c);
                    async move {
                        calls.fetch_add(1, AtomicOrdering::SeqCst);
                        if hang.load(AtomicOrdering::SeqCst) {
                            tokio::time::sleep(Duration::from_secs(4)).await;
                        }
                        "v5.2.3"
                    }
                }),
            )
            .route("/api/v2/app/webapiVersion", get(|| async { "2.15.1" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { Json(serde_json::json!({ "libtorrent": "2.0.14.0" })) }),
            )
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let hang = Arc::clone(&hang_mode_list);
                    let calls = Arc::clone(&list_calls_c);
                    async move {
                        calls.fetch_add(1, AtomicOrdering::SeqCst);
                        if hang.load(AtomicOrdering::SeqCst) {
                            tokio::time::sleep(Duration::from_secs(4)).await;
                        }
                        Json(serde_json::json!([{
                            "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            "name": "SlowServer.Snapshot",
                            "state": "stalledUP",
                            "save_path": "/downloads",
                            "size": 100,
                            "downloaded": 100,
                            "uploaded": 0,
                            "progress": 1.0,
                            "ratio": 0.0,
                            "seeding_time": 10
                        }]))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("slow-8085".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        // 1) Cold miss on hanging client_version bounds < 3.5s and caches unreachable state + cooldown.
        let t0 = Instant::now();
        let v1 = client.client_version().await.unwrap();
        assert!(!v1.reachable);
        assert!(
            t0.elapsed() < Duration::from_millis(3500),
            "expected < 3500ms cold miss, got {:?}",
            t0.elapsed()
        );
        assert_eq!(ver_calls.load(AtomicOrdering::SeqCst), 1);

        // Second client_version within cooldown returns immediately (< 50ms) without hitting server.
        let t1 = Instant::now();
        let v2 = client.client_version().await.unwrap();
        assert!(!v2.reachable);
        assert!(
            t1.elapsed() < Duration::from_millis(50),
            "expected < 50ms during cooldown, got {:?}",
            t1.elapsed()
        );
        assert_eq!(ver_calls.load(AtomicOrdering::SeqCst), 1);

        // 2) Cold miss on hanging list_transfers bounds < 3.5s and trips exponential cooldown.
        let t2 = Instant::now();
        let err = client.list_transfers().await.unwrap_err();
        assert!(err.to_string().contains("timed out") || !err.to_string().is_empty());
        assert!(
            t2.elapsed() < Duration::from_millis(3500),
            "expected < 3500ms cold miss, got {:?}",
            t2.elapsed()
        );
        assert_eq!(list_calls.load(AtomicOrdering::SeqCst), 1);

        // Second list_transfers within cold cooldown fails closed immediately (< 50ms), never Ok(Vec::new()).
        let t3 = Instant::now();
        let err_during_cd = client.list_transfers().await.unwrap_err();
        assert!(err_during_cd.to_string().contains("cooldown"));
        assert!(
            t3.elapsed() < Duration::from_millis(50),
            "expected < 50ms during cooldown, got {:?}",
            t3.elapsed()
        );
        assert_eq!(list_calls.load(AtomicOrdering::SeqCst), 1);

        // Expired cooldown with no prior snapshot triggers background refresh and fails closed immediately (< 50ms).
        *client.transfer_refresh_cooldown.write().await =
            Some(Instant::now() - Duration::from_secs(20));
        let t_exp = Instant::now();
        let err_after_exp = client.list_transfers().await.unwrap_err();
        assert!(err_after_exp.to_string().contains("refreshing"));
        assert!(
            t_exp.elapsed() < Duration::from_millis(50),
            "expected non-blocking background refresh on expired cooldown, got {:?}",
            t_exp.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(qbit_backoff_cooldown(1), Duration::from_secs(15));
        assert_eq!(qbit_backoff_cooldown(2), Duration::from_secs(30));
        assert_eq!(qbit_backoff_cooldown(3), Duration::from_secs(60));
        assert_eq!(qbit_backoff_cooldown(4), Duration::from_secs(120));

        // 3) Warm SWR: clear cooldown, let one fetch succeed, then re-enable hang and confirm stale return < 50ms.
        hang_mode.store(false, AtomicOrdering::SeqCst);
        *client.transfer_refresh_cooldown.write().await = None;
        let ok_list = client.list_transfers().await.unwrap();
        assert_eq!(ok_list.len(), 1);
        assert_eq!(ok_list[0].name, "SlowServer.Snapshot");

        hang_mode.store(true, AtomicOrdering::SeqCst);
        // Simulate stale cached_transfers (sync_state untouched -> cached_transfers is None) while last_known_transfers is populated.
        let t4 = Instant::now();
        let swr_list = client.list_transfers().await.unwrap();
        assert_eq!(swr_list.len(), 1);
        assert_eq!(swr_list[0].name, "SlowServer.Snapshot");
        assert!(
            t4.elapsed() < Duration::from_millis(50),
            "expected < 50ms SWR return, got {:?}",
            t4.elapsed()
        );
    }

    fn make_qbit_test_torrent(announce: &str) -> Vec<u8> {
        let piece_hash = [0x11u8; 20];
        let mut info = Vec::new();
        info.extend_from_slice(
            b"d6:lengthi16384e4:name8:test.bin12:piece lengthi16384e6:pieces20:",
        );
        info.extend_from_slice(&piece_hash);
        info.push(b'e');
        let mut root = Vec::new();
        root.extend_from_slice(format!("d8:announce{}:{announce}", announce.len()).as_bytes());
        root.extend_from_slice(b"4:info");
        root.extend_from_slice(&info);
        root.push(b'e');
        root
    }

    #[tokio::test]
    async fn qbit_v5_add_transfer_sends_stopped_paused_auto_tmm_layout_and_disable_limits() {
        let recorded_body = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec_add = Arc::clone(&recorded_body);
        let rec_prefs = Arc::clone(&recorded_body);

        let app = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route(
                "/api/v2/torrents/add",
                post(move |body: axum::body::Bytes| {
                    let rec = Arc::clone(&rec_add);
                    async move {
                        rec.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/setPreferences",
                post(
                    move |axum::extract::Form(form): axum::extract::Form<
                        HashMap<String, String>,
                    >| {
                        let rec = Arc::clone(&rec_prefs);
                        async move {
                            if let Some(j) = form.get("json") {
                                rec.lock().unwrap().push(j.clone());
                            }
                            "Ok."
                        }
                    },
                ),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("qbit-instance-a".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let torrent = make_qbit_test_torrent("https://example.invalid/announce");
        let added = client
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent),
                save_path: Some(PathBuf::from("/downloads/movies")),
                category: Some("movies".into()),
                tags: vec!["cross-seed".into()],
                paused: true,
                skip_hash_check: true,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: Some(false),
                content_layout: Some(monarr_core::TransferContentLayout::NoSubfolder),
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: Some(-1.0),
                seeding_time_limit_mins: Some(4320),
                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(added.state, TransferState::Paused);
        assert_eq!(added.ratio_limit, Some(-1.0));
        assert_eq!(added.seeding_time_limit_mins, Some(4320));

        client.disable_default_share_limits().await.unwrap();

        let calls = recorded_body.lock().unwrap().clone();
        let add_raw = &calls[0];
        assert!(add_raw.contains("name=\"paused\""));
        assert!(add_raw.contains("name=\"stopped\""));
        assert!(add_raw.contains("name=\"autoTMM\""));
        assert!(add_raw.contains("name=\"contentLayout\""));
        assert!(add_raw.contains("NoSubfolder"));
        assert!(add_raw.contains("name=\"ratioLimit\""));
        assert!(add_raw.contains("name=\"seedingTimeLimit\""));
        let prefs_val = &calls[1];
        assert!(prefs_val.contains("\"max_ratio_enabled\":false"));
        assert!(prefs_val.contains("\"max_seeding_time_enabled\":false"));
        assert!(prefs_val.contains("\"max_inactive_seeding_time_enabled\":false"));
    }

    #[test]
    fn to_transfer_info_hydrates_share_limits_and_preserves_unlimited_sentinel() {
        let raw = QbitTorrentJson {
            hash: "DeadBeef".repeat(5),
            name: "Movie".into(),
            state: "stalledUP".into(),
            category: "tv".into(),
            tags: "hd, x265".into(),
            save_path: "/data/tv".into(),
            content_path: "/data/tv/Movie".into(),
            size: 1000,
            downloaded: 1000,
            uploaded: 2000,
            dlspeed: 0,
            upspeed: 0,
            progress: 1.0,
            ratio: 2.0,
            seeding_time: 600,
            added_on: 1_700_000_000,
            completion_on: 1_700_000_100,
            tracker: "https://tracker.invalid/announce".into(),
            is_private: Some(true),
            last_activity: 1_700_000_500,
            ratio_limit: Some(-1.0),
            seeding_time_limit: Some(10080),
            inactive_seeding_time_limit: Some(-2),
            infohash_v2: Some("ff".repeat(32)),
            ..Default::default()
        };
        let info = QbittorrentBackend::to_transfer_info(raw, "qb-unit");
        assert_eq!(info.info_hash_v2, Some("ff".repeat(32)));
        for value in ["", " ", "malformed"] {
            let row = QbitTorrentJson {
                infohash_v2: Some(value.into()),
                ..Default::default()
            };
            let mapped = QbittorrentBackend::to_transfer_info(row, "qb-unit");
            assert_eq!(
                mapped.info_hash_v2.as_deref(),
                (!value.is_empty()).then_some(value)
            );
        }
        assert_eq!(info.instance_id, "qb-unit");
        assert_eq!(info.client_state.as_deref(), Some("stalledUP"));
        assert_eq!(info.ratio_limit, Some(-1.0));
        assert_eq!(info.seeding_time_limit_mins, Some(10080));
        assert_eq!(info.inactive_seeding_time_limit_mins, None);
        assert!(info.last_activity_at.is_some());
    }

    #[tokio::test]
    async fn router_honors_preferred_backend_name_for_multi_instance_qbit() {
        let app_a = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route("/api/v2/torrents/add", post(|| async { "Ok." }));
        let app_b = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route("/api/v2/torrents/add", post(|| async { "Ok." }));
        let lis_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = lis_a.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(lis_a, app_a).await;
        });
        let lis_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = lis_b.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(lis_b, app_b).await;
        });

        let client_a = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("qbit-movies".into()),
                url: format!("http://{addr_a}"),
                username: String::new(),
                password: SecretString::new(""),
                default_category: None,
                read_only: false,
                allowed_write_categories: Vec::new(),
                audit_concurrency: 2,
                ..Default::default()
            })
            .unwrap(),
        );
        let client_b = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("qbit-tv".into()),
                url: format!("http://{addr_b}"),
                username: String::new(),
                password: SecretString::new(""),
                default_category: None,
                read_only: false,
                allowed_write_categories: Vec::new(),
                audit_concurrency: 2,
                ..Default::default()
            })
            .unwrap(),
        );

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router.register_backend(client_a).await;
        router.register_backend(client_b).await;

        let torrent = make_qbit_test_torrent("https://example.invalid/announce");
        let added = router
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent.clone()),
                save_path: Some(PathBuf::from("/downloads/tv")),
                category: Some("tv".into()),
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: Some(false),
                content_layout: None,
                preferred_backend_name: Some("qbit-tv".into()),
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap();
        assert_eq!(added.save_path, PathBuf::from("/downloads/tv"));

        // Non-existent preferred_backend_name fails closed.
        let missing_err = router
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: Some("qbit-unknown".into()),
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                download_path: None,
                use_download_path: None,
                stop_condition: None,
                sequential_download: None,
                first_last_piece_prio: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                dl_limit_bps: None,
                up_limit_bps: None,
                rename: None,
                add_to_top_of_queue: None,
                usenet_binding_id: None,
                instance_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(missing_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn transfer_router_disabled_backend_rejects_explicit_and_strict_trackers() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct CountingBackend {
            kind: TransferBackendKind,
            name: &'static str,
            add_calls: Arc<AtomicUsize>,
            list_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TransferBackend for CountingBackend {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![TransferInfo {
                    id: format!("id-{}", self.name),
                    info_hash: format!("hash-{}", self.name),
                    name: format!("item-{}", self.name),
                    backend: self.kind,
                    instance_id: self.name.to_string(),
                    state: TransferState::Seeding,
                    save_path: PathBuf::from("/tmp"),
                    is_private: true,
                    total_bytes: 100,
                    downloaded_bytes: 100,
                    progress: 1.0,
                    ..Default::default()
                }])
            }
            async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
                self.add_calls.fetch_add(1, Ordering::SeqCst);
                Ok(TransferInfo {
                    id: format!("added-id-{}", self.name),
                    info_hash: format!("added-{}", self.name),
                    name: format!("added-{}", self.name),
                    backend: self.kind,
                    instance_id: self.name.to_string(),
                    state: TransferState::Downloading,
                    save_path: PathBuf::from("/tmp"),
                    is_private: true,
                    total_bytes: 100,
                    ..Default::default()
                })
            }
            async fn control_transfer(
                &self,
                _info_hash: &str,
                _action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let ext_enabled = Arc::new(AtomicBool::new(false));
        let usenet_enabled = Arc::new(AtomicBool::new(true));

        let qbit_adds = Arc::new(AtomicUsize::new(0));
        let qbit_lists = Arc::new(AtomicUsize::new(0));
        let usenet_adds = Arc::new(AtomicUsize::new(0));
        let usenet_lists = Arc::new(AtomicUsize::new(0));

        let qbit_backend = Arc::new(CountingBackend {
            kind: TransferBackendKind::Qbittorrent,
            name: "qbit-main",
            add_calls: Arc::clone(&qbit_adds),
            list_calls: Arc::clone(&qbit_lists),
        });
        let usenet_backend = Arc::new(CountingBackend {
            kind: TransferBackendKind::Usenet,
            name: "usenet-main",
            add_calls: Arc::clone(&usenet_adds),
            list_calls: Arc::clone(&usenet_lists),
        });

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router.register_backend(qbit_backend.clone()).await;
        router.register_backend(usenet_backend.clone()).await;

        {
            let ext = Arc::clone(&ext_enabled);
            let usn = Arc::clone(&usenet_enabled);
            router.set_backend_enabled_predicate(Arc::new(move |kind| match kind {
                TransferBackendKind::Usenet => usn.load(Ordering::SeqCst),
                TransferBackendKind::MonarrSwarm => false,
                TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission => {
                    ext.load(Ordering::SeqCst)
                }
            }));
        }

        // 1. Disabled backends are skipped by list_transfers and registered_kinds.
        let listed = router.list_transfers().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].backend, TransferBackendKind::Usenet);
        assert_eq!(qbit_lists.load(Ordering::SeqCst), 0);
        assert_eq!(
            router.registered_kinds().await,
            vec![TransferBackendKind::Usenet]
        );

        let make_req = |tracker: Option<&str>,
                        pref: Option<TransferBackendKind>,
                        pref_name: Option<&str>,
                        source: TransferSource| AddTransferRequest {
            preferred_backend: pref,
            tracker_hint: tracker.map(str::to_string),
            preferred_backend_name: pref_name.map(str::to_string),
            ..AddTransferRequest::from_source(source)
        };

        // 2. BTN with BtExternal DISABLED -> MUST fail closed (ModuleDisabled(BtExternal)).
        let btn_err = router
            .add_transfer(make_req(
                Some("broadcasthe.net"),
                None,
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            btn_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal)
        ));

        // 3. Explicit preferred_backend and preferred_backend_name targeting disabled BtExternal -> reject.
        let explicit_qbit_err = router
            .add_transfer(make_req(
                None,
                Some(TransferBackendKind::Qbittorrent),
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:1111111111111111111111111111111111111111".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            explicit_qbit_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal)
        ));

        let named_qbit_err = router
            .add_transfer(make_req(
                None,
                None,
                Some("qbit-main"),
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:2222222222222222222222222222222222222222".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            named_qbit_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal)
        ));

        let mismatch = router
            .add_transfer(make_req(
                None,
                None,
                Some("qbit-main"),
                TransferSource::NzbBytes(b"<nzb/>".to_vec()),
            ))
            .await
            .unwrap_err();
        assert!(matches!(mismatch, MonarrError::Policy(_)));

        // 4. NZB while Usenet is disabled -> reject ModuleDisabled(Usenet).
        usenet_enabled.store(false, Ordering::SeqCst);
        let nzb_err = router
            .add_transfer(make_req(
                None,
                None,
                None,
                TransferSource::NzbBytes(b"<nzb/>".to_vec()),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            nzb_err,
            MonarrError::ModuleDisabled(ModuleId::Usenet)
        ));
        assert_eq!(usenet_adds.load(Ordering::SeqCst), 0);

        // 5. Unregister Qbittorrent while BtExternal is enabled -> BTN fails closed with Policy error.
        ext_enabled.store(true, Ordering::SeqCst);
        let removed = router
            .unregister_backend_kind(TransferBackendKind::Qbittorrent)
            .await;
        assert_eq!(removed, 1);
        let btn_unreg_err = router
            .add_transfer(make_req(
                Some("landof.tv"),
                None,
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:3333333333333333333333333333333333333333".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(btn_unreg_err, MonarrError::Policy(_)));

        // 6. Re-register Qbittorrent -> raw magnet on BTN is held fail-closed, while verified private metainfo dispatches!
        router.register_backend(qbit_backend.clone()).await;
        let btn_magnet_err = router
            .add_transfer(make_req(
                Some("broadcasthe.net"),
                None,
                None,
                TransferSource::Magnet(
                    "magnet:?xt=urn:btih:5555555555555555555555555555555555555555".into(),
                ),
            ))
            .await
            .unwrap_err();
        assert!(matches!(btn_magnet_err, MonarrError::Policy(_)));
        let (btn_raw, _) = build_valid_torrent(
            "https://broadcasthe.net/pass/announce",
            "Router.Dispatch.mkv",
            b"btn-router",
        );
        let btn_ok = router
            .add_transfer(make_req(
                Some("broadcasthe.net"),
                None,
                None,
                TransferSource::TorrentBytes(btn_raw),
            ))
            .await
            .unwrap();
        assert_eq!(btn_ok.backend, TransferBackendKind::Qbittorrent);
        assert_eq!(qbit_adds.load(Ordering::SeqCst), 1);
    }

    async fn read_raw_http_request(stream: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt as _;
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 512];
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(String::from_utf8_lossy(&buf).into_owned());
            }
        }
    }

    #[tokio::test]
    async fn sync_maindata_retries_transient_keepalive_reset_with_fresh_connection() {
        use tokio::io::AsyncWriteExt as _;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conn_count_srv = Arc::clone(&conn_count);

        let srv = tokio::spawn(async move {
            // Connection 1: serves rid=0 with keep-alive, then abruptly drops the socket when rid=1
            // arrives on that reused pooled connection (simulating qBittorrent closing idle/stale socket).
            let (mut sock1, _) = listener.accept().await.unwrap();
            conn_count_srv.fetch_add(1, AtomicOrdering::SeqCst);
            let req1 = read_raw_http_request(&mut sock1).await.unwrap();
            assert!(
                req1.contains("GET /api/v2/sync/maindata?rid=0 "),
                "req1={req1}"
            );
            let body1 = serde_json::json!({
                "rid": 1,
                "full_update": true,
                "torrents": {
                    "deadbeef01": {
                        "name": "Transient.Show.S01E01",
                        "state": "downloading",
                        "progress": 0.5,
                        "save_path": "/downloads/tv"
                    }
                }
            })
            .to_string();
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                body1.len(),
                body1
            );
            sock1.write_all(resp1.as_bytes()).await.unwrap();
            sock1.flush().await.unwrap();

            // Wait for hyper to reuse pooled connection #1 for rid=1, then drop without responding.
            let stale_req = read_raw_http_request(&mut sock1).await.unwrap();
            assert!(
                stale_req.contains("GET /api/v2/sync/maindata?rid=1 "),
                "stale_req={stale_req}"
            );
            drop(sock1);

            // Connection 2: retry must open a fresh TCP connection with `Connection: close`.
            let (mut sock2, _) = listener.accept().await.unwrap();
            conn_count_srv.fetch_add(1, AtomicOrdering::SeqCst);
            let retry_req = read_raw_http_request(&mut sock2).await.unwrap();
            assert!(
                retry_req.contains("GET /api/v2/sync/maindata?rid=1 "),
                "retry_req={retry_req}"
            );
            assert!(
                retry_req.to_ascii_lowercase().contains("connection: close"),
                "retry must request Connection: close, got:\n{retry_req}"
            );
            let body2 = serde_json::json!({
                "rid": 2,
                "full_update": false,
                "torrents": {
                    "deadbeef01": {
                        "state": "uploading",
                        "progress": 1.0,
                        "content_path": "/downloads/tv/Transient.Show.S01E01.mkv"
                    }
                }
            })
            .to_string();
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body2.len(),
                body2
            );
            sock2.write_all(resp2.as_bytes()).await.unwrap();
            sock2.flush().await.unwrap();
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("sync-retry".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let d0 = qb.sync_maindata().await.unwrap();
        assert!(d0.is_empty());

        let d1 = qb.sync_maindata().await.unwrap();
        assert_eq!(d1.len(), 1);
        assert_eq!(d1[0].info_hash, "deadbeef01");
        assert_eq!(
            d1[0].save_path,
            PathBuf::from("/downloads/tv/Transient.Show.S01E01.mkv")
        );
        assert_eq!(qb.sync_state.read().await.rid, 2);
        assert_eq!(conn_count.load(AtomicOrdering::SeqCst), 2);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn sync_maindata_retries_transient_error_then_reauths_on_403_and_timeouts() {
        use tokio::io::AsyncWriteExt as _;

        // Part A: transient drop -> fresh retry gets 403 -> login sets SID -> fresh retry succeeds.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            // 1. Initial login succeeds and sets SID cookie.
            let (mut sock_login1, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_login1).await.unwrap();
            assert!(req.starts_with("POST /api/v2/auth/login "), "req={req}");
            sock_login1
                .write_all(
                    b"HTTP/1.1 200 OK\r\nSet-Cookie: SID=sess1; Path=/\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.",
                )
                .await
                .unwrap();
            drop(sock_login1);

            // 2. First sync_maindata attempt drops socket abruptly.
            let (mut sock_drop, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_drop).await.unwrap();
            assert!(
                req.contains("GET /api/v2/sync/maindata?rid=0 "),
                "req={req}"
            );
            drop(sock_drop);

            // 3. Fresh retry hits 403 Forbidden (e.g. qBittorrent restarted and lost SID).
            let (mut sock_403, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_403).await.unwrap();
            assert!(req.to_ascii_lowercase().contains("connection: close"));
            sock_403
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden",
                )
                .await
                .unwrap();
            drop(sock_403);

            // 4. Re-login issues new SID cookie.
            let (mut sock_login2, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_login2).await.unwrap();
            assert!(req.starts_with("POST /api/v2/auth/login "), "req={req}");
            sock_login2
                .write_all(
                    b"HTTP/1.1 200 OK\r\nSet-Cookie: SID=sess2; Path=/\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk.",
                )
                .await
                .unwrap();
            drop(sock_login2);

            // 5. Final retry on fresh client carries new SID=sess2 cookie and succeeds.
            let (mut sock_ok, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_ok).await.unwrap();
            assert!(
                req.contains("SID=sess2"),
                "fresh client must share cookie jar after re-login, got:\n{req}"
            );
            let body = r#"{"rid":7,"full_update":true,"torrents":{}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock_ok.write_all(resp.as_bytes()).await.unwrap();
            drop(sock_ok);

            // Part B: timeout on first attempt retries cleanly on fresh connection.
            let (mut sock_slow, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let _ = read_raw_http_request(&mut sock_slow).await;
                tokio::time::sleep(Duration::from_millis(220)).await;
                drop(sock_slow);
            });

            let (mut sock_fast, _) = listener.accept().await.unwrap();
            let req = read_raw_http_request(&mut sock_fast).await.unwrap();
            assert!(req.to_ascii_lowercase().contains("connection: close"));
            sock_fast
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("sync-reauth".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("secret"),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let d0 = qb.sync_maindata().await.unwrap();
        assert!(d0.is_empty());
        assert_eq!(qb.sync_state.read().await.rid, 7);

        let body = qb
            .get_json_or_text_with_retry_timeout(
                "/api/v2/sync/maindata?rid=7",
                Duration::from_millis(80),
            )
            .await
            .unwrap();
        assert_eq!(body, "{}");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn transfer_router_global_limits_invokes_failing_default_backend_once() {
        #[derive(Clone)]
        enum Mode {
            Ok(GlobalSpeedLimits),
            TransferErr(&'static str),
            PolicyErr(&'static str),
        }

        struct LimitsMockBackend {
            kind: TransferBackendKind,
            name: &'static str,
            get_calls: Arc<AtomicUsize>,
            set_calls: Arc<AtomicUsize>,
            get_mode: Arc<StdRwLock<Mode>>,
            set_mode: Arc<StdRwLock<Mode>>,
        }

        impl LimitsMockBackend {
            fn new(
                kind: TransferBackendKind,
                name: &'static str,
                get_mode: Mode,
                set_mode: Mode,
            ) -> Self {
                Self {
                    kind,
                    name,
                    get_calls: Arc::new(AtomicUsize::new(0)),
                    set_calls: Arc::new(AtomicUsize::new(0)),
                    get_mode: Arc::new(StdRwLock::new(get_mode)),
                    set_mode: Arc::new(StdRwLock::new(set_mode)),
                }
            }

            fn eval_mode(&self, mode: &StdRwLock<Mode>) -> Result<GlobalSpeedLimits> {
                match &*mode.read().unwrap() {
                    Mode::Ok(l) => Ok(l.clone()),
                    Mode::TransferErr(msg) => Err(MonarrError::Transfer {
                        backend: self.name.into(),
                        message: (*msg).into(),
                    }),
                    Mode::PolicyErr(msg) => Err(MonarrError::Policy((*msg).into())),
                }
            }
        }

        #[async_trait]
        impl TransferBackend for LimitsMockBackend {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
            async fn get_global_limits(&self) -> Result<GlobalSpeedLimits> {
                self.get_calls.fetch_add(1, AtomicOrdering::SeqCst);
                self.eval_mode(&self.get_mode)
            }
            async fn set_global_limits(
                &self,
                _dl_bps: Option<u64>,
                _ul_bps: Option<u64>,
                _toggle_alt: Option<bool>,
            ) -> Result<GlobalSpeedLimits> {
                self.set_calls.fetch_add(1, AtomicOrdering::SeqCst);
                self.eval_mode(&self.set_mode)
            }
        }

        let fallback_limits = GlobalSpeedLimits {
            instance_id: "transmission".into(),
            download_limit_bps: 420_000,
            upload_limit_bps: 210_000,
            alt_speed_enabled: true,
            current_dl_rate_bps: 0,
            current_ul_rate_bps: 0,
        };
        let qbit1 = Arc::new(LimitsMockBackend::new(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            Mode::TransferErr("qbit1 down"),
            Mode::TransferErr("qbit1 set down"),
        ));
        let qbit2 = Arc::new(LimitsMockBackend::new(
            TransferBackendKind::Qbittorrent,
            "qbit-2",
            Mode::Ok(GlobalSpeedLimits::default()),
            Mode::Ok(GlobalSpeedLimits::default()),
        ));
        let fallback = Arc::new(LimitsMockBackend::new(
            TransferBackendKind::Transmission,
            "transmission",
            Mode::Ok(fallback_limits.clone()),
            Mode::Ok(fallback_limits.clone()),
        ));

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router.register_backend(qbit1.clone()).await;
        router.register_backend(qbit2.clone()).await;
        router.register_backend(fallback.clone()).await;

        // 1. CLI-26: All default_kind instances are tried first; qbit-2 succeeds before Transmission fallback.
        let got = router.get_global_limits().await.unwrap();
        assert_eq!(got.download_limit_bps, 0);
        assert_eq!(qbit1.get_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(qbit2.get_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(fallback.get_calls.load(AtomicOrdering::SeqCst), 0);

        let set = router
            .set_global_limits(Some(100), Some(200), Some(true))
            .await
            .unwrap();
        assert_eq!(set.upload_limit_bps, 0);
        assert_eq!(qbit1.set_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(qbit2.set_calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(fallback.set_calls.load(AtomicOrdering::SeqCst), 0);

        // 2. When all backends fail, each unique candidate (both default instances + fallback) is invoked once.
        *qbit2.get_mode.write().unwrap() = Mode::TransferErr("qbit2 down");
        *qbit2.set_mode.write().unwrap() = Mode::TransferErr("qbit2 set down");
        *fallback.get_mode.write().unwrap() = Mode::TransferErr("fallback down");
        *fallback.set_mode.write().unwrap() = Mode::TransferErr("fallback set down");
        assert!(matches!(
            router.get_global_limits().await,
            Err(MonarrError::Transfer { .. })
        ));
        assert_eq!(qbit1.get_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(qbit2.get_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(fallback.get_calls.load(AtomicOrdering::SeqCst), 1);

        assert!(matches!(
            router.set_global_limits(None, None, None).await,
            Err(MonarrError::Transfer { .. })
        ));
        assert_eq!(qbit1.set_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(qbit2.set_calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(fallback.set_calls.load(AtomicOrdering::SeqCst), 1);

        // 3. Policy error from default backend short-circuits set_global_limits immediately without fallback.
        *qbit1.set_mode.write().unwrap() = Mode::PolicyErr("read_only");
        let policy_err = router
            .set_global_limits(Some(500), None, None)
            .await
            .unwrap_err();
        assert!(matches!(policy_err, MonarrError::Policy(_)));
        assert_eq!(qbit1.set_calls.load(AtomicOrdering::SeqCst), 3);
        assert_eq!(fallback.set_calls.load(AtomicOrdering::SeqCst), 1);
    }

    #[test]
    fn transfer_router_detects_strict_whitelist_magnet_tr_params() {
        let req_btn = AddTransferRequest {
            source: TransferSource::Magnet(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Flandof.tv.%2Fpasskey%2Fannounce"
                    .to_string(),
            ),
            save_path: None,
            category: None,
            tags: vec![],
            paused: false,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            download_path: None,
            use_download_path: None,
            stop_condition: None,
            sequential_download: None,
            first_last_piece_prio: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            rename: None,
            add_to_top_of_queue: None,
            usenet_binding_id: None,
            instance_id: None,
        };
        assert_eq!(
            TransferRouter::is_strict_whitelist_request(&req_btn).as_deref(),
            Some("landof.tv")
        );

        let req_pub = AddTransferRequest {
            source: TransferSource::Magnet(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce"
                    .to_string(),
            ),
            ..req_btn
        };
        assert_eq!(TransferRouter::is_strict_whitelist_request(&req_pub), None);
    }

    #[tokio::test]
    async fn validate_btn_external_client_fails_closed_on_unknown_and_probe_error() {
        for (client, ver) in [
            ("qBittorrent", ""),
            ("qBittorrent", "unknown"),
            ("Transmission", ""),
            ("Transmission", "unknown"),
        ] {
            let err = validate_btn_external_client(client, ver).unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {client} '{ver}', got {err:?}"
            );
            assert!(err.to_string().contains(client));
        }

        // 1. qBittorrent fails closed on probe error, empty/unknown version, and unwhitelisted
        // version, then succeeds on whitelisted version and caches for 5m without re-probing.
        let qbit_mode = Arc::new(std::sync::Mutex::new("error".to_string()));
        let qbit_ver_calls = Arc::new(AtomicUsize::new(0));
        let qbit_add_calls = Arc::new(AtomicUsize::new(0));
        let qbit_mode_srv = Arc::clone(&qbit_mode);
        let qbit_ver_srv = Arc::clone(&qbit_ver_calls);
        let qbit_add_srv = Arc::clone(&qbit_add_calls);

        let qbit_app = Router::new()
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route(
                "/api/v2/app/preferences",
                get(|| async { r#"{"anonymous_mode":false}"# }),
            )
            .route(
                "/api/v2/app/version",
                get(move || {
                    let mode = qbit_mode_srv.lock().unwrap().clone();
                    let calls = Arc::clone(&qbit_ver_srv);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        match mode.as_str() {
                            "error" => (StatusCode::INTERNAL_SERVER_ERROR, "probe failed"),
                            "empty" => (StatusCode::OK, ""),
                            "bad_ver" => (StatusCode::OK, "v4.5.0"),
                            _ => (StatusCode::OK, "v5.0.0"),
                        }
                    }
                }),
            )
            .route(
                "/api/v2/torrents/add",
                post(move || {
                    let calls = Arc::clone(&qbit_add_srv);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            );
        let qbit_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let qbit_addr = qbit_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(qbit_listener, qbit_app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("qb-btn".into()),
            url: format!("http://{qbit_addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 2,
            ..Default::default()
        })
        .unwrap();

        let (btn_raw_1, _) = build_valid_torrent(
            "https://landof.tv/passkey/announce",
            "Show.S01E01.1080p.mkv",
            b"btn payload 1",
        );
        let (btn_raw_2, _) = build_valid_torrent(
            "https://landof.tv/passkey/announce",
            "Show.S01E02.1080p.mkv",
            b"btn payload 2",
        );
        let make_btn_req = |raw: Vec<u8>| AddTransferRequest {
            source: TransferSource::TorrentBytes(raw),
            save_path: None,
            category: None,
            tags: vec![],
            paused: true,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: None,
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            download_path: None,
            use_download_path: None,
            stop_condition: None,
            sequential_download: None,
            first_last_piece_prio: None,
            inactive_seeding_time_limit_mins: None,
            share_limit_action: None,
            dl_limit_bps: None,
            up_limit_bps: None,
            rename: None,
            add_to_top_of_queue: None,
            usenet_binding_id: None,
            instance_id: None,
        };

        for mode in ["error", "empty", "bad_ver"] {
            *qbit_mode.lock().unwrap() = mode.to_string();
            let err = qb
                .add_transfer(make_btn_req(btn_raw_1.clone()))
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "qBit mode '{mode}' must fail closed with Policy error, got {err:?}"
            );
        }
        assert_eq!(qbit_add_calls.load(Ordering::SeqCst), 0);

        *qbit_mode.lock().unwrap() = "good".to_string();
        let before_good_probes = qbit_ver_calls.load(Ordering::SeqCst);
        qb.add_transfer(make_btn_req(btn_raw_1.clone()))
            .await
            .unwrap();
        assert_eq!(
            qbit_ver_calls.load(Ordering::SeqCst),
            before_good_probes + 1
        );
        // Second strict-whitelist add within 5m hits the verified cache (no extra probe).
        qb.add_transfer(make_btn_req(btn_raw_2.clone()))
            .await
            .unwrap();
        assert_eq!(
            qbit_ver_calls.load(Ordering::SeqCst),
            before_good_probes + 1
        );
        assert_eq!(qbit_add_calls.load(Ordering::SeqCst), 2);

        // 2. Transmission fails closed on probe error, unknown/empty version, and unwhitelisted
        // version, then succeeds on whitelisted version and caches for 5m without re-probing.
        let tr_mode = Arc::new(std::sync::Mutex::new("error".to_string()));
        let tr_session_calls = Arc::new(AtomicUsize::new(0));
        let tr_add_calls = Arc::new(AtomicUsize::new(0));
        let tr_mode_srv = Arc::clone(&tr_mode);
        let tr_sess_srv = Arc::clone(&tr_session_calls);
        let tr_add_srv = Arc::clone(&tr_add_calls);

        let tr_app = Router::new().route(
            "/transmission/rpc",
            post(move |Json(body): Json<serde_json::Value>| {
                let mode = tr_mode_srv.lock().unwrap().clone();
                let sess_calls = Arc::clone(&tr_sess_srv);
                let add_calls = Arc::clone(&tr_add_srv);
                async move {
                    let method = body["method"].as_str().unwrap_or("");
                    if method == "session-get" {
                        sess_calls.fetch_add(1, Ordering::SeqCst);
                        return match mode.as_str() {
                            "error" => (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(serde_json::json!({"result": "error"})),
                            ),
                            "unknown" => (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "result": "success",
                                    "arguments": { "version": "unknown" }
                                })),
                            ),
                            "missing" => (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "result": "success",
                                    "arguments": {}
                                })),
                            ),
                            "bad_ver" => (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "result": "success",
                                    "arguments": { "version": "4.1.9 (deadbeef)" }
                                })),
                            ),
                            _ => (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "result": "success",
                                    "arguments": { "version": "4.0.6 (38c164933e)", "rpc-version": 17 }
                                })),
                            ),
                        };
                    }
                    if method == "torrent-add" {
                        add_calls.fetch_add(1, Ordering::SeqCst);
                        return (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "result": "success",
                                "arguments": {
                                    "torrent-added": {
                                        "hashString": "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                                        "name": "Show.S01E01"
                                    }
                                }
                            })),
                        );
                    }
                    (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({"result": "unknown method"})),
                    )
                }
            }),
        );
        let tr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tr_addr = tr_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(tr_listener, tr_app).await;
        });

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{tr_addr}/transmission/rpc"),
            username: None,
            password: None,
            read_only: false,
            path_mappings: Vec::new(),
        })
        .unwrap();

        for mode in ["error", "unknown", "missing", "bad_ver"] {
            *tr_mode.lock().unwrap() = mode.to_string();
            let err = tr
                .add_transfer(make_btn_req(btn_raw_1.clone()))
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "Transmission mode '{mode}' must fail closed with Policy error, got {err:?}"
            );
        }
        assert_eq!(tr_add_calls.load(Ordering::SeqCst), 0);

        *tr_mode.lock().unwrap() = "good".to_string();
        let before_tr_probes = tr_session_calls.load(Ordering::SeqCst);
        tr.add_transfer(make_btn_req(btn_raw_1)).await.unwrap();
        assert_eq!(
            tr_session_calls.load(Ordering::SeqCst),
            before_tr_probes + 1
        );
        // Second strict-whitelist add within 5m hits verified cache (no extra session-get).
        tr.add_transfer(make_btn_req(btn_raw_2)).await.unwrap();
        assert_eq!(
            tr_session_calls.load(Ordering::SeqCst),
            before_tr_probes + 1
        );
        assert_eq!(tr_add_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn tracker_route_requires_domain_boundary() {
        let mut routes = BTreeMap::new();
        routes.insert("landof.tv".to_string(), TransferBackendKind::Qbittorrent);
        routes.insert(
            "passthepopcorn.me".to_string(),
            TransferBackendKind::Transmission,
        );
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Usenet,
            tracker_routes: routes,
            ..Default::default()
        });

        let make_req = |hint: Option<&str>, magnet: &str| AddTransferRequest {
            tracker_hint: hint.map(str::to_string),
            ..AddTransferRequest::from_source(TransferSource::Magnet(magnet.to_string()))
        };

        let bare_magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";

        // Substring spoofs must NOT match routes or strict-whitelist policy.
        for spoof in [
            "evil-landof.tv",
            "landof.tv.attacker.com",
            "https://evil.com/announce?q=landof.tv",
            "landof.tv@evil.com",
            "fake-passthepopcorn.me",
        ] {
            let req = make_req(Some(spoof), bare_magnet);
            assert_eq!(
                router.select_backend_kind(&req),
                TransferBackendKind::Usenet,
                "spoof '{spoof}' must not match tracker_routes"
            );
            assert_eq!(
                TransferRouter::is_strict_whitelist_request(&req),
                None,
                "spoof '{spoof}' must not match strict-whitelist"
            );
        }

        // Exact and subdomain hosts match cleanly, including URLs and ports.
        assert_eq!(
            router.select_backend_kind(&make_req(Some("tracker.landof.tv.:8443"), bare_magnet)),
            TransferBackendKind::Qbittorrent
        );
        assert_eq!(
            router.select_backend_kind(&make_req(
                Some("https://please.passthepopcorn.me/announce"),
                bare_magnet
            )),
            TransferBackendKind::Transmission
        );

        let spoof_magnet = make_req(
            None,
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Fevil-landof.tv%2Fannounce",
        );
        assert_eq!(
            TransferRouter::is_strict_whitelist_request(&spoof_magnet),
            None
        );
        assert_eq!(
            router.select_backend_kind(&spoof_magnet),
            TransferBackendKind::Usenet
        );
    }

    #[tokio::test]
    async fn qbit_4x_and_5x_capability_negotiation_eliminates_404_on_pause_resume_and_add() {
        use std::sync::Mutex;

        async fn run_case(app_ver: &'static str, api_ver: &'static str, expect_stop_start: bool) {
            let paths_hit = Arc::new(Mutex::new(Vec::<String>::new()));
            let add_body = Arc::new(Mutex::new(String::new()));
            let not_found_hits = Arc::new(AtomicUsize::new(0));

            let mk_ok = |label: &'static str, log: Arc<Mutex<Vec<String>>>| {
                move || {
                    let log = Arc::clone(&log);
                    async move {
                        log.lock().unwrap().push(label.to_string());
                        "Ok."
                    }
                }
            };
            let mk_404 =
                |label: &'static str, log: Arc<Mutex<Vec<String>>>, nf: Arc<AtomicUsize>| {
                    move || {
                        let log = Arc::clone(&log);
                        let nf = Arc::clone(&nf);
                        async move {
                            log.lock().unwrap().push(format!("404:{label}"));
                            nf.fetch_add(1, Ordering::SeqCst);
                            (StatusCode::NOT_FOUND, "Not Found")
                        }
                    }
                };

            let app = Router::new()
                .route("/api/v2/app/version", get(move || async move { app_ver }))
                .route(
                    "/api/v2/app/webapiVersion",
                    get(move || async move { api_ver }),
                )
                .route(
                    "/api/v2/app/buildInfo",
                    get(|| async { Json(serde_json::json!({ "libtorrent": "2.0.10.0" })) }),
                )
                .route(
                    "/api/v2/torrents/add",
                    post({
                        let body_cap = Arc::clone(&add_body);
                        move |body: axum::body::Bytes| {
                            let body_cap = Arc::clone(&body_cap);
                            async move {
                                *body_cap.lock().unwrap() =
                                    String::from_utf8_lossy(&body).into_owned();
                                "Ok."
                            }
                        }
                    }),
                )
                .route(
                    "/api/v2/torrents/pause",
                    if expect_stop_start {
                        post(mk_404(
                            "pause",
                            Arc::clone(&paths_hit),
                            Arc::clone(&not_found_hits),
                        ))
                    } else {
                        post(mk_ok("pause", Arc::clone(&paths_hit)))
                    },
                )
                .route(
                    "/api/v2/torrents/resume",
                    if expect_stop_start {
                        post(mk_404(
                            "resume",
                            Arc::clone(&paths_hit),
                            Arc::clone(&not_found_hits),
                        ))
                    } else {
                        post(mk_ok("resume", Arc::clone(&paths_hit)))
                    },
                )
                .route(
                    "/api/v2/torrents/stop",
                    if expect_stop_start {
                        post(mk_ok("stop", Arc::clone(&paths_hit)))
                    } else {
                        post(mk_404(
                            "stop",
                            Arc::clone(&paths_hit),
                            Arc::clone(&not_found_hits),
                        ))
                    },
                )
                .route(
                    "/api/v2/torrents/start",
                    if expect_stop_start {
                        post(mk_ok("start", Arc::clone(&paths_hit)))
                    } else {
                        post(mk_404(
                            "start",
                            Arc::clone(&paths_hit),
                            Arc::clone(&not_found_hits),
                        ))
                    },
                );

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let qb = QbittorrentBackend::new(QbittorrentConfig {
                id: Some(if expect_stop_start { "qbit5" } else { "qbit4" }.into()),
                url: format!("http://{addr}"),
                username: String::new(),
                password: SecretString::new(""),
                ..Default::default()
            })
            .unwrap();

            let caps = qb.ensure_capabilities().await.unwrap();
            assert_eq!(caps.supports_stop_start, expect_stop_start);
            assert!(caps.btn_whitelisted);

            qb.add_transfer(AddTransferRequest {
                paused: true,
                share_limit_action: Some("Stop".into()),
                ..AddTransferRequest::from_source(TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ))
            })
            .await
            .unwrap();

            let captured_add = add_body.lock().unwrap().clone();
            if expect_stop_start {
                assert!(captured_add.contains("name=\"stopped\""));
                assert!(captured_add.contains("name=\"shareLimitAction\""));
            } else {
                assert!(captured_add.contains("name=\"paused\""));
                assert!(!captured_add.contains("name=\"shareLimitAction\""));
            }

            qb.control_transfer(
                "0123456789abcdef0123456789abcdef01234567",
                TransferAction::Pause,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();
            qb.control_transfer(
                "0123456789abcdef0123456789abcdef01234567",
                TransferAction::Resume,
                DeletePolicy::TorrentOnly,
            )
            .await
            .unwrap();

            assert_eq!(
                not_found_hits.load(Ordering::SeqCst),
                0,
                "zero 404s allowed for {app_ver} ({api_ver}); hits={:?}",
                paths_hit.lock().unwrap()
            );
            let expected = if expect_stop_start {
                vec!["stop".to_string(), "start".to_string()]
            } else {
                vec!["pause".to_string(), "resume".to_string()]
            };
            assert_eq!(*paths_hit.lock().unwrap(), expected);
        }

        run_case("v4.6.7", "2.9.3", false).await;
        run_case("v5.0.5", "2.11.2", true).await;
        run_case("v5.1.4", "2.11.4", true).await;
        run_case("v5.3.1", "2.16.2", true).await;
    }

    #[tokio::test]
    async fn qbit_sync_maindata_preserves_private_categories_tags_and_update_config_resets_rid() {
        use axum::extract::Query;
        use std::sync::Mutex;

        let seen_rids = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen_rids);
        let app = Router::new().route(
            "/api/v2/sync/maindata",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let seen_srv = Arc::clone(&seen_srv);
                async move {
                    let rid = q.get("rid").cloned().unwrap_or_default();
                    seen_srv.lock().unwrap().push(rid.clone());
                    if rid == "0" {
                        Json(serde_json::json!({
                            "rid": 1,
                            "full_update": true,
                            "torrents": {
                                "abcd000000000000000000000000000000000001": {
                                    "name": "Private.Movie.2025",
                                    "state": "downloading",
                                    "progress": 0.4,
                                    "private": true,
                                    "category": "movies",
                                    "tags": "ptp",
                                    "save_path": "/downloads/movies",
                                    "size": 1000
                                }
                            },
                            "categories": {
                                "movies": { "name": "movies", "savePath": "/downloads/movies" }
                            },
                            "tags": ["ptp", "hd"],
                            "server_state": {
                                "free_space_on_disk": 500_000_000_000u64,
                                "connection_status": "connected",
                                "use_alt_speed_limits": false
                            }
                        }))
                    } else {
                        Json(serde_json::json!({
                            "rid": 2,
                            "torrents": {
                                "abcd000000000000000000000000000000000001": {
                                    "state": "uploading",
                                    "progress": 1.0,
                                    "upspeed": 50_000
                                }
                            },
                            "tags": ["seeded"],
                            "tags_removed": ["hd"],
                            "server_state": {
                                "free_space_on_disk": 499_000_000_000u64,
                                "use_alt_speed_limits": true
                            }
                        }))
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("seedbox-1".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            ..Default::default()
        })
        .unwrap();

        let first = qb.sync_maindata_detailed().await.unwrap();
        assert!(first.full_update);
        assert_eq!(first.updated.len(), 1);
        assert!(first.updated[0].is_private);
        assert_eq!(first.updated[0].instance_id, "seedbox-1");

        let second = qb.sync_maindata_detailed().await.unwrap();
        assert!(!second.full_update);
        assert_eq!(second.completions.len(), 1);
        assert!(
            second.updated[0].is_private,
            "incremental rid patch must preserve private=true"
        );
        assert_eq!(second.server_state.free_space_on_disk, 499_000_000_000);
        assert!(second.server_state.use_alt_speed_limits);
        let tags = qb.list_tags_impl().await.unwrap();
        assert_eq!(tags, vec!["ptp".to_string(), "seeded".to_string()]);
        let cats = qb.list_categories_impl().await.unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].name, "movies");

        // Updating credentials/URL must reset rid back to 0 for a clean resync.
        qb.update_config(QbittorrentConfig {
            id: Some("seedbox-1".into()),
            url: format!("http://{addr}/"),
            username: String::new(),
            password: SecretString::new(""),
            ..Default::default()
        });
        let third = qb.sync_maindata_detailed().await.unwrap();
        assert!(third.full_update);
        assert_eq!(
            seen_rids.lock().unwrap().as_slice(),
            &["0".to_string(), "1".to_string(), "0".to_string()]
        );
    }

    #[tokio::test]
    async fn qbit_preferences_allowlist_blocks_rce_and_logs_redact_passkeys() {
        let set_hits = Arc::new(AtomicUsize::new(0));
        let set_hits_srv = Arc::clone(&set_hits);
        let app = Router::new()
            .route(
                "/api/v2/app/preferences",
                get(|| async {
                    Json(serde_json::json!({
                        "listen_port": 51413,
                        "dht": false,
                        "current_network_interface": "wg0",
                        "slow_torrent_dl_rate_threshold": 2,
                        "slow_torrent_ul_rate_threshold": 1,
                        "slow_torrent_inactive_timer": 180,
                        "save_resume_data_interval": 15,
                        "recheck_completed_torrents": true,
                        "enable_upload_suggestions": false,
                        "ssrf_mitigation": true,
                        "validate_https_tracker_certificate": true,
                        "max_ratio_act": 0,
                        "web_ui_password": "should-never-surface"
                    }))
                }),
            )
            .route(
                "/api/v2/app/setPreferences",
                post(move || {
                    let set_hits_srv = Arc::clone(&set_hits_srv);
                    async move {
                        set_hits_srv.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/log/main",
                get(|| async {
                    Json(serde_json::json!([{
                        "id": 1,
                        "message": "Announce failed: https://landof.tv/announce?passkey=deadbeef1234567890abcdef",
                        "timestamp": 1700000000,
                        "type": 4
                    }]))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            ..Default::default()
        })
        .unwrap();

        // Forbidden RCE / auth keys MUST be rejected with ZERO HTTP calls.
        for bad in [
            serde_json::json!({ "autorun_program": "/bin/sh -c id" }),
            serde_json::json!({ "web_ui_password": "hacked" }),
            serde_json::json!({ "save_path": "/downloads/../../etc" }),
            serde_json::json!({ "ssrf_mitigation": false }),
            serde_json::json!({ "validate_https_tracker_certificate": false }),
            serde_json::json!({ "max_ratio_act": 1 }),
        ] {
            let err = qb.patch_safe_preferences(&bad).await.unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
        }
        assert_eq!(set_hits.load(Ordering::SeqCst), 0);

        // Allowlisted patch succeeds.
        let prefs = qb
            .patch_safe_preferences(&serde_json::json!({
                "listen_port": 51413,
                "dht": false,
                "slow_torrent_dl_rate_threshold": 2,
                "slow_torrent_ul_rate_threshold": 1,
                "slow_torrent_inactive_timer": 180,
                "save_resume_data_interval": 15,
                "recheck_completed_torrents": true,
                "enable_upload_suggestions": false,
                "ssrf_mitigation": true,
                "validate_https_tracker_certificate": true,
                "max_ratio_act": 0,
            }))
            .await
            .unwrap();
        assert_eq!(prefs.listen_port, Some(51413));
        assert_eq!(prefs.slow_torrent_dl_rate_threshold, Some(2));
        assert_eq!(prefs.slow_torrent_ul_rate_threshold, Some(1));
        assert_eq!(prefs.slow_torrent_inactive_timer, Some(180));
        assert_eq!(prefs.save_resume_data_interval, Some(15));
        assert_eq!(prefs.recheck_completed_torrents, Some(true));
        assert_eq!(prefs.enable_upload_suggestions, Some(false));
        assert_eq!(set_hits.load(Ordering::SeqCst), 1);

        // This server replies Ok. to every POST but keeps DHT off. Neither
        // an ignored edit nor an absent field is a verified success.
        for ignored in [
            serde_json::json!({ "dht": true }),
            serde_json::json!({ "hashing_threads": 8 }),
        ] {
            let err = qb.patch_safe_preferences(&ignored).await.unwrap_err();
            assert!(err.to_string().contains("differs after submission"));
        }
        assert_eq!(set_hits.load(Ordering::SeqCst), 3);

        // Log messages MUST redact passkeys before returning.
        let logs = qb.logs_main(-1, true, true, true, true).await.unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].kind, "warning");
        assert!(!logs[0].message.contains("deadbeef1234567890abcdef"));
    }

    #[tokio::test]
    async fn qbit_verify_paths_probes_hardlink_same_fs_and_flags_missing_dir() {
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let media_dir = dir.path().join("media");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&media_dir).unwrap();

        let app = Router::new()
            .route(
                "/api/v2/app/defaultSavePath",
                get(|| async { "/remote/dl" }),
            )
            .route(
                "/api/v2/torrents/categories",
                get(|| async {
                    Json(serde_json::json!({
                        "tv": { "name": "tv", "savePath": "/remote/dl" }
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("local-qbit".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            path_mappings: vec![monarr_core::RemotePathMapping {
                remote_prefix: "/remote/dl".into(),
                local_prefix: dl_dir.to_string_lossy().into_owned(),
            }],
            ..Default::default()
        })
        .unwrap();

        let report = qb
            .verify_paths(std::slice::from_ref(&media_dir))
            .await
            .unwrap();
        assert!(report.all_ok, "expected all_ok, got {report:?}");
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].hardlink_ok, Some(true));
        assert_eq!(report.items[0].same_device_as_media, Some(true));
        // Ensure RAII guards cleaned up all temporary probe files.
        assert_eq!(std::fs::read_dir(&dl_dir).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&media_dir).unwrap().count(), 0);

        // Unmapped non-existent directory fails cleanly with actionable error.
        qb.update_config(QbittorrentConfig {
            id: Some("local-qbit".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            path_mappings: vec![monarr_core::RemotePathMapping {
                remote_prefix: "/remote/dl".into(),
                local_prefix: dir
                    .path()
                    .join("does-not-exist")
                    .to_string_lossy()
                    .into_owned(),
            }],
            ..Default::default()
        });
        let bad_report = qb.verify_paths(&[media_dir]).await.unwrap();
        assert!(!bad_report.all_ok);
        assert!(!bad_report.items[0].exists);
        assert!(bad_report.items[0].error.is_some());
    }

    #[tokio::test]
    async fn qbit_batch_control_collapses_multi_hash_into_single_http_call() {
        use std::sync::Mutex;

        let tag_calls = Arc::new(AtomicUsize::new(0));
        let seen_hashes = Arc::new(Mutex::new(String::new()));
        let tag_calls_srv = Arc::clone(&tag_calls);
        let seen_srv = Arc::clone(&seen_hashes);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([
                        { "hash": "aaaa000000000000000000000000000000000001", "name": "One", "state": "uploading" },
                        { "hash": "aaaa000000000000000000000000000000000002", "name": "Two", "state": "uploading" }
                    ]))
                }),
            )
            .route(
                "/api/v2/torrents/addTags",
                post(
                    move |axum::extract::Form(form): axum::extract::Form<
                        HashMap<String, String>,
                    >| {
                        let c = Arc::clone(&tag_calls_srv);
                        let s = Arc::clone(&seen_srv);
                        async move {
                            c.fetch_add(1, Ordering::SeqCst);
                            *s.lock().unwrap() = form.get("hashes").cloned().unwrap_or_default();
                            "Ok."
                        }
                    },
                ),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("batch-qbit".into()),
                url: format!("http://{addr}"),
                username: String::new(),
                password: SecretString::new(""),
                ..Default::default()
            })
            .unwrap(),
        );
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_qbit_backend(qb).await;

        router
            .batch_control(
                &[
                    "aaaa000000000000000000000000000000000001".into(),
                    "aaaa000000000000000000000000000000000002".into(),
                ],
                &QbitBatchTransferAction::AddTags {
                    tags: vec!["monarr-batch".into()],
                },
            )
            .await
            .unwrap();

        let err = router
            .batch_control(
                &["aaaa000000000000000000000000000000000001".into()],
                &QbitBatchTransferAction::Remove {
                    delete_policy: DeletePolicy::ForceDelete,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "{err}");

        assert_eq!(tag_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *seen_hashes.lock().unwrap(),
            "aaaa000000000000000000000000000000000001|aaaa000000000000000000000000000000000002"
        );
    }

    #[tokio::test]
    async fn router_hot_reloads_qbit_instances_and_resolves_vault_password_precedence() {
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let n1 = router
            .replace_qbit_instances(vec![
                QbittorrentConfig {
                    id: Some("box-a".into()),
                    url: "http://127.0.0.1:8080".into(),
                    ..Default::default()
                },
                QbittorrentConfig {
                    id: Some("box-b".into()),
                    url: "http://127.0.0.1:8081".into(),
                    ..Default::default()
                },
            ])
            .await
            .unwrap();
        assert_eq!(n1, 2);
        assert_eq!(router.qbit_instances_snapshot().await.len(), 2);

        // The first existing instance must stay unchanged if the second
        // constructor fails. Even routing an unchanged endpoint is observable.
        let first = router.qbit_backends().await[0].clone();
        let before = first.cfg().display_name.clone();
        let mut modified = first.cfg();
        modified.display_name = Some("Uncommitted".into());
        assert!(router
            .replace_qbit_instances(vec![
                modified,
                QbittorrentConfig {
                    id: Some("bad".into()),
                    url: "invalid".into(),
                    ..Default::default()
                }
            ])
            .await
            .is_err());
        assert_eq!(first.cfg().display_name, before);
        assert_eq!(router.qbit_instances_snapshot().await.len(), 2);

        // Hot-reload drops box-b and updates box-a in-place.
        let n2 = router
            .replace_qbit_instances(vec![QbittorrentConfig {
                id: Some("box-a".into()),
                display_name: Some("Primary Seedbox".into()),
                url: "http://127.0.0.1:9090".into(),
                ..Default::default()
            }])
            .await
            .unwrap();
        assert_eq!(n2, 1);
        let snaps = router.qbit_instances_snapshot().await;
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].instance_id, "box-a");
        assert_eq!(snaps[0].display_name, "Primary Seedbox");
        assert_eq!(snaps[0].url, "http://127.0.0.1:9090");

        // Vault password resolution order:
        // - Primary (id: None): canonical -> legacy -> cfg fallback.
        // - Named (id: Some("box-a")): strictly instance-scoped -> cfg fallback (CDS-03 isolation).
        let primary_cfg = QbittorrentConfig {
            id: None,
            password: SecretString::new("cfg-fallback"),
            ..Default::default()
        };
        let named_cfg = QbittorrentConfig {
            id: Some("box-a".into()),
            password: SecretString::new("cfg-fallback"),
            ..Default::default()
        };
        let mut vault = HashMap::new();
        vault.insert("qbit.password".to_string(), SecretString::new("legacy-pw"));
        assert_eq!(
            resolve_qbit_vault_password(&primary_cfg, |k| vault.get(k).cloned()).expose_secret(),
            "legacy-pw"
        );
        assert_eq!(
            resolve_qbit_vault_password(&named_cfg, |k| vault.get(k).cloned()).expose_secret(),
            "cfg-fallback"
        );
        vault.insert(
            "clients.qbittorrent.password".to_string(),
            SecretString::new("canonical-pw"),
        );
        assert_eq!(
            resolve_qbit_vault_password(&primary_cfg, |k| vault.get(k).cloned()).expose_secret(),
            "canonical-pw"
        );
        assert_eq!(
            resolve_qbit_vault_password(&named_cfg, |k| vault.get(k).cloned()).expose_secret(),
            "cfg-fallback"
        );
        vault.insert(
            "clients.qbittorrent.box-a.password".to_string(),
            SecretString::new("instance-pw"),
        );
        assert_eq!(
            resolve_qbit_vault_password(&named_cfg, |k| vault.get(k).cloned()).expose_secret(),
            "instance-pw"
        );
    }

    #[tokio::test]
    async fn qbit_4x_and_5x_set_tags_uses_native_endpoint_on_v5_and_fallback_on_v4_with_zero_404s()
    {
        use std::sync::Mutex;

        async fn run_case(app_ver: &'static str, api_ver: &'static str, expect_set_tags: bool) {
            let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
            let not_found_hits = Arc::new(AtomicUsize::new(0));

            let mk_ok = |label: &'static str, log: Arc<Mutex<Vec<(String, String)>>>| {
                move |axum::extract::Form(form): axum::extract::Form<HashMap<String, String>>| {
                    let log = Arc::clone(&log);
                    async move {
                        let tags = form.get("tags").cloned().unwrap_or_default();
                        log.lock().unwrap().push((label.to_string(), tags));
                        "Ok."
                    }
                }
            };
            let mk_404 = |nf: Arc<AtomicUsize>| {
                move || {
                    let nf = Arc::clone(&nf);
                    async move {
                        nf.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::NOT_FOUND, "Not Found")
                    }
                }
            };

            let app = Router::new()
                .route("/api/v2/app/version", get(move || async move { app_ver }))
                .route(
                    "/api/v2/app/webapiVersion",
                    get(move || async move { api_ver }),
                )
                .route(
                    "/api/v2/app/buildInfo",
                    get(|| async { Json(serde_json::json!({ "libtorrent": "2.0.10.0" })) }),
                )
                .route(
                    "/api/v2/torrents/setTags",
                    if expect_set_tags {
                        post(mk_ok("setTags", Arc::clone(&calls)))
                    } else {
                        post(mk_404(Arc::clone(&not_found_hits)))
                    },
                )
                .route(
                    "/api/v2/torrents/removeTags",
                    post(mk_ok("removeTags", Arc::clone(&calls))),
                )
                .route(
                    "/api/v2/torrents/addTags",
                    post(mk_ok("addTags", Arc::clone(&calls))),
                );

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let qb = QbittorrentBackend::new(QbittorrentConfig {
                id: Some("tag-test".into()),
                url: format!("http://{addr}"),
                username: String::new(),
                password: SecretString::new(""),
                ..Default::default()
            })
            .unwrap();

            qb.batch_control(
                &[
                    "1111000000000000000000000000000000000001".into(),
                    "1111000000000000000000000000000000000002".into(),
                ],
                &QbitBatchTransferAction::SetTags {
                    tags: vec!["alpha".into(), "beta".into()],
                },
            )
            .await
            .unwrap();

            assert_eq!(not_found_hits.load(Ordering::SeqCst), 0);
            let recorded = calls.lock().unwrap().clone();
            if expect_set_tags {
                assert_eq!(recorded, vec![("setTags".into(), "alpha,beta".into())]);
            } else {
                assert_eq!(
                    recorded,
                    vec![
                        ("removeTags".into(), String::new()),
                        ("addTags".into(), "alpha,beta".into()),
                    ]
                );
            }
        }

        run_case("v4.6.7", "2.9.3", false).await;
        run_case("v5.0.5", "2.11.2", false).await;
        run_case("v5.1.4", "2.11.4", true).await;
        run_case("v5.3.1", "2.16.2", true).await;
    }

    #[tokio::test]
    async fn qbit_sync_maindata_403_reauth_resets_rid_to_zero_and_peers_delta_tracks_rid() {
        use axum::extract::Query;
        use std::sync::Mutex;

        let maindata_rids = Arc::new(Mutex::new(Vec::<String>::new()));
        let maindata_rids_srv = Arc::clone(&maindata_rids);
        let force_403 = Arc::new(AtomicBool::new(false));
        let force_403_srv = Arc::clone(&force_403);
        let peer_rids = Arc::new(Mutex::new(Vec::<String>::new()));
        let peer_rids_srv = Arc::clone(&peer_rids);

        let app = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route(
                "/api/v2/sync/maindata",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let rids = Arc::clone(&maindata_rids_srv);
                    let f403 = Arc::clone(&force_403_srv);
                    async move {
                        let rid = q.get("rid").cloned().unwrap_or_default();
                        rids.lock().unwrap().push(rid.clone());
                        if f403.swap(false, Ordering::SeqCst) {
                            return (StatusCode::FORBIDDEN, Json(serde_json::json!({})));
                        }
                        if rid == "0" {
                            (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "rid": 5,
                                    "full_update": true,
                                    "torrents": {}
                                })),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "rid": 6,
                                    "torrents": {}
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let rids = Arc::clone(&peer_rids_srv);
                    async move {
                        let rid = q.get("rid").cloned().unwrap_or_default();
                        rids.lock().unwrap().push(rid.clone());
                        if rid == "0" {
                            Json(serde_json::json!({
                                "rid": 11,
                                "full_update": true,
                                "peers": {
                                    "8.8.8.8:51413": {
                                        "ip": "8.8.8.8",
                                        "port": 51413,
                                        "client": "qBittorrent/5.1.0",
                                        "up_speed": 1000
                                    },
                                    "1.1.1.1:51413": {
                                        "ip": "1.1.1.1",
                                        "port": 51413,
                                        "client": "libtorrent/2.0",
                                        "up_speed": 2000
                                    }
                                }
                            }))
                        } else {
                            Json(serde_json::json!({
                                "rid": 12,
                                "peers": {
                                    "8.8.8.8:51413": {
                                        "up_speed": 9999
                                    }
                                },
                                "peers_removed": ["1.1.1.1:51413"]
                            }))
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("reauth-rid".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            ..Default::default()
        })
        .unwrap();

        let first = qb.sync_maindata_detailed().await.unwrap();
        assert!(first.full_update);
        assert_eq!(qb.sync_state.read().await.rid, 5);

        // Next sync hits 403 -> re-login -> retries with rid=0 (full resync!).
        force_403.store(true, Ordering::SeqCst);
        let after_403 = qb.sync_maindata_detailed().await.unwrap();
        assert!(after_403.full_update);
        assert_eq!(
            maindata_rids.lock().unwrap().as_slice(),
            &["0".to_string(), "5".to_string(), "0".to_string()]
        );

        // Per-hash incremental sync/torrentPeers uses rid=0 then rid=11, patches speeds, removes peers.
        let p1 = qb
            .sync_torrent_peers_delta(
                "abcdef0000000000000000000000000000000001",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(p1.len(), 2);
        let p2 = qb
            .sync_torrent_peers_delta(
                "abcdef0000000000000000000000000000000001",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(p2.len(), 1);
        assert_eq!(p2[0].ip, "8.8.8.8");
        assert_eq!(p2[0].upload_rate_bps, 9999);
        assert_eq!(
            peer_rids.lock().unwrap().as_slice(),
            &["0".to_string(), "11".to_string()]
        );
    }

    #[tokio::test]
    async fn qbit_add_transfer_applies_initial_file_priorities_post_add() {
        use std::sync::Mutex;

        let prio_calls = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let prio_srv = Arc::clone(&prio_calls);
        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async { Json(serde_json::json!([])) }),
            )
            .route("/api/v2/app/version", get(|| async { "v5.1.0" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.2" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { Json(serde_json::json!({ "libtorrent": "2.0.10.0" })) }),
            )
            .route("/api/v2/torrents/add", post(|| async { "Ok." }))
            .route(
                "/api/v2/torrents/properties",
                get(|| async { Json(serde_json::json!({ "is_private": false })) }),
            )
            .route(
                "/api/v2/torrents/filePrio",
                post(
                    move |axum::extract::Form(form): axum::extract::Form<
                        HashMap<String, String>,
                    >| {
                        let prio_srv = Arc::clone(&prio_srv);
                        async move {
                            prio_srv.lock().unwrap().push((
                                form.get("hash").cloned().unwrap_or_default(),
                                form.get("id").cloned().unwrap_or_default(),
                                form.get("priority").cloned().unwrap_or_default(),
                            ));
                            "Ok."
                        }
                    },
                ),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("prio-qbit".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            ..Default::default()
        })
        .unwrap();

        let torrent_bytes = make_qbit_test_torrent("https://public.example/announce");
        let expected_hash = TorrentMetainfo::from_bytes(&torrent_bytes)
            .unwrap()
            .info_hash_v1_hex;
        let mut prios = BTreeMap::new();
        prios.insert(0, TransferFilePriority::DoNotDownload);
        prios.insert(1, TransferFilePriority::Maximal);
        prios.insert(2, TransferFilePriority::DoNotDownload);

        qb.add_transfer(AddTransferRequest {
            paused: true,
            initial_file_priorities: Some(prios),
            ..AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent_bytes))
        })
        .await
        .unwrap();

        let calls = prio_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], (expected_hash.clone(), "0|2".into(), "0".into()));
        assert_eq!(calls[1], (expected_hash, "1".into(), "7".into()));
    }

    #[tokio::test]
    async fn qbit_url_validation_and_login_403_backoff_prevent_ip_ban() {
        // Invalid URL schemes and embedded credentials fail closed at construction time.
        assert!(QbittorrentBackend::new(QbittorrentConfig {
            url: "file:///etc/passwd".into(),
            ..Default::default()
        })
        .is_err());
        assert!(QbittorrentBackend::new(QbittorrentConfig {
            url: "http://user:pass@127.0.0.1:8080".into(),
            ..Default::default()
        })
        .is_err());

        let login_attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&login_attempts);
        let app = Router::new().route(
            "/api/v2/auth/login",
            post(move || {
                let attempts = Arc::clone(&attempts_srv);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::FORBIDDEN, "Your IP address has been banned")
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("ban-guard".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("wrong-pass"),
            ..Default::default()
        })
        .unwrap();

        let err1 = qb.health_check().await.unwrap_err();
        assert!(err1.to_string().contains("403"), "err1={err1}");
        // Immediate second attempt must be blocked locally by backoff (0 extra HTTP login calls).
        let err2 = qb.health_check().await.unwrap_err();
        assert!(err2.to_string().contains("backoff"), "err2={err2}");
        assert_eq!(login_attempts.load(Ordering::SeqCst), 1);

        // Updating credentials resets login backoff immediately.
        qb.update_config(QbittorrentConfig {
            id: Some("ban-guard".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("new-pass"),
            ..Default::default()
        });
        let _ = qb.health_check().await.unwrap_err();
        assert_eq!(login_attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn qbit_vpn_watchdog_detects_bound_missing_and_unbound_interfaces() {
        use std::sync::Mutex;

        let iface_cfg = Arc::new(Mutex::new(("wg0".to_string(), "connected".to_string())));
        let iface_srv = Arc::clone(&iface_cfg);
        let conn_srv = Arc::clone(&iface_cfg);

        let app = Router::new()
            .route(
                "/api/v2/app/preferences",
                get(move || {
                    let iface = iface_srv.lock().unwrap().0.clone();
                    async move {
                        Json(serde_json::json!({
                            "current_network_interface": iface,
                            "listen_port": 51413,
                            "dht": false,
                            "pex": false,
                            "lsd": false
                        }))
                    }
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceList",
                get(|| async {
                    Json(serde_json::json!([
                        { "name": "WireGuard Tunnel", "value": "wg0" },
                        { "name": "Ethernet", "value": "eth0" }
                    ]))
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceAddressList",
                get(|axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                    if q.get("iface").map(String::as_str) == Some("wg0") {
                        Json(serde_json::json!(["10.64.0.2"]))
                    } else {
                        Json(serde_json::json!([]))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/categories",
                get(|| async {
                    Json(serde_json::json!({
                        "tv": { "name": "tv", "savePath": "/downloads/tv", "download_path": false }
                    }))
                }),
            )
            .route(
                "/api/v2/transfer/info",
                get(move || {
                    let conn = conn_srv.lock().unwrap().1.clone();
                    async move { Json(serde_json::json!({ "connection_status": conn })) }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("vpn-box".into()),
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            ..Default::default()
        })
        .unwrap();

        let connected = qb.vpn_status().await.unwrap();
        assert_eq!(connected.health, QbitVpnHealth::BoundConnected);
        assert!(connected.interface_present);
        let ifaces = qb.network_interfaces().await.unwrap();
        let wg0 = ifaces
            .iter()
            .find(|i| i.id == "wg0")
            .expect("wg0 parsed via real qBit 'value' key");
        assert_eq!(wg0.name, "WireGuard Tunnel");
        assert_eq!(wg0.addresses, vec!["10.64.0.2".to_string()]);
        let cats = qb.list_categories_impl().await.unwrap();
        assert_eq!(cats.len(), 1);
        assert_eq!(cats[0].download_path, None);

        // Missing VPN interface triggers InterfaceMissing kill-switch alert.
        *qb.vpn_cache.write().await = None;
        *iface_cfg.lock().unwrap() = ("tun9".into(), "disconnected".into());
        let missing = qb.vpn_status().await.unwrap();
        assert_eq!(missing.health, QbitVpnHealth::InterfaceMissing);
        assert!(!missing.interface_present);

        // Empty interface reports Unbound, which is a choice and not a problem.
        *qb.vpn_cache.write().await = None;
        *iface_cfg.lock().unwrap() = (String::new(), "connected".into());
        let unbound = qb.vpn_status().await.unwrap();
        assert_eq!(unbound.health, QbitVpnHealth::Unbound);
        assert_eq!(unbound.warnings, Vec::<String>::new());
        let diagnosis = qb.diagnose_instance().await.unwrap();
        assert!(!diagnosis.issues.iter().any(|i| i.code.starts_with("vpn")));
    }

    #[tokio::test]
    async fn qbit_snapshot_and_sync_loop_hydrate_capabilities_and_vpn_on_fresh_sync() {
        let app = Router::new()
            .route("/api/v2/app/version", get(|| async { "v5.1.2" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.2" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { Json(serde_json::json!({ "libtorrent": "2.0.10.0" })) }),
            )
            .route(
                "/api/v2/app/preferences",
                get(|| async {
                    Json(serde_json::json!({
                        "current_network_interface": "wg0",
                        "listen_port": 51413,
                        "dht": false,
                        "pex": false,
                        "lsd": false
                    }))
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceList",
                get(|| async {
                    Json(serde_json::json!([
                        { "name": "WireGuard wg0", "value": "wg0" }
                    ]))
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceAddressList",
                get(|| async { Json(serde_json::json!(["10.64.0.2"])) }),
            )
            .route(
                "/api/v2/sync/maindata",
                get(|| async {
                    Json(serde_json::json!({
                        "rid": 1,
                        "full_update": true,
                        "torrents": {},
                        "server_state": {
                            "free_space_on_disk": 100_000_000_000u64,
                            "connection_status": "connected"
                        }
                    }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("primary".into()),
                url: format!("http://{addr}"),
                username: String::new(),
                password: SecretString::new(""),
                ..Default::default()
            })
            .unwrap(),
        );

        // 1. Direct sync_maindata -> snapshot() hydrates capabilities & VPN when reachable.
        qb.sync_maindata_detailed().await.unwrap();
        let snap = qb.snapshot().await;
        assert!(snap.reachable);
        assert_eq!(snap.freshness.state, QbitSyncStateKind::Fresh);
        let caps = snap.capabilities.expect("capabilities must be hydrated");
        assert!(caps.btn_whitelisted);
        assert!(caps.supports_stop_start);
        let vpn = snap.vpn.expect("vpn status must be hydrated");
        assert_eq!(vpn.health, QbitVpnHealth::BoundConnected);
        assert!(vpn.interface_present);

        // 2. ExternalClientsModule delta-sync tick emits ClientHealthChanged with live vpn_health.
        let qb2 = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("primary".into()),
                url: format!("http://{addr}"),
                username: String::new(),
                password: SecretString::new(""),
                ..Default::default()
            })
            .unwrap(),
        );
        let router = TransferRouter::new(ExternalClientsConfig {
            enable_delta_sync: true,
            sync_interval_secs: 60,
            ..Default::default()
        });
        router.register_qbit_backend(Arc::clone(&qb2)).await;
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        let module = ExternalClientsModule::with_events(router, bus);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(async move {
            let _ = module.run(cancel_clone).await;
        });

        let ev = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(MonarrEvent::ClientHealthChanged {
                    instance_id,
                    state,
                    vpn_health,
                    ..
                }) = rx.recv().await
                {
                    break (instance_id, state, vpn_health);
                }
            }
        })
        .await
        .expect("expected ClientHealthChanged event");
        cancel.cancel();
        let _ = handle.await;

        assert_eq!(ev.0, "primary");
        assert_eq!(ev.1, QbitSyncStateKind::Fresh);
        assert_eq!(ev.2, Some(QbitVpnHealth::BoundConnected));
    }

    #[tokio::test]
    async fn qbit_and_transmission_refuse_redirects_and_validate_ssrf_urls() {
        // Transmission URL validation rejects IMDS, metadata hostnames, bad schemes, port 0, embedded creds.
        for bad_url in [
            "http://169.254.169.254/transmission/rpc",
            "http://metadata.google.internal/transmission/rpc",
            "http://[fe80::1]:9091/transmission/rpc",
            "http://127.0.0.1:0/transmission/rpc",
            "http://user:pass@127.0.0.1:9091/transmission/rpc",
            "file:///etc/passwd",
            "http://127.0.0.1:9091/transmission\r\n/rpc",
        ] {
            assert!(
                TransmissionBackend::new(TransmissionConfig {
                    url: bad_url.into(),
                    username: None,
                    password: None,
                    read_only: false,
                    path_mappings: Vec::new(),
                })
                .is_err(),
                "expected TransmissionBackend::new to reject '{bad_url}'"
            );
        }

        // Redirect target server MUST never receive any forwarded Authorization/Cookie request.
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_c = Arc::clone(&target_hits);
        let target_app = Router::new().fallback(get(move || {
            let hits = Arc::clone(&target_hits_c);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                (StatusCode::OK, "leaked")
            }
        }));
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_srv = tokio::spawn(async move {
            let _ = axum::serve(target_listener, target_app).await;
        });

        let loc_url = format!("http://{target_addr}/stolen");
        let loc_for_qbit = loc_url.clone();
        let loc_for_tr = loc_url.clone();
        let redir_app = Router::new()
            .route(
                "/api/v2/app/version",
                get(move || {
                    let loc = loc_for_qbit.clone();
                    async move { (StatusCode::FOUND, [(axum::http::header::LOCATION, loc)], "") }
                }),
            )
            .route(
                "/transmission/rpc",
                post(move || {
                    let loc = loc_for_tr.clone();
                    async move {
                        (
                            StatusCode::TEMPORARY_REDIRECT,
                            [(axum::http::header::LOCATION, loc)],
                            "",
                        )
                    }
                }),
            );
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_srv = tokio::spawn(async move {
            let _ = axum::serve(redir_listener, redir_app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            url: format!("http://{redir_addr}"),
            api_key: Some(SecretString::new("qbt_AbCdEfGhIjKlMnOpQrStUvWxYz12")),
            ..Default::default()
        })
        .unwrap();
        let qb_err = qb.fetch_client_version().await.unwrap_err().to_string();
        assert!(
            qb_err.contains("redirect") && qb_err.contains("canonical"),
            "expected clear redirect error pointing to canonical URL, got: {qb_err}"
        );

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{redir_addr}/transmission/rpc"),
            username: Some("tr".into()),
            password: Some(SecretString::new("secret")),
            read_only: false,
            path_mappings: Vec::new(),
        })
        .unwrap();
        let tr_err = tr.fetch_client_version().await.unwrap_err().to_string();
        assert!(
            tr_err.contains("redirect") && tr_err.contains("canonical"),
            "expected clear Transmission redirect error, got: {tr_err}"
        );

        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must receive 0 requests (no credential/cookie leak)"
        );

        // Bounded response reader rejects oversized payloads without unbounded buffering.
        let big_app = Router::new().route("/big", get(|| async { vec![b'x'; 2048] }));
        let big_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let big_addr = big_listener.local_addr().unwrap();
        let big_srv = tokio::spawn(async move {
            let _ = axum::serve(big_listener, big_app).await;
        });
        let raw_client = Client::builder().no_proxy().build().unwrap();
        let resp = raw_client
            .get(format!("http://{big_addr}/big"))
            .send()
            .await
            .unwrap();
        let err = read_bounded_response_bytes(resp, 512, "/big").await;
        assert!(matches!(err, Err(BoundedBodyError::Oversized(_))));

        target_srv.abort();
        redir_srv.abort();
        big_srv.abort();
    }

    #[tokio::test]
    async fn audit_fleet_egress_ips_isolates_trackers_canonicalizes_v6_and_handles_dual_stack() {
        async fn make_inst(
            id: &str,
            v4: Option<&str>,
            v6: Option<&str>,
            trackers: &[&str],
        ) -> Arc<QbittorrentBackend> {
            let qb = Arc::new(
                QbittorrentBackend::new(QbittorrentConfig {
                    id: Some(id.into()),
                    url: "http://127.0.0.1:8080".into(),
                    ..Default::default()
                })
                .unwrap(),
            );
            {
                let mut st = qb.sync_state.write().await;
                st.full_server_state.last_external_address_v4 = v4.map(str::to_string);
                st.full_server_state.last_external_address_v6 = v6.map(str::to_string);
                for (i, tr) in trackers.iter().enumerate() {
                    st.torrents.insert(
                        format!("{id}-h{i}"),
                        QbitTorrentJson {
                            hash: format!("{id}-h{i}"),
                            name: format!("Release-{i}"),
                            tracker: (*tr).to_string(),
                            ..Default::default()
                        },
                    );
                }
            }
            qb
        }

        // 1. Non-strict instances (strict_count == 0) must be excluded even with 5 distinct IPs.
        let router_non_strict = TransferRouter::new(ExternalClientsConfig::default());
        for i in 1..=5 {
            router_non_strict
                .register_qbit_backend(
                    make_inst(
                        &format!("pub-{i}"),
                        Some(&format!("198.51.100.{i}")),
                        None,
                        &["https://public.tracker.example/announce"],
                    )
                    .await,
                )
                .await;
        }
        let non_strict_audit = router_non_strict.audit_fleet_egress_ips().await;
        assert!(!non_strict_audit.exceeded);
        assert!(non_strict_audit.distinct_ips.is_empty());
        assert!(non_strict_audit.warnings.is_empty());

        // 2. 3 dual-stack hosts seeding BTN + 3 DIFFERENT dual-stack hosts seeding PTP
        //    (12 total IPs across 6 hosts, 2 IPv6 non-canonical spellings collapsing cleanly)
        //    must NOT trigger false exceeded alerts!
        let router_split = TransferRouter::new(ExternalClientsConfig::default());
        for (idx, (v4, v6)) in [
            ("198.51.100.1", "2001:0DB8:0000:0000::0001"),
            ("198.51.100.2", "2001:db8::2"),
            ("198.51.100.3", "2001:db8::3"),
        ]
        .into_iter()
        .enumerate()
        {
            router_split
                .register_qbit_backend(
                    make_inst(
                        &format!("btn-{idx}"),
                        Some(v4),
                        Some(v6),
                        &["https://tracker.landof.tv/pass/announce"],
                    )
                    .await,
                )
                .await;
        }
        // Duplicate host with canonical IPv6 spelling sharing the same BTN egress host.
        router_split
            .register_qbit_backend(
                make_inst(
                    "btn-dup-v6",
                    None,
                    Some("2001:db8::1"),
                    &["https://broadcasthe.net/pass/announce"],
                )
                .await,
            )
            .await;
        for (idx, (v4, v6)) in [
            ("203.0.113.1", "2001:db8:1::1"),
            ("203.0.113.2", "2001:db8:1::2"),
            ("203.0.113.3", "2001:db8:1::3"),
        ]
        .into_iter()
        .enumerate()
        {
            router_split
                .register_qbit_backend(
                    make_inst(
                        &format!("ptp-{idx}"),
                        Some(v4),
                        Some(v6),
                        &["https://please.passthepopcorn.me/pass/announce"],
                    )
                    .await,
                )
                .await;
        }
        let split_audit = router_split.audit_fleet_egress_ips().await;
        assert!(
            !split_audit.exceeded,
            "3 dual-stack BTN + 3 dual-stack PTP hosts must not exceed 3-IP per-tracker limit: {:?}",
            split_audit.warnings
        );
        assert!(split_audit
            .distinct_ips
            .contains(&"2001:db8::1".to_string()));
        assert!(!split_audit
            .distinct_ips
            .contains(&"2001:0DB8:0000:0000::0001".to_string()));

        // 3. Adding a 4th distinct PTP egress host triggers exceeded specifically for PTP.
        router_split
            .register_qbit_backend(
                make_inst(
                    "ptp-4",
                    Some("203.0.113.4"),
                    None,
                    &["https://please.passthepopcorn.me/pass/announce"],
                )
                .await,
            )
            .await;
        let exceeded_audit = router_split.audit_fleet_egress_ips().await;
        assert!(exceeded_audit.exceeded);
        assert_eq!(exceeded_audit.warnings.len(), 1);
        assert!(exceeded_audit.warnings[0].contains("PTP"));
        assert!(!exceeded_audit.warnings[0].contains("BTN"));
    }

    #[test]
    fn qbit_completion_path_rejects_malformed_content_path_without_fallback() {
        let base_files = vec![TransferFile {
            path: PathBuf::from("/remote/tv/Valid.Show.S01E01/ep1.mkv"),
            size_bytes: 1024,
            verified_bytes: 1024,
            progress: 1.0,
            priority: TransferFilePriority::Normal,
            ..Default::default()
        }];
        let make_qbit = |content_path: Option<&str>, save_path: &str, name: &str| TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            name: name.into(),
            save_path: PathBuf::from(save_path),
            content_path: content_path.map(PathBuf::from),
            files: base_files.clone(),
            ..Default::default()
        };

        for bad_cp in [
            "/remote/../escape/Bad.Show.S01E01.mkv",
            "/remote/tv",
            "/remote/tv/",
            " /remote/tv ",
            "/",
            ".",
            "..",
            "",
            "   ",
            "/remote/tv/bad\0file.mkv",
        ] {
            assert_eq!(
                completion_path_for_transfer(&make_qbit(
                    Some(bad_cp),
                    "/remote/tv",
                    "Valid.Show.S01E01",
                )),
                None,
                "expected malformed qBit content_path {bad_cp:?} to fail closed without fallback"
            );
        }

        // Absent content_path still rejects malformed save_path or name.
        assert_eq!(
            completion_path_for_transfer(&make_qbit(None, "/remote/../escape", "Valid.Show")),
            None
        );
        for bad_name in [
            "",
            "   ",
            ".",
            "..",
            "../unrelated",
            "sub/file",
            "bad\0name",
        ] {
            let mut t = make_qbit(None, "/remote/tv", bad_name);
            t.files.clear();
            assert_eq!(
                completion_path_for_transfer(&t),
                None,
                "expected malformed qBit name {bad_name:?} to be rejected"
            );
        }
    }

    #[test]
    fn qbit_completion_path_preserves_valid_content_path_absent_identity_and_other_backends() {
        // Legitimate single-file qBit torrent.
        let single_file = TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            name: "Show.S01E01".into(),
            save_path: PathBuf::from("/downloads/tv"),
            content_path: Some(PathBuf::from("/downloads/tv/Show.S01E01.mkv")),
            ..Default::default()
        };
        assert_eq!(
            completion_path_for_transfer(&single_file),
            Some(PathBuf::from("/downloads/tv/Show.S01E01.mkv"))
        );

        // Legitimate multi-file qBit torrent scoped root.
        let multi_file = TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            name: "Show.S01".into(),
            save_path: PathBuf::from("/downloads/tv"),
            content_path: Some(PathBuf::from("/downloads/tv/Show.S01")),
            ..Default::default()
        };
        assert_eq!(
            completion_path_for_transfer(&multi_file),
            Some(PathBuf::from("/downloads/tv/Show.S01"))
        );

        // Absent content_path falls back to completed non-skipped files, then save_path/name.
        let absent_with_files = TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            name: "Show.S01".into(),
            save_path: PathBuf::from("/downloads/tv"),
            content_path: None,
            files: vec![TransferFile {
                path: PathBuf::from("/downloads/tv/Show.S01/ep1.mkv"),
                progress: 1.0,
                priority: TransferFilePriority::Normal,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            completion_path_for_transfer(&absent_with_files),
            Some(PathBuf::from("/downloads/tv/Show.S01/ep1.mkv"))
        );

        let absent_no_files = TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            name: "Show.S01E02".into(),
            save_path: PathBuf::from("/downloads/tv"),
            content_path: None,
            ..Default::default()
        };
        assert_eq!(
            completion_path_for_transfer(&absent_no_files),
            Some(PathBuf::from("/downloads/tv/Show.S01E02"))
        );

        // Other backends preserve existing behavior.
        let tr = TransferInfo {
            backend: TransferBackendKind::Transmission,
            name: "Show.S01E03".into(),
            save_path: PathBuf::from("/downloads/tv"),
            content_path: Some(PathBuf::from("/downloads/tv")),
            ..Default::default()
        };
        assert_eq!(
            completion_path_for_transfer(&tr),
            Some(PathBuf::from("/downloads/tv/Show.S01E03"))
        );

        let usenet = TransferInfo {
            backend: TransferBackendKind::Usenet,
            name: "Some NZB Subject".into(),
            save_path: PathBuf::from("/downloads/usenet"),
            content_path: None,
            files: vec![TransferFile {
                path: PathBuf::from("/downloads/usenet/Show.S01E04.mkv"),
                progress: 1.0,
                priority: TransferFilePriority::Normal,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            completion_path_for_transfer(&usenet),
            Some(PathBuf::from("/downloads/usenet/Show.S01E04.mkv"))
        );
    }

    #[test]
    fn btn_alias_requires_only_trusted_announces() {
        let (raw, _) = build_valid_torrent("https://tracker.landof.tv/pass/announce", "a", b"abc");
        let mut meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        let mut req = AddTransferRequest::from_source(TransferSource::TorrentBytes(raw));
        req.tracker_hint = Some("broadcasthe.net".into());
        validate_strict_private_request_and_metadata(&req, Some(&meta)).unwrap();
        for host in ["landof.tv.example", "evil-landof.tv", "passthepopcorn.me"] {
            meta.announce_list = vec![vec![format!("https://{host}/announce")]];
            assert!(matches!(
                validate_strict_private_request_and_metadata(&req, Some(&meta)),
                Err(MonarrError::Policy(_))
            ));
        }
    }

    #[tokio::test]
    async fn w10_strict_private_metadata_and_unavailable_verification_and_token_rotation() {
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&dl_dir).unwrap();

        #[derive(Clone)]
        struct ServerState {
            app_version: String,
            webapi_version: String,
            anonymous_mode: Option<bool>,
            prefs_status: StatusCode,
            current_api_key: String,
            rotated_key: String,
            fail_files: bool,
            fail_categories: bool,
            adds: usize,
        }

        let st = Arc::new(Mutex::new(ServerState {
            app_version: "v5.3.1".into(),
            webapi_version: "2.16.2".into(),
            anonymous_mode: Some(false),
            prefs_status: StatusCode::OK,
            current_api_key: "qbt_InitialKey123456789012345678".into(),
            rotated_key: "qbt_RotatedKey123456789012345678".into(),
            fail_files: false,
            fail_categories: false,
            adds: 0,
        }));

        let check_auth = |headers: &axum::http::HeaderMap, cur: &ServerState| -> bool {
            let bearer = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "));
            if bearer == Some(cur.current_api_key.as_str()) {
                return true;
            }
            headers
                .get(axum::http::header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|c| c.contains("SID=rot-sid"))
        };

        let st_srv = Arc::clone(&st);
        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(|| async {
                    (
                        StatusCode::OK,
                        [(axum::http::header::SET_COOKIE, "SID=rot-sid; Path=/")],
                        "Ok.",
                    )
                }),
            )
            .route(
                "/api/v2/app/version",
                get({
                    let s = Arc::clone(&st_srv);
                    move |headers: axum::http::HeaderMap| {
                        let s = Arc::clone(&s);
                        async move {
                            let g = s.lock().unwrap();
                            if !check_auth(&headers, &g) {
                                return (StatusCode::FORBIDDEN, String::new());
                            }
                            (StatusCode::OK, g.app_version.clone())
                        }
                    }
                }),
            )
            .route(
                "/api/v2/app/webapiVersion",
                get({
                    let s = Arc::clone(&st_srv);
                    move || {
                        let s = Arc::clone(&s);
                        async move { s.lock().unwrap().webapi_version.clone() }
                    }
                }),
            )
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { r#"{"libtorrent":"2.0.14.0"}"# }),
            )
            .route(
                "/api/v2/app/preferences",
                get({
                    let s = Arc::clone(&st_srv);
                    move || {
                        let s = Arc::clone(&s);
                        async move {
                            let g = s.lock().unwrap();
                            if g.prefs_status != StatusCode::OK {
                                return (g.prefs_status, "unavailable".to_string());
                            }
                            (
                                StatusCode::OK,
                                serde_json::json!({
                                    "anonymous_mode": g.anonymous_mode.unwrap_or(false),
                                    "save_path": "/remote/dl"
                                })
                                .to_string(),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/v2/app/defaultSavePath",
                get(|| async { "/remote/dl" }),
            )
            .route(
                "/api/v2/torrents/categories",
                get({
                    let s = Arc::clone(&st_srv);
                    move || {
                        let s = Arc::clone(&s);
                        async move {
                            if s.lock().unwrap().fail_categories {
                                return (StatusCode::INTERNAL_SERVER_ERROR, "cat fail".to_string());
                            }
                            (StatusCode::OK, "{}".to_string())
                        }
                    }
                }),
            )
            .route(
                "/api/v2/app/rotateAPIKey",
                post({
                    let s = Arc::clone(&st_srv);
                    move |headers: axum::http::HeaderMap| {
                        let s = Arc::clone(&s);
                        async move {
                            let mut g = s.lock().unwrap();
                            if !check_auth(&headers, &g) {
                                return (StatusCode::UNAUTHORIZED, String::new());
                            }
                            g.current_api_key = g.rotated_key.clone();
                            (
                                StatusCode::OK,
                                serde_json::json!({ "apiKey": g.current_api_key }).to_string(),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    serde_json::json!([{
                        "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "name": "Movie.2026.mkv",
                        "state": "stalledUP",
                        "save_path": "/remote/dl",
                        "size": 4096,
                        "progress": 1.0,
                        "has_metadata": true
                    }])
                    .to_string()
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get({
                    let s = Arc::clone(&st_srv);
                    move || {
                        let s = Arc::clone(&s);
                        async move {
                            if s.lock().unwrap().fail_files {
                                return (StatusCode::INTERNAL_SERVER_ERROR, "files error".to_string());
                            }
                            (
                                StatusCode::OK,
                                serde_json::json!([{"name":"Movie.2026.mkv","size":4096,"progress":1.0}]).to_string(),
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/v2/torrents/add",
                post({
                    let s = Arc::clone(&st_srv);
                    move |headers: axum::http::HeaderMap| {
                        let s = Arc::clone(&s);
                        async move {
                            let mut g = s.lock().unwrap();
                            if !check_auth(&headers, &g) {
                                return (StatusCode::FORBIDDEN, "bad auth".to_string());
                            }
                            g.adds += 1;
                            (
                                StatusCode::OK,
                                serde_json::json!({"success_count":1,"failure_count":0,"pending_count":0}).to_string(),
                            )
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("w10-qbit".into()),
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pw"),
            api_key: Some(SecretString::new("qbt_InitialKey123456789012345678")),
            path_mappings: vec![RemotePathMapping {
                remote_prefix: "/remote/dl".into(),
                local_prefix: dl_dir.to_string_lossy().into_owned(),
            }],
            ..Default::default()
        })
        .unwrap();

        let (btn_priv, _) =
            build_valid_torrent("https://landof.tv/pass/announce", "Priv.mkv", b"abc");
        let (btn_pub, _) =
            build_fixture_torrent("https://landof.tv/pass/announce", "Pub.mkv", b"abc", false);

        // 1. Unknown privacy on strict private route (Magnet) is held BEFORE submit.
        let mut mag_req = AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Flandof.tv%2Fannounce".into(),
        ));
        mag_req.tracker_hint = Some("landof.tv".into());
        assert!(matches!(
            qb.add_transfer(mag_req).await,
            Err(MonarrError::Policy(_))
        ));

        // 2. Non-private .torrent on strict private route is rejected.
        assert!(matches!(
            qb.add_transfer(AddTransferRequest::from_source(
                TransferSource::TorrentBytes(btn_pub)
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));

        // 3. Mismatched tracker_hint vs announce URL fails closed.
        let mut mismatch_req =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(btn_priv.clone()));
        mismatch_req.tracker_hint = Some("passthepopcorn.me".into());
        assert!(matches!(
            qb.add_transfer(mismatch_req).await,
            Err(MonarrError::Policy(_))
        ));

        // 4. Unavailable preferences verification fails closed instead of failing open.
        st.lock().unwrap().prefs_status = StatusCode::INTERNAL_SERVER_ERROR;
        assert!(matches!(
            qb.add_transfer(AddTransferRequest::from_source(
                TransferSource::TorrentBytes(btn_priv.clone())
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(st.lock().unwrap().adds, 0);

        // Restore prefs. BTN's indexer and announce domains identify the same tracker.
        st.lock().unwrap().prefs_status = StatusCode::OK;
        let mut btn_req =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(btn_priv.clone()));
        btn_req.tracker_hint = Some("broadcasthe.net".into());
        qb.add_transfer(btn_req).await.unwrap();
        assert_eq!(st.lock().unwrap().adds, 1);

        // 5. Key rotation + server downgrade must invalidate trust caches and reject unapproved version!
        let route_before = qb.handoff_route(None).unwrap();
        let rotated = qb.rotate_api_key().await.unwrap();
        assert_eq!(rotated.expose_secret(), "qbt_RotatedKey123456789012345678");
        assert_ne!(route_before.0, qb.handoff_route(None).unwrap().0);
        st.lock().unwrap().app_version = "v4.5.0".into();
        let (btn_priv_2, _) =
            build_valid_torrent("https://landof.tv/pass/announce", "Priv2.mkv", b"xyz");
        assert!(matches!(
            qb.add_transfer(AddTransferRequest::from_source(
                TransferSource::TorrentBytes(btn_priv_2)
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));

        // 6. Incomplete inventory (/torrents/files error) fails removal_inventory(true) closed,
        //    and verify_paths fails all_ok when categories probe fails.
        st.lock().unwrap().fail_files = true;
        assert!(qb.removal_inventory(true).await.is_err());
        st.lock().unwrap().fail_categories = true;
        let path_rep = qb.verify_paths(&[]).await.unwrap();
        assert!(!path_rep.all_ok);
    }

    #[tokio::test]
    async fn w10_transmission_pinning_path_mappings_session_rotation_and_incomplete_inventory() {
        use axum::response::IntoResponse;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let dl_dir = dir.path().join("downloads");
        let media_dir = dir.path().join("media");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&media_dir).unwrap();

        struct TrState {
            sid: String,
            version: String,
            last_download_dir: Option<String>,
            omit_files: bool,
        }
        let st = Arc::new(Mutex::new(TrState {
            sid: "tr-s1".into(),
            version: "4.0.6 (38c164933e)".into(),
            last_download_dir: None,
            omit_files: false,
        }));

        let st_srv = Arc::clone(&st);
        let app = Router::new().route(
            "/transmission/rpc",
            post(move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<serde_json::Value>| {
                let st = Arc::clone(&st_srv);
                async move {
                    let mut g = st.lock().unwrap();
                    let sent = headers
                        .get("X-Transmission-Session-Id")
                        .and_then(|v| v.to_str().ok());
                    if sent != Some(g.sid.as_str()) {
                        let mut h = axum::http::HeaderMap::new();
                        h.insert("X-Transmission-Session-Id", g.sid.parse().unwrap());
                        return (StatusCode::CONFLICT, h, axum::Json(serde_json::json!({}))).into_response();
                    }
                    let method = body["method"].as_str().unwrap_or("");
                    match method {
                        "session-get" => (
                            StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "result": "success",
                                "arguments": {
                                    "version": g.version,
                                    "rpc-version": 17,
                                    "download-dir": "/remote/dl"
                                }
                            })),
                        )
                            .into_response(),
                        "torrent-add" => {
                            g.last_download_dir = body["arguments"]["download-dir"]
                                .as_str()
                                .map(str::to_string);
                            (
                                StatusCode::OK,
                                axum::Json(serde_json::json!({
                                    "result": "success",
                                    "arguments": {
                                        "torrent-added": {
                                            "hashString": "0123456789abcdef0123456789abcdef01234567",
                                            "name": "Mapped.Show.mkv"
                                        }
                                    }
                                })),
                            )
                                .into_response()
                        }
                        "torrent-get" => (
                            StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "result": "success",
                                "arguments": {
                                    "torrents": [{
                                        "id": 1,
                                        "hashString": "0123456789abcdef0123456789abcdef01234567",
                                        "name": "Mapped.Show.mkv",
                                        "status": 6,
                                        "downloadDir": "/remote/dl",
                                        "totalSize": 1024,
                                        "downloadedEver": 1024,
                                        "uploadedEver": 0,
                                        "rateDownload": 0,
                                        "rateUpload": 0,
                                        "percentDone": 1.0,
                                        "uploadRatio": 0.0,
                                        "secondsSeeding": 10,
                                        "addedDate": 1700000000,
                                        "doneDate": 1700000001,
                                        "isPrivate": true,
                                        "labels": [],
                                        "error": 0,
                                        "metadataPercentComplete": 1.0,
                                        "leftUntilDone": 0,
                                        "haveUnchecked": 0,
                                        "haveValid": 1024,
                                        "files": if g.omit_files {
                                            serde_json::json!([])
                                        } else {
                                            serde_json::json!([{"name": "Mapped.Show.mkv", "length": 1024, "bytesCompleted": 1024}])
                                        },
                                        "fileStats": if g.omit_files {
                                            serde_json::json!([])
                                        } else {
                                            serde_json::json!([{"bytesCompleted": 1024, "wanted": true, "priority": 0}])
                                        }
                                    }]
                                }
                            })),
                        )
                            .into_response(),
                        _ => (StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({"result":"err"}))).into_response(),
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tr = TransmissionBackend::new_named(
            "tr-pinned",
            TransmissionConfig {
                url: format!("http://{addr}/transmission/rpc"),
                username: None,
                password: None,
                read_only: false,
                path_mappings: vec![RemotePathMapping {
                    remote_prefix: "/remote/dl".into(),
                    local_prefix: dl_dir.to_string_lossy().into_owned(),
                }],
            },
        )
        .unwrap();

        // Pin capabilities & verify local<->remote path mappings + hardlink device verification.
        let caps = tr.ensure_capabilities().await.unwrap();
        assert!(caps.supports_v2_torrents);
        assert_eq!(
            tr.translate_remote_to_local(Path::new("/remote/dl/Show.mkv"))
                .unwrap(),
            dl_dir.join("Show.mkv")
        );
        let p_rep = tr.verify_paths(&[media_dir]).await.unwrap();
        assert!(p_rep.all_ok, "{p_rep:?}");

        // Submit translates local save_path -> remote download-dir and enforces private metadata.
        let (priv_raw, _) =
            build_valid_torrent("https://landof.tv/pass/announce", "Mapped.Show.mkv", b"tr");
        let mut req =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(priv_raw.clone()));
        req.save_path = Some(dl_dir.join("tv"));
        req.paused = true;
        let info = tr.add_transfer(req).await.unwrap();
        assert_eq!(info.save_path, PathBuf::from("/remote/dl/tv"));
        assert_eq!(
            st.lock().unwrap().last_download_dir.as_deref(),
            Some("/remote/dl/tv")
        );

        // Session rotation after daemon downgrade invalidates version cache & rejects strict route.
        let route_before = tr.handoff_route(None).unwrap();
        {
            let mut g = st.lock().unwrap();
            g.sid = "tr-s2".into();
            g.version = "4.1.9 (unapproved)".into();
        }
        assert!(matches!(
            tr.add_transfer(AddTransferRequest::from_source(
                TransferSource::TorrentBytes(priv_raw)
            ))
            .await,
            Err(MonarrError::Policy(_))
        ));
        tr.update_path_mappings(vec![]);
        assert_ne!(route_before.0, tr.handoff_route(None).unwrap().0);

        // Incomplete file inventory fails removal_inventory(true) closed.
        st.lock().unwrap().omit_files = true;
        assert!(tr.removal_inventory(true).await.is_err());
    }

    #[tokio::test]
    async fn probe_route_allows_prefetch_placeholders_while_prepare_transfer_stays_strict() {
        use std::sync::atomic::AtomicBool;

        struct StubBtBackend {
            kind: TransferBackendKind,
            name: &'static str,
            existing_hash: Option<&'static str>,
        }

        #[async_trait]
        impl TransferBackend for StubBtBackend {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self
                    .existing_hash
                    .map(|h| TransferInfo {
                        id: h.to_string(),
                        info_hash: h.to_string(),
                        backend: self.kind,
                        instance_id: self.name.to_string(),
                        ..Default::default()
                    })
                    .into_iter()
                    .collect())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                if self
                    .existing_hash
                    .is_some_and(|h| h.eq_ignore_ascii_case(info_hash))
                {
                    return Ok(Some(TransferInfo {
                        id: info_hash.to_string(),
                        info_hash: info_hash.to_string(),
                        backend: self.kind,
                        instance_id: self.name.to_string(),
                        ..Default::default()
                    }));
                }
                Ok(None)
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!("probe_route must not mutate")
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                unreachable!("probe_route must not mutate")
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let dup_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        let bt_enabled = Arc::new(AtomicBool::new(true));
        {
            let bt_flag = Arc::clone(&bt_enabled);
            router.set_backend_enabled_predicate(Arc::new(move |kind| match kind {
                TransferBackendKind::Usenet => true,
                TransferBackendKind::MonarrSwarm => false,
                TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission => {
                    bt_flag.load(AtomicOrdering::SeqCst)
                }
            }));
        }

        // Unwhitelisted strict route (Usenet registered, no BT client) fails closed even in probe_route.
        router
            .register_backend(Arc::new(StubBtBackend {
                kind: TransferBackendKind::Usenet,
                name: "nzb-stub",
                existing_hash: None,
            }))
            .await;
        let mut strict_empty =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(Vec::new()));
        strict_empty.tracker_hint = Some("landof.tv".into());
        assert!(matches!(
            router.probe_route(&strict_empty).await,
            Err(MonarrError::Policy(_))
        ));

        // Register whitelisted qBittorrent backend -> pre-fetch placeholders pass probe_route.
        router
            .register_backend(Arc::new(StubBtBackend {
                kind: TransferBackendKind::Qbittorrent,
                name: "qbit-stub",
                existing_hash: Some(dup_hash),
            }))
            .await;

        let resolved_irc = router.probe_route(&strict_empty).await.unwrap();
        assert_eq!(resolved_irc.instance_id(), "qbit-stub");

        let mut strict_magnet = AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        ));
        strict_magnet.tracker_hint = Some("broadcasthe.net".into());
        assert_eq!(
            router
                .probe_route(&strict_magnet)
                .await
                .unwrap()
                .instance_id(),
            "qbit-stub"
        );

        let mut general_empty =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(Vec::new()));
        general_empty.tracker_hint = Some("general-gazelle.example".into());
        assert_eq!(
            router
                .probe_route(&general_empty)
                .await
                .unwrap()
                .instance_id(),
            "qbit-stub"
        );

        // prepare_transfer STILL rejects placeholder/unverified sources fail closed.
        assert!(router.prepare_transfer(&strict_empty).await.is_err());
        assert!(router.prepare_transfer(&strict_magnet).await.is_err());
        assert!(router.prepare_transfer(&general_empty).await.is_err());

        // Duplicate info_hash still fails closed in probe_route.
        let mut dup_probe = AddTransferRequest::from_source(TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{dup_hash}"
        )));
        dup_probe.tracker_hint = Some("general-gazelle.example".into());
        assert!(matches!(
            router.probe_route(&dup_probe).await,
            Err(MonarrError::Policy(_))
        ));

        // Disabled BtExternal still fails closed with ModuleDisabled(BtExternal).
        bt_enabled.store(false, AtomicOrdering::SeqCst);
        assert!(matches!(
            router.probe_route(&strict_empty).await,
            Err(MonarrError::ModuleDisabled(ModuleId::BtExternal))
        ));
    }

    #[test]
    fn cli01_cli02_cli03_strict_whitelist_and_host_normalization() {
        // CLI-02: udp:// percent-encoded & IDN hosts normalize; scheme-less https:host rejected.
        assert_eq!(
            extract_tracker_host("udp://landof%2etv:6969/announce").as_deref(),
            Some("landof.tv")
        );
        assert_eq!(
            extract_tracker_host("udp://ｌａｎｄｏｆ.ｔｖ:6969/announce").as_deref(),
            Some("landof.tv")
        );
        assert_eq!(
            extract_tracker_host("ｌａｎｄｏｆ.ｔｖ").as_deref(),
            Some("landof.tv")
        );
        assert_eq!(extract_tracker_host("https:landof.tv"), None);
        assert_eq!(
            extract_tracker_host("udp://landof%252etv:6969/announce"),
            None
        );
        assert_eq!(
            extract_tracker_host("udp://landof.tv%2fevil.org/announce"),
            None
        );

        // CLI-03: prerelease and malformed version strings rejected across strict validators.
        for bad in ["5.3.1 (beta)", "5.3.1 rc1", "5.3.1 git", "5..1", "5.1.0.99"] {
            assert!(
                validate_btn_external_client("qBittorrent", bad).is_err(),
                "{bad}"
            );
            assert!(
                validate_ptp_external_client("qBittorrent", bad).is_err(),
                "{bad}"
            );
            assert!(
                !crate::qbit_supervisor::evaluate_upgrade_guard(bad, &[], &["5.3.1"], None,)
                    .allowed,
                "{bad}"
            );
        }

        // CLI-01: mixed strict `[landof.tv, passthepopcorn.me]` and rogue `[landof.tv, evil.org]` rejected.
        let make_torrent = |ann: &str, list: &[&str]| -> Vec<u8> {
            let mut list_bencode = String::from("l");
            for u in list {
                list_bencode.push_str(&format!("l{}:{}e", u.len(), u));
            }
            list_bencode.push('e');
            let pieces = b"01234567890123456789";
            let mut out = format!(
                "d8:announce{}:{ann}13:announce-list{list_bencode}4:infod6:lengthi10e4:name4:test12:piece lengthi16384e6:pieces20:",
                ann.len()
            )
            .into_bytes();
            out.extend_from_slice(pieces);
            out.extend_from_slice(b"7:privatei1eee");
            out
        };
        let mixed = make_torrent(
            "https://landof.tv/announce",
            &[
                "https://landof.tv/announce",
                "https://passthepopcorn.me/announce",
            ],
        );
        let req_mixed = AddTransferRequest::from_source(TransferSource::TorrentBytes(mixed));
        assert!(matches!(
            validate_strict_private_request_and_metadata(&req_mixed, None),
            Err(MonarrError::Policy(_))
        ));

        let rogue = make_torrent(
            "https://landof.tv/announce",
            &["https://landof.tv/announce", "https://evil.org/announce"],
        );
        let mut req_rogue = AddTransferRequest::from_source(TransferSource::TorrentBytes(rogue));
        req_rogue.tracker_hint = Some("landof.tv".into());
        assert!(matches!(
            validate_strict_private_request_and_metadata(&req_rogue, None),
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn cli04_cli26_cli32_router_named_dup_subdomain_health_and_usenet_route() {
        #[derive(Clone)]
        struct HealthStub {
            id: &'static str,
            kind: TransferBackendKind,
            existing: Option<&'static str>,
            healthy: bool,
        }
        #[async_trait]
        impl TransferBackend for HealthStub {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.id
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self
                    .existing
                    .map(|h| TransferInfo {
                        id: h.to_string(),
                        info_hash: h.to_string(),
                        backend: self.kind,
                        instance_id: self.id.to_string(),
                        ..Default::default()
                    })
                    .into_iter()
                    .collect())
            }
            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .existing
                    .filter(|h| h.eq_ignore_ascii_case(info_hash))
                    .map(|h| TransferInfo {
                        id: h.to_string(),
                        info_hash: h.to_string(),
                        backend: self.kind,
                        instance_id: self.id.to_string(),
                        ..Default::default()
                    }))
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                unreachable!()
            }
            async fn control_transfer(
                &self,
                _: &str,
                _: TransferAction,
                _: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                if self.healthy {
                    Ok(())
                } else {
                    Err(MonarrError::Network("down".into()))
                }
            }
        }

        let dup = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router
            .register_backend(Arc::new(HealthStub {
                id: "qbit-1",
                kind: TransferBackendKind::Qbittorrent,
                existing: Some(dup),
                healthy: true,
            }))
            .await;
        router
            .register_backend(Arc::new(HealthStub {
                id: "qbit-2",
                kind: TransferBackendKind::Qbittorrent,
                existing: None,
                healthy: false,
            }))
            .await;

        // CLI-04: named-backend probe_route still enforces cross-client duplicate hash check.
        let mut req = AddTransferRequest::from_source(TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{dup}"
        )));
        req.instance_id = Some("qbit-2".into());
        assert!(matches!(
            router.probe_route(&req).await,
            Err(MonarrError::Policy(_))
        ));

        // CLI-26: active_backends_default_first keeps 2nd+ default-kind instances.
        assert_eq!(router.active_backends_default_first().await.len(), 2);

        // CLI-26: health_check actually probes backends.
        assert!(router.health_check().await.is_err());

        // CLI-26: longest suffix match beats alphabetical BTreeMap order.
        router
            .try_set_tracker_route("example.com".into(), TransferBackendKind::Qbittorrent)
            .unwrap();
        router
            .try_set_tracker_route("sub.example.com".into(), TransferBackendKind::Transmission)
            .unwrap();
        let mut sub_req = AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb&tr=https://sub.example.com/ann".into(),
        ));
        assert_eq!(
            router.select_backend_kind(&sub_req),
            TransferBackendKind::Transmission
        );
        sub_req.tracker_hint = Some("deep.sub.example.com".into());
        assert_eq!(
            router.select_backend_kind(&sub_req),
            TransferBackendKind::Transmission
        );

        // CLI-32: Usenet rejected for strict BT tracker domains; unknown instance path lookup errs.
        assert!(router
            .try_set_tracker_route("landof.tv".into(), TransferBackendKind::Usenet)
            .is_err());
        assert!(matches!(
            router
                .translate_remote_to_local_for_instance(Some("missing"), Path::new("/dl"))
                .await,
            Err(MonarrError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn critical_sys_2_cross_client_duplicate_hash_bypasses_stale_cache_and_fails_closed_on_503(
    ) {
        let dup_hash = "d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0";
        let qbit1_mode = Arc::new(std::sync::Mutex::new(0u8)); // 0=empty, 1=has_hash, 2=http_503
        let qbit2_adds = Arc::new(AtomicUsize::new(0));

        let qbit1_mode_srv = Arc::clone(&qbit1_mode);
        let app1 = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/app/version", get(|| async { "v5.1.2" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
            .route(
                "/api/v2/torrents/info",
                get(move || {
                    let mode = *qbit1_mode_srv.lock().unwrap();
                    async move {
                        match mode {
                            0 => (StatusCode::OK, "[]".to_string()),
                            1 => (
                                StatusCode::OK,
                                serde_json::json!([{
                                    "hash": dup_hash,
                                    "name": "Show.S01E01.1080p",
                                    "state": "uploading",
                                    "progress": 1.0,
                                    "save_path": "/downloads",
                                    "tracker": "https://tracker.landof.tv/pass/announce",
                                    "private": true
                                }])
                                .to_string(),
                            ),
                            _ => (
                                StatusCode::SERVICE_UNAVAILABLE,
                                "qBit restarting".to_string(),
                            ),
                        }
                    }
                }),
            );
        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = l1.local_addr().unwrap();
        let srv1 = tokio::spawn(async move {
            let _ = axum::serve(l1, app1).await;
        });

        let qbit2_adds_srv = Arc::clone(&qbit2_adds);
        let app2 = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/app/version", get(|| async { "v5.1.2" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
            .route("/api/v2/torrents/info", get(|| async { "[]" }))
            .route(
                "/api/v2/torrents/add",
                post(move || {
                    qbit2_adds_srv.fetch_add(1, AtomicOrdering::SeqCst);
                    async { "Ok." }
                }),
            );
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = l2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let _ = axum::serve(l2, app2).await;
        });

        let qb1 = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("qbit-1".into()),
                url: format!("http://{addr1}"),
                ..Default::default()
            })
            .unwrap(),
        );
        let qb2 = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("qbit-2".into()),
                url: format!("http://{addr2}"),
                ..Default::default()
            })
            .unwrap(),
        );

        // Warm qbit-1's `last_known_transfers` cache with `[]` while empty.
        assert!(qb1.list_transfers().await.unwrap().is_empty());

        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_qbit_backend(Arc::clone(&qb1)).await;
        router.register_qbit_backend(Arc::clone(&qb2)).await;

        let mut req = AddTransferRequest::from_source(TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{dup_hash}"
        )));
        req.instance_id = Some("qbit-2".into());

        // 1. qbit-1 receives `dup_hash` immediately after `last_known_transfers` was cached empty.
        // Live `removal_inventory(false)` MUST detect `dup_hash` and block `prepare_transfer`.
        *qbit1_mode.lock().unwrap() = 1;
        let err = match router.prepare_transfer(&req).await {
            Ok(_) => panic!("expected duplicate hash on qbit-1 to be rejected"),
            Err(e) => e,
        };
        assert!(
            matches!(err, MonarrError::Policy(ref msg) if msg.contains("duplicate transfer")),
            "expected duplicate hash policy error, got: {err}"
        );

        // 2. qbit-1 returns HTTP 503 while its <=300s `last_known_transfers` cache is still empty.
        // `prepare_transfer` MUST fail closed rather than falling back to stale `[]`.
        *qbit1_mode.lock().unwrap() = 2;
        assert!(
            router.prepare_transfer(&req).await.is_err(),
            "prepare_transfer must fail closed when sibling BT client is unreachable/503"
        );
        assert_eq!(qbit2_adds.load(AtomicOrdering::SeqCst), 0);

        srv1.abort();
        srv2.abort();
    }

    #[tokio::test]
    async fn critical_sys_3_vpn_preflight_blocks_missing_disconnected_and_policy_unbound_on_add_and_resume(
    ) {
        // State: (current_network_interface, connection_status, wg0_present)
        let state = Arc::new(std::sync::Mutex::new((
            "wg0".to_string(),
            "disconnected".to_string(),
            false,
        )));
        let add_hits = Arc::new(AtomicUsize::new(0));
        let resume_hits = Arc::new(AtomicUsize::new(0));

        let st_prefs = Arc::clone(&state);
        let st_ifaces = Arc::clone(&state);
        let st_xfer = Arc::clone(&state);
        let add_hits_srv = Arc::clone(&add_hits);
        let resume_hits_srv = Arc::clone(&resume_hits);

        let app = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/app/version", get(|| async { "v5.1.2" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { Json(serde_json::json!({"libtorrent": "2.0.11.0"})) }),
            )
            .route(
                "/api/v2/app/preferences",
                get(move || {
                    let iface = st_prefs.lock().unwrap().0.clone();
                    async move {
                        Json(serde_json::json!({
                            "current_network_interface": iface,
                            "anonymous_mode": false,
                            "dht": false,
                            "pex": false,
                            "lsd": false
                        }))
                    }
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceList",
                get(move || {
                    let (iface, conn, wg0_present) = st_ifaces.lock().unwrap().clone();
                    async move {
                        let mut list = vec![serde_json::json!({"id": "eth0", "name": "eth0"})];
                        if wg0_present {
                            list.push(serde_json::json!({"id": "wg0", "name": "wg0"}));
                        }
                        if iface == "wg0" && !wg0_present && conn == "connected" {
                            // A missing list gives no evidence that wg0 still exists.
                            list.clear();
                        }
                        Json(list)
                    }
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceAddressList",
                get(|| async { Json(serde_json::json!(["10.64.0.2"])) }),
            )
            .route(
                "/api/v2/transfer/info",
                get(move || {
                    let conn = st_xfer.lock().unwrap().1.clone();
                    async move { Json(serde_json::json!({ "connection_status": conn })) }
                }),
            )
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1",
                        "name": "Test.Torrent",
                        "state": "pausedUP",
                        "progress": 1.0,
                        "save_path": "/downloads"
                    }]))
                }),
            )
            .route(
                "/api/v2/torrents/add",
                post(move || {
                    add_hits_srv.fetch_add(1, AtomicOrdering::SeqCst);
                    async { "Ok." }
                }),
            )
            .route(
                "/api/v2/torrents/start",
                post(move || {
                    resume_hits_srv.fetch_add(1, AtomicOrdering::SeqCst);
                    async { "Ok." }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("vpn-qbit".into()),
            url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap();

        let magnet_req = || {
            AddTransferRequest::from_source(TransferSource::Magnet(
                "magnet:?xt=urn:btih:e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1".into(),
            ))
        };
        let hash = "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1";

        // 1. InterfaceMissing unconditionally blocks add_transfer & Resume even without vpn_policy.
        assert!(matches!(
            qb.add_transfer(magnet_req()).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            qb.control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // 2. BoundDisconnected unconditionally blocks add_transfer & Resume.
        *state.lock().unwrap() = ("wg0".into(), "disconnected".into(), true);
        assert!(matches!(
            qb.add_transfer(magnet_req()).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            qb.control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // 3. With mandatory VPN policy (`wg0`), Unbound and wrong-interface (`eth0`) fail closed
        //    and re-surface warnings + critical diagnostics.
        let qb = qb.with_vpn_policy(true, Some("wg0".into()));
        *state.lock().unwrap() = (String::new(), "connected".into(), true);
        let unbound_status = qb.vpn_status_uncached().await.unwrap();
        assert_eq!(unbound_status.health, QbitVpnHealth::Unbound);
        assert!(unbound_status
            .warnings
            .iter()
            .any(|w| w.contains("VPN policy requires")));
        let diag = qb.diagnose_instance().await.unwrap();
        assert!(diag.issues.iter().any(|i| i.code == "vpn_unbound"));
        assert!(matches!(
            qb.add_transfer(magnet_req()).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            qb.control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                .await,
            Err(MonarrError::Policy(_))
        ));

        *state.lock().unwrap() = ("eth0".into(), "connected".into(), true);
        assert!(matches!(
            qb.add_transfer(magnet_req()).await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(add_hits.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(resume_hits.load(AtomicOrdering::SeqCst), 0);

        // 4. Healthy `wg0` + `connected` passes preflight for Resume and add_transfer.
        *state.lock().unwrap() = ("wg0".into(), "connected".into(), true);
        qb.control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        assert_eq!(resume_hits.load(AtomicOrdering::SeqCst), 1);

        // Even after a healthy transfer, a missing interface list or a
        // failed live status must not authorize work using an old sync.
        qb.sync_state
            .write()
            .await
            .full_server_state
            .connection_status = "connected".into();
        for (iface, connection, present) in [
            ("wg0", "connected", false),
            ("wg0", "", true),
            ("WG0", "connected", true),
        ] {
            *state.lock().unwrap() = (iface.into(), connection.into(), present);
            assert!(matches!(
                qb.control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                    .await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                qb.reannounce_transfer(hash).await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                qb.resume_session().await,
                Err(MonarrError::Policy(_))
            ));
            let patch = TransferTuningPatch {
                force_start: Some(true),
                ..Default::default()
            };
            assert!(matches!(
                qb.tune_transfer_impl(hash, &patch).await,
                Err(MonarrError::Policy(_))
            ));
        }
        assert_eq!(resume_hits.load(AtomicOrdering::SeqCst), 1);

        srv.abort();
    }

    #[tokio::test]
    async fn high_sys_5_fleet_egress_audit_and_prospective_gate_include_transmission_and_fail_closed_on_none_ip(
    ) {
        async fn spawn_empty_qbit_with_btn_seed(
            id: &str,
            v4: Option<&str>,
            seed_btn: bool,
        ) -> (Arc<QbittorrentBackend>, tokio::task::JoinHandle<()>) {
            let app = Router::new()
                .route("/api/v2/auth/login", post(|| async { "Ok." }))
                .route("/api/v2/torrents/info", get(|| async { "[]" }));
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let _ = axum::serve(l, app).await;
            });
            let qb = Arc::new(
                QbittorrentBackend::new(QbittorrentConfig {
                    id: Some(id.into()),
                    url: format!("http://{addr}"),
                    ..Default::default()
                })
                .unwrap(),
            );
            {
                let mut st = qb.sync_state.write().await;
                st.rid = 1;
                st.full_server_state.last_external_address_v4 = v4.map(str::to_string);
                if seed_btn {
                    st.torrents.insert(
                        format!("{id}-btn"),
                        QbitTorrentJson {
                            hash: format!("{id:0<40}").chars().take(40).collect(),
                            name: format!("BTN-{id}"),
                            tracker: "https://tracker.landof.tv/pass/announce".into(),
                            ..Default::default()
                        },
                    );
                }
            }
            (qb, srv)
        }

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mut handles = Vec::new();
        for idx in 1..=3 {
            let (qb, h) = spawn_empty_qbit_with_btn_seed(
                &format!("qb-{idx}"),
                Some(&format!("198.51.100.{idx}")),
                true,
            )
            .await;
            handles.push(h);
            router.register_qbit_backend(qb).await;
        }

        // 4th qBittorrent instance with unverified `None` external IP (not yet seeding BTN).
        let (qb4, h4) = spawn_empty_qbit_with_btn_seed("qb-4", None, false).await;
        handles.push(h4);
        router.register_qbit_backend(qb4).await;

        // Also register a Transmission instance seeding BTN with `None` external IP.
        let tr_hash = "f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2";
        let tr_app = Router::new().route(
            "/transmission/rpc",
            post(move || async move {
                Json(serde_json::json!({
                    "result": "success",
                    "arguments": {
                        "torrents": [{
                            "hashString": tr_hash,
                            "name": "BTN.Transmission.Pack",
                            "status": 6,
                            "error": 0,
                            "downloadDir": "/downloads",
                            "totalSize": 1024,
                            "percentDone": 1.0,
                            "metadataPercentComplete": 1.0,
                            "leftUntilDone": 0,
                            "isPrivate": true,
                            "addedDate": 1700000000,
                            "labels": [],
                            "trackers": [{"announce": "https://tracker.landof.tv/pass/announce", "tier": 0}],
                            "trackerStats": [{"announce": "https://tracker.landof.tv/pass/announce", "tier": 0, "hasAnnounced": true, "lastAnnounceSucceeded": true, "lastAnnounceResult": "Success", "seederCount": 10}]
                        }]
                    }
                }))
            }),
        );
        let tl = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let taddr = tl.local_addr().unwrap();
        let tsrv = tokio::spawn(async move {
            let _ = axum::serve(tl, tr_app).await;
        });
        handles.push(tsrv);

        let raw_btn_torrent = {
            let announce = "https://tracker.landof.tv/pass/announce";
            let info = b"d6:lengthi1024e4:name8:test.mkv12:piece lengthi16384e6:pieces20:012345678901234567897:privatei1ee";
            let mut out = format!("d8:announce{}:{announce}4:info", announce.len()).into_bytes();
            out.extend_from_slice(info);
            out.push(b'e');
            out
        };

        // 1. Before Transmission is added: routing a BTN torrent onto `qb-4` (`None` IP) would push
        //    simultaneous BTN egress hosts from 3 -> 4 (unverified), so `prepare_transfer` &
        //    `prepare_pinned_transfer` MUST reject with `MonarrError::Policy`.
        let mut req_qb4 =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(raw_btn_torrent.clone()));
        req_qb4.instance_id = Some("qb-4".into());
        req_qb4.tracker_hint = Some("landof.tv".into());
        assert!(matches!(
            router.prepare_transfer(&req_qb4).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            router.prepare_pinned_transfer(&req_qb4).await,
            Err(MonarrError::Policy(_))
        ));
        // Routing onto `qb-1` (already one of the 3 active BTN egress hosts!) remains `3 <= 3` -> Ok!
        let mut req_qb1 = req_qb4.clone();
        req_qb1.instance_id = Some("qb-1".into());
        assert!(router.prepare_transfer(&req_qb1).await.is_ok());

        // 2. Register Transmission seeding `landof.tv` with `None` external IP:
        //    `audit_fleet_egress_ips` includes Transmission, flags `unverified_egress`, and sets `exceeded = true`,
        //    and `prepare_transfer` targeting Transmission rejects with `MonarrError::Policy`.
        let tr = Arc::new(
            TransmissionBackend::new_named(
                "tr-4",
                TransmissionConfig {
                    url: format!("http://{taddr}/transmission/rpc"),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        router.register_transmission_backend(tr).await;

        let audit = router.audit_fleet_egress_ips().await;
        assert!(
            audit.exceeded,
            "3 qBit IPs + 1 unverified Transmission seeding BTN must exceed 3-IP ceiling: {audit:?}"
        );
        assert!(audit
            .per_instance
            .iter()
            .any(|e| e.instance_id == "tr-4" && e.strict_tracker_torrents == 1));
        assert!(audit
            .warnings
            .iter()
            .any(|w| w.contains("unverified_egress") && w.contains("tr-4")));

        let mut req_tr =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(raw_btn_torrent));
        req_tr.instance_id = Some("tr-4".into());
        req_tr.tracker_hint = Some("landof.tv".into());
        assert!(matches!(
            router.prepare_transfer(&req_tr).await,
            Err(MonarrError::Policy(_))
        ));

        for h in handles {
            h.abort();
        }
    }

    #[tokio::test]
    async fn p0_03_strict_egress_ceiling_blocks_fourth_unknown_qbit_and_transmission_with_zero_rpcs(
    ) {
        use std::sync::atomic::AtomicUsize;

        let rpc_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&rpc_hits);
        let app = axum::Router::new().fallback(move || {
            let hits = Arc::clone(&hits_clone);
            async move {
                hits.fetch_add(1, AtomicOrdering::SeqCst);
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let router = TransferRouter::new(ExternalClientsConfig::default());
        for i in 1..=3 {
            let qb = Arc::new(
                QbittorrentBackend::new(QbittorrentConfig {
                    id: Some(format!("btn-qbit-{i}")),
                    url: format!("http://{addr}"),
                    ..Default::default()
                })
                .unwrap(),
            );
            {
                let mut st = qb.sync_state.write().await;
                st.full_server_state.last_external_address_v4 = Some(format!("198.51.100.{i}"));
                st.torrents.insert(
                    format!("ab0{i}000000000000000000000000000000000000"),
                    QbitTorrentJson {
                        hash: format!("ab0{i}000000000000000000000000000000000000"),
                        name: format!("Seeded.Show.S01E0{i}"),
                        tracker: "https://landof.tv/passkey/announce".into(),
                        ..Default::default()
                    },
                );
            }
            router.register_qbit_backend(qb).await;
        }

        // Build a valid private BTN v1 .torrent payload.
        let info = monarr_metainfo::bencode::BencodeValue::Dict(BTreeMap::from([
            (
                b"length".to_vec(),
                monarr_metainfo::bencode::BencodeValue::Int(1024),
            ),
            (
                b"name".to_vec(),
                monarr_metainfo::bencode::BencodeValue::Bytes(b"Show.S01E09.1080p.mkv".to_vec()),
            ),
            (
                b"piece length".to_vec(),
                monarr_metainfo::bencode::BencodeValue::Int(16384),
            ),
            (
                b"pieces".to_vec(),
                monarr_metainfo::bencode::BencodeValue::Bytes(vec![0x11; 20]),
            ),
            (
                b"private".to_vec(),
                monarr_metainfo::bencode::BencodeValue::Int(1),
            ),
        ]));
        let raw_info = info.encode();
        let btn_torrent = monarr_metainfo::metainfo::build_torrent_bytes_from_raw_info(
            &raw_info,
            Some("https://landof.tv/passkey/announce"),
            &[],
        );

        // 1) 4th qBittorrent instance with unknown external IP (None, None) MUST fail closed with 0 RPCs.
        let qb4 = Arc::new(
            QbittorrentBackend::new(QbittorrentConfig {
                id: Some("btn-qbit-4-unbound".into()),
                url: format!("http://{addr}"),
                ..Default::default()
            })
            .unwrap(),
        );
        router.register_qbit_backend(qb4).await;

        let mut req_qbit4 =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(btn_torrent.clone()));
        req_qbit4.instance_id = Some("btn-qbit-4-unbound".into());
        let err_qbit4 = match router.prepare_transfer(&req_qbit4).await {
            Ok(_) => panic!("expected 4th unknown-IP qBit to fail closed"),
            Err(e) => e,
        };
        assert!(
            matches!(err_qbit4, MonarrError::Policy(ref m) if m.contains("ceiling")),
            "unexpected error: {err_qbit4}"
        );
        assert_eq!(rpc_hits.load(AtomicOrdering::SeqCst), 0);

        assert!(router.prepare_pinned_transfer(&req_qbit4).await.is_err());
        assert_eq!(rpc_hits.load(AtomicOrdering::SeqCst), 0);

        // Submitting to one of the existing 3 BTN instances still passes egress budget preflight.
        let mut req_existing =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(btn_torrent.clone()));
        req_existing.instance_id = Some("btn-qbit-2".into());
        assert!(router
            .ensure_strict_tracker_egress_budget(
                &req_existing,
                TransferBackendKind::Qbittorrent,
                "btn-qbit-2",
            )
            .await
            .is_ok());
        assert_eq!(rpc_hits.load(AtomicOrdering::SeqCst), 0);

        // 2) Registering a Transmission instance as a 4th host MUST ALSO fail closed with 0 RPCs.
        let tr = Arc::new(
            TransmissionBackend::new_named(
                "tr-4",
                TransmissionConfig {
                    url: format!("http://{addr}/transmission/rpc"),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        router
            .replace_transmission_instances(std::slice::from_ref(&tr))
            .await;

        let mut req_tr =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(btn_torrent.clone()));
        req_tr.instance_id = Some("tr-4".into());
        req_tr.preferred_backend = Some(TransferBackendKind::Transmission);
        let err_tr = match router.prepare_transfer(&req_tr).await {
            Ok(_) => panic!("expected 4th Transmission host to fail closed"),
            Err(e) => e,
        };
        assert!(
            matches!(err_tr, MonarrError::Policy(ref m) if m.contains("ceiling")),
            "unexpected error: {err_tr}"
        );
        assert_eq!(rpc_hits.load(AtomicOrdering::SeqCst), 0);

        srv.abort();

        // 3) Valid 3-instance BTN qBittorrent fleet MUST accept end-to-end `add_transfer` on one of its 3 instances.
        let ok_adds = Arc::new(AtomicUsize::new(0));
        let ok_adds_c = Arc::clone(&ok_adds);
        let ok_app = axum::Router::new()
            .route(
                "/api/v2/auth/login",
                axum::routing::post(|| async { "Ok." }),
            )
            .route(
                "/api/v2/app/version",
                axum::routing::get(|| async { "v5.0.4" }),
            )
            .route(
                "/api/v2/app/webapiVersion",
                axum::routing::get(|| async { "2.11.2" }),
            )
            .route(
                "/api/v2/app/buildInfo",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({ "libtorrent": "2.0.10.0" }))
                }),
            )
            .route(
                "/api/v2/app/preferences",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "current_network_interface": "",
                        "current_interface_address": "",
                        "anonymous_mode": false,
                        "dht": false,
                        "pex": false,
                        "lsd": false,
                        "listen_port": 51413
                    }))
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceList",
                axum::routing::get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/api/v2/app/networkInterfaceAddressList",
                axum::routing::get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/api/v2/transfer/info",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({ "connection_status": "connected" }))
                }),
            )
            .route(
                "/api/v2/torrents/info",
                axum::routing::get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/api/v2/torrents/add",
                axum::routing::post(move || {
                    let hits = Arc::clone(&ok_adds_c);
                    async move {
                        hits.fetch_add(1, AtomicOrdering::SeqCst);
                        "Ok."
                    }
                }),
            );
        let ok_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_addr = ok_listener.local_addr().unwrap();
        let ok_srv = tokio::spawn(async move {
            let _ = axum::serve(ok_listener, ok_app).await;
        });

        let ok_router = TransferRouter::new(ExternalClientsConfig::default());
        for i in 1..=3 {
            let qb = Arc::new(
                QbittorrentBackend::new(QbittorrentConfig {
                    id: Some(format!("valid-btn-{i}")),
                    url: format!("http://{ok_addr}"),
                    ..Default::default()
                })
                .unwrap(),
            );
            {
                let mut st = qb.sync_state.write().await;
                st.rid = 1;
                st.last_sync = Some(Instant::now());
                st.full_server_state.last_external_address_v4 = Some(format!("198.51.100.{i}"));
                st.torrents.insert(
                    format!("cd0{i}000000000000000000000000000000000000"),
                    QbitTorrentJson {
                        hash: format!("cd0{i}000000000000000000000000000000000000"),
                        name: format!("Existing.Show.S01E0{i}"),
                        tracker: "https://landof.tv/passkey/announce".into(),
                        ..Default::default()
                    },
                );
            }
            ok_router.register_qbit_backend(qb).await;
        }
        let mut req_valid_3 =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(btn_torrent));
        req_valid_3.instance_id = Some("valid-btn-2".into());
        let added = ok_router.add_transfer(req_valid_3).await.expect(
            "3-instance BTN qBit fleet must accept add_transfer on an existing BTN instance",
        );
        assert_eq!(added.instance_id, "valid-btn-2");
        assert_eq!(ok_adds.load(AtomicOrdering::SeqCst), 1);

        ok_srv.abort();
    }

    #[tokio::test]
    async fn p0_03_faulted_vpn_blocks_add_transfer_and_interface_patch_clears_cached_external_ips()
    {
        use axum::routing::{get, post};
        use std::sync::atomic::AtomicUsize;

        let add_hits = Arc::new(AtomicUsize::new(0));
        let iface_state = Arc::new(StdRwLock::new((
            "wg0".to_string(),
            "disconnected".to_string(),
        )));
        let add_hits_c = Arc::clone(&add_hits);
        let st_prefs = Arc::clone(&iface_state);
        let st_set = Arc::clone(&iface_state);
        let st_xfer = Arc::clone(&iface_state);

        let app = axum::Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route("/api/v2/app/version", get(|| async { "v5.3.1" }))
            .route("/api/v2/app/webapiVersion", get(|| async { "2.16.2" }))
            .route(
                "/api/v2/app/preferences",
                get(move || {
                    let st = Arc::clone(&st_prefs);
                    async move {
                        let (iface, _) = st.read().unwrap().clone();
                        axum::Json(serde_json::json!({
                            "current_network_interface": iface,
                            "current_interface_address": "",
                            "anonymous_mode": false,
                            "dht": false,
                            "pex": false,
                            "lsd": false,
                            "listen_port": 51413
                        }))
                    }
                }),
            )
            .route(
                "/api/v2/app/setPreferences",
                post(move |body: String| {
                    let st = Arc::clone(&st_set);
                    async move {
                        for (k, v) in url::form_urlencoded::parse(body.as_bytes()) {
                            if k == "json" {
                                if let Ok(p) = serde_json::from_str::<serde_json::Value>(&v) {
                                    if let Some(ni) =
                                        p.get("current_network_interface").and_then(|x| x.as_str())
                                    {
                                        st.write().unwrap().0 = ni.to_string();
                                    }
                                }
                            }
                        }
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceList",
                get(|| async {
                    axum::Json(serde_json::json!([
                        { "name": "eth0", "value": "eth0" }
                    ]))
                }),
            )
            .route(
                "/api/v2/app/networkInterfaceAddressList",
                get(|| async { axum::Json(serde_json::json!(["192.168.1.10"])) }),
            )
            .route(
                "/api/v2/transfer/info",
                get(move || {
                    let st = Arc::clone(&st_xfer);
                    async move {
                        let (_, conn) = st.read().unwrap().clone();
                        axum::Json(serde_json::json!({ "connection_status": conn }))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/info",
                get(|| async { axum::Json(serde_json::json!([])) }),
            )
            .route(
                "/api/v2/torrents/add",
                post(move || {
                    let hits = Arc::clone(&add_hits_c);
                    async move {
                        hits.fetch_add(1, AtomicOrdering::SeqCst);
                        "Ok."
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let qb = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("vpn-qbit".into()),
            url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap();

        // Bound interface `wg0` is absent from `networkInterfaceList` -> InterfaceMissing blocks add_transfer with 0 /torrents/add hits.
        let magnet = AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:1111111111111111111111111111111111111111".into(),
        ));
        let err = qb.add_transfer(magnet.clone()).await.unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "unexpected error: {err}"
        );
        assert_eq!(add_hits.load(AtomicOrdering::SeqCst), 0);

        // Bound interface `eth0` exists but connection_status='disconnected' -> BoundDisconnected blocks add_transfer.
        *qb.vpn_cache.write().await = None;
        *iface_state.write().unwrap() = ("eth0".into(), "disconnected".into());
        let err_disc = qb.add_transfer(magnet).await.unwrap_err();
        assert!(
            matches!(err_disc, MonarrError::Policy(_)),
            "unexpected error: {err_disc}"
        );
        assert_eq!(add_hits.load(AtomicOrdering::SeqCst), 0);

        // Clearing `current_network_interface` via patch_safe_preferences flushes cached external IPs immediately.
        {
            let mut st = qb.sync_state.write().await;
            st.full_server_state.last_external_address_v4 = Some("198.51.100.99".into());
            st.full_server_state.last_external_address_v6 = Some("2001:db8::99".into());
        }
        qb.patch_safe_preferences(&serde_json::json!({
            "current_network_interface": "",
            "current_interface_address": ""
        }))
        .await
        .unwrap();
        let st_after = qb.cached_server_state().await;
        assert_eq!(st_after.last_external_address_v4, None);
        assert_eq!(st_after.last_external_address_v6, None);

        srv.abort();
    }

    #[tokio::test]
    async fn transfer_router_enforces_monarr_swarm_four_walls() {
        struct MockBackend {
            kind: TransferBackendKind,
            name: &'static str,
        }

        #[async_trait]
        impl TransferBackend for MockBackend {
            fn kind(&self) -> TransferBackendKind {
                self.kind
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(Vec::new())
            }
            async fn get_transfer(&self, _hash: &str) -> Result<Option<TransferInfo>> {
                Ok(None)
            }
            async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
                Ok(TransferInfo {
                    id: "0123456789abcdef0123456789abcdef01234567".into(),
                    info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
                    name: format!("mock-{}", self.name),
                    backend: self.kind,
                    instance_id: self.name.into(),
                    state: TransferState::Queued,
                    save_path: PathBuf::from("/tmp"),
                    tracker_domain: req.tracker_hint,
                    category: req.category,
                    tags: req.tags,
                    added_at: Utc::now(),
                    ..TransferInfo::default()
                })
            }
            async fn control_transfer(
                &self,
                _hash: &str,
                _action: TransferAction,
                _delete_policy: DeletePolicy,
            ) -> Result<()> {
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }

        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        router
            .register_swarm_backend(Arc::new(MockBackend {
                kind: TransferBackendKind::MonarrSwarm,
                name: "monarr_swarm",
            }))
            .await
            .unwrap();
        router
            .register_backend(Arc::new(MockBackend {
                kind: TransferBackendKind::Qbittorrent,
                name: "qbit-main",
            }))
            .await;

        // Wall 1: tracker routes reject BTN/PTP -> MonarrSwarm and swarm URI -> qBittorrent.
        for bad_domain in ["broadcasthe.net", "landof.tv", "passthepopcorn.me"] {
            assert!(
                router
                    .try_set_tracker_route(bad_domain.into(), TransferBackendKind::MonarrSwarm)
                    .is_err(),
                "must block {bad_domain} -> MonarrSwarm"
            );
        }
        assert!(router
            .try_set_tracker_route(
                "monarr-swarm+https://mirror.example/m/1".into(),
                TransferBackendKind::Qbittorrent
            )
            .is_err());

        // Wall 1: manifest URIs route strictly to MonarrSwarm and cannot mix with BTN/PTP.
        let swarm_req = AddTransferRequest::from_source(TransferSource::Magnet(
            "monarr-swarm+https://mirror.example/m/abc".into(),
        ));
        assert_eq!(
            router.select_backend_kind(&swarm_req),
            TransferBackendKind::MonarrSwarm
        );
        let picked = router.probe_route(&swarm_req).await.unwrap();
        assert_eq!(picked.kind(), TransferBackendKind::MonarrSwarm);

        let mut mix_btn = swarm_req.clone();
        mix_btn.tracker_hint = Some("https://tracker.broadcasthe.net/announce".into());
        assert!(router.probe_route(&mix_btn).await.is_err());

        assert!(validate_strict_private_request_and_metadata(&swarm_req, None).is_err());
        let mut excluded = swarm_req.clone();
        excluded.tags.push("No-Swarm".into());
        assert!(router.probe_route(&excluded).await.is_err());
        assert!(!is_swarm_manifest_uri(&format!(
            "{}é",
            "a".repeat(SWARM_MANIFEST_SCHEME.len() - 1)
        )));
        for bad_manifest in [
            "monarr-swarm+https://tracker.broadcasthe%252enet/m/1",
            r"monarr-swarm+https://safe.example\@landof.tv/m/1",
            "monarr-swarm+https://landof.tv@safe.example/m/1",
            "monarr-swarm+https://tracker.broadcasthe.net/m/1",
            "monarr-swarm+https://tracker.broadcasthe%2enet/m/1",
            "monarr-swarm+https://tracker.broadcasthe.net\\@evil.example/m/1",
            "monarr-swarm+https://LANDOF%2eTV./m/1",
            "monarr-swarm+https://please.passthepopcorn.me/m/1",
            "monarr-swarm+https://please.passthepopcorn%2eme/m/1",
        ] {
            let req = AddTransferRequest::from_source(TransferSource::Magnet(bad_manifest.into()));
            assert!(
                router.probe_route(&req).await.is_err(),
                "must block manifest '{bad_manifest}'"
            );
            let mut named = req;
            named.preferred_backend_name = Some("monarr_swarm".into());
            assert!(
                router.probe_route(&named).await.is_err(),
                "must block named manifest '{bad_manifest}'"
            );
        }

        let mut force_qbit = swarm_req.clone();
        force_qbit.preferred_backend_name = Some("qbit-main".into());
        assert!(router.probe_route(&force_qbit).await.is_err());

        // Wall 1: explicit MonarrSwarm route refuses BTN/PTP/strict trackers.
        for bad_hint in [
            "https://tracker.broadcasthe.net/announce",
            "https://landof.tv/announce",
            "https://please.passthepopcorn.me/announce",
        ] {
            let mut req = AddTransferRequest::from_source(TransferSource::Magnet(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            ));
            req.preferred_backend = Some(TransferBackendKind::MonarrSwarm);
            req.tracker_hint = Some(bad_hint.into());
            assert!(router.probe_route(&req).await.is_err());
        }

        // Wall 2: audit_fleet_egress_ips ignores MonarrSwarm completely.
        let audit = router.audit_fleet_egress_ips().await;
        assert!(
            audit
                .per_instance
                .iter()
                .all(|e| !e.instance_id.eq_ignore_ascii_case("monarr_swarm")),
            "MonarrSwarm must be excluded from BTN/PTP egress audit: {:?}",
            audit.per_instance
        );

        // Ordinary torrents never fall back onto MonarrSwarm when qBittorrent is absent.
        let swarm_only = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::Qbittorrent,
            ..Default::default()
        });
        swarm_only
            .register_swarm_backend(Arc::new(MockBackend {
                kind: TransferBackendKind::MonarrSwarm,
                name: "monarr_swarm",
            }))
            .await
            .unwrap();
        let plain_mag = AddTransferRequest::from_source(TransferSource::Magnet(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
        ));
        assert!(swarm_only.probe_route(&plain_mag).await.is_err());
    }
}
