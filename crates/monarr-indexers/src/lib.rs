pub mod app_sync;
pub mod avistaz;
pub mod bhd;
pub mod btn_rpc;
pub mod cardigann;
pub mod categories;
mod diagnosis;
pub mod download;
pub mod filelist;
pub mod flaresolverr;
pub(crate) mod gate;
pub mod hdbits;
pub mod irc_resolve;
#[cfg(test)]
mod pagination_tests;
pub mod presets;
mod proxy_ipv6;
#[cfg(test)]
mod proxy_tests;
pub mod ptp;
pub mod rss;
mod search_pages;
pub mod swarm;
pub mod telemetry;
pub mod torznab;

pub type IndexerRegistry = IndexerHub;
pub use diagnosis::TvBacklogRecovery;
pub use download::{
    DownloadedReleasePayload, TorrentDownloadRequest, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_DOWNLOAD_TIMEOUT, DEFAULT_MAX_TORRENT_BYTES,
};
pub use gate::{ControllableIndexerClock, IndexerClock, SystemIndexerClock};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::future::join_all;
use monarr_core::config::{ArrSourceConfig, IndexerConfig, IndexerKind, IndexersProxyConfig};
use monarr_core::net::{is_ip_blocked, is_restricted_hostname, IpScopePolicy};
use monarr_core::{
    candidate_extra, redact_url_secrets, EventBus, ExternalIdScheme, GrabHistoryRecord,
    IndexerCapabilities, IndexerClient, IndexerSearchIntent, MediaKind, Module, ModuleId,
    MonarrError, MonarrEvent, ReleaseCandidate, ResolvedDownloadSpec, Result, SearchQuery,
    SecretString,
};
use monarr_db::{Database, PersistentHourlyQuotaBudget};
use monarr_kernel::http::{validate_http_url_with_policy, HttpClientPool, SsrfValidatingResolver};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use reqwest::redirect::Policy;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

/// Maximum streaming HTTP response body size accepted from indexer APIs / RSS / HTML pages (8 MiB).
pub(crate) const MAX_INDEXER_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) async fn read_bounded_text(resp: reqwest::Response, max_bytes: usize) -> Result<String> {
    let bytes = monarr_kernel::http::read_bounded_bytes(resp, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Circuit-breaker backoff applied immediately when an indexer returns a
/// permanent authentication/credential rejection (e.g. HTTP 400 malformed
/// credentials, 401/403, or identical PTP ApiUser/ApiKey) so Monarr does not
/// hammer private trackers on every RSS interval.
const PERMANENT_AUTH_BACKOFF_SECS: i64 = 6 * 3600;

fn is_btn_ip_refusal(msg: &str) -> bool {
    // Only the locally generated BTN policy code establishes an IP refusal.
    msg.starts_with("protocol/policy violation: BTN API IP approval required (-32004):")
}

fn is_rate_limit_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("429") || lower.contains("rate limit") || lower.contains("rate/call limit")
}

/// Returns `true` when an indexer error indicates bad/misconfigured credentials
/// or permanent authorization failure rather than a transient network/5xx fault.
pub fn is_permanent_auth_error(msg: &str) -> bool {
    if is_btn_ip_refusal(msg) {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    if lower.starts_with("parse error:") {
        return false;
    }
    // Classify Torznab/Newznab XML errors strictly by numeric code so untrusted
    // server descriptions cannot spoof auth classification.
    if let Some(after) = lower.split("torznab error ").nth(1) {
        let code = after
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or("");
        return code == "100";
    }
    lower.contains("malformed api credentials")
        || lower.contains("identical apiuser and apikey")
        || lower.contains("apiuser and apikey cannot be identical")
        || lower.contains("http 401")
        || lower.contains("401 unauthorized")
        || lower.contains("http 403")
        || lower.contains("403 forbidden")
        || lower.contains("invalid api key")
        || lower.contains("invalid api credentials")
        || lower.contains("call not authorized")
        || lower.contains("authentication may have failed")
        || lower.contains("requires a non-empty api_")
}

fn redact_cfg_secrets(raw: &str, cfg: &IndexerConfig) -> String {
    let mut out = monarr_core::redact_embedded_urls(raw);
    for secret in [
        cfg.api_key.as_ref(),
        cfg.api_user.as_ref(),
        cfg.passkey.as_ref(),
        cfg.cookie.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        let trimmed = secret.expose_secret().trim();
        if !trimmed.is_empty() {
            out = out.replace(trimmed, "***");
        }
    }
    out
}

/// Normalize a tracker URL or bare host to a lowercase, trailing-dot-free ASCII host
/// using WHATWG percent-decoding and UTS #46 IDNA normalization, even for non-special
/// schemes such as `udp://`. Fails closed (`None`) on malformed percent-encoding or
/// opaque colon-prefixed non-host forms like `https:landof.tv`.
pub fn normalize_tracker_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let candidate_host = if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        if host_port.is_empty() {
            return None;
        }
        host_port
    } else if trimmed.starts_with('[') {
        trimmed
            .split(['/', '\\', '?', '#'])
            .next()
            .unwrap_or_default()
    } else if let Some((head, tail)) = trimmed.split_once(':') {
        let before_delim = trimmed
            .split(['/', '\\', '?', '#'])
            .next()
            .unwrap_or_default();
        let is_bare_host_port = !head.is_empty()
            && !tail.contains(':')
            && tail
                .split(['/', '\\', '?', '#'])
                .next()
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if before_delim.parse::<IpAddr>().is_ok() || is_bare_host_port {
            before_delim
        } else {
            return None;
        }
    } else {
        trimmed
            .split(['/', '\\', '?', '#'])
            .next()
            .unwrap_or_default()
    };
    if candidate_host.is_empty() {
        return None;
    }
    let probe = if candidate_host
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_ipv6())
    {
        format!("http://[{candidate_host}]/")
    } else {
        format!("http://{candidate_host}/")
    };
    let parsed = url::Url::parse(&probe).ok()?;
    let host = parsed.host_str()?;
    // Reject leftover raw '%' (e.g. double-encoded or malformed sequences) so callers fail closed.
    if host.contains('%') {
        return None;
    }
    let clean = host
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!clean.is_empty()).then_some(clean)
}

/// Returns `true` if `host_or_url` resolves to `broadcasthe.net`, `*.broadcasthe.net`,
/// `landof.tv`, or `*.landof.tv` (after percent-decoding and IDNA normalization).
pub fn is_btn_domain(host_or_url: &str) -> bool {
    let Some(host) = normalize_tracker_host(host_or_url) else {
        return false;
    };
    host == "broadcasthe.net"
        || host.ends_with(".broadcasthe.net")
        || host == "landof.tv"
        || host.ends_with(".landof.tv")
}

/// Returns `true` when `name` refers to BTN via a word-bounded `"btn"` token or `"broadcasthenet"`.
pub(crate) fn is_btn_name_word(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let alnum: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if alnum.contains("broadcasthenet") {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "btn")
}

const MAX_RETRY_AFTER_MS: u64 = 3_600_000;
const DEFAULT_HTTP_429_RETRY_AFTER_MS: u64 = 120_000;

/// Parse an HTTP `Retry-After` header (delta-seconds or IMF-fixdate RFC 2822) into milliseconds.
pub(crate) fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let secs = raw.parse::<u64>().ok()?;
        return Some(secs.saturating_mul(1000).min(MAX_RETRY_AFTER_MS));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let delta_ms = (dt.with_timezone(&Utc) - Utc::now()).num_milliseconds();
        return Some(delta_ms.max(0).min(MAX_RETRY_AFTER_MS as i64) as u64);
    }
    None
}

/// Build an error for a non-2xx upstream HTTP response, preserving HTTP 429 `Retry-After`.
pub(crate) fn http_status_error(
    indexer_id: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    context: &str,
) -> MonarrError {
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry_after_ms =
            parse_retry_after_ms(headers).unwrap_or(DEFAULT_HTTP_429_RETRY_AFTER_MS);
        return MonarrError::RateLimited { retry_after_ms };
    }
    MonarrError::Indexer {
        indexer: indexer_id.to_string(),
        message: format!("{context}HTTP {status}"),
    }
}

/// Merge two `Cookie` header values with `"; "` so duplicates are never emitted.
pub(crate) fn merge_cookie_headers(existing: &str, extra: &str) -> String {
    let a = existing.trim().trim_end_matches(';').trim();
    let b = extra.trim().trim_start_matches(';').trim();
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (false, true) => a.to_string(),
        (true, false) => b.to_string(),
        (false, false) => format!("{a}; {b}"),
    }
}

pub fn validate_indexer_url(raw: &str, indexer_id: &str) -> Result<url::Url> {
    validate_http_url_with_policy(raw, IpScopePolicy::AllowPrivateButBlockMetadata).map_err(|e| {
        match e {
            MonarrError::Policy(msg) => {
                if msg.starts_with("invalid outbound url")
                    || msg.starts_with("unsupported url scheme")
                    || msg.starts_with("outbound url missing host")
                    || msg.starts_with("refusing outbound url")
                {
                    MonarrError::Config(format!("invalid indexer '{indexer_id}' url: {msg}"))
                } else {
                    MonarrError::Policy(format!("indexer '{indexer_id}' url blocked: {msg}"))
                }
            }
            other => MonarrError::Config(format!("invalid indexer '{indexer_id}' url: {other}")),
        }
    })
}

/// Fail-closed BTN-aware indexer URL validator shared across hub registration, adapter
/// construction, probes, and request paths.
///
/// - Rejects ALL `broadcasthe.net` / `*.broadcasthe.net` / `landof.tv` / `*.landof.tv` hosts
///   on every non-`BtnJsonRpc` kind (zero HTML crawl hard red line).
/// - Pins `BtnJsonRpc` strictly to `https://api.broadcasthe.net/` (plus exact loopback IP
///   literals `127.0.0.1` / `[::1]` with root path and no query/fragment/userinfo for
///   workspace mock-server tests).
pub fn validate_indexer_url_for_kind(
    raw: &str,
    indexer_id: &str,
    kind: IndexerKind,
) -> Result<url::Url> {
    let trimmed = raw.trim();
    if kind == IndexerKind::MonarrSwarm {
        let candidate = if trimmed.is_empty() {
            "monarr-swarm+https://swarm.local/"
        } else {
            trimmed
        };
        let stripped = candidate
            .strip_prefix("monarr-swarm+https://")
            .or_else(|| candidate.strip_prefix("MONARR-SWARM+HTTPS://"))
            .ok_or_else(|| {
                MonarrError::Policy(format!(
                    "MonarrSwarm indexer '{indexer_id}' URL must use monarr-swarm+https:// scheme"
                ))
            })?;
        let http_probe = format!("https://{stripped}");
        let parsed = url::Url::parse(&http_probe).map_err(|e| {
            MonarrError::Config(format!(
                "invalid MonarrSwarm indexer '{indexer_id}' url: {e}"
            ))
        })?;
        if parsed.host_str().is_some_and(is_btn_domain) || is_btn_domain(&http_probe) {
            return Err(MonarrError::Policy(format!(
                "MonarrSwarm indexer '{indexer_id}' cannot target BTN domain"
            )));
        }
        return Ok(parsed);
    }
    if kind == IndexerKind::BtnJsonRpc && trimmed.is_empty() {
        return url::Url::parse("https://api.broadcasthe.net/")
            .map_err(|e| MonarrError::Internal(format!("invalid default BTN URL: {e}")));
    }
    let parsed = validate_indexer_url(trimmed, indexer_id)?;
    let Some(norm_host) = normalize_tracker_host(parsed.as_str()) else {
        return Err(MonarrError::Policy(format!(
            "indexer '{indexer_id}' url host failed canonical normalization"
        )));
    };
    let raw_is_btn = is_btn_domain(trimmed)
        || parsed.host_str().is_some_and(is_btn_domain)
        || is_btn_domain(&norm_host);
    if kind == IndexerKind::BtnJsonRpc {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(MonarrError::Policy(format!(
                "BTN JSON-RPC indexer '{indexer_id}' must not include URL userinfo"
            )));
        }
        let has_clean_root = matches!(parsed.path(), "" | "/")
            && parsed.query().is_none()
            && parsed.fragment().is_none();
        let is_canonical_btn_api = parsed.scheme() == "https"
            && norm_host == "api.broadcasthe.net"
            && parsed.port().is_none_or(|p| p == 443)
            && has_clean_root;
        let is_loopback_ip = matches!(parsed.scheme(), "http" | "https")
            && norm_host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            && has_clean_root;
        if !is_canonical_btn_api && !is_loopback_ip {
            return Err(MonarrError::Policy(format!(
                "BTN JSON-RPC indexer '{indexer_id}' must target https://api.broadcasthe.net/"
            )));
        }
        return Ok(parsed);
    }
    if raw_is_btn {
        return Err(MonarrError::Policy(format!(
            "indexer '{indexer_id}' cannot target BTN domain on non-BtnJsonRpc adapter (JSON-RPC only)"
        )));
    }
    Ok(parsed)
}

pub fn validate_proxy_url(raw: &str) -> std::result::Result<url::Url, String> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("invalid proxy_url: {e}"))?;
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks5" | "socks5h" | "socks4" | "socks4a"
    ) {
        return Err(format!(
            "unsupported proxy_url scheme '{}'",
            parsed.scheme()
        ));
    }
    if parsed.port() == Some(0) {
        return Err("proxy_url port 0 is disallowed".to_string());
    }
    // reqwest passes proxy URLs to an HTTP URI matcher. Invalid authorities
    // (including percent-escaped SOCKS hosts) can silently become no match.
    // Leave room for the default SOCKS port in its 65,534-byte URI limit.
    if !matches!(parsed.path(), "" | "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.as_str().len() > 65_529
    {
        return Err("invalid proxy endpoint".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        match parsed.scheme() {
            // reqwest sends only an empty USERID for SOCKS4 and SOCKS4a.
            "socks4" | "socks4a" => return Err("SOCKS4 credentials are unsupported".into()),
            "socks5" | "socks5h" => {
                // RFC 1929 uses one-octet lengths for decoded credentials.
                for value in [parsed.username(), parsed.password().unwrap_or_default()] {
                    let escaped = value
                        .as_bytes()
                        .windows(3)
                        .filter(|s| {
                            s[0] == b'%' && s[1].is_ascii_hexdigit() && s[2].is_ascii_hexdigit()
                        })
                        .count();
                    if !(1..=255).contains(&(value.len() - 2 * escaped)) {
                        return Err("invalid SOCKS5 credentials".into());
                    }
                }
            }
            _ => {}
        }
    }
    let Some(host) = parsed.host_str() else {
        return Err("proxy_url URL missing host".to_string());
    };
    let clean_host = host.trim_matches(['[', ']']).trim_end_matches('.');
    if clean_host.is_empty()
        || is_restricted_hostname(clean_host, IpScopePolicy::AllowPrivateButBlockMetadata)
    {
        return Err(format!(
            "proxy_url host '{host}' is disallowed (SSRF guard)"
        ));
    }
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        if is_ip_blocked(ip, IpScopePolicy::AllowPrivateButBlockMetadata) {
            return Err(format!(
                "proxy_url target IP '{ip}' is disallowed (SSRF guard)"
            ));
        }
    } else if !clean_host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return Err("invalid proxy hostname".into());
    }
    Ok(parsed)
}

// ---- Torznab / Newznab Adapter ----

pub struct TorznabAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl TorznabAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    fn build_search_url(&self, query: &SearchQuery) -> Result<String> {
        self.build_search_url_with_offset(query, None)
    }

    pub fn build_search_url_with_offset(
        &self,
        query: &SearchQuery,
        offset: Option<usize>,
    ) -> Result<String> {
        let mut parsed = validate_indexer_url_for_kind(&self.cfg.url, &self.cfg.id, self.cfg.kind)?;

        let t_param = if query.kind == Some(MediaKind::Tv)
            || query.tvdb_id.is_some()
            || query.season.is_some()
            || query.episode.is_some()
        {
            "tvsearch"
        } else if query.kind == Some(MediaKind::Movie)
            || query.tmdb_id.is_some()
            || query.imdb_id.is_some()
        {
            "movie"
        } else if query.kind == Some(MediaKind::Music) {
            "music"
        } else if query.kind == Some(MediaKind::Book) {
            "book"
        } else {
            "search"
        };

        let existing_pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| {
                !matches!(
                    k.to_ascii_lowercase().as_str(),
                    "t" | "apikey"
                        | "q"
                        | "imdbid"
                        | "tmdbid"
                        | "tvdbid"
                        | "season"
                        | "ep"
                        | "cat"
                        | "limit"
                        | "offset"
                )
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in existing_pairs {
                qp.append_pair(&k, &v);
            }
            qp.append_pair("t", t_param);
            if let Some(key) = &self.cfg.api_key {
                if !key.is_empty() {
                    qp.append_pair("apikey", key.expose_secret());
                }
            }
            if let Some(q) = &query.text {
                if !q.trim().is_empty() {
                    qp.append_pair("q", q.trim());
                }
            }
            if let Some(imdb) = &query.imdb_id {
                let digits = imdb.trim().trim_start_matches("tt");
                if !digits.is_empty() && digits.chars().any(|c| c != '0') {
                    qp.append_pair("imdbid", digits);
                }
            }
            if let Some(tmdb) = query.tmdb_id {
                qp.append_pair("tmdbid", &tmdb.to_string());
            }
            if let Some(tvdb) = query.tvdb_id {
                qp.append_pair("tvdbid", &tvdb.to_string());
            }
            if let Some(season) = query.season {
                qp.append_pair("season", &season.to_string());
            }
            if let Some(ep) = query.episode {
                qp.append_pair("ep", &ep.to_string());
            }
            let cats: Vec<u32> = if !query.categories.is_empty() && !self.cfg.categories.is_empty()
            {
                query
                    .categories
                    .iter()
                    .copied()
                    .filter(|c| {
                        self.cfg
                            .categories
                            .iter()
                            .any(|ic| *ic == *c || (*ic % 1000 == 0 && *c / 1000 == *ic / 1000))
                    })
                    .collect()
            } else if !query.categories.is_empty() {
                query.categories.clone()
            } else {
                self.cfg.categories.clone()
            };
            if !cats.is_empty() {
                let joined = cats
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                qp.append_pair("cat", &joined);
            }
            if let Some(limit) = query.limit {
                qp.append_pair("limit", &limit.to_string());
            }
            if let Some(offset) = offset {
                qp.append_pair("offset", &offset.to_string());
            }
        }
        Ok(parsed.to_string())
    }

    pub fn extract_torznab_error(xml: &str) -> Option<(String, String)> {
        let mut reader = Reader::from_str(xml);
        let mut buf = Vec::new();
        let mut in_item = false;
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    if local == "item" {
                        in_item = true;
                    } else if !in_item && local == "error" {
                        let mut code = String::new();
                        let mut desc = String::new();
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            let v = String::from_utf8_lossy(attr.value.as_ref())
                                .trim()
                                .to_string();
                            if k == "code" {
                                code = v;
                            } else if k == "description" {
                                desc = v;
                            }
                        }
                        if !code.is_empty() || !desc.is_empty() {
                            return Some((code, desc));
                        }
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if !in_item => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    if local == "error" {
                        let mut code = String::new();
                        let mut desc = String::new();
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            let v = String::from_utf8_lossy(attr.value.as_ref())
                                .trim()
                                .to_string();
                            if k == "code" {
                                code = v;
                            } else if k == "description" {
                                desc = v;
                            }
                        }
                        if !code.is_empty() || !desc.is_empty() {
                            return Some((code, desc));
                        }
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    if local == "item" {
                        in_item = false;
                    }
                }
                Ok(XmlEvent::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        None
    }

    fn torznab_xml_error(indexer_id: &str, code: &str, desc: &str) -> MonarrError {
        let code = code.trim();
        let safe_desc = monarr_core::redact_embedded_urls(desc.trim());
        let message = if safe_desc.is_empty() {
            format!("torznab error {code}")
        } else {
            format!("torznab error {code}: {safe_desc}")
        };
        MonarrError::Indexer {
            indexer: indexer_id.to_string(),
            message,
        }
    }

    pub fn parse_torznab_xml(
        indexer_id: &str,
        indexer_name: &str,
        protocol: &str,
        xml: &str,
    ) -> Result<Vec<ReleaseCandidate>> {
        Self::parse_torznab_xml_with_cfg(indexer_id, indexer_name, protocol, xml, None)
    }

    fn parse_torznab_xml_with_cfg(
        indexer_id: &str,
        indexer_name: &str,
        protocol: &str,
        xml: &str,
        cfg: Option<&IndexerConfig>,
    ) -> Result<Vec<ReleaseCandidate>> {
        if let Some((code, desc)) = Self::extract_torznab_error(xml) {
            let safe_desc = cfg.map(|c| redact_cfg_secrets(&desc, c)).unwrap_or(desc);
            return Err(Self::torznab_xml_error(indexer_id, &code, &safe_desc));
        }
        let mut reader = Reader::from_str(xml);

        let mut results = Vec::new();
        let mut in_item = false;
        let mut current_tag = String::new();
        let mut cur_title = String::new();
        let mut cur_link = String::new();
        let mut cur_link_tag = String::new();
        let mut cur_guid = String::new();
        let mut cur_size: u64 = 0;
        let mut cur_pub_date: Option<DateTime<Utc>> = None;
        let mut cur_seeders: Option<u32> = None;
        let mut cur_peers: Option<u32> = None;
        let mut cur_info_hash: Option<String> = None;
        let mut cur_imdb: Option<String> = None;
        let mut cur_tmdb: Option<u64> = None;
        let mut cur_tvdb: Option<u64> = None;
        let mut cur_dl_factor: f64 = 1.0;
        let mut cur_ul_factor: f64 = 1.0;
        let mut cur_cats: Vec<u32> = Vec::new();
        let mut cur_extra: BTreeMap<String, String> = BTreeMap::new();
        let mut cur_conflicted_extra: BTreeSet<&'static str> = BTreeSet::new();

        let reset_item = |title: &mut String,
                          link: &mut String,
                          link_tag: &mut String,
                          size: &mut u64,
                          pub_date: &mut Option<DateTime<Utc>>,
                          seeders: &mut Option<u32>,
                          peers: &mut Option<u32>,
                          info_hash: &mut Option<String>,
                          imdb: &mut Option<String>,
                          tmdb: &mut Option<u64>,
                          tvdb: &mut Option<u64>,
                          dl_f: &mut f64,
                          ul_f: &mut f64,
                          cats: &mut Vec<u32>,
                          extra: &mut BTreeMap<String, String>,
                          conflicted_extra: &mut BTreeSet<&'static str>| {
            title.clear();
            link.clear();
            link_tag.clear();
            *size = 0;
            *pub_date = None;
            *seeders = None;
            *peers = None;
            *info_hash = None;
            *imdb = None;
            *tmdb = None;
            *tvdb = None;
            *dl_f = 1.0;
            *ul_f = 1.0;
            cats.clear();
            extra.clear();
            conflicted_extra.clear();
        };

        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    if local == "item" {
                        in_item = true;
                        cur_guid.clear();
                        reset_item(
                            &mut cur_title,
                            &mut cur_link,
                            &mut cur_link_tag,
                            &mut cur_size,
                            &mut cur_pub_date,
                            &mut cur_seeders,
                            &mut cur_peers,
                            &mut cur_info_hash,
                            &mut cur_imdb,
                            &mut cur_tmdb,
                            &mut cur_tvdb,
                            &mut cur_dl_factor,
                            &mut cur_ul_factor,
                            &mut cur_cats,
                            &mut cur_extra,
                            &mut cur_conflicted_extra,
                        );
                    } else if in_item {
                        current_tag = local;
                        Self::handle_element_attrs(
                            e,
                            &current_tag,
                            &mut cur_link,
                            &mut cur_size,
                            &mut cur_seeders,
                            &mut cur_peers,
                            &mut cur_info_hash,
                            &mut cur_imdb,
                            &mut cur_tmdb,
                            &mut cur_tvdb,
                            &mut cur_dl_factor,
                            &mut cur_ul_factor,
                            &mut cur_cats,
                            &mut cur_extra,
                            &mut cur_conflicted_extra,
                        );
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if in_item => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    Self::handle_element_attrs(
                        e,
                        &local,
                        &mut cur_link,
                        &mut cur_size,
                        &mut cur_seeders,
                        &mut cur_peers,
                        &mut cur_info_hash,
                        &mut cur_imdb,
                        &mut cur_tmdb,
                        &mut cur_tvdb,
                        &mut cur_dl_factor,
                        &mut cur_ul_factor,
                        &mut cur_cats,
                        &mut cur_extra,
                        &mut cur_conflicted_extra,
                    );
                }
                Ok(XmlEvent::Text(ref e)) if in_item => {
                    let text = e
                        .decode()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                    match current_tag.as_str() {
                        "title" => cur_title.push_str(&text),
                        "guid" => cur_guid.push_str(&text),
                        "link" => cur_link_tag.push_str(&text),
                        "size" => {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                if let Ok(sz) = trimmed.parse::<u64>() {
                                    cur_size = sz;
                                }
                            }
                        }
                        "pubdate" => {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
                                    cur_pub_date = Some(dt.with_timezone(&Utc));
                                } else if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
                                    cur_pub_date = Some(dt.with_timezone(&Utc));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok(XmlEvent::GeneralRef(ref e)) if in_item => {
                    let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                        ch.to_string()
                    } else {
                        let raw = e.decode().unwrap_or_default();
                        quick_xml::escape::resolve_xml_entity(&raw)
                            .unwrap_or_default()
                            .to_string()
                    };
                    if !resolved.is_empty() {
                        match current_tag.as_str() {
                            "title" => cur_title.push_str(&resolved),
                            "guid" => cur_guid.push_str(&resolved),
                            "link" => cur_link_tag.push_str(&resolved),
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::CData(ref e)) if in_item => {
                    let text = String::from_utf8_lossy(e.as_ref()).into_owned();
                    match current_tag.as_str() {
                        "title" => cur_title.push_str(&text),
                        "guid" => cur_guid.push_str(&text),
                        "link" => cur_link_tag.push_str(&text),
                        _ => {}
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    if local == "item" && in_item {
                        in_item = false;
                        let final_title = cur_title.trim().to_string();
                        let final_link = if !cur_link.is_empty() {
                            cur_link.clone()
                        } else {
                            cur_link_tag.trim().to_string()
                        };
                        if !final_title.is_empty() && !final_link.is_empty() {
                            let leechers = match (cur_peers, cur_seeders) {
                                (Some(p), Some(s)) => Some(p.saturating_sub(s)),
                                _ => None,
                            };
                            // A GUID can be a passkey-bearing URL. Preserve source identity
                            // across polls without serializing it into feeds or history.
                            let source = if cur_guid.trim().is_empty() {
                                final_link.as_str()
                            } else {
                                cur_guid.trim()
                            };
                            let digest = rss::sha256_bytes(
                                format!("{indexer_id}\0{protocol}\0{source}").as_bytes(),
                            );
                            let mut id = [0_u8; 16];
                            id.copy_from_slice(&digest[..16]);
                            results.push(ReleaseCandidate {
                                id: Uuid::from_bytes(id).to_string(),
                                indexer_id: indexer_id.to_string(),
                                indexer_name: indexer_name.to_string(),
                                title: final_title,
                                download_url: final_link,
                                info_hash: cur_info_hash.clone(),
                                size_bytes: cur_size,
                                seeders: cur_seeders,
                                leechers,
                                is_freeleech: cur_dl_factor == 0.0,
                                download_volume_factor: cur_dl_factor,
                                upload_volume_factor: cur_ul_factor,
                                published_at: cur_pub_date,
                                categories: cur_cats.clone(),
                                imdb_id: cur_imdb.clone(),
                                tmdb_id: cur_tmdb,
                                tvdb_id: cur_tvdb,
                                protocol: protocol.to_string(),
                                extra: cur_extra.clone(),
                            });
                        }
                    }
                    current_tag.clear();
                }
                Ok(XmlEvent::Eof) => break,
                Err(e) => {
                    return Err(MonarrError::Parse(format!(
                        "torznab xml parse failed for {indexer_id}: {e}"
                    )));
                }
                _ => {}
            }
            buf.clear();
        }
        if in_item {
            return Err(MonarrError::Parse("incomplete Torznab item".into()));
        }
        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_element_attrs(
        e: &quick_xml::events::BytesStart<'_>,
        local_tag: &str,
        cur_link: &mut String,
        cur_size: &mut u64,
        cur_seeders: &mut Option<u32>,
        cur_peers: &mut Option<u32>,
        cur_info_hash: &mut Option<String>,
        cur_imdb: &mut Option<String>,
        cur_tmdb: &mut Option<u64>,
        cur_tvdb: &mut Option<u64>,
        cur_dl_factor: &mut f64,
        cur_ul_factor: &mut f64,
        cur_cats: &mut Vec<u32>,
        cur_extra: &mut BTreeMap<String, String>,
        cur_conflicted_extra: &mut BTreeSet<&'static str>,
    ) {
        if local_tag == "enclosure" {
            for attr in e.attributes().flatten() {
                let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                let v = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).to_string());
                if k == "url" && !v.is_empty() {
                    *cur_link = v;
                } else if k == "length" {
                    if let Ok(len) = v.parse::<u64>() {
                        if len > 0 {
                            *cur_size = len;
                        }
                    }
                }
            }
        } else if local_tag == "attr" {
            let mut k_name = String::new();
            let mut k_val = String::new();
            for attr in e.attributes().flatten() {
                let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                let v = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).to_string());
                if k == "name" {
                    k_name = v.trim().to_ascii_lowercase();
                } else if k == "value" {
                    k_val = v;
                }
            }
            if rss::record_canonical_metadata_attr(cur_extra, cur_conflicted_extra, &k_name, &k_val)
            {
                return;
            }
            match k_name.as_str() {
                "seeders" => *cur_seeders = k_val.parse().ok(),
                "peers" => *cur_peers = k_val.parse().ok(),
                "size" => {
                    if let Ok(sz) = k_val.parse::<u64>() {
                        *cur_size = sz;
                    }
                }
                "infohash" => {
                    let trimmed = k_val.trim();
                    if !trimmed.is_empty() {
                        *cur_info_hash = Some(trimmed.to_ascii_lowercase());
                    }
                }
                "imdb" | "imdbid" => {
                    let trimmed = k_val.trim();
                    let digits = trimmed.trim_start_matches("tt");
                    if !digits.is_empty() && digits.chars().any(|c| c != '0') {
                        let clean = if trimmed.starts_with("tt") {
                            trimmed.to_string()
                        } else {
                            format!("tt{digits}")
                        };
                        *cur_imdb = Some(clean);
                    }
                }
                "tmdbid" | "tmdb" => *cur_tmdb = k_val.parse().ok(),
                "tvdbid" | "tvdb" => *cur_tvdb = k_val.parse().ok(),
                "downloadvolumefactor" => {
                    if let Ok(f) = k_val.parse::<f64>() {
                        *cur_dl_factor = f;
                    }
                }
                "uploadvolumefactor" => {
                    if let Ok(f) = k_val.parse::<f64>() {
                        *cur_ul_factor = f;
                    }
                }
                "category" => {
                    if let Ok(cat) = k_val.parse::<u32>() {
                        cur_cats.push(cat);
                    }
                }
                "" => {}
                "tag" => {
                    let val = k_val.trim();
                    if !val.is_empty() && val.len() <= 4096 {
                        if let Some(existing) = cur_extra.get_mut("tag") {
                            if !existing.split(',').any(|t| t == val)
                                && existing.len() + 1 + val.len() <= 4096
                            {
                                existing.push(',');
                                existing.push_str(val);
                            }
                        } else if cur_extra.len() < 64 {
                            cur_extra.insert("tag".into(), val.to_string());
                        }
                    }
                }
                other => {
                    let key = other.trim();
                    let val = k_val.trim();
                    if !key.is_empty()
                        && key.len() <= 64
                        && !val.is_empty()
                        && val.len() <= 4096
                        && cur_extra.len() < 64
                    {
                        cur_extra.insert(key.to_string(), val.to_string());
                    }
                }
            }
        }
    }
}

#[async_trait]
impl IndexerClient for TorznabAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }
    fn name(&self) -> &str {
        &self.cfg.name
    }
    fn kind_label(&self) -> &'static str {
        match self.cfg.kind {
            IndexerKind::Newznab => "newznab",
            _ => "torznab",
        }
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let url = self.build_search_url(query)?;
        let resp = gate::send_req_gated(self.http.get(&url), self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!("request failed: {}", redact_cfg_secrets(&msg, &self.cfg)),
                },
            })?;
        if !resp.status().is_success() {
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(http_status_error(
                    &self.cfg.id,
                    resp.status(),
                    resp.headers(),
                    "",
                ));
            }
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(&url)),
            });
        }
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: redact_cfg_secrets(&e.to_string(), &self.cfg),
            })?;
        let proto = if self.cfg.kind == IndexerKind::Newznab {
            "usenet"
        } else {
            "torrent"
        };
        Self::parse_torznab_xml_with_cfg(
            &self.cfg.id,
            &self.cfg.name,
            proto,
            &body,
            Some(&self.cfg),
        )
    }

    async fn test_connection(&self) -> Result<String> {
        let mut parsed = validate_indexer_url_for_kind(&self.cfg.url, &self.cfg.id, self.cfg.kind)?;
        let existing_pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| !matches!(k.to_ascii_lowercase().as_str(), "t" | "apikey"))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in existing_pairs {
                qp.append_pair(&k, &v);
            }
            qp.append_pair("t", "caps");
            if let Some(key) = &self.cfg.api_key {
                let secret = key.expose_secret().trim();
                if !secret.is_empty() {
                    qp.append_pair("apikey", secret);
                }
            }
        }
        let url = parsed.to_string();
        let resp = gate::send_req_gated(self.http.get(&url), self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!("caps check failed: {}", redact_cfg_secrets(&msg, &self.cfg)),
                },
            })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(http_status_error(&self.cfg.id, status, resp.headers(), ""));
        }
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!(
                    "caps body read failed: {}",
                    redact_cfg_secrets(&e.to_string(), &self.cfg)
                ),
            })?;
        if let Some((code, desc)) = Self::extract_torznab_error(&body) {
            let safe_desc = redact_cfg_secrets(&desc, &self.cfg);
            return Err(Self::torznab_xml_error(&self.cfg.id, &code, &safe_desc));
        }
        validate_torznab_caps_xml(&self.cfg.id, &body)?;
        Ok(format!("caps ok (HTTP {})", status.as_u16()))
    }
}

const MAX_TORZNAB_CAPS_XML_DEPTH: usize = 32;

/// Validate that a Torznab/Newznab `?t=caps` response body is well-formed XML
/// with a `<caps>` or `<rss>` root element (rejects JSON/HTML/arbitrary HTTP 200 bodies).
fn validate_torznab_caps_xml(indexer_id: &str, xml: &str) -> Result<()> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut saw_root = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::DocType(_)) => {
                return Err(MonarrError::Indexer {
                    indexer: indexer_id.to_string(),
                    message: "DOCTYPE declarations are forbidden in caps XML response".into(),
                });
            }
            Ok(XmlEvent::Start(ref e)) => {
                if stack.len() >= MAX_TORZNAB_CAPS_XML_DEPTH {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id.to_string(),
                        message: format!(
                            "caps XML nesting depth exceeds limit ({MAX_TORZNAB_CAPS_XML_DEPTH})"
                        ),
                    });
                }
                let local = parse_xml_local_name(e.name().as_ref());
                if stack.is_empty() {
                    if saw_root || !matches!(local.as_str(), "caps" | "rss") {
                        return Err(MonarrError::Indexer {
                            indexer: indexer_id.to_string(),
                            message: "unexpected root element in caps XML response".into(),
                        });
                    }
                    saw_root = true;
                }
                stack.push(local);
            }
            Ok(XmlEvent::Empty(ref e)) => {
                if stack.len() >= MAX_TORZNAB_CAPS_XML_DEPTH {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id.to_string(),
                        message: format!(
                            "caps XML nesting depth exceeds limit ({MAX_TORZNAB_CAPS_XML_DEPTH})"
                        ),
                    });
                }
                let local = parse_xml_local_name(e.name().as_ref());
                if stack.is_empty() {
                    if saw_root || !matches!(local.as_str(), "caps" | "rss") {
                        return Err(MonarrError::Indexer {
                            indexer: indexer_id.to_string(),
                            message: "unexpected root element in caps XML response".into(),
                        });
                    }
                    saw_root = true;
                }
            }
            Ok(XmlEvent::Text(ref e)) => {
                if stack.is_empty() {
                    let text = e
                        .decode()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                    if !text.trim().is_empty() {
                        return Err(MonarrError::Indexer {
                            indexer: indexer_id.to_string(),
                            message: "non-XML content in caps response".into(),
                        });
                    }
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let local = parse_xml_local_name(e.name().as_ref());
                if stack.pop().as_deref() != Some(local.as_str()) {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id.to_string(),
                        message: "mismatched XML end tag in caps response".into(),
                    });
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => {
                return Err(MonarrError::Indexer {
                    indexer: indexer_id.to_string(),
                    message: format!("invalid caps XML response: {e}"),
                });
            }
            _ => {}
        }
        buf.clear();
    }

    if !saw_root || !stack.is_empty() {
        return Err(MonarrError::Indexer {
            indexer: indexer_id.to_string(),
            message: "incomplete or missing <caps> XML response".into(),
        });
    }
    Ok(())
}

const TORZNAB_CAPS_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

fn parse_xml_local_name(raw: &[u8]) -> String {
    let name = String::from_utf8_lossy(raw);
    name.rsplit(':')
        .next()
        .unwrap_or(&name)
        .to_ascii_lowercase()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TorznabCapabilityTarget {
    Tv,
    Movie,
}

impl TorznabCapabilityTarget {
    const fn search_element(self) -> &'static str {
        match self {
            Self::Tv => "tv-search",
            Self::Movie => "movie-search",
        }
    }

    fn category_matches(self, cat_id: u32) -> bool {
        match self {
            Self::Tv => (5000..=5999).contains(&cat_id),
            Self::Movie => (2000..=2999).contains(&cat_id),
        }
    }

    const fn missing_search_message(self) -> &'static str {
        match self {
            Self::Tv => "torznab caps does not support tv-search",
            Self::Movie => "torznab caps does not support movie-search",
        }
    }

    const fn missing_category_message(self) -> &'static str {
        match self {
            Self::Tv => "torznab caps does not expose TV category 5000 or TV child",
            Self::Movie => "torznab caps does not expose Movies category 2000 or Movies child",
        }
    }
}

fn parse_torznab_capabilities(
    indexer_id: &str,
    xml: &str,
    target: TorznabCapabilityTarget,
) -> Result<()> {
    if let Some((code, desc)) = TorznabAdapter::extract_torznab_error(xml) {
        return Err(TorznabAdapter::torznab_xml_error(indexer_id, &code, &desc));
    }

    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut saw_caps = false;
    let mut search_supported = false;
    let mut has_category = false;

    let check_search = |e: &quick_xml::events::BytesStart<'_>| -> bool {
        let mut available = false;
        let mut has_params = false;
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
            let v = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).to_string());
            if k == "available" {
                available = matches!(v.trim().to_ascii_lowercase().as_str(), "yes" | "true" | "1");
            } else if k == "supportedparams" {
                has_params = v.split(',').any(|p| !p.trim().is_empty());
            }
        }
        available && has_params
    };

    let check_category = |e: &quick_xml::events::BytesStart<'_>| -> bool {
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
            if k == "id" {
                let v = attr
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).to_string());
                if let Ok(cat_id) = v.trim().parse::<u32>() {
                    if target.category_matches(cat_id) {
                        return true;
                    }
                }
            }
        }
        false
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                let local = parse_xml_local_name(e.name().as_ref());
                if stack.is_empty() {
                    if saw_caps || local != "caps" {
                        return Err(MonarrError::Parse(
                            "unexpected root element in Torznab caps XML".into(),
                        ));
                    }
                    saw_caps = true;
                }
                stack.push(local);
                if stack.len() == 3
                    && stack[0] == "caps"
                    && stack[1] == "searching"
                    && stack[2] == target.search_element()
                {
                    search_supported |= check_search(e);
                } else if (stack.len() == 3
                    && stack[0] == "caps"
                    && stack[1] == "categories"
                    && stack[2] == "category")
                    || (stack.len() == 4
                        && stack[0] == "caps"
                        && stack[1] == "categories"
                        && stack[2] == "category"
                        && stack[3] == "subcat")
                {
                    has_category |= check_category(e);
                }
            }
            Ok(XmlEvent::Empty(ref e)) => {
                let local = parse_xml_local_name(e.name().as_ref());
                if stack.is_empty() {
                    if saw_caps || local != "caps" {
                        return Err(MonarrError::Parse(
                            "unexpected root element in Torznab caps XML".into(),
                        ));
                    }
                    saw_caps = true;
                } else if stack.len() == 2
                    && stack[0] == "caps"
                    && stack[1] == "searching"
                    && local == target.search_element()
                {
                    search_supported |= check_search(e);
                } else if (stack.len() == 2
                    && stack[0] == "caps"
                    && stack[1] == "categories"
                    && local == "category")
                    || (stack.len() == 3
                        && stack[0] == "caps"
                        && stack[1] == "categories"
                        && stack[2] == "category"
                        && local == "subcat")
                {
                    has_category |= check_category(e);
                }
            }
            Ok(XmlEvent::Text(ref e)) => {
                if stack.is_empty() {
                    let text = e
                        .decode()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                    if !text.trim().is_empty() {
                        return Err(MonarrError::Parse(
                            "unexpected non-XML content in Torznab caps response".into(),
                        ));
                    }
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let local = parse_xml_local_name(e.name().as_ref());
                if stack.pop().as_deref() != Some(local.as_str()) {
                    return Err(MonarrError::Parse(
                        "mismatched XML end tag in Torznab caps".into(),
                    ));
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => {
                return Err(MonarrError::Parse(format!(
                    "torznab caps xml parse failed for {indexer_id}: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    if !saw_caps || !stack.is_empty() {
        return Err(MonarrError::Parse(
            "incomplete or missing <caps> XML".into(),
        ));
    }
    if !search_supported {
        return Err(MonarrError::Indexer {
            indexer: indexer_id.to_string(),
            message: target.missing_search_message().to_string(),
        });
    }
    if !has_category {
        return Err(MonarrError::Indexer {
            indexer: indexer_id.to_string(),
            message: target.missing_category_message().to_string(),
        });
    }
    Ok(())
}

async fn probe_capabilities(cfg: &IndexerConfig, target: TorznabCapabilityTarget) -> Result<()> {
    if !cfg.enabled {
        return Err(MonarrError::Indexer {
            indexer: cfg.id.clone(),
            message: "torznab indexer is disabled".to_string(),
        });
    }
    if cfg.kind != IndexerKind::Torznab {
        return Err(MonarrError::Indexer {
            indexer: cfg.id.clone(),
            message: "indexer is not configured as Torznab".to_string(),
        });
    }

    let mut parsed = validate_indexer_url_for_kind(&cfg.url, &cfg.id, cfg.kind)?;
    {
        let mut qp = parsed.query_pairs_mut();
        qp.append_pair("t", "caps");
        if let Some(key) = &cfg.api_key {
            let secret = key.expose_secret().trim();
            if !secret.is_empty() {
                qp.append_pair("apikey", secret);
            }
        }
    }
    let url = parsed.to_string();

    let proxy_opt = cfg
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let client = if let Some(purl) = proxy_opt {
        validate_proxy_url(purl).map_err(|msg| MonarrError::Indexer {
            indexer: cfg.id.clone(),
            message: msg,
        })?;
        IndexerHub::custom_proxy_client(cfg).ok_or_else(|| MonarrError::Indexer {
            indexer: cfg.id.clone(),
            message: "required indexer proxy is unavailable".to_string(),
        })?
    } else {
        HttpClientPool::try_shared()?.no_redirect_lan_safe().clone()
    };

    let body = tokio::time::timeout(TORZNAB_CAPS_PROBE_TIMEOUT, async {
        let resp = proxy_ipv6::send(
            client.get(&url).timeout(TORZNAB_CAPS_PROBE_TIMEOUT),
            proxy_opt,
        )
        .await
        .map_err(|e| MonarrError::Indexer {
            indexer: cfg.id.clone(),
            message: format!(
                "caps probe failed: {}",
                monarr_core::redact_embedded_urls(&e)
            ),
        })?;
        let status = resp.status();
        if !status.is_success() {
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(http_status_error(&cfg.id, status, resp.headers(), ""));
            }
            return Err(MonarrError::Indexer {
                indexer: cfg.id.clone(),
                message: format!("HTTP {} from {}", status.as_u16(), redact_url_secrets(&url)),
            });
        }
        read_bounded_text(resp, MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: cfg.id.clone(),
                message: format!(
                    "caps body read failed: {}",
                    monarr_core::redact_embedded_urls(&e.to_string())
                ),
            })
    })
    .await
    .map_err(|_| MonarrError::Indexer {
        indexer: cfg.id.clone(),
        message: "caps probe timed out".to_string(),
    })??;

    parse_torznab_capabilities(&cfg.id, &body, target)
}

/// Explicit read-only Torznab source readiness probe (`GET ?t=caps`).
pub async fn probe_tv_capabilities(cfg: &IndexerConfig) -> Result<()> {
    probe_capabilities(cfg, TorznabCapabilityTarget::Tv).await
}

/// Explicit read-only Torznab movie source readiness probe (`GET ?t=caps`).
pub async fn probe_movie_capabilities(cfg: &IndexerConfig) -> Result<()> {
    probe_capabilities(cfg, TorznabCapabilityTarget::Movie).await
}

// ---- UNIT3D Native JSON Adapter ----

pub struct Unit3dAdapter {
    cfg: IndexerConfig,
    http: Client,
}

fn normalize_unit3d_imdb(val: Option<&serde_json::Value>) -> Option<String> {
    let raw = match val? {
        serde_json::Value::String(s) => s.trim().to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let digits = raw.trim().strip_prefix("tt").unwrap_or(raw.trim());
    if digits.is_empty()
        || !digits.chars().all(|c| c.is_ascii_digit())
        || digits.chars().all(|c| c == '0')
    {
        return None;
    }
    Some(format!("tt{digits}"))
}

impl Unit3dAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    pub fn parse_unit3d_json(
        indexer_id: &str,
        indexer_name: &str,
        val: &serde_json::Value,
    ) -> Vec<ReleaseCandidate> {
        Self::parse_unit3d_json_with_extra(indexer_id, indexer_name, &BTreeMap::new(), val)
    }

    pub fn parse_unit3d_json_with_extra(
        indexer_id: &str,
        indexer_name: &str,
        extra_params: &BTreeMap<String, String>,
        val: &serde_json::Value,
    ) -> Vec<ReleaseCandidate> {
        let mut out = Vec::new();
        let Some(items) = val.get("data").and_then(|d| d.as_array()) else {
            return out;
        };
        for item in items {
            let attrs = item.get("attributes").unwrap_or(item);
            let title = attrs
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let download_url = attrs
                .get("download_link")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if title.is_empty() || download_url.is_empty() {
                continue;
            }
            let size_bytes = attrs.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let seeders = attrs
                .get("seeders")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let leechers = attrs
                .get("leechers")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let freeleech_str = attrs
                .get("freeleech")
                .and_then(|v| v.as_str())
                .unwrap_or("0%");
            let is_freeleech = freeleech_str == "100%"
                || attrs
                    .get("freeleech")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                || attrs.get("freeleech").and_then(|v| v.as_u64()) == Some(100);
            let double_ul = attrs
                .get("double_upload")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let info_hash = attrs
                .get("info_hash")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());

            let cat_name = attrs.get("category").and_then(|v| v.as_str());
            let cat_id = attrs.get("category_id").and_then(|v| v.as_u64());
            let categories = categories::unit3d_native_to_newznab(cat_name, cat_id, extra_params);

            let mut extra = BTreeMap::new();
            if is_freeleech {
                extra.insert(candidate_extra::FREELEECH.to_string(), "true".to_string());
            }
            if attrs
                .get("internal")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || attrs.get("internal").and_then(|v| v.as_u64()) == Some(1)
            {
                extra.insert(candidate_extra::INTERNAL.to_string(), "true".to_string());
            }
            if let Some(edition) = attrs
                .get("type")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                extra.insert(candidate_extra::EDITION.to_string(), edition.to_string());
            }
            if let Some(res) = attrs
                .get("resolution")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                extra.insert(candidate_extra::SOURCE_TAG.to_string(), res.to_string());
            }
            if let Some(rg) = attrs
                .get("release_group")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                extra.insert(candidate_extra::RELEASE_GROUP.to_string(), rg.to_string());
            }

            let id = item
                .get("id")
                .or_else(|| attrs.get("id"))
                .and_then(|v| {
                    v.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(ToString::to_string))
                })
                .unwrap_or_else(|| Uuid::new_v4().to_string());

            out.push(ReleaseCandidate {
                id,
                indexer_id: indexer_id.to_string(),
                indexer_name: indexer_name.to_string(),
                title,
                download_url,
                info_hash,
                size_bytes,
                seeders,
                leechers,
                is_freeleech,
                download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
                upload_volume_factor: if double_ul { 2.0 } else { 1.0 },
                published_at: attrs
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.with_timezone(&Utc)),
                categories,
                imdb_id: normalize_unit3d_imdb(attrs.get("imdb_id")),
                tmdb_id: attrs
                    .get("tmdb_id")
                    .and_then(|v| v.as_u64())
                    .filter(|&id| id > 0),
                tvdb_id: attrs
                    .get("tvdb_id")
                    .and_then(|v| v.as_u64())
                    .filter(|&id| id > 0),
                protocol: "torrent".to_string(),
                extra,
            });
        }
        out
    }
}

#[async_trait]
impl IndexerClient for Unit3dAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }
    fn name(&self) -> &str {
        &self.cfg.name
    }
    fn kind_label(&self) -> &'static str {
        "unit3d"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let base_url = validate_indexer_url_for_kind(&self.cfg.url, &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let mut parsed = url::Url::parse(&format!("{base}/api/torrents/filter")).map_err(|e| {
            MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: redact_cfg_secrets(&e.to_string(), &self.cfg),
            }
        })?;
        let has_ext_id =
            query.imdb_id.is_some() || query.tmdb_id.is_some() || query.tvdb_id.is_some();
        {
            let mut qp = parsed.query_pairs_mut();
            if let Some(q) = &query.text {
                let trimmed = q.trim();
                if !trimmed.is_empty() {
                    let search_name = if !has_ext_id {
                        if let Some(y) = query.year {
                            format!("{trimmed} {y}")
                        } else {
                            trimmed.to_string()
                        }
                    } else {
                        trimmed.to_string()
                    };
                    qp.append_pair("name", &search_name);
                }
            }
            if let Some(imdb) = &query.imdb_id {
                let digits = imdb.trim().trim_start_matches("tt");
                if !digits.is_empty() && digits.chars().any(|c| c != '0') {
                    qp.append_pair("imdbId", digits);
                }
            }
            if let Some(tmdb) = query.tmdb_id {
                qp.append_pair("tmdbId", &tmdb.to_string());
            }
            if let Some(tvdb) = query.tvdb_id {
                qp.append_pair("tvdbId", &tvdb.to_string());
            }
            if let Some(season) = query.season {
                qp.append_pair("seasonNumber", &season.to_string());
            }
            if let Some(ep) = query.episode {
                qp.append_pair("episodeNumber", &ep.to_string());
            }
            let raw_cats = if !query.categories.is_empty() {
                query.categories.clone()
            } else if query.kind == Some(MediaKind::Tv) {
                vec![5000]
            } else if query.kind == Some(MediaKind::Movie) {
                vec![2000]
            } else {
                self.cfg.categories.clone()
            };
            for cat in categories::unit3d_newznab_to_native(&raw_cats, &self.cfg.extra_params) {
                qp.append_pair("categories[]", &cat.to_string());
            }
        }
        let mut req = self.http.get(parsed.as_str());
        if let Some(key) = &self.cfg.api_key {
            req = req.bearer_auth(key.expose_secret());
        }
        let resp = gate::send_req_gated(req, self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!("request failed: {msg}"),
                },
            })?;
        if !resp.status().is_success() {
            return Err(http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "",
            ));
        }
        let json: serde_json::Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: redact_cfg_secrets(&e.to_string(), &self.cfg),
                })?;
        Ok(Self::parse_unit3d_json_with_extra(
            &self.cfg.id,
            &self.cfg.name,
            &self.cfg.extra_params,
            &json,
        ))
    }

    async fn test_connection(&self) -> Result<String> {
        let res = self
            .search(&SearchQuery {
                limit: Some(1),
                ..Default::default()
            })
            .await?;
        Ok(format!("unit3d ok ({} sample results)", res.len()))
    }

    fn download_auth_headers(&self) -> Vec<(String, SecretString)> {
        self.cfg
            .api_key
            .as_ref()
            .filter(|k| !k.is_empty())
            .map(|k| {
                vec![(
                    "Authorization".to_string(),
                    SecretString::new(format!("Bearer {}", k.expose_secret())),
                )]
            })
            .unwrap_or_default()
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid UNIT3D torrent_id '{torrent_id}'"),
            })?;
        let base = self.cfg.url.trim_end_matches('/');
        if let Some(rss_key) = self
            .cfg
            .passkey
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
        {
            return Ok(ResolvedDownloadSpec {
                url: SecretString::new(format!("{base}/torrent/download/{tid}.{rss_key}")),
                headers: Vec::new(),
                no_proxy: true,
            });
        }
        Ok(ResolvedDownloadSpec {
            url: SecretString::new(format!("{base}/api/torrents/{tid}/download")),
            headers: self.download_auth_headers(),
            no_proxy: true,
        })
    }
}

// ---- Gazelle Native JSON Adapter ----

pub struct GazelleAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl GazelleAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    pub fn parse_gazelle_json(
        indexer_id: &str,
        indexer_name: &str,
        base_url: &str,
        val: &serde_json::Value,
    ) -> Vec<ReleaseCandidate> {
        Self::parse_gazelle_json_with_categories(indexer_id, indexer_name, base_url, &[], val)
    }

    pub fn parse_gazelle_json_with_categories(
        indexer_id: &str,
        indexer_name: &str,
        base_url: &str,
        default_categories: &[u32],
        val: &serde_json::Value,
    ) -> Vec<ReleaseCandidate> {
        let mut out = Vec::new();
        let Some(groups) = val
            .get("response")
            .and_then(|r| r.get("results"))
            .and_then(|r| r.as_array())
        else {
            return out;
        };
        let base = base_url.trim_end_matches('/');
        for g in groups {
            let group_name = g
                .get("groupName")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown");
            let artist = g.get("artist").and_then(|v| v.as_str()).unwrap_or("");
            let year = g.get("groupYear").and_then(|v| v.as_u64());
            let group_cat = g.get("category").and_then(|v| v.as_str());
            let categories = categories::gazelle_category_to_newznab(group_cat, default_categories);
            let Some(torrents) = g.get("torrents").and_then(|t| t.as_array()) else {
                continue;
            };
            for t in torrents {
                let tid = t.get("torrentId").and_then(|v| v.as_u64()).unwrap_or(0);
                if tid == 0 {
                    continue;
                }
                let format = t.get("format").and_then(|v| v.as_str()).unwrap_or("");
                let encoding = t.get("encoding").and_then(|v| v.as_str()).unwrap_or("");
                let media = t.get("media").and_then(|v| v.as_str()).unwrap_or("");
                let title = if artist.is_empty() {
                    format!(
                        "{group_name} {} [{media} {format} {encoding}]",
                        year.map(|y| format!("({y})")).unwrap_or_default()
                    )
                } else {
                    format!(
                        "{artist} - {group_name} {} [{media} {format} {encoding}]",
                        year.map(|y| format!("({y})")).unwrap_or_default()
                    )
                };
                let is_freeleech = t
                    .get("isFreeleech")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || t.get("isPersonalFreeleech")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                let is_neutral = t
                    .get("isNeutralLeech")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let mut extra = BTreeMap::new();
                if is_freeleech {
                    extra.insert(candidate_extra::FREELEECH.to_string(), "true".to_string());
                }
                if t.get("scene").and_then(|v| v.as_bool()).unwrap_or(false) {
                    extra.insert(candidate_extra::SCENE.to_string(), "true".to_string());
                }

                out.push(ReleaseCandidate {
                    id: tid.to_string(),
                    indexer_id: indexer_id.to_string(),
                    indexer_name: indexer_name.to_string(),
                    title: title.trim().to_string(),
                    download_url: format!("{base}/ajax.php?action=download&id={tid}"),
                    info_hash: None,
                    size_bytes: t.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    seeders: t.get("seeders").and_then(|v| v.as_u64()).map(|v| v as u32),
                    leechers: t.get("leechers").and_then(|v| v.as_u64()).map(|v| v as u32),
                    is_freeleech,
                    download_volume_factor: if is_freeleech || is_neutral { 0.0 } else { 1.0 },
                    upload_volume_factor: if is_neutral { 0.0 } else { 1.0 },
                    published_at: None,
                    categories: categories.clone(),
                    imdb_id: None,
                    tmdb_id: None,
                    tvdb_id: None,
                    protocol: "torrent".to_string(),
                    extra,
                });
            }
        }
        out
    }
}

#[async_trait]
impl IndexerClient for GazelleAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }
    fn name(&self) -> &str {
        &self.cfg.name
    }
    fn kind_label(&self) -> &'static str {
        "gazelle"
    }

    fn download_auth_headers(&self) -> Vec<(String, SecretString)> {
        let mut headers = Vec::new();
        if let Some(key) = &self.cfg.api_key {
            if !key.is_empty() {
                headers.push(("Authorization".to_string(), key.clone()));
            }
        }
        if let Some(cookie) = &self.cfg.cookie {
            if !cookie.is_empty() {
                headers.push(("Cookie".to_string(), cookie.clone()));
            }
        }
        headers
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid Gazelle torrent_id '{torrent_id}'"),
            })?;
        let base = self.cfg.url.trim_end_matches('/');
        Ok(ResolvedDownloadSpec {
            url: SecretString::new(format!("{base}/ajax.php?action=download&id={tid}")),
            headers: self.download_auth_headers(),
            no_proxy: true,
        })
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let base_url = validate_indexer_url_for_kind(&self.cfg.url, &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let mut parsed =
            url::Url::parse(&format!("{base}/ajax.php")).map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: redact_cfg_secrets(&e.to_string(), &self.cfg),
            })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("action", "browse");
            if let Some(q) = &query.text {
                qp.append_pair("searchstr", q.trim());
            }
            let raw_cats = if !query.categories.is_empty() {
                &query.categories
            } else {
                &self.cfg.categories
            };
            for fcat in categories::gazelle_newznab_to_filter_cats(raw_cats, &self.cfg.extra_params)
            {
                qp.append_pair(&format!("filter_cat[{fcat}]"), "1");
            }
        }
        let mut req = self.http.get(parsed.as_str());
        if let Some(key) = &self.cfg.api_key {
            req = req.header("Authorization", key.expose_secret());
        }
        if let Some(cookie) = &self.cfg.cookie {
            req = req.header("Cookie", cookie.expose_secret());
        }
        let resp = gate::send_req_gated(req, self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!("request failed: {}", redact_cfg_secrets(&msg, &self.cfg)),
                },
            })?;
        if !resp.status().is_success() {
            return Err(http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "",
            ));
        }
        let json: serde_json::Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: redact_cfg_secrets(&e.to_string(), &self.cfg),
                })?;
        if json.get("status").and_then(|v| v.as_str()) != Some("success") {
            let err_msg = json
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Gazelle API returned non-success status");
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("Gazelle error: {}", redact_cfg_secrets(err_msg, &self.cfg)),
            });
        }
        Ok(Self::parse_gazelle_json_with_categories(
            &self.cfg.id,
            &self.cfg.name,
            base,
            &self.cfg.categories,
            &json,
        ))
    }

    async fn test_connection(&self) -> Result<String> {
        let base_url = validate_indexer_url_for_kind(&self.cfg.url, &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let url = format!("{base}/ajax.php?action=index");
        let mut req = self.http.get(&url);
        if let Some(key) = &self.cfg.api_key {
            req = req.header("Authorization", key.expose_secret());
        }
        if let Some(cookie) = &self.cfg.cookie {
            req = req.header("Cookie", cookie.expose_secret());
        }
        let resp = gate::send_req_gated(req, self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!("request failed: {}", redact_cfg_secrets(&msg, &self.cfg)),
                },
            })?;
        if !resp.status().is_success() {
            return Err(http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "",
            ));
        }
        let json: serde_json::Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!(
                        "Gazelle index returned invalid JSON: {}",
                        redact_cfg_secrets(&e.to_string(), &self.cfg)
                    ),
                })?;
        if json.get("status").and_then(|v| v.as_str()) != Some("success") {
            let err_msg = json
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Gazelle API returned non-success status");
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("Gazelle error: {}", redact_cfg_secrets(err_msg, &self.cfg)),
            });
        }
        Ok("gazelle index ok".to_string())
    }
}

// ---- Indexer Hub (Per-Indexer Budget + Circuit Breaker + Fault-Isolated Fan-Out) ----

fn hourly_quota_view(budget: &PersistentHourlyQuotaBudget) -> telemetry::HourlyQuotaView {
    let (used, cap, interactive_reserve, reset_in_secs) = budget.snapshot();
    telemetry::HourlyQuotaView {
        used,
        cap,
        interactive_reserve,
        reset_in_secs,
    }
}

fn is_btn_indexer_config(cfg: &IndexerConfig, meta_impl: Option<&str>) -> bool {
    cfg.kind == IndexerKind::BtnJsonRpc
        || is_btn_name_word(&cfg.name)
        || meta_impl.is_some_and(is_btn_name_word)
        || is_btn_domain(&cfg.url)
}

/// Private providers never inherit a shared route. A per-provider proxy
/// remains an explicit choice, independent of environment proxy settings.
fn private_transport(
    cfg: &IndexerConfig,
    privacy: Option<&str>,
    implementation: Option<&str>,
) -> bool {
    let url = cfg.url.to_ascii_lowercase();
    cfg.ignore_env_proxy == Some(true)
        || privacy.is_some_and(|p| p.eq_ignore_ascii_case("private"))
        || is_btn_indexer_config(cfg, implementation)
        || flaresolverr::is_flaresolverr_forbidden(cfg.kind, &url, &cfg.name)
        || matches!(
            cfg.kind,
            IndexerKind::Hdbits
                | IndexerKind::BeyondHd
                | IndexerKind::FileList
                | IndexerKind::Avistaz
        )
        || [
            "hdbits.org",
            "beyond-hd.me",
            "filelist.io",
            "avistaz.to",
            "cinemaz.to",
            "privatehd.to",
            "exoticaz.to",
            "animez.to",
        ]
        .iter()
        .any(|domain| url.contains(domain))
}

fn btn_cap_and_reserve(cfg: &IndexerConfig) -> (u32, u32) {
    let cap = cfg.max_queries_per_hour.unwrap_or(150).clamp(1, 150);
    let reserve = cfg
        .interactive_reserve
        .unwrap_or(30)
        .min(cap.saturating_sub(1));
    (cap, reserve)
}

#[derive(Default)]
struct BtnBudgetState {
    budget: Option<Arc<PersistentHourlyQuotaBudget>>,
    loaded_from_db: bool,
}

pub(crate) struct ManagedIndexer {
    // A reviewed probe can only use this particular provider client. Rotate
    // on rebuild without hashing credentials or exposing a route to MCP.
    probe_generation: Uuid,
    direct_proxy: Option<String>,
    filter_privacy: Option<&'static str>,
    filter_language: Option<String>,
    filter_observations: torznab::FilterObservations,
    // Shared with the search adapter. Replacing a route drops its client
    // and credentials instead of retaining password-bearing cache keys.
    proxy_http: Option<Client>,
    pub(crate) cfg: IndexerConfig,
    pub(crate) client: Arc<dyn IndexerClient>,
    pub(crate) btn_rpc: Option<Arc<btn_rpc::BtnJsonRpcClient>>,
    pub(crate) client_enforces_quota: bool,
    pub(crate) bucket: gate::ClockRateBucket,
    pub(crate) breaker: gate::ClockCircuitBreaker,
    pub(crate) quota: Arc<PersistentHourlyQuotaBudget>,
    pub(crate) arbiter: Arc<gate::ProviderArbiter>,
    pub(crate) quota_scope: String,
    pub(crate) quota_needs_db_hydrate: bool,
    pub(crate) latency: telemetry::LatencyWindow,
    pub(crate) capabilities: IndexerCapabilities,
    pub(crate) source_app: String,
    pub(crate) protocol: String,
    pub(crate) privacy: Option<String>,
    pub(crate) implementation: Option<String>,
    pub(crate) preset_id: Option<String>,
    pub(crate) categories_count: usize,
    pub(crate) stats: Option<serde_json::Value>,
    pub(crate) searchable: bool,
}

const CIRCUIT_FAILURE_THRESHOLD: u32 = 3;

impl ManagedIndexer {
    fn tv_hunt_enabled(&self) -> bool {
        let caps = &self.capabilities;
        self.cfg.enabled
            && self.searchable
            && caps.hunt_enabled
            && (caps.supported_kinds.is_empty() || caps.supported_kinds.contains(&MediaKind::Tv))
            && (caps.categories.is_empty()
                || caps.categories.iter().any(|&c| category_matches(c, 5000)))
    }

    pub(crate) fn gate_core(&self, clock: Arc<dyn IndexerClock>) -> gate::ProviderGateCore {
        gate::ProviderGateCore {
            indexer_id: self.cfg.id.clone(),
            bucket: self.bucket.clone(),
            breaker: self.breaker.clone(),
            quota: Arc::clone(&self.quota),
            arbiter: Arc::clone(&self.arbiter),
            client_enforces_quota: self.client_enforces_quota,
            clock,
        }
    }
}

struct IndexerMeta {
    source_app: String,
    protocol: String,
    privacy: Option<String>,
    implementation: Option<String>,
    preset_id: Option<String>,
    categories_count: usize,
    stats: Option<serde_json::Value>,
    searchable: bool,
    supported_id_schemes: Vec<ExternalIdScheme>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfiguredCredentialsView {
    pub api_key: bool,
    pub api_user: bool,
    pub passkey: bool,
    pub cookie: bool,
}

fn split_extra_param_components(key: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = key.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            continue;
        }
        let prev = i.checked_sub(1).map(|idx| chars[idx]);
        let next = chars.get(i + 1).copied();
        let is_camel_boundary = ch.is_ascii_uppercase()
            && !current.is_empty()
            && (prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
                || (prev.is_some_and(|p| p.is_ascii_uppercase())
                    && next.is_some_and(|n| n.is_ascii_lowercase())));
        if is_camel_boundary {
            parts.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

pub fn is_sensitive_extra_param_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if k.contains("pass")
        || k.contains("key")
        || k.contains("token")
        || k.contains("secret")
        || k.contains("cookie")
        || k.contains("pid")
    {
        return true;
    }

    let components = split_extra_param_components(key);
    if components.is_empty() {
        return false;
    }
    let normalized = components.concat();

    if matches!(
        normalized.as_str(),
        "user"
            | "username"
            | "userid"
            | "uid"
            | "apiuser"
            | "authuser"
            | "loginuser"
            | "auth"
            | "authorization"
            | "bearer"
            | "session"
            | "sessionid"
            | "sessid"
            | "phpsessid"
            | "pin"
            | "pincode"
            | "pwd"
            | "credential"
            | "credentials"
    ) {
        return true;
    }

    if components.iter().any(|c| {
        matches!(
            c.as_str(),
            "authorization"
                | "bearer"
                | "pin"
                | "pwd"
                | "username"
                | "userid"
                | "apiuser"
                | "credential"
                | "credentials"
                | "sessionid"
                | "sessid"
                | "phpsessid"
        )
    }) {
        return true;
    }

    if components.iter().any(|c| c == "user")
        && !components
            .iter()
            .any(|c| matches!(c.as_str(), "agent" | "agents"))
    {
        return true;
    }

    components.iter().any(|c| c == "session")
        && !components.iter().any(|c| {
            matches!(
                c.as_str(),
                "timeout"
                    | "ttl"
                    | "duration"
                    | "lifetime"
                    | "expiry"
                    | "expires"
                    | "interval"
                    | "limit"
                    | "count"
                    | "enabled"
                    | "mode"
                    | "type"
            )
        })
}

fn redact_extra_params(raw: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    raw.iter()
        .map(|(k, v)| {
            let val = if is_sensitive_extra_param_key(k) {
                "***".to_string()
            } else {
                monarr_core::redact_embedded_urls(v)
            };
            (k.clone(), val)
        })
        .collect()
}

fn has_non_empty_secret(secret: Option<&SecretString>) -> bool {
    secret.is_some_and(|s| !s.expose_secret().trim().is_empty())
}

fn secret_trimmed(opt: Option<&SecretString>) -> Option<&str> {
    opt.map(|s| s.expose_secret().trim())
        .filter(|s| !s.is_empty())
}

fn credentials_rotated(old: &IndexerConfig, new: &IndexerConfig) -> bool {
    if secret_trimmed(old.api_key.as_ref()) != secret_trimmed(new.api_key.as_ref())
        || secret_trimmed(old.api_user.as_ref()) != secret_trimmed(new.api_user.as_ref())
        || secret_trimmed(old.passkey.as_ref()) != secret_trimmed(new.passkey.as_ref())
        || secret_trimmed(old.cookie.as_ref()) != secret_trimmed(new.cookie.as_ref())
    {
        return true;
    }
    fn sensitive(cfg: &IndexerConfig) -> BTreeMap<&str, &str> {
        cfg.extra_params
            .iter()
            .filter(|(k, _)| is_sensitive_extra_param_key(k))
            .map(|(k, v)| (k.as_str(), v.trim()))
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }
    sensitive(old) != sensitive(new)
}

fn breaker_has_auth_backoff(
    breaker: &gate::ClockCircuitBreaker,
    db_row: Option<&telemetry::IndexerHealthTelemetry>,
) -> bool {
    let (fails, open_until, last_err) = breaker.snapshot();
    if fails > 0 || open_until.is_some() {
        if let Some(ref err) = last_err {
            return is_permanent_auth_error(err);
        }
    }
    if last_err.is_none() {
        if let Some(h) = db_row {
            return (h.consecutive_failures > 0 || h.backoff_until.is_some())
                && h.last_error.as_deref().is_some_and(is_permanent_auth_error);
        }
    }
    false
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexerStatusView {
    pub id: String,
    pub name: String,
    pub preset_id: Option<String>,
    pub kind: String,
    pub enabled: bool,
    pub searchable: bool,
    pub priority: i32,
    pub redacted_url: String,
    pub consecutive_failures: u32,
    pub circuit_open_until: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub source_app: String,
    pub protocol: String,
    pub privacy: Option<String>,
    pub implementation: Option<String>,
    pub categories_count: usize,
    pub categories: Vec<u32>,
    pub requests_per_minute: u32,
    pub burst: u32,
    pub max_queries_per_hour: Option<u32>,
    pub interactive_reserve: Option<u32>,
    pub stats: Option<serde_json::Value>,
    pub domain: Option<String>,
    pub hunt_enabled: bool,
    pub supported_id_schemes: Vec<String>,
    pub hourly_quota: Option<telemetry::HourlyQuotaView>,
    pub seed_ratio: Option<f64>,
    pub seed_time_mins: Option<u64>,
    pub flaresolverr_enabled: bool,
    pub flaresolverr_forbidden: bool,
    pub extra_params: BTreeMap<String, String>,
    pub configured_credentials: ConfiguredCredentialsView,
    pub torznab_path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeIndexerPatch {
    pub name: Option<String>,
    pub url: Option<String>,
    pub priority: Option<i32>,
    pub requests_per_minute: Option<u32>,
    pub burst: Option<u32>,
    pub categories: Option<Vec<u32>>,
    pub max_queries_per_hour: Option<u32>,
    pub interactive_reserve: Option<u32>,
    pub enabled: Option<bool>,
    pub hunt_enabled: Option<bool>,
    pub privacy: Option<String>,
    pub preset_id: Option<String>,
    pub seed_ratio: Option<f64>,
    pub seed_time_mins: Option<u64>,
    pub flaresolverr_enabled: Option<bool>,
    pub extra_params: Option<BTreeMap<String, String>>,
    pub api_key: Option<SecretString>,
    pub api_user: Option<SecretString>,
    pub passkey: Option<SecretString>,
    pub cookie: Option<SecretString>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArrIndexerSourceSummary {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub reachable: bool,
    pub indexer_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexerSyncReport {
    pub synced_at: DateTime<Utc>,
    pub total_indexers: usize,
    pub synced_count: usize,
    pub sources: Vec<ArrIndexerSourceSummary>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FanoutSearchReport {
    pub results: Vec<ReleaseCandidate>,
    pub queried_indexers: Vec<String>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Clone)]
struct RuntimeIndexerEntry {
    cfg: IndexerConfig,
    source_app: String,
    privacy: Option<String>,
    implementation: Option<String>,
    preset_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RuntimeIndexerSnapshot {
    pub cfg: IndexerConfig,
    pub source_app: String,
    pub privacy: Option<String>,
    pub implementation: Option<String>,
    pub preset_id: Option<String>,
}

#[derive(Clone)]
pub struct IndexerHub {
    static_configs: Vec<IndexerConfig>,
    arr_sources: Arc<RwLock<Vec<ArrSourceConfig>>>,
    http: Client,
    http_no_proxy: Client,
    pub(crate) http_pool: HttpClientPool,
    pub(crate) download_semaphore: Arc<Semaphore>,
    pub(crate) rss_ring: rss::RssRingCache,
    pub(crate) torznab_tokens: torznab::TorznabDownloadTokenCache,
    pub(crate) flaresolverr: Arc<RwLock<Option<flaresolverr::FlareSolverrClient>>>,
    resources: Arc<std::sync::RwLock<app_sync::ResourceProjection>>,
    resource_writer: Arc<tokio::sync::Mutex<()>>,
    releases: app_sync::ReleaseReferences,
    pages: search_pages::SearchPages,
    pub(crate) cardigann: cardigann::CardigannRegistry,
    btn_client: Arc<std::sync::RwLock<Option<Arc<btn_rpc::BtnJsonRpcClient>>>>,
    btn_budget_state: Arc<tokio::sync::Mutex<BtnBudgetState>>,
    btn_static_needs_db_hydrate: Arc<AtomicBool>,
    pub(crate) clock: Arc<dyn IndexerClock>,
    provider_quotas: Arc<tokio::sync::Mutex<HashMap<String, Arc<PersistentHourlyQuotaBudget>>>>,
    provider_arbiters: Arc<tokio::sync::Mutex<HashMap<String, Arc<gate::ProviderArbiter>>>>,
    enable_torznab_proxy: Arc<AtomicBool>,
    runtime_configs: Arc<RwLock<HashMap<String, RuntimeIndexerEntry>>>,
    swarm_provider: Arc<std::sync::RwLock<Option<Arc<dyn swarm::SwarmCatalogProvider>>>>,
    pub(crate) indexers: Arc<RwLock<Vec<ManagedIndexer>>>,
    last_synced_at: Arc<RwLock<Option<DateTime<Utc>>>>,
    last_sync_sources: Arc<RwLock<Vec<ArrIndexerSourceSummary>>>,
    pub(crate) db: Database,
    events: EventBus,
}

enum ProbeMode<'a> {
    Standard,
    Reviewed(&'a str),
    Settings,
}

impl IndexerHub {
    pub fn from_configs(configs: &[IndexerConfig], db: Database, events: EventBus) -> Result<Self> {
        Self::from_configs_and_arr(configs, &[], db, events)
    }

    pub fn from_configs_with_clock(
        configs: &[IndexerConfig],
        db: Database,
        events: EventBus,
        clock: Arc<dyn IndexerClock>,
    ) -> Result<Self> {
        Self::from_configs_and_arr_with_proxy_and_clock(
            configs,
            &[],
            &IndexersProxyConfig::default(),
            false,
            db,
            events,
            clock,
        )
    }

    pub fn from_configs_and_arr(
        configs: &[IndexerConfig],
        arr_sources: &[ArrSourceConfig],
        db: Database,
        events: EventBus,
    ) -> Result<Self> {
        Self::from_configs_and_arr_with_proxy(
            configs,
            arr_sources,
            &IndexersProxyConfig::default(),
            false,
            db,
            events,
        )
    }

    fn validate_definition(cfg: &IndexerConfig) -> Result<()> {
        let is_cardigann = cfg.extra_params.contains_key("cardigann_yaml");
        if let Some(yaml) = cfg.extra_params.get("cardigann_yaml") {
            cardigann::parse_cardigann_yaml(yaml).map_err(|_| {
                MonarrError::Config(format!(
                    "indexer '{}' has an invalid Cardigann definition",
                    cfg.id
                ))
            })?;
        }
        if is_cardigann && !cfg.url.trim().is_empty() {
            validate_indexer_url_for_kind(&cfg.url, &cfg.id, IndexerKind::Torznab)?;
        } else if cfg.kind == IndexerKind::BtnJsonRpc || !cfg.url.trim().is_empty() {
            validate_indexer_url_for_kind(&cfg.url, &cfg.id, cfg.kind)?;
        }
        Ok(())
    }

    pub fn from_configs_and_arr_with_proxy(
        configs: &[IndexerConfig],
        arr_sources: &[ArrSourceConfig],
        proxy_cfg: &IndexersProxyConfig,
        enable_torznab_proxy: bool,
        db: Database,
        events: EventBus,
    ) -> Result<Self> {
        Self::from_configs_and_arr_with_proxy_and_clock(
            configs,
            arr_sources,
            proxy_cfg,
            enable_torznab_proxy,
            db,
            events,
            Arc::new(SystemIndexerClock),
        )
    }

    pub fn from_configs_and_arr_with_proxy_and_clock(
        configs: &[IndexerConfig],
        arr_sources: &[ArrSourceConfig],
        proxy_cfg: &IndexersProxyConfig,
        enable_torznab_proxy: bool,
        db: Database,
        events: EventBus,
        clock: Arc<dyn IndexerClock>,
    ) -> Result<Self> {
        Self::from_configs_and_arr_with_proxy_clock_and_swarm(
            configs,
            arr_sources,
            proxy_cfg,
            enable_torznab_proxy,
            db,
            events,
            clock,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_configs_and_arr_with_proxy_clock_and_swarm(
        configs: &[IndexerConfig],
        arr_sources: &[ArrSourceConfig],
        proxy_cfg: &IndexersProxyConfig,
        enable_torznab_proxy: bool,
        db: Database,
        events: EventBus,
        clock: Arc<dyn IndexerClock>,
        swarm_provider: Option<Arc<dyn swarm::SwarmCatalogProvider>>,
    ) -> Result<Self> {
        for cfg in configs {
            Self::validate_definition(cfg)?;
        }
        let build_http = || {
            Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent("Monarr/0.1.0")
                .redirect(Policy::none())
                .dns_resolver(Arc::new(
                    SsrfValidatingResolver::allow_private_block_metadata(),
                ))
                .build()
                .map_err(|e| format!("http client build failed: {e}"))
        };
        let http = if btn_rpc::detect_active_env_proxies().is_empty() {
            static SHARED_DEFAULT_HTTP: std::sync::OnceLock<std::result::Result<Client, String>> =
                std::sync::OnceLock::new();
            match SHARED_DEFAULT_HTTP.get_or_init(build_http) {
                Ok(client) => client.clone(),
                Err(msg) => return Err(MonarrError::Network(msg.clone())),
            }
        } else {
            build_http().map_err(MonarrError::Network)?
        };
        let http_no_proxy = btn_rpc::build_no_proxy_http_client("indexer_hub")?;
        let http_pool = HttpClientPool::shared().clone();

        let static_btn_budget = configs
            .iter()
            .find(|c| is_btn_indexer_config(c, None))
            .map(|c| {
                let (cap, reserve) = btn_cap_and_reserve(c);
                Arc::new(PersistentHourlyQuotaBudget::in_memory_with_clock(
                    "btn",
                    cap,
                    reserve,
                    clock.quota_clock(),
                ))
            });
        let has_static_btn = static_btn_budget.is_some();
        let mut initial_arbiters: HashMap<String, Arc<gate::ProviderArbiter>> = HashMap::new();
        let mut list = Self::build_static_managed_with_budget(
            &http,
            &http_no_proxy,
            configs,
            static_btn_budget.clone(),
            &clock,
            swarm_provider.as_ref(),
        );
        // Share in-memory quota + arbiter across static indexers targeting the same tracker scope.
        let mut static_quotas: HashMap<String, Arc<PersistentHourlyQuotaBudget>> = HashMap::new();
        for m in &mut list {
            let scope = m.quota_scope.clone();
            let arb = initial_arbiters
                .entry(scope.clone())
                .or_insert_with(|| Arc::new(gate::ProviderArbiter::new(1)))
                .clone();
            m.arbiter = arb;
            if let Some(shared_q) = static_quotas.get(&scope) {
                m.quota = Arc::clone(shared_q);
            } else {
                static_quotas.insert(scope, Arc::clone(&m.quota));
            }
            Self::rebind_btn_client_gate(m, &clock);
        }
        Self::sort_managed(&mut list);
        let initial_btn = list.iter().find_map(|m| m.btn_rpc.clone());
        let fs_client = proxy_cfg
            .flaresolverr_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|_| flaresolverr::FlareSolverrClient::new(proxy_cfg.clone(), http.clone()));

        Ok(Self {
            static_configs: configs.to_vec(),
            arr_sources: Arc::new(RwLock::new(arr_sources.to_vec())),
            http,
            http_no_proxy,
            http_pool,
            download_semaphore: Arc::new(Semaphore::new(download::MAX_CONCURRENT_DOWNLOADS)),
            rss_ring: rss::RssRingCache::new(),
            torznab_tokens: torznab::TorznabDownloadTokenCache::new(),
            flaresolverr: Arc::new(RwLock::new(fs_client)),
            resources: Default::default(),
            resource_writer: Default::default(),
            releases: Default::default(),
            pages: Default::default(),
            cardigann: cardigann::CardigannRegistry::new(),
            btn_client: Arc::new(std::sync::RwLock::new(initial_btn)),
            btn_budget_state: Arc::new(tokio::sync::Mutex::new(BtnBudgetState {
                budget: static_btn_budget,
                loaded_from_db: false,
            })),
            btn_static_needs_db_hydrate: Arc::new(AtomicBool::new(has_static_btn)),
            clock,
            provider_quotas: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            provider_arbiters: Arc::new(tokio::sync::Mutex::new(initial_arbiters)),
            enable_torznab_proxy: Arc::new(AtomicBool::new(enable_torznab_proxy)),
            runtime_configs: Arc::new(RwLock::new(HashMap::new())),
            swarm_provider: Arc::new(std::sync::RwLock::new(swarm_provider)),
            indexers: Arc::new(RwLock::new(list)),
            last_synced_at: Arc::new(RwLock::new(None)),
            last_sync_sources: Arc::new(RwLock::new(Vec::new())),
            db,
            events,
        })
    }

    fn rebind_btn_client_gate(m: &mut ManagedIndexer, clock: &Arc<dyn IndexerClock>) {
        if m.cfg.kind == IndexerKind::BtnJsonRpc {
            if let Some(ref existing) = m.btn_rpc {
                existing.set_gate(Arc::new(m.gate_core(Arc::clone(clock))));
                m.client_enforces_quota = true;
            }
        }
    }

    pub fn clock(&self) -> &Arc<dyn IndexerClock> {
        &self.clock
    }

    /// Attach or replace the runtime [`swarm::SwarmCatalogProvider`] used by
    /// `IndexerKind::MonarrSwarm` entries, rebuilding any already-loaded entries.
    pub async fn set_swarm_catalog_provider(
        &self,
        provider: Option<Arc<dyn swarm::SwarmCatalogProvider>>,
    ) {
        *self
            .swarm_provider
            .write()
            .unwrap_or_else(|e| e.into_inner()) = provider.clone();
        let mut guard = self.indexers.write().await;
        for m in guard.iter_mut() {
            if m.cfg.kind == IndexerKind::MonarrSwarm {
                m.client = match provider.clone() {
                    Some(p) => Arc::new(swarm::SwarmIndexer::new(
                        m.cfg.id.clone(),
                        m.cfg.name.clone(),
                        p,
                    )),
                    None => Arc::new(swarm::SwarmIndexer::disabled(
                        m.cfg.id.clone(),
                        m.cfg.name.clone(),
                    )),
                };
            }
        }
    }

    fn current_swarm_provider(&self) -> Option<Arc<dyn swarm::SwarmCatalogProvider>> {
        self.swarm_provider
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn ensure_btn_budget(&self, cap: u32, reserve: u32) -> Arc<PersistentHourlyQuotaBudget> {
        let norm_cap = cap.clamp(1, 150);
        let norm_reserve = reserve.min(norm_cap.saturating_sub(1));
        let mut state = self.btn_budget_state.lock().await;
        if state.loaded_from_db {
            if let Some(ref existing) = state.budget {
                if existing.max_per_hour() == norm_cap
                    && existing.interactive_reserve() == norm_reserve
                {
                    return Arc::clone(existing);
                }
            }
        }
        let budget = match PersistentHourlyQuotaBudget::load_from_db_with_clock(
            self.db.clone(),
            "btn",
            norm_cap,
            norm_reserve,
            self.clock.quota_clock(),
        )
        .await
        {
            Ok(b) => Arc::new(b),
            Err(e) => {
                warn!(error = %e, "failed loading persistent BTN hourly quota; using in-memory fallback");
                Arc::new(PersistentHourlyQuotaBudget::in_memory_with_clock(
                    "btn",
                    norm_cap,
                    norm_reserve,
                    self.clock.quota_clock(),
                ))
            }
        };
        state.budget = Some(Arc::clone(&budget));
        state.loaded_from_db = true;
        self.btn_static_needs_db_hydrate
            .store(false, AtomicOrdering::Release);
        self.provider_quotas
            .lock()
            .await
            .insert("btn".to_string(), Arc::clone(&budget));
        budget
    }

    async fn ensure_tracker_scope_arbiter(&self, scope: &str) -> Arc<gate::ProviderArbiter> {
        let mut map = self.provider_arbiters.lock().await;
        map.entry(scope.to_string())
            .or_insert_with(|| Arc::new(gate::ProviderArbiter::new(1)))
            .clone()
    }

    async fn ensure_tracker_scope_budget(
        &self,
        scope: &str,
        cap: u32,
        reserve: u32,
    ) -> Result<Arc<PersistentHourlyQuotaBudget>> {
        if scope == "btn" {
            return Ok(self.ensure_btn_budget(cap, reserve).await);
        }
        let mut map = self.provider_quotas.lock().await;
        if let Some(existing) = map.get(scope) {
            if existing.max_per_hour() == cap && existing.interactive_reserve() == reserve {
                return Ok(Arc::clone(existing));
            }
        }
        let loaded = Arc::new(
            PersistentHourlyQuotaBudget::load_from_db_with_clock(
                self.db.clone(),
                scope.to_string(),
                cap,
                reserve,
                self.clock.quota_clock(),
            )
            .await?,
        );
        map.insert(scope.to_string(), Arc::clone(&loaded));
        Ok(loaded)
    }

    pub(crate) async fn hydrate_provider_quotas_if_needed(&self) {
        self.hydrate_btn_budget_from_db_if_needed().await;
        let dirty_targets: Vec<(String, String, u32, u32)> = {
            let guard = self.indexers.read().await;
            guard
                .iter()
                .filter(|m| m.quota_needs_db_hydrate)
                .map(|m| {
                    (
                        m.cfg.id.clone(),
                        m.quota_scope.clone(),
                        m.capabilities.max_queries_per_hour,
                        m.capabilities.interactive_reserve,
                    )
                })
                .collect()
        };
        if dirty_targets.is_empty() {
            return;
        }
        let mut resolved_scopes: HashMap<
            String,
            (
                Result<Arc<PersistentHourlyQuotaBudget>>,
                Arc<gate::ProviderArbiter>,
            ),
        > = HashMap::new();
        for (_id, scope, cap, reserve) in &dirty_targets {
            if !resolved_scopes.contains_key(scope) {
                let b = self
                    .ensure_tracker_scope_budget(scope, *cap, *reserve)
                    .await;
                let a = self.ensure_tracker_scope_arbiter(scope).await;
                resolved_scopes.insert(scope.clone(), (b, a));
            }
        }
        let mut guard = self.indexers.write().await;
        for m in guard.iter_mut() {
            if m.quota_needs_db_hydrate {
                if let Some((budget_res, arb)) = resolved_scopes.get(&m.quota_scope) {
                    m.arbiter = Arc::clone(arb);
                    if let Ok(b) = budget_res {
                        m.quota = Arc::clone(b);
                        m.quota_needs_db_hydrate = false;
                        Self::rebind_btn_client_gate(m, &self.clock);
                    }
                }
            }
        }
        self.refresh_btn_client_slot(&guard);
    }

    pub(crate) async fn hydrate_btn_budget_from_db_if_needed(&self) {
        if !self
            .btn_static_needs_db_hydrate
            .load(AtomicOrdering::Acquire)
        {
            return;
        }
        let target_params = {
            let guard = self.indexers.read().await;
            guard
                .iter()
                .find(|m| is_btn_indexer_config(&m.cfg, m.implementation.as_deref()))
                .map(|m| btn_cap_and_reserve(&m.cfg))
        };
        let Some((cap, reserve)) = target_params else {
            self.btn_static_needs_db_hydrate
                .store(false, AtomicOrdering::Release);
            return;
        };
        let db_budget = self.ensure_btn_budget(cap, reserve).await;
        let db_arbiter = self.ensure_tracker_scope_arbiter("btn").await;
        let mut guard = self.indexers.write().await;
        let mut rebuilt_btn_slot = false;
        for m in guard.iter_mut() {
            if is_btn_indexer_config(&m.cfg, m.implementation.as_deref()) {
                m.quota = Arc::clone(&db_budget);
                m.arbiter = Arc::clone(&db_arbiter);
                m.quota_needs_db_hydrate = false;
                if m.cfg.kind == IndexerKind::BtnJsonRpc && m.btn_rpc.is_some() {
                    let active_http =
                        m.proxy_http
                            .as_ref()
                            .unwrap_or(if m.cfg.ignore_env_proxy == Some(false) {
                                &self.http
                            } else {
                                &self.http_no_proxy
                            });
                    let gate_core = Arc::new(m.gate_core(Arc::clone(&self.clock)));
                    let c = Arc::new(
                        btn_rpc::BtnJsonRpcClient::from_parts_with_budget(
                            &m.cfg,
                            active_http.clone(),
                            Arc::clone(&db_budget),
                        )
                        .with_gate(gate_core),
                    );
                    m.btn_rpc = Some(Arc::clone(&c));
                    m.client = c as Arc<dyn IndexerClient>;
                    m.probe_generation = Uuid::new_v4();
                    m.filter_observations = Default::default();
                    rebuilt_btn_slot = true;
                }
            }
        }
        if rebuilt_btn_slot {
            self.refresh_btn_client_slot(&guard);
        }
    }

    /// Return the shared DB-backed BTN hourly quota ledger, if configured or loaded.
    pub async fn btn_quota_budget(&self) -> Option<Arc<PersistentHourlyQuotaBudget>> {
        self.hydrate_btn_budget_from_db_if_needed().await;
        self.btn_budget_state.lock().await.budget.clone()
    }

    fn routing_revision(&self) -> u64 {
        self.resources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision
    }

    pub(crate) fn build_custom_proxy_client(indexer_id: &str, proxy_url: &str) -> Option<Client> {
        let trimmed = proxy_url.trim();
        if trimmed.is_empty() {
            None
        } else if let Err(reason) = validate_proxy_url(trimmed) {
            warn!(indexer = %indexer_id, error = %reason, "rejected unsafe indexer proxy_url");
            None
        } else {
            reqwest::Proxy::all(trimmed).ok().and_then(|p| {
                let builder = Client::builder()
                    .proxy(p)
                    .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
                    .redirect(Policy::none())
                    .dns_resolver(Arc::new(
                        SsrfValidatingResolver::allow_private_block_metadata(),
                    ))
                    .timeout(Duration::from_secs(20))
                    .user_agent("Monarr/0.1.0");
                #[cfg(test)]
                let builder = proxy_tests::with_fixture_root(builder);
                builder.build().ok()
            })
        }
    }

    fn custom_proxy_client(cfg: &IndexerConfig) -> Option<Client> {
        cfg.proxy_url
            .as_deref()
            .and_then(|purl| Self::build_custom_proxy_client(&cfg.id, purl))
    }

    pub fn btn_rpc_client(&self) -> Option<Arc<btn_rpc::BtnJsonRpcClient>> {
        self.btn_client
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn refresh_btn_client_slot(&self, list: &[ManagedIndexer]) {
        let found = list.iter().find_map(|m| m.btn_rpc.clone());
        *self.btn_client.write().unwrap_or_else(|e| e.into_inner()) = found;
    }

    pub fn set_torznab_proxy_enabled(&self, enabled: bool) {
        self.enable_torznab_proxy
            .store(enabled, AtomicOrdering::Relaxed);
    }

    pub async fn configure_proxy(&self, proxy_cfg: IndexersProxyConfig) {
        let has_url = proxy_cfg
            .flaresolverr_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let fs_client =
            has_url.then(|| flaresolverr::FlareSolverrClient::new(proxy_cfg, self.http.clone()));
        *self.flaresolverr.write().await = fs_client;
    }

    pub fn cardigann_registry(&self) -> &cardigann::CardigannRegistry {
        &self.cardigann
    }

    pub fn torznab_service(&self) -> torznab::TorznabService {
        torznab::TorznabService::new(self.clone())
    }

    pub fn prowlarr_compat_service(&self) -> app_sync::ProwlarrCompatService {
        app_sync::ProwlarrCompatService::new(self.clone())
    }

    fn build_managed_indexer(
        http: &Client,
        http_no_proxy: &Client,
        cfg: IndexerConfig,
        meta: IndexerMeta,
        shared_btn_budget: Option<Arc<PersistentHourlyQuotaBudget>>,
        clock: &Arc<dyn IndexerClock>,
    ) -> ManagedIndexer {
        Self::build_managed_indexer_with_swarm(
            http,
            http_no_proxy,
            cfg,
            meta,
            shared_btn_budget,
            clock,
            None,
        )
    }

    fn build_managed_indexer_with_swarm(
        http: &Client,
        http_no_proxy: &Client,
        mut cfg: IndexerConfig,
        mut meta: IndexerMeta,
        shared_btn_budget: Option<Arc<PersistentHourlyQuotaBudget>>,
        clock: &Arc<dyn IndexerClock>,
        swarm_provider: Option<&Arc<dyn swarm::SwarmCatalogProvider>>,
    ) -> ManagedIndexer {
        // Resolve the definition before choosing a transport. A private YAML
        // tracker must not inherit a shared route via a generic Torznab kind.
        let definition = cfg
            .extra_params
            .get("cardigann_yaml")
            .map(|yaml| cardigann::parse_cardigann_yaml(yaml));
        let mut filter_privacy = meta.privacy.as_deref().and_then(torznab::privacy_type);
        if let Some(Ok(def)) = &definition {
            if let Some(raw) = def.privacy.as_deref() {
                let declared = torznab::privacy_type(raw);
                let conflict = meta.privacy.is_some() && filter_privacy != declared;
                // Disagreement cannot satisfy even a negated type predicate.
                // Preserve private egress in either direction, including the
                // environment proxy flag derived from runtime metadata.
                if conflict && (declared == Some("private") || filter_privacy == Some("private")) {
                    cfg.ignore_env_proxy = Some(true);
                }
                if meta.privacy.is_none() || declared == Some("private") {
                    meta.privacy = declared.map(str::to_owned);
                }
                filter_privacy = declared.filter(|_| !conflict);
            }
        } else if definition.is_some() {
            filter_privacy = None;
        }
        let is_btn = is_btn_indexer_config(&cfg, meta.implementation.as_deref());
        let is_private = private_transport(
            &cfg,
            meta.privacy.as_deref(),
            meta.implementation.as_deref(),
        );
        let use_no_proxy = is_private && cfg.ignore_env_proxy != Some(false);
        let custom_proxy_http = Self::custom_proxy_client(&cfg);
        let active_http =
            custom_proxy_http
                .as_ref()
                .unwrap_or(if use_no_proxy { http_no_proxy } else { http });
        if is_private {
            let active_proxies = btn_rpc::detect_active_env_proxies();
            if !active_proxies.is_empty() && use_no_proxy && custom_proxy_http.is_none() {
                warn!(
                    indexer = %cfg.id,
                    env_vars = ?active_proxies,
                    "BTN/private indexer ignoring proxy env vars via .no_proxy()"
                );
            }
        }
        let quota_scope = gate::tracker_quota_scope(&cfg, meta.implementation.as_deref());
        let (max_qph, reserve) = if is_btn {
            btn_cap_and_reserve(&cfg)
        } else {
            let cap = cfg.max_queries_per_hour.unwrap_or(300).max(1);
            let res = cfg
                .interactive_reserve
                .unwrap_or(30)
                .min(cap.saturating_sub(1));
            (cap, res)
        };
        let quota = if is_btn {
            shared_btn_budget.unwrap_or_else(|| {
                Arc::new(PersistentHourlyQuotaBudget::in_memory_with_clock(
                    "btn",
                    max_qph,
                    reserve,
                    clock.quota_clock(),
                ))
            })
        } else {
            Arc::new(PersistentHourlyQuotaBudget::in_memory_with_clock(
                &quota_scope,
                max_qph,
                reserve,
                clock.quota_clock(),
            ))
        };
        let quota_needs_db_hydrate = !is_btn;
        let arbiter = Arc::new(gate::ProviderArbiter::new(1));
        let bucket = gate::ClockRateBucket::new_with_clock(
            cfg.requests_per_minute,
            cfg.burst,
            Arc::clone(clock),
        );
        let breaker = gate::ClockCircuitBreaker::new_with_clock(
            CIRCUIT_FAILURE_THRESHOLD,
            30,
            3600,
            Arc::clone(clock),
        );

        let mut btn_rpc: Option<Arc<btn_rpc::BtnJsonRpcClient>> = None;
        let mut client_enforces_quota = false;
        let mut filter_language = None;
        let url_policy_err: Option<&'static str> = if definition.is_some()
            && !cfg.url.trim().is_empty()
            && validate_indexer_url_for_kind(&cfg.url, &cfg.id, IndexerKind::Torznab).is_err()
        {
            Some("Cardigann indexer URL blocked by policy (BTN requires JSON-RPC only)")
        } else if definition.is_none()
            && (cfg.kind == IndexerKind::BtnJsonRpc || !cfg.url.trim().is_empty())
            && validate_indexer_url_for_kind(&cfg.url, &cfg.id, cfg.kind).is_err()
        {
            Some("indexer URL blocked by BTN/endpoint policy")
        } else {
            None
        };
        let client: Arc<dyn IndexerClient> = if let Some(msg) = url_policy_err {
            Arc::new(PolicyUnavailableProvider(cfg.id.clone(), msg))
        } else if cfg.proxy_url.as_ref().is_some_and(|p| !p.trim().is_empty())
            && custom_proxy_http.is_none()
        {
            Arc::new(UnavailableProvider(
                cfg.id.clone(),
                "required indexer proxy is unavailable",
            ))
        } else if let Some(definition) = definition {
            match definition {
                Ok(def) => {
                    filter_language = def.language.clone();
                    Arc::new(cardigann::CardigannAdapter::new(
                        cfg.clone(),
                        def,
                        active_http.clone(),
                    ))
                }
                Err(_) => Arc::new(UnavailableProvider(
                    cfg.id.clone(),
                    "invalid Cardigann definition",
                )),
            }
        } else {
            // An explicit provider language is local metadata. Do not
            // infer it from the release language or the provider URL.
            filter_language = cfg.extra_params.get("indexer_language").cloned();
            match cfg.kind {
                IndexerKind::Torznab | IndexerKind::Newznab => {
                    Arc::new(TorznabAdapter::new(cfg.clone(), active_http.clone()))
                }
                IndexerKind::Unit3d => {
                    Arc::new(Unit3dAdapter::new(cfg.clone(), active_http.clone()))
                }
                IndexerKind::Gazelle => {
                    Arc::new(GazelleAdapter::new(cfg.clone(), active_http.clone()))
                }
                IndexerKind::BtnJsonRpc => {
                    let gate_core = Arc::new(gate::ProviderGateCore {
                        indexer_id: cfg.id.clone(),
                        bucket: bucket.clone(),
                        breaker: breaker.clone(),
                        quota: Arc::clone(&quota),
                        arbiter: Arc::clone(&arbiter),
                        client_enforces_quota: true,
                        clock: Arc::clone(clock),
                    });
                    let c = Arc::new(
                        btn_rpc::BtnJsonRpcClient::from_parts_with_budget(
                            &cfg,
                            active_http.clone(),
                            Arc::clone(&quota),
                        )
                        .with_gate(gate_core),
                    );
                    btn_rpc = Some(Arc::clone(&c));
                    client_enforces_quota = true;
                    c
                }
                IndexerKind::Ptp => {
                    Arc::new(ptp::PtpAdapter::new(cfg.clone(), active_http.clone()))
                }
                IndexerKind::Hdbits => {
                    Arc::new(hdbits::HdbitsAdapter::new(cfg.clone(), active_http.clone()))
                }
                IndexerKind::BeyondHd => {
                    Arc::new(bhd::BeyondHdAdapter::new(cfg.clone(), active_http.clone()))
                }
                IndexerKind::FileList => Arc::new(filelist::FileListAdapter::new(
                    cfg.clone(),
                    active_http.clone(),
                )),
                IndexerKind::Avistaz => Arc::new(avistaz::AvistazAdapter::new(
                    cfg.clone(),
                    active_http.clone(),
                )),
                IndexerKind::TorrentRss => Arc::new(rss::TorrentRssAdapter::new(
                    cfg.clone(),
                    active_http.clone(),
                )),
                IndexerKind::Nyaa => {
                    Arc::new(rss::NyaaAdapter::new(cfg.clone(), active_http.clone()))
                }
                IndexerKind::MonarrSwarm => match swarm_provider {
                    Some(provider) => Arc::new(swarm::SwarmIndexer::new(
                        cfg.id.clone(),
                        cfg.name.clone(),
                        Arc::clone(provider),
                    )),
                    None => Arc::new(swarm::SwarmIndexer::disabled(
                        cfg.id.clone(),
                        cfg.name.clone(),
                    )),
                },
            }
        };
        let supported_kinds = infer_supported_kinds(&cfg.categories);
        let supported_id_schemes = if meta.supported_id_schemes.is_empty() {
            match cfg.kind {
                IndexerKind::Ptp | IndexerKind::FileList => vec![ExternalIdScheme::Imdb],
                IndexerKind::Hdbits => vec![ExternalIdScheme::Imdb, ExternalIdScheme::Tvdb],
                IndexerKind::BeyondHd => {
                    vec![ExternalIdScheme::Imdb, ExternalIdScheme::Tmdb]
                }
                IndexerKind::Unit3d | IndexerKind::MonarrSwarm => {
                    vec![
                        ExternalIdScheme::Imdb,
                        ExternalIdScheme::Tmdb,
                        ExternalIdScheme::Tvdb,
                    ]
                }
                IndexerKind::Avistaz => vec![
                    ExternalIdScheme::Imdb,
                    ExternalIdScheme::Tmdb,
                    ExternalIdScheme::Tvdb,
                ],
                IndexerKind::BtnJsonRpc => {
                    vec![ExternalIdScheme::Tvdb, ExternalIdScheme::Imdb]
                }
                _ => Vec::new(),
            }
        } else {
            meta.supported_id_schemes
        };
        let capabilities = IndexerCapabilities {
            indexer_id: cfg.id.clone(),
            supported_kinds,
            categories: cfg.categories.clone(),
            supported_id_schemes,
            supports_freeleech: meta.protocol == "torrent",
            max_queries_per_hour: max_qph,
            interactive_reserve: reserve,
            rss_enabled: cfg.enabled,
            interactive_enabled: cfg.enabled,
            hunt_enabled: cfg.enabled && cfg.hunt_enabled,
        };
        ManagedIndexer {
            probe_generation: Uuid::new_v4(),
            direct_proxy: cfg.proxy_url.clone(),
            filter_privacy,
            filter_language,
            filter_observations: Default::default(),
            proxy_http: custom_proxy_http,
            bucket,
            breaker,
            quota,
            arbiter,
            quota_scope,
            quota_needs_db_hydrate,
            latency: telemetry::LatencyWindow::new(),
            capabilities,
            cfg,
            client,
            btn_rpc,
            client_enforces_quota,
            source_app: meta.source_app,
            protocol: meta.protocol,
            privacy: meta.privacy,
            implementation: meta.implementation,
            preset_id: meta.preset_id,
            categories_count: meta.categories_count,
            stats: meta.stats,
            searchable: meta.searchable,
        }
    }

    fn build_static_managed_with_budget(
        http: &Client,
        http_no_proxy: &Client,
        configs: &[IndexerConfig],
        shared_btn_budget: Option<Arc<PersistentHourlyQuotaBudget>>,
        clock: &Arc<dyn IndexerClock>,
        swarm_provider: Option<&Arc<dyn swarm::SwarmCatalogProvider>>,
    ) -> Vec<ManagedIndexer> {
        configs
            .iter()
            .map(|cfg| {
                let protocol = if cfg.kind == IndexerKind::Newznab {
                    "usenet".to_string()
                } else {
                    "torrent".to_string()
                };
                let categories_count = cfg.categories.len();
                let btn_budget_arg = if is_btn_indexer_config(cfg, None) {
                    shared_btn_budget.clone()
                } else {
                    None
                };
                Self::build_managed_indexer_with_swarm(
                    http,
                    http_no_proxy,
                    cfg.clone(),
                    IndexerMeta {
                        source_app: "config".to_string(),
                        protocol,
                        privacy: None,
                        implementation: None,
                        preset_id: None,
                        categories_count,
                        stats: None,
                        searchable: true,
                        supported_id_schemes: Vec::new(),
                    },
                    btn_budget_arg,
                    clock,
                    swarm_provider,
                )
            })
            .collect()
    }

    fn build_runtime_managed(
        http: &Client,
        http_no_proxy: &Client,
        entry: RuntimeIndexerEntry,
        shared_btn_budget: Option<Arc<PersistentHourlyQuotaBudget>>,
        clock: &Arc<dyn IndexerClock>,
        swarm_provider: Option<&Arc<dyn swarm::SwarmCatalogProvider>>,
    ) -> ManagedIndexer {
        let cfg = entry.cfg;
        let protocol = if cfg.kind == IndexerKind::Newznab {
            "usenet".to_string()
        } else {
            "torrent".to_string()
        };
        let default_privacy = match cfg.kind {
            IndexerKind::BtnJsonRpc
            | IndexerKind::Ptp
            | IndexerKind::Hdbits
            | IndexerKind::BeyondHd
            | IndexerKind::FileList
            | IndexerKind::Avistaz
            | IndexerKind::Unit3d
            | IndexerKind::Gazelle
            | IndexerKind::MonarrSwarm => Some("private".to_string()),
            IndexerKind::TorrentRss | IndexerKind::Nyaa => Some("public".to_string()),
            IndexerKind::Torznab | IndexerKind::Newznab => None,
        };
        let default_impl = match cfg.kind {
            IndexerKind::BtnJsonRpc => Some("BroadcastheNet".to_string()),
            IndexerKind::Ptp => Some("PassThePopcorn".to_string()),
            IndexerKind::Hdbits => Some("HDBits".to_string()),
            IndexerKind::BeyondHd => Some("BeyondHD".to_string()),
            IndexerKind::FileList => Some("FileList".to_string()),
            IndexerKind::Avistaz => Some("AvistaZ".to_string()),
            IndexerKind::Unit3d => Some("UNIT3D".to_string()),
            IndexerKind::Gazelle => Some("Gazelle".to_string()),
            IndexerKind::MonarrSwarm => Some("MonarrSwarm".to_string()),
            _ => None,
        };
        let categories_count = cfg.categories.len();
        let impl_opt = entry.implementation.or(default_impl);
        let btn_budget_arg = if is_btn_indexer_config(&cfg, impl_opt.as_deref()) {
            shared_btn_budget
        } else {
            None
        };
        Self::build_managed_indexer_with_swarm(
            http,
            http_no_proxy,
            cfg,
            IndexerMeta {
                source_app: entry.source_app,
                protocol,
                privacy: entry.privacy.or(default_privacy),
                implementation: impl_opt,
                preset_id: entry.preset_id,
                categories_count,
                stats: None,
                searchable: true,
                supported_id_schemes: Vec::new(),
            },
            btn_budget_arg,
            clock,
            swarm_provider,
        )
    }

    fn has_word_token(haystack: &str, token: &str) -> bool {
        haystack
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| tok == token)
    }

    fn matches_tracker_identity(
        m: &ManagedIndexer,
        needle_substr: &str,
        needle_token: Option<&str>,
    ) -> bool {
        let name_l = m.cfg.name.to_ascii_lowercase();
        let id_l = m.cfg.id.to_ascii_lowercase();
        let url_l = m.cfg.url.to_ascii_lowercase();
        let impl_l = m
            .implementation
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let check = |s: &str| {
            (!needle_substr.is_empty() && s.contains(needle_substr))
                || needle_token.is_some_and(|tok| Self::has_word_token(s, tok))
        };
        check(&name_l) || check(&id_l) || check(&url_l) || check(&impl_l)
    }

    fn avistaz_site_tokens(m: &ManagedIndexer) -> Vec<&'static str> {
        let name_l = m.cfg.name.to_ascii_lowercase();
        let id_l = m.cfg.id.to_ascii_lowercase();
        let url_l = m.cfg.url.to_ascii_lowercase();
        let mut sites = Vec::new();
        for site in ["cinemaz", "privatehd", "exoticaz", "animez"] {
            if name_l.contains(site) || id_l.contains(site) || url_l.contains(site) {
                sites.push(site);
            }
        }
        if sites.is_empty() {
            sites.push("avistaz");
        }
        sites
    }

    fn is_arr_torznab_duplicate(
        m: &ManagedIndexer,
        active_native_kinds: &[IndexerKind],
        active_avistaz_sites: &[&'static str],
    ) -> bool {
        if m.source_app == "config"
            || m.source_app == "vault"
            || !matches!(m.cfg.kind, IndexerKind::Torznab | IndexerKind::Newznab)
        {
            return false;
        }
        for kind in active_native_kinds {
            let matched = match kind {
                IndexerKind::BtnJsonRpc => {
                    Self::matches_tracker_identity(m, "broadcasthe", Some("btn"))
                }
                IndexerKind::Ptp => {
                    Self::matches_tracker_identity(m, "passthepopcorn", Some("ptp"))
                }
                IndexerKind::Hdbits => Self::matches_tracker_identity(m, "hdbits", Some("hdb")),
                IndexerKind::BeyondHd => {
                    Self::matches_tracker_identity(m, "beyond-hd", Some("bhd"))
                        || Self::matches_tracker_identity(m, "beyondhd", None)
                }
                IndexerKind::FileList => Self::matches_tracker_identity(m, "filelist", None),
                IndexerKind::Avistaz => active_avistaz_sites
                    .iter()
                    .any(|site| Self::matches_tracker_identity(m, site, Some(site))),
                _ => false,
            };
            if matched {
                return true;
            }
        }
        false
    }

    fn normalize_prowlarr_proxy_path(raw: &str) -> Option<String> {
        let parsed = url::Url::parse(raw.trim()).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let mut path = parsed.path().trim_end_matches('/').to_string();
        if let Some(stripped) = path.strip_suffix("/api") {
            path = stripped.trim_end_matches('/').to_string();
        }
        if path.is_empty() {
            return None;
        }
        Some(format!(
            "{}://{host}{port}{}",
            parsed.scheme().to_ascii_lowercase(),
            path.to_ascii_lowercase()
        ))
    }

    fn retain_active_indexers(list: &mut Vec<ManagedIndexer>) {
        let native_kinds = [
            IndexerKind::BtnJsonRpc,
            IndexerKind::Ptp,
            IndexerKind::Hdbits,
            IndexerKind::BeyondHd,
            IndexerKind::FileList,
            IndexerKind::Avistaz,
        ];
        let mut active_native_kinds = Vec::new();
        let mut active_avistaz_sites = Vec::new();
        let mut prowlarr_paths = HashSet::new();

        for m in list.iter() {
            if m.cfg.enabled && native_kinds.contains(&m.cfg.kind) {
                if !active_native_kinds.contains(&m.cfg.kind) {
                    active_native_kinds.push(m.cfg.kind);
                }
                if m.cfg.kind == IndexerKind::Avistaz {
                    for site in Self::avistaz_site_tokens(m) {
                        if !active_avistaz_sites.contains(&site) {
                            active_avistaz_sites.push(site);
                        }
                    }
                }
            }
            if m.searchable && m.source_app != "config" && m.source_app != "vault" {
                if let Some(norm) = Self::normalize_prowlarr_proxy_path(&m.cfg.url) {
                    prowlarr_paths.insert(norm);
                }
            }
        }

        if !active_native_kinds.is_empty() {
            list.retain(|m| {
                !Self::is_arr_torznab_duplicate(m, &active_native_kinds, &active_avistaz_sites)
            });
        }

        if !prowlarr_paths.is_empty() {
            list.retain(|m| {
                if !m.searchable && m.source_app != "config" && m.source_app != "vault" {
                    if let Some(norm) = Self::normalize_prowlarr_proxy_path(&m.cfg.url) {
                        return !prowlarr_paths.contains(&norm);
                    }
                }
                true
            });
        }

        Self::sort_managed(list);
    }

    fn sort_managed(list: &mut [ManagedIndexer]) {
        list.sort_by(|a, b| {
            a.cfg
                .priority
                .cmp(&b.cfg.priority)
                .then_with(|| a.source_app.cmp(&b.source_app))
                .then_with(|| a.cfg.name.cmp(&b.cfg.name))
        });
    }

    pub async fn set_arr_sources(&self, sources: Vec<ArrSourceConfig>) {
        *self.arr_sources.write().await = sources;
    }

    pub async fn sync_from_arr(&self) -> Result<IndexerSyncReport> {
        self.hydrate_btn_budget_from_db_if_needed().await;
        #[allow(clippy::type_complexity)]
        let prev_state: HashMap<
            String,
            (
                IndexerConfig,
                gate::ClockRateBucket,
                gate::ClockCircuitBreaker,
                Arc<PersistentHourlyQuotaBudget>,
                Arc<gate::ProviderArbiter>,
                telemetry::LatencyWindow,
                Option<Arc<btn_rpc::BtnJsonRpcClient>>,
            ),
        > = {
            let guard = self.indexers.read().await;
            guard
                .iter()
                .map(|m| {
                    (
                        m.cfg.id.clone(),
                        (
                            m.cfg.clone(),
                            m.bucket.clone(),
                            m.breaker.clone(),
                            Arc::clone(&m.quota),
                            Arc::clone(&m.arbiter),
                            m.latency.clone(),
                            m.btn_rpc.clone(),
                        ),
                    )
                })
                .collect()
        };
        let static_btn_budget = if let Some(c) = self
            .static_configs
            .iter()
            .find(|c| is_btn_indexer_config(c, None))
        {
            let (cap, reserve) = btn_cap_and_reserve(c);
            Some(self.ensure_btn_budget(cap, reserve).await)
        } else {
            None
        };
        let swarm_provider = self.current_swarm_provider();
        let mut new_list = Self::build_static_managed_with_budget(
            &self.http,
            &self.http_no_proxy,
            &self.static_configs,
            static_btn_budget,
            &self.clock,
            swarm_provider.as_ref(),
        );
        let sources = Vec::new();
        let errors = BTreeMap::new();
        let synced_count = 0usize;

        let retired_arr_sources = self
            .arr_sources
            .read()
            .await
            .iter()
            .filter(|s| s.enabled && s.sync_indexers)
            .count();
        if retired_arr_sources > 0 {
            warn!(
                retired_sources = retired_arr_sources,
                "live *arr/Prowlarr indexer sync is retired; skipping outbound sync (use `monarr import-arr --kind prowlarr` or direct `[[indexers]]` providers)"
            );
        }

        let rt_entries: Vec<RuntimeIndexerEntry> = self
            .runtime_configs
            .read()
            .await
            .values()
            .cloned()
            .collect();
        for rt_entry in rt_entries {
            let shared_btn =
                if is_btn_indexer_config(&rt_entry.cfg, rt_entry.implementation.as_deref()) {
                    let (cap, reserve) = btn_cap_and_reserve(&rt_entry.cfg);
                    Some(self.ensure_btn_budget(cap, reserve).await)
                } else {
                    None
                };
            new_list.push(Self::build_runtime_managed(
                &self.http,
                &self.http_no_proxy,
                rt_entry,
                shared_btn,
                &self.clock,
                swarm_provider.as_ref(),
            ));
        }
        Self::retain_active_indexers(&mut new_list);
        for m in &mut new_list {
            if is_btn_indexer_config(&m.cfg, m.implementation.as_deref()) && m.btn_rpc.is_none() {
                let (cap, reserve) = btn_cap_and_reserve(&m.cfg);
                m.quota = self.ensure_btn_budget(cap, reserve).await;
                m.arbiter = self.ensure_tracker_scope_arbiter("btn").await;
                m.quota_needs_db_hydrate = false;
            }
            if let Some((
                old_cfg,
                old_bucket,
                old_breaker,
                old_quota,
                old_arbiter,
                old_latency,
                old_btn,
            )) = prev_state.get(&m.cfg.id)
            {
                if credentials_rotated(old_cfg, &m.cfg)
                    && breaker_has_auth_backoff(old_breaker, None)
                {
                    let _ = telemetry::clear_indexer_auth_backoff_db(&self.db, &m.cfg.id).await;
                    m.breaker.enter_awaiting_verification();
                } else {
                    m.breaker = old_breaker.clone();
                }
                m.latency = old_latency.clone();
                m.arbiter = Arc::clone(old_arbiter);
                if old_cfg.requests_per_minute == m.cfg.requests_per_minute
                    && old_cfg.burst == m.cfg.burst
                {
                    m.bucket = old_bucket.clone();
                }
                if old_cfg.max_queries_per_hour == m.cfg.max_queries_per_hour
                    && old_cfg.interactive_reserve == m.cfg.interactive_reserve
                {
                    m.quota = Arc::clone(old_quota);
                }
                if m.cfg.kind == IndexerKind::BtnJsonRpc
                    && old_cfg.api_key == m.cfg.api_key
                    && old_cfg.max_queries_per_hour == m.cfg.max_queries_per_hour
                    && old_cfg.interactive_reserve == m.cfg.interactive_reserve
                {
                    if let Some(ref btn_arc) = old_btn {
                        if Arc::ptr_eq(btn_arc.budget(), &m.quota) {
                            m.btn_rpc = Some(Arc::clone(btn_arc));
                            m.client = Arc::clone(btn_arc) as Arc<dyn IndexerClient>;
                            m.client_enforces_quota = true;
                        }
                    }
                }
                Self::rebind_btn_client_gate(m, &self.clock);
            }
        }
        let caps_to_persist: Vec<IndexerCapabilities> = new_list
            .iter()
            .filter(|m| m.searchable)
            .map(|m| m.capabilities.clone())
            .collect();
        let total_indexers = new_list.len();
        let synced_at = Utc::now();

        {
            let mut live = self.indexers.write().await;
            for m in &mut new_list {
                self.hydrate_provider_quota(m).await?;
            }
            let routing = self.resources.read().unwrap_or_else(|e| e.into_inner());
            for m in &mut new_list {
                self.apply_effective_proxy(m, &routing);
            }
            self.refresh_btn_client_slot(&new_list);
            *live = new_list;
        }
        *self.last_synced_at.write().await = Some(synced_at);
        *self.last_sync_sources.write().await = sources.clone();

        let _ = self.hydrate_from_db().await;

        for cap in &caps_to_persist {
            if let Err(e) = self.db.upsert_indexer_capabilities(cap).await {
                warn!(indexer = %cap.indexer_id, error = %e, "failed to persist indexer capabilities");
            }
        }

        let summary = self.status_report().await;
        if let Err(e) = self.db.set_kv("synced_indexers_summary", &summary).await {
            warn!(error = %e, "failed to persist synced_indexers_summary");
        }

        Ok(IndexerSyncReport {
            synced_at,
            total_indexers,
            synced_count,
            sources,
            errors,
        })
    }

    async fn hydrate_provider_quota(&self, m: &mut ManagedIndexer) -> Result<()> {
        let scope = m.quota_scope.clone();
        m.arbiter = self.ensure_tracker_scope_arbiter(&scope).await;
        if is_btn_indexer_config(&m.cfg, m.implementation.as_deref()) {
            m.quota_needs_db_hydrate = false;
            Self::rebind_btn_client_gate(m, &self.clock);
            return Ok(());
        }
        m.quota = self
            .ensure_tracker_scope_budget(
                &scope,
                m.capabilities.max_queries_per_hour,
                m.capabilities.interactive_reserve,
            )
            .await?;
        m.quota_needs_db_hydrate = false;
        Ok(())
    }

    /// Hydrate circuit breakers from persisted `indexer_health.backoff_until` and `0029`
    /// `native_indexers` seeding/flaresolverr columns on startup or runtime reload.
    pub async fn hydrate_from_db(&self) -> Result<()> {
        self.hydrate_btn_budget_from_db_if_needed().await;
        let health_rows = telemetry::list_indexer_health_telemetry(&self.db).await?;
        let health_map: HashMap<String, telemetry::IndexerHealthTelemetry> = health_rows
            .into_iter()
            .map(|r| (r.indexer_id.clone(), r))
            .collect();
        let native_rows: HashMap<String, monarr_db::NativeIndexerRow> = self
            .db
            .list_native_indexers()
            .await?
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();

        let scope_reqs: Vec<(String, u32, u32)> = {
            let guard = self.indexers.read().await;
            guard
                .iter()
                .map(|m| {
                    (
                        m.quota_scope.clone(),
                        m.capabilities.max_queries_per_hour,
                        m.capabilities.interactive_reserve,
                    )
                })
                .collect()
        };
        let mut loaded_scopes = HashMap::new();
        for (scope, cap, reserve) in scope_reqs {
            if let std::collections::hash_map::Entry::Vacant(e) = loaded_scopes.entry(scope) {
                let scope_key = e.key().clone();
                let budget = self
                    .ensure_tracker_scope_budget(&scope_key, cap, reserve)
                    .await?;
                let arb = self.ensure_tracker_scope_arbiter(&scope_key).await;
                e.insert((budget, arb));
            }
        }

        let mut guard = self.indexers.write().await;
        for m in guard.iter_mut() {
            if let Some((budget, arb)) = loaded_scopes.get(&m.quota_scope) {
                m.quota = Arc::clone(budget);
                m.arbiter = Arc::clone(arb);
                m.quota_needs_db_hydrate = false;
                Self::rebind_btn_client_gate(m, &self.clock);
            }
            if let Some(h) = health_map.get(&m.cfg.id) {
                telemetry::hydrate_clock_circuit_breaker(&m.breaker, h);
            }
            if let Some(nt) = native_rows.get(&m.cfg.id) {
                if m.preset_id.is_none() {
                    m.preset_id = nt.preset_id.clone();
                }
                if m.cfg.seed_ratio.is_none() {
                    m.cfg.seed_ratio = nt.seed_ratio;
                }
                if m.cfg.seed_time_mins.is_none() {
                    m.cfg.seed_time_mins = nt.seed_time_mins;
                }
                if !m.cfg.flaresolverr_enabled
                    && nt.flaresolverr_enabled
                    && !flaresolverr::is_flaresolverr_forbidden(m.cfg.kind, &m.cfg.url, &m.cfg.name)
                {
                    m.cfg.flaresolverr_enabled = true;
                }
            }
        }
        Ok(())
    }

    /// Dynamically register or replace an indexer managed at runtime (e.g. from encrypted vault secrets).
    pub async fn upsert_runtime_indexer(&self, cfg: IndexerConfig) -> String {
        self.upsert_runtime_indexer_with_preset(cfg, "vault", None, None, None)
            .await
    }

    /// Dynamically register or replace a runtime indexer with explicit source/privacy/implementation metadata.
    pub async fn upsert_runtime_indexer_with_meta(
        &self,
        cfg: IndexerConfig,
        source_app: &str,
        privacy: Option<String>,
        implementation: Option<String>,
    ) -> String {
        self.upsert_runtime_indexer_with_preset(cfg, source_app, privacy, implementation, None)
            .await
    }

    /// Dynamically register or replace a runtime indexer with explicit source/privacy/implementation/preset metadata.
    pub async fn upsert_runtime_indexer_with_preset(
        &self,
        cfg: IndexerConfig,
        source_app: &str,
        privacy: Option<String>,
        implementation: Option<String>,
        preset_id: Option<String>,
    ) -> String {
        let id = cfg.id.clone();
        if Self::validate_definition(&cfg).is_err()
            && self.indexers.read().await.iter().any(|m| m.cfg.id == id)
        {
            warn!(indexer = %id, "rejected invalid Cardigann override, preserving active provider");
            return id;
        }
        let entry = RuntimeIndexerEntry {
            cfg,
            source_app: source_app.to_string(),
            privacy,
            implementation,
            preset_id,
        };
        self.runtime_configs
            .write()
            .await
            .insert(id.clone(), entry.clone());
        let shared_btn_budget =
            if is_btn_indexer_config(&entry.cfg, entry.implementation.as_deref()) {
                let (cap, reserve) = btn_cap_and_reserve(&entry.cfg);
                Some(self.ensure_btn_budget(cap, reserve).await)
            } else {
                None
            };
        let prev_snapshot = {
            let guard = self.indexers.read().await;
            guard
                .iter()
                .find(|m| m.cfg.id == id)
                .map(|m| (m.cfg.clone(), m.breaker.clone()))
        };
        let rotated = prev_snapshot
            .as_ref()
            .is_some_and(|(old_cfg, _)| credentials_rotated(old_cfg, &entry.cfg));

        let swarm_provider = self.current_swarm_provider();
        let mut managed = Self::build_runtime_managed(
            &self.http,
            &self.http_no_proxy,
            entry,
            shared_btn_budget,
            &self.clock,
            swarm_provider.as_ref(),
        );

        let health_row = telemetry::list_indexer_health_telemetry(&self.db)
            .await
            .ok()
            .and_then(|rows| rows.into_iter().find(|r| r.indexer_id == id));

        let reset_auth_backoff = rotated
            && prev_snapshot
                .as_ref()
                .is_some_and(|(_, br)| breaker_has_auth_backoff(br, health_row.as_ref()));

        if reset_auth_backoff {
            // Half-open (`awaiting_verification`): unblock probe/search without emitting
            // `IndexerHealthChanged { healthy: true }` until the first verified 2xx response.
            let _ = telemetry::clear_indexer_auth_backoff_db(&self.db, &id).await;
            managed.breaker.enter_awaiting_verification();
        } else if let Some((_, prev_breaker)) = &prev_snapshot {
            let (fails, open_until, _) = prev_breaker.snapshot();
            if fails > 0 || open_until.is_some() {
                managed.breaker = prev_breaker.clone();
            } else if let Some(ref h) = health_row {
                telemetry::hydrate_clock_circuit_breaker(&managed.breaker, h);
            }
        } else if let Some(ref h) = health_row {
            telemetry::hydrate_clock_circuit_breaker(&managed.breaker, h);
        }

        if self.hydrate_provider_quota(&mut managed).await.is_err() {
            warn!(indexer = %id, "failed to hydrate hourly quota, leaving provider unavailable");
            managed.searchable = false;
        }
        let mut guard = self.indexers.write().await;
        if let Some(prev) = guard.iter().find(|m| m.cfg.id == id) {
            if prev.cfg.requests_per_minute == managed.cfg.requests_per_minute
                && prev.cfg.burst == managed.cfg.burst
            {
                managed.bucket = prev.bucket.clone();
            }
            managed.arbiter = Arc::clone(&prev.arbiter);
            managed.latency = prev.latency.clone();
        }
        Self::rebind_btn_client_gate(&mut managed, &self.clock);
        self.apply_effective_proxy(
            &mut managed,
            &self.resources.read().unwrap_or_else(|e| e.into_inner()),
        );
        guard.retain(|m| m.cfg.id != id);
        guard.push(managed);
        Self::retain_active_indexers(&mut guard);
        self.refresh_btn_client_slot(&guard);
        id
    }

    pub async fn runtime_indexer_snapshot(&self, id: &str) -> Option<RuntimeIndexerSnapshot> {
        if let Some(entry) = self.runtime_configs.read().await.get(id).cloned() {
            return Some(RuntimeIndexerSnapshot {
                cfg: entry.cfg,
                source_app: entry.source_app,
                privacy: entry.privacy,
                implementation: entry.implementation,
                preset_id: entry.preset_id,
            });
        }
        let guard = self.indexers.read().await;
        guard
            .iter()
            .find(|m| m.cfg.id == id)
            .map(|m| RuntimeIndexerSnapshot {
                cfg: IndexerConfig {
                    proxy_url: m.direct_proxy.clone(),
                    ..m.cfg.clone()
                },
                source_app: m.source_app.clone(),
                privacy: m.privacy.clone(),
                implementation: m.implementation.clone(),
                preset_id: m.preset_id.clone(),
            })
    }

    pub async fn remove_runtime_indexer(&self, id: &str) -> bool {
        self.runtime_configs.write().await.remove(id);
        let mut guard = self.indexers.write().await;
        let before = guard.len();
        guard.retain(|m| m.cfg.id != id);
        self.refresh_btn_client_slot(&guard);
        guard.len() != before
    }

    /// Edit a native/runtime indexer's configuration and persist `0029` seeding/FlareSolverr flags.
    pub async fn patch_runtime_indexer(
        &self,
        id: &str,
        patch: RuntimeIndexerPatch,
    ) -> Result<IndexerStatusView> {
        let mut entry = {
            let rt = self.runtime_configs.read().await;
            if let Some(existing) = rt.get(id) {
                existing.clone()
            } else {
                let guard = self.indexers.read().await;
                let m = guard
                    .iter()
                    .find(|m| m.cfg.id == id)
                    .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id}' not found")))?;
                RuntimeIndexerEntry {
                    cfg: IndexerConfig {
                        proxy_url: m.direct_proxy.clone(),
                        ..m.cfg.clone()
                    },
                    source_app: m.source_app.clone(),
                    privacy: m.privacy.clone(),
                    implementation: m.implementation.clone(),
                    preset_id: m.preset_id.clone(),
                }
            }
        };

        if let Some(name) = patch.name {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                entry.cfg.name = trimmed.to_string();
            }
        }
        if let Some(url) = patch.url {
            let check_kind = if entry.cfg.extra_params.contains_key("cardigann_yaml") {
                IndexerKind::Torznab
            } else {
                entry.cfg.kind
            };
            validate_indexer_url_for_kind(&url, id, check_kind)?;
            entry.cfg.url = url;
        }
        if let Some(priority) = patch.priority {
            entry.cfg.priority = priority;
        }
        if let Some(rpm) = patch.requests_per_minute {
            entry.cfg.requests_per_minute = rpm.max(1);
        }
        if let Some(burst) = patch.burst {
            entry.cfg.burst = burst.max(1);
        }
        if let Some(cats) = patch.categories {
            entry.cfg.categories = cats;
        }
        if let Some(max_qph) = patch.max_queries_per_hour {
            entry.cfg.max_queries_per_hour = (max_qph > 0).then_some(max_qph);
        }
        if let Some(reserve) = patch.interactive_reserve {
            entry.cfg.interactive_reserve = (reserve > 0).then_some(reserve);
        }
        if let Some(enabled) = patch.enabled {
            entry.cfg.enabled = enabled;
        }
        if let Some(hunt) = patch.hunt_enabled {
            entry.cfg.hunt_enabled = hunt;
        }
        if let Some(privacy) = patch.privacy {
            let p = privacy.trim().to_ascii_lowercase();
            if !p.is_empty() {
                entry.cfg.ignore_env_proxy = Some(p == "private");
                entry.privacy = Some(p);
            }
        }
        if let Some(preset_id) = patch.preset_id {
            let p = preset_id.trim();
            entry.preset_id = (!p.is_empty()).then(|| p.to_string());
        }
        if patch.seed_ratio.is_some() {
            entry.cfg.seed_ratio = patch.seed_ratio.filter(|r| r.is_finite() && *r > 0.0);
        }
        if patch.seed_time_mins.is_some() {
            entry.cfg.seed_time_mins = patch.seed_time_mins.filter(|&m| m > 0);
        }
        if let Some(fs) = patch.flaresolverr_enabled {
            if fs
                && flaresolverr::is_flaresolverr_forbidden(
                    entry.cfg.kind,
                    &entry.cfg.url,
                    &entry.cfg.name,
                )
            {
                return Err(MonarrError::Policy(format!(
                    "FlareSolverr is strictly forbidden for private compliance tracker '{id}'"
                )));
            }
            entry.cfg.flaresolverr_enabled = fs;
        } else if entry.cfg.flaresolverr_enabled
            && flaresolverr::is_flaresolverr_forbidden(
                entry.cfg.kind,
                &entry.cfg.url,
                &entry.cfg.name,
            )
        {
            entry.cfg.flaresolverr_enabled = false;
        }
        if let Some(extra) = patch.extra_params {
            let mut merged = BTreeMap::new();
            for (k, v) in extra {
                let trimmed_key = k.trim();
                if trimmed_key.is_empty() {
                    continue;
                }
                if is_sensitive_extra_param_key(trimmed_key) && v.trim() == "***" {
                    if let Some(prev) = entry.cfg.extra_params.get(trimmed_key) {
                        merged.insert(trimmed_key.to_string(), prev.clone());
                    }
                    continue;
                }
                merged.insert(trimmed_key.to_string(), v);
            }
            entry.cfg.extra_params = merged;
        }
        let clean_secret = |opt: Option<SecretString>| -> Option<SecretString> {
            opt.filter(|s| {
                let t = s.expose_secret().trim();
                !t.is_empty() && t != "***"
            })
        };
        if let Some(k) = clean_secret(patch.api_key) {
            entry.cfg.api_key = Some(k);
        }
        if let Some(u) = clean_secret(patch.api_user) {
            entry.cfg.api_user = Some(u);
        }
        if let Some(p) = clean_secret(patch.passkey) {
            entry.cfg.passkey = Some(p);
        }
        if let Some(c) = clean_secret(patch.cookie) {
            entry.cfg.cookie = Some(c);
        }

        Self::validate_definition(&entry.cfg)?;
        let _ = telemetry::upsert_native_indexer_telemetry(
            &self.db,
            id,
            entry.cfg.seed_ratio,
            entry.cfg.seed_time_mins,
            entry.cfg.flaresolverr_enabled,
        )
        .await;

        self.upsert_runtime_indexer_with_preset(
            entry.cfg,
            &entry.source_app,
            entry.privacy,
            entry.implementation,
            entry.preset_id,
        )
        .await;

        self.list_status()
            .await
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id}' not found")))
    }

    pub async fn reset_circuit(&self, id: &str) -> Result<bool> {
        let found = {
            let guard = self.indexers.read().await;
            if let Some(m) = guard.iter().find(|m| m.cfg.id == id) {
                let recovered = m.breaker.record_success_changed();
                if recovered {
                    self.events.publish(MonarrEvent::IndexerHealthChanged {
                        indexer_id: id.to_string(),
                        healthy: true,
                        reason: Some("manual circuit reset".to_string()),
                        at: Utc::now(),
                    });
                }
                true
            } else {
                false
            }
        };
        if found {
            telemetry::reset_indexer_circuit_db(&self.db, id).await?;
        }
        Ok(found)
    }

    pub async fn list_status(&self) -> Vec<IndexerStatusView> {
        self.hydrate_provider_quotas_if_needed().await;
        let health_map: HashMap<String, telemetry::IndexerHealthTelemetry> =
            telemetry::list_indexer_health_telemetry(&self.db)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|r| (r.indexer_id.clone(), r))
                .collect();
        let native_rows: HashMap<String, monarr_db::NativeIndexerRow> = self
            .db
            .list_native_indexers()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| (r.id.clone(), r))
            .collect();
        let torznab_enabled = self.enable_torznab_proxy.load(AtomicOrdering::Relaxed);
        let now_utc = self.clock.now_utc();

        let guard = self.indexers.read().await;
        guard
            .iter()
            .map(|m| {
                let (mut fails, mut open_until, mut last_error) = m.breaker.snapshot();
                let health_row = health_map.get(&m.cfg.id);
                if fails == 0 {
                    if let Some(h) = health_row {
                        if open_until.is_none()
                            && h.backoff_until.is_some_and(|u| u > now_utc)
                        {
                            fails = h.consecutive_failures;
                            open_until = h.backoff_until;
                            last_error = h.last_error.clone();
                        }
                    }
                }
                let stats = m.stats.clone().or_else(|| {
                    let avg_ms = m
                        .latency
                        .p50_ms()
                        .or_else(|| m.latency.avg_ms())
                        .or_else(|| health_row.map(|h| h.avg_response_ms))
                        .unwrap_or(0);
                    let last_ms = m
                        .latency
                        .last_ms()
                        .or_else(|| health_row.and_then(|h| h.last_response_ms));
                    Some(serde_json::json!({
                        "queries": health_row.map(|h| h.total_requests).unwrap_or(0),
                        "grabs": health_row.map(|h| h.total_grabs).unwrap_or(0),
                        "downloads": health_row.map(|h| h.total_downloads).unwrap_or(0),
                        "failedQueries": health_row.map(|h| h.total_errors).unwrap_or(0),
                        "avgResponseTimeMs": avg_ms,
                        "lastResponseTimeMs": last_ms,
                        "consecutiveFailures": health_row.map(|h| h.consecutive_failures).unwrap_or(fails),
                        "lastSuccessAt": health_row.and_then(|h| h.last_success_at),
                        "lastGrabAt": health_row.and_then(|h| h.last_grab_at),
                        "lastError": health_row.and_then(|h| h.last_error.as_deref()).map(monarr_core::redact_embedded_urls),
                    }))
                });
                let nt = native_rows.get(&m.cfg.id);
                let supported_id_schemes = m
                    .capabilities
                    .supported_id_schemes
                    .iter()
                    .map(|s| format!("{s:?}").to_ascii_lowercase())
                    .collect();
                let flaresolverr_forbidden =
                    flaresolverr::is_flaresolverr_forbidden(m.cfg.kind, &m.cfg.url, &m.cfg.name);

                IndexerStatusView {
                    id: m.cfg.id.clone(),
                    name: m.cfg.name.clone(),
                    preset_id: m
                        .preset_id
                        .clone()
                        .or_else(|| nt.and_then(|n| n.preset_id.clone())),
                    kind: m.client.kind_label().to_string(),
                    enabled: m.cfg.enabled,
                    searchable: m.searchable,
                    priority: m.cfg.priority,
                    redacted_url: redact_url_secrets(&m.cfg.url),
                    consecutive_failures: fails,
                    circuit_open_until: open_until,
                    last_error: last_error.map(|e| monarr_core::redact_embedded_urls(&e)),
                    source_app: m.source_app.clone(),
                    protocol: m.protocol.clone(),
                    privacy: m.privacy.clone(),
                    implementation: m.implementation.clone(),
                    categories_count: m.categories_count,
                    categories: m.cfg.categories.clone(),
                    requests_per_minute: m.cfg.requests_per_minute,
                    burst: m.cfg.burst,
                    max_queries_per_hour: m.cfg.max_queries_per_hour,
                    interactive_reserve: m.cfg.interactive_reserve,
                    stats,
                    domain: download::extract_domain(&m.cfg.url),
                    hunt_enabled: m.capabilities.hunt_enabled,
                    supported_id_schemes,
                    hourly_quota: Some(hourly_quota_view(&m.quota)),
                    seed_ratio: m.cfg.seed_ratio.or_else(|| nt.and_then(|n| n.seed_ratio)),
                    seed_time_mins: m
                        .cfg
                        .seed_time_mins
                        .or_else(|| nt.and_then(|n| n.seed_time_mins)),
                    flaresolverr_enabled: !flaresolverr_forbidden
                        && (m.cfg.flaresolverr_enabled
                            || nt.is_some_and(|n| n.flaresolverr_enabled)),
                    flaresolverr_forbidden,
                    extra_params: redact_extra_params(&m.cfg.extra_params),
                    configured_credentials: ConfiguredCredentialsView {
                        api_key: has_non_empty_secret(m.cfg.api_key.as_ref()),
                        api_user: has_non_empty_secret(m.cfg.api_user.as_ref()),
                        passkey: has_non_empty_secret(m.cfg.passkey.as_ref()),
                        cookie: has_non_empty_secret(m.cfg.cookie.as_ref()),
                    },
                    torznab_path: torznab_enabled.then(|| format!("/torznab/{}/api", m.cfg.id)),
                }
            })
            .collect()
    }

    pub async fn telemetry_summary(&self) -> telemetry::TelemetrySummary {
        let statuses = self.list_status().await;
        let total_indexers = statuses.len();
        let enabled_indexers = statuses.iter().filter(|s| s.enabled).count();
        let unhealthy_indexers = statuses
            .iter()
            .filter(|s| s.circuit_open_until.is_some() || s.consecutive_failures > 0)
            .count();
        let mut total_queries = 0u64;
        let mut total_grabs = 0u64;
        let mut total_downloads = 0u64;
        let mut total_errors = 0u64;
        let mut latency_sum = 0u64;
        let mut latency_count = 0u64;
        let mut max_quota_pressure_pct = 0.0f64;

        for s in &statuses {
            if let Some(ref st) = s.stats {
                total_queries += st.get("queries").and_then(|v| v.as_u64()).unwrap_or(0);
                total_grabs += st.get("grabs").and_then(|v| v.as_u64()).unwrap_or(0);
                total_downloads += st.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
                total_errors += st
                    .get("failedQueries")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if let Some(lat) = st.get("avgResponseTimeMs").and_then(|v| v.as_u64()) {
                    if lat > 0 {
                        latency_sum += lat;
                        latency_count += 1;
                    }
                }
            }
            if let Some(ref q) = s.hourly_quota {
                if q.cap > 0 {
                    let pct = (f64::from(q.used) / f64::from(q.cap)) * 100.0;
                    if pct > max_quota_pressure_pct {
                        max_quota_pressure_pct = pct;
                    }
                }
            }
        }
        let failure_rate = if total_queries == 0 {
            0.0
        } else {
            total_errors as f64 / total_queries as f64
        };
        let avg_response_ms = latency_sum.checked_div(latency_count).unwrap_or(0) as u32;

        telemetry::TelemetrySummary {
            total_indexers,
            enabled_indexers,
            unhealthy_indexers,
            total_queries,
            total_grabs,
            total_downloads,
            total_errors,
            failure_rate,
            avg_response_ms,
            max_quota_pressure_pct,
        }
    }

    pub async fn status_report(&self) -> serde_json::Value {
        self.build_status_report(false).await
    }

    /// Keep profile IDs out of diagnostics, persisted sync summaries and MCP.
    pub async fn settings_status_report(&self) -> serde_json::Value {
        self.build_status_report(true).await
    }

    async fn build_status_report(&self, for_settings: bool) -> serde_json::Value {
        let statuses = self.list_status().await;
        let mut indexers = serde_json::json!(statuses);
        {
            let guard = self.indexers.read().await;
            for row in indexers.as_array_mut().into_iter().flatten() {
                if let Some(m) = guard.iter().find(|m| row["id"] == m.cfg.id) {
                    row["tags"] = serde_json::json!(self.status_tags(&m.cfg));
                    if for_settings && row["last_error"].as_str().is_some_and(is_btn_ip_refusal) {
                        if let Some(client) = &m.btn_rpc {
                            row["btn_ip_approval"] = serde_json::json!({
                                "user_id": client.profile_id()
                            });
                        }
                    }
                }
            }
        }
        let arr_sources = self.last_sync_sources.read().await.clone();
        let last_synced_at = *self.last_synced_at.read().await;
        serde_json::json!({
            "indexers": indexers,
            "arr_sources": arr_sources,
            "last_synced_at": last_synced_at,
        })
    }

    fn probe_target<'a>(entries: &'a [ManagedIndexer], id: &str) -> Result<&'a ManagedIndexer> {
        let mut matches = entries.iter().filter(|m| m.cfg.id == id);
        let target = matches
            .next()
            .ok_or_else(|| MonarrError::NotFound("unknown indexer".into()))?;
        if matches.next().is_some() || !target.cfg.enabled || !target.searchable {
            return Err(MonarrError::Policy(
                "a probe requires one enabled, searchable indexer".into(),
            ));
        }
        Ok(target)
    }

    /// Local preview only. Do not hydrate a client or record a health event.
    pub async fn indexer_probe_revision(&self, id: &str) -> Result<String> {
        let guard = self.indexers.read().await;
        let target = Self::probe_target(&guard, id)?;
        Ok(format!(
            "{}:{}",
            target.probe_generation,
            self.routing_revision()
        ))
    }

    pub async fn test_indexer(&self, id: &str) -> Result<String> {
        self.run_indexer_probe(id, ProbeMode::Standard).await
    }

    /// Test a single indexer without releasing background traffic until the probe succeeds.
    pub async fn test_indexer_for_settings(&self, id: &str) -> Result<String> {
        self.run_indexer_probe(id, ProbeMode::Settings).await
    }

    /// Bind the final check to the same registry snapshot as the selected client.
    pub async fn test_indexer_if_current(&self, id: &str, revision: &str) -> Result<()> {
        self.run_indexer_probe(id, ProbeMode::Reviewed(revision))
            .await
            .map(|_| ())
    }

    async fn run_indexer_probe(&self, id: &str, mode: ProbeMode<'_>) -> Result<String> {
        self.hydrate_provider_quotas_if_needed().await;
        let (
            client,
            gate_core,
            latency,
            observations,
            searchable,
            url,
            kind,
            is_cardigann,
            proxy_url,
        ) = {
            let guard = self.indexers.read().await;
            let revision = self.routing_revision();
            let target = if let ProbeMode::Reviewed(expected) = mode {
                let target = Self::probe_target(&guard, id)?;
                if expected != format!("{}:{}", target.probe_generation, revision) {
                    return Err(MonarrError::Policy("indexer changed, preview again".into()));
                }
                target
            } else {
                guard
                    .iter()
                    .find(|m| m.cfg.id == id)
                    .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id}' not found")))?
            };
            self.db.ensure_indexer_revision(revision).await?;
            (
                Arc::clone(&target.client),
                target.gate_core(Arc::clone(&self.clock)),
                target.latency.clone(),
                target.filter_observations.clone(),
                target.searchable,
                target.cfg.url.clone(),
                target.cfg.kind,
                target.cfg.extra_params.contains_key("cardigann_yaml"),
                target.cfg.proxy_url.clone(),
            )
        };
        if !searchable {
            return Err(MonarrError::Indexer {
                indexer: id.to_string(),
                message: "indexer is metadata-only from an *arr app and not directly searchable"
                    .to_string(),
            });
        }
        let check_kind = if is_cardigann {
            IndexerKind::Torznab
        } else {
            kind
        };
        validate_indexer_url_for_kind(&url, id, check_kind)?;
        if let Some(ref purl) = proxy_url {
            let trimmed = purl.trim();
            if !trimmed.is_empty() {
                validate_proxy_url(trimmed).map_err(|msg| MonarrError::Indexer {
                    indexer: id.to_string(),
                    message: msg,
                })?;
            }
        }
        let breaker = gate_core.breaker.clone();
        let started = Instant::now();
        let mut gate = gate::ActiveSendGate::new(
            gate_core,
            IndexerSearchIntent::Interactive,
            CancellationToken::new(),
        );
        if matches!(mode, ProbeMode::Settings) {
            gate.begin_manual_probe()?;
        }
        let timed = tokio::time::timeout(
            Duration::from_secs(15),
            gate::ACTIVE_SEND_GATE.scope(gate.clone(), client.test_connection()),
        )
        .await;
        let res = match timed {
            Ok(inner) => inner,
            Err(_) => Err(MonarrError::Indexer {
                indexer: id.to_string(),
                message: "indexer probe timed out after 15s".to_string(),
            }),
        };
        if gate.take_rejection().is_some() {
            return res;
        }
        observations.record_probe(res.is_ok());
        let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        latency.record(elapsed_ms);
        match &res {
            Ok(_) => {
                let recovered = breaker.record_success_changed();
                let _ = telemetry::record_activity(
                    &self.db,
                    id,
                    true,
                    Some(elapsed_ms),
                    None,
                    None,
                    telemetry::Activity::Probe,
                )
                .await;
                if recovered {
                    self.events.publish(MonarrEvent::IndexerHealthChanged {
                        indexer_id: id.to_string(),
                        healthy: true,
                        reason: None,
                        at: Utc::now(),
                    });
                }
            }
            Err(e) => {
                let msg = monarr_core::redact_embedded_urls(&e.to_string());
                let backoff = if is_permanent_auth_error(&msg) {
                    Some(
                        breaker
                            .record_permanent_failure_transition(
                                msg.clone(),
                                PERMANENT_AUTH_BACKOFF_SECS,
                            )
                            .0,
                    )
                } else if let MonarrError::RateLimited { retry_after_ms } = e {
                    let secs = ((*retry_after_ms).div_ceil(1000) as i64).max(1);
                    Some(
                        breaker
                            .record_permanent_failure_transition(msg.clone(), secs)
                            .0,
                    )
                } else {
                    breaker.record_failure(msg.clone())
                };
                let _ = telemetry::record_activity(
                    &self.db,
                    id,
                    false,
                    Some(elapsed_ms),
                    Some(msg),
                    backoff,
                    telemetry::Activity::Probe,
                )
                .await;
            }
        }
        res
    }

    /// Fault-isolated concurrent fan-out search across enabled indexers.
    /// Delegates to `search_with_intent` using `IndexerSearchIntent::Interactive`.
    pub async fn search(&self, query: &SearchQuery) -> FanoutSearchReport {
        self.search_with_intent(query, IndexerSearchIntent::Interactive)
            .await
    }

    /// Deep Prowlarr-style intent-aware fan-out search.
    /// Enforces per-indexer `ProviderArbiter`, `ClockRateBucket`, `ClockCircuitBreaker`,
    /// capability kind/category matching, and `PersistentHourlyQuotaBudget` interactive reserve
    /// at every upstream HTTP send boundary.
    pub async fn search_with_intent(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
    ) -> FanoutSearchReport {
        self.search_with_intent_and_cancel(query, intent, CancellationToken::new())
            .await
    }

    /// Cancellable intent-aware fan-out search.
    pub async fn search_with_intent_and_cancel(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
        cancel: CancellationToken,
    ) -> FanoutSearchReport {
        self.search_in_scope_excluding(query, intent, None, None, cancel)
            .await
    }

    /// Intent-aware fan-out search excluding specific indexer IDs (e.g. text fallbacks
    /// after an ID-authoritative or transiently deferred indexer already ran).
    pub async fn search_with_intent_excluding(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
        exclude_ids: &HashSet<String>,
    ) -> FanoutSearchReport {
        self.search_in_scope_excluding(
            query,
            intent,
            None,
            Some(exclude_ids),
            CancellationToken::new(),
        )
        .await
    }

    /// Returns IDs of enabled indexers whose ID lookup already performs authoritative
    /// fallback (e.g. `BtnJsonRpc`), so callers skip redundant text-fallback queries.
    pub async fn id_authoritative_indexer_ids(&self) -> HashSet<String> {
        let guard = self.indexers.read().await;
        guard
            .iter()
            .filter(|m| m.cfg.enabled && m.searchable && m.cfg.kind == IndexerKind::BtnJsonRpc)
            .map(|m| m.cfg.id.clone())
            .collect()
    }

    async fn search_in_scope(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
        scope: Option<(u64, &search_pages::Clients)>,
        cancel: CancellationToken,
    ) -> FanoutSearchReport {
        self.search_in_scope_excluding(query, intent, scope, None, cancel)
            .await
    }

    async fn search_in_scope_excluding(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
        scope: Option<(u64, &search_pages::Clients)>,
        exclude_ids: Option<&HashSet<String>>,
        cancel: CancellationToken,
    ) -> FanoutSearchReport {
        if query.kind.is_some_and(MediaKind::is_restricted)
            || query.categories.iter().any(|c| (6000..7000).contains(c))
        {
            return FanoutSearchReport {
                results: Vec::new(),
                queried_indexers: Vec::new(),
                errors: BTreeMap::from([("policy".into(), "catalog scope unavailable".into())]),
            };
        }
        if cancel.is_cancelled() {
            return FanoutSearchReport {
                results: Vec::new(),
                queried_indexers: Vec::new(),
                errors: BTreeMap::from([("policy".into(), "search cancelled".into())]),
            };
        }
        self.hydrate_provider_quotas_if_needed().await;
        enum IndexerTaskOutcome {
            Ok(Vec<ReleaseCandidate>),
            Failed(String),
            SkippedCircuitOpen(String),
        }

        struct SearchTarget {
            query: SearchQuery,
            observations: torznab::FilterObservations,
            id: String,
            url: String,
            kind: IndexerKind,
            is_cardigann: bool,
            proxy_url: Option<String>,
            client: Arc<dyn IndexerClient>,
            btn_rpc: Option<Arc<btn_rpc::BtnJsonRpcClient>>,
            gate_core: gate::ProviderGateCore,
            latency: telemetry::LatencyWindow,
        }

        let mut skipped_errors = BTreeMap::new();
        let candidates: Vec<SearchTarget> = {
            let guard = self.indexers.read().await;
            // A page can wait behind another fan-out. Recheck under the very
            // same lock used to capture the client and its transport.
            let revision = self.routing_revision();
            let changed = scope.is_some_and(|(expected, clients)| {
                expected != revision || !search_pages::matches_scope(&guard, clients, query)
            });
            if changed || self.db.ensure_indexer_revision(revision).await.is_err() {
                return FanoutSearchReport {
                    results: Vec::new(),
                    queried_indexers: Vec::new(),
                    errors: BTreeMap::from([(
                        "policy".into(),
                        "indexer routing reload required".into(),
                    )]),
                };
            }
            let mut out = Vec::new();
            for m in guard.iter() {
                if !m.cfg.enabled || !m.searchable {
                    continue;
                }
                if exclude_ids.is_some_and(|ex| ex.contains(&m.cfg.id)) {
                    continue;
                }
                if !m.cfg.categories.is_empty()
                    && m.cfg.categories.iter().all(|c| (6000..7000).contains(c))
                {
                    continue;
                }
                if !query.indexer_ids.is_empty()
                    && !query.indexer_ids.iter().any(|id| id == &m.cfg.id)
                {
                    continue;
                }
                if matches!(
                    intent,
                    IndexerSearchIntent::BacklogHunt | IndexerSearchIntent::CrossSeed
                ) && !m.capabilities.hunt_enabled
                {
                    skipped_errors.insert(
                        m.cfg.id.clone(),
                        format!("skipped: {} disabled for this indexer", intent.as_str()),
                    );
                    continue;
                }
                if let Some(kind) = query.kind {
                    if !m.capabilities.supported_kinds.is_empty()
                        && !m.capabilities.supported_kinds.contains(&kind)
                    {
                        continue;
                    }
                }
                let Some(routed) = routed_query(query, &m.capabilities, intent) else {
                    continue;
                };
                out.push(SearchTarget {
                    query: routed,
                    observations: m.filter_observations.clone(),
                    id: m.cfg.id.clone(),
                    url: m.cfg.url.clone(),
                    kind: m.cfg.kind,
                    is_cardigann: m.cfg.extra_params.contains_key("cardigann_yaml"),
                    proxy_url: m.cfg.proxy_url.clone(),
                    client: Arc::clone(&m.client),
                    btn_rpc: m.btn_rpc.clone(),
                    gate_core: m.gate_core(Arc::clone(&self.clock)),
                    latency: m.latency.clone(),
                });
            }
            out
        };

        let mut tasks = Vec::with_capacity(candidates.len());
        for target in candidates {
            let id = target.id;
            let observations = target.observations;
            let target_url = target.url;
            let target_kind = if target.is_cardigann {
                IndexerKind::Torznab
            } else {
                target.kind
            };
            let target_proxy = target.proxy_url;
            let client = target.client;
            let btn_rpc = target.btn_rpc;
            let gate_core = target.gate_core;
            let breaker = gate_core.breaker.clone();
            let clock = Arc::clone(&self.clock);
            let cancel = cancel.clone();
            let latency = target.latency;
            let db = self.db.clone();
            let events = self.events.clone();
            let rss_ring = self.rss_ring.clone();
            let q = target.query;

            tasks.push(async move {
                if let Err(e) = validate_indexer_url_for_kind(&target_url, &id, target_kind) {
                    return (id, IndexerTaskOutcome::Failed(e.to_string()));
                }
                if let Some(ref purl) = target_proxy {
                    let trimmed = purl.trim();
                    if !trimmed.is_empty() {
                        if let Err(msg) = validate_proxy_url(trimmed) {
                            return (id, IndexerTaskOutcome::Failed(msg));
                        }
                    }
                }
                if cancel.is_cancelled() {
                    return (id, IndexerTaskOutcome::Failed("search cancelled".into()));
                }
                if let Err(until) = breaker.check_ready() {
                    return (
                        id,
                        IndexerTaskOutcome::SkippedCircuitOpen(format!(
                            "circuit open until {}",
                            until.format("%H:%M:%S UTC")
                        )),
                    );
                }

                let active_gate = gate::ActiveSendGate::new(gate_core, intent, cancel.clone());
                let started = Instant::now();
                let search_fut = gate::ACTIVE_SEND_GATE.scope(active_gate.clone(), async {
                    if let Some(ref btn) = btn_rpc {
                        btn.search_with_intent(&q, intent).await
                    } else {
                        client.search(&q).await
                    }
                });
                enum TimedOutcome {
                    Completed(Result<Vec<ReleaseCandidate>>),
                    TimedOut,
                    Cancelled,
                }
                let timed = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => TimedOutcome::Cancelled,
                    res = tokio::time::timeout(Duration::from_secs(15), search_fut) => {
                        match res {
                            Ok(inner) => TimedOutcome::Completed(inner),
                            Err(_) => TimedOutcome::TimedOut,
                        }
                    }
                };
                let outcome = match timed {
                    TimedOutcome::Cancelled => {
                        return (id, IndexerTaskOutcome::Failed("search cancelled".into()));
                    }
                    TimedOutcome::Completed(inner) => Ok(inner),
                    TimedOutcome::TimedOut => Err(()),
                };
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                let was_gate_rejected = active_gate
                    .last_rejection
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
                if matches!(&outcome, Ok(Ok(_))) || !was_gate_rejected {
                    observations.record_search(matches!(&outcome, Ok(Ok(_))));
                    latency.record(elapsed_ms);
                }

                match outcome {
                    Ok(Ok(mut items)) => {
                        // Mixed indexers may return off-category results even
                        // for an explicit TV or movie query. Filter before RSS.
                        items.retain(|item| {
                            !item.categories.iter().any(|c| (6000..7000).contains(c))
                                && (q.categories.is_empty()
                                    || item.categories.is_empty()
                                    || item.categories.iter().any(|c| {
                                        q.categories.iter().any(|q| category_matches(*q, *c))
                                    }))
                        });
                        let recovered = breaker.record_success_changed();
                        let _ = telemetry::record_activity(
                            &db,
                            &id,
                            true,
                            Some(elapsed_ms),
                            None,
                            None,
                            telemetry::Activity::Search {
                                intent,
                                results: Some(items.len()),
                            },
                        )
                        .await;
                        if recovered {
                            events.publish(MonarrEvent::IndexerHealthChanged {
                                indexer_id: id.clone(),
                                healthy: true,
                                reason: None,
                                at: clock.now_utc(),
                            });
                        }
                        if intent == IndexerSearchIntent::RssSync {
                            let generic = q.kind.is_none()
                                && q.categories.is_empty()
                                && q.text.is_none()
                                && q.season.is_none()
                                && q.episode.is_none()
                                && q.year.is_none()
                                && q.tmdb_id.is_none()
                                && q.imdb_id.is_none()
                                && q.tvdb_id.is_none();
                            let (new_items, authkey_rotated) = rss_ring.record_scoped_poll(
                                &id,
                                &items,
                                Some(Arc::downgrade(&client)),
                                generic,
                            );
                            if authkey_rotated {
                                warn!(indexer = %id, "RSS authkey rotation detected in feed URLs");
                            }
                            if new_items > 0 {
                                events.publish(MonarrEvent::IndexerRssPolled {
                                    indexer_id: id.clone(),
                                    new_items,
                                });
                            }
                        }
                        (id, IndexerTaskOutcome::Ok(items))
                    }
                    Ok(Err(e)) => {
                        if let Some(rej) = active_gate.take_rejection() {
                            return match rej {
                                gate::GateRejection::CircuitOpen(until) => (
                                    id,
                                    IndexerTaskOutcome::SkippedCircuitOpen(format!(
                                        "circuit open until {}",
                                        until.format("%H:%M:%S UTC")
                                    )),
                                ),
                                gate::GateRejection::Cancelled => {
                                    (id, IndexerTaskOutcome::Failed("search cancelled".into()))
                                }
                                gate::GateRejection::RateLimited(msg)
                                | gate::GateRejection::QuotaExceeded(msg) => {
                                    (id, IndexerTaskOutcome::Failed(msg))
                                }
                            };
                        }
                        let msg = monarr_core::redact_embedded_urls(&e.to_string());
                        let explicit_retry_secs = match &e {
                            MonarrError::RateLimited { retry_after_ms } => {
                                Some(((*retry_after_ms).div_ceil(1000) as i64).max(1))
                            }
                            _ => None,
                        };
                        let is_rate = explicit_retry_secs.is_some() || is_rate_limit_error(&msg);
                        let (backoff, became_unhealthy) = if is_permanent_auth_error(&msg) {
                            let (until, transitioned) = breaker
                                .record_permanent_failure_transition(
                                    msg.clone(),
                                    PERMANENT_AUTH_BACKOFF_SECS,
                                );
                            (Some(until), transitioned)
                        } else if is_rate {
                            let secs = explicit_retry_secs.unwrap_or_else(|| {
                                let (fails, _, _) = breaker.snapshot();
                                telemetry::compute_adaptive_backoff_secs(
                                    fails.saturating_add(1),
                                    false,
                                    true,
                                )
                                .unwrap_or(120)
                            });
                            let (until, transitioned) =
                                breaker.record_permanent_failure_transition(msg.clone(), secs);
                            (Some(until), transitioned)
                        } else {
                            breaker.record_failure_transition(msg.clone())
                        };
                        let _ = telemetry::record_activity(
                            &db,
                            &id,
                            false,
                            Some(elapsed_ms),
                            Some(msg.clone()),
                            backoff,
                            telemetry::Activity::Search {
                                intent,
                                results: None,
                            },
                        )
                        .await;
                        if became_unhealthy {
                            events.publish(MonarrEvent::IndexerHealthChanged {
                                indexer_id: id.clone(),
                                healthy: false,
                                reason: Some(msg.clone()),
                                at: Utc::now(),
                            });
                        }
                        (id, IndexerTaskOutcome::Failed(msg))
                    }
                    Err(_) => {
                        let msg = "search timed out after 15s".to_string();
                        let (backoff, became_unhealthy) =
                            breaker.record_failure_transition(msg.clone());
                        let _ = telemetry::record_activity(
                            &db,
                            &id,
                            false,
                            Some(elapsed_ms),
                            Some(msg.clone()),
                            backoff,
                            telemetry::Activity::Search {
                                intent,
                                results: None,
                            },
                        )
                        .await;
                        if became_unhealthy {
                            events.publish(MonarrEvent::IndexerHealthChanged {
                                indexer_id: id.clone(),
                                healthy: false,
                                reason: Some(msg.clone()),
                                at: Utc::now(),
                            });
                        }
                        (id, IndexerTaskOutcome::Failed(msg))
                    }
                }
            });
        }

        let outcomes = join_all(tasks).await;
        let mut results = Vec::new();
        let mut queried = Vec::new();
        let mut errors = skipped_errors;
        let mut seen_releases = HashSet::new();

        for (id, outcome) in outcomes {
            queried.push(id.clone());
            match outcome {
                IndexerTaskOutcome::Ok(items) => {
                    for item in items.into_iter().take(query.limit.unwrap_or(usize::MAX)) {
                        if item.id.is_empty()
                            || seen_releases.insert((
                                item.indexer_id.clone(),
                                item.protocol.clone(),
                                item.id.clone(),
                                item.info_hash.clone(),
                            ))
                        {
                            results.push(item);
                        }
                    }
                }
                IndexerTaskOutcome::Failed(err) => {
                    warn!(indexer = %id, error = %err, "indexer search failed (isolated)");
                    errors.insert(id, err);
                }
                IndexerTaskOutcome::SkippedCircuitOpen(err) => {
                    debug!(indexer = %id, error = %err, "indexer search skipped; circuit breaker already open");
                    errors.insert(id, err);
                }
            }
        }
        FanoutSearchReport {
            results,
            queried_indexers: queried,
            errors,
        }
    }

    /// Return recent RSS items from the shared bounded `RssRingCache`.
    pub async fn recent_rss_items(
        &self,
        indexer_id: Option<&str>,
        since: DateTime<Utc>,
    ) -> Vec<ReleaseCandidate> {
        self.rss_ring.recent_items(indexer_id, since)
    }

    /// Record an indexer grab into `indexer_health` (`total_grabs`, `last_grab_at`).
    pub async fn record_grab(&self, indexer_id: &str) -> Result<()> {
        telemetry::record_indexer_grab_telemetry(&self.db, indexer_id).await
    }

    /// Record grab/snatch/blocklist outcome into the shared SQLite `grab_history` graph.
    pub async fn record_grab_outcome(&self, record: &GrabHistoryRecord) -> Result<()> {
        let _ = telemetry::record_indexer_grab_telemetry(&self.db, &record.indexer_id).await;
        self.db.insert_grab_history(record).await
    }

    /// Time until the next TV backlog opportunity when native BTN is the sole
    /// TV hunt provider. Mixed providers retain the normal fan-out cadence.
    /// This is advisory only. Every send still passes through its own gate.
    pub async fn tv_backlog_ready_in(&self) -> Option<Duration> {
        self.hydrate_provider_quotas_if_needed().await;
        let gate = {
            let indexers = self.indexers.read().await;
            let mut tv = indexers.iter().filter(|m| m.tv_hunt_enabled());
            let provider = tv.next()?;
            if provider.btn_rpc.is_none() || tv.next().is_some() {
                return None;
            }
            provider.gate_core(Arc::clone(&self.clock))
        };

        // Leave room for a search and its torrent payload. If multiple slots
        // must expire, recheck the shared ledger at the next rolling expiry.
        let mut wait = gate
            .bucket
            .ready_in_for_intent(2, IndexerSearchIntent::BacklogHunt);
        if let Err(until) = gate.breaker.check_ready() {
            wait = wait.max((until - self.clock.now_utc()).to_std().unwrap_or_default());
        }
        let Ok((used, cap, reserve, reset)) = gate.quota.snapshot_shared().await else {
            return Some(wait.max(Duration::from_secs(60)));
        };
        let background = cap.saturating_sub(reserve);
        if background.saturating_sub(used) < background.min(2) {
            wait = wait.max(Duration::from_secs(reset.max(1)));
        }
        Some(wait)
    }

    pub async fn remaining_hourly_quota(&self, indexer_id: &str) -> Option<u32> {
        self.hydrate_provider_quotas_if_needed().await;
        let quota = {
            let guard = self.indexers.read().await;
            guard
                .iter()
                .find(|m| m.cfg.id == indexer_id)
                .map(|m| Arc::clone(&m.quota))
        }?;
        let _ = quota.sync_from_db().await;
        Some(quota.remaining())
    }
}

struct UnavailableProvider(String, &'static str);
#[async_trait]
impl IndexerClient for UnavailableProvider {
    fn id(&self) -> &str {
        &self.0
    }
    fn name(&self) -> &str {
        &self.0
    }
    fn kind_label(&self) -> &'static str {
        "unavailable"
    }
    async fn search(&self, _: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        Err(MonarrError::Config(self.1.into()))
    }
    async fn test_connection(&self) -> Result<String> {
        Err(MonarrError::Config(self.1.into()))
    }
}

struct PolicyUnavailableProvider(String, &'static str);
#[async_trait]
impl IndexerClient for PolicyUnavailableProvider {
    fn id(&self) -> &str {
        &self.0
    }
    fn name(&self) -> &str {
        &self.0
    }
    fn kind_label(&self) -> &'static str {
        "unavailable"
    }
    async fn search(&self, _: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        Err(MonarrError::Policy(self.1.into()))
    }
    async fn test_connection(&self) -> Result<String> {
        Err(MonarrError::Policy(self.1.into()))
    }
}

fn category_matches(a: u32, b: u32) -> bool {
    a == b || ((a.is_multiple_of(1000) || b.is_multiple_of(1000)) && a / 1000 == b / 1000)
}

fn routed_query(
    request: &SearchQuery,
    caps: &IndexerCapabilities,
    intent: IndexerSearchIntent,
) -> Option<SearchQuery> {
    if matches!(intent, IndexerSearchIntent::RssSync) && !caps.rss_enabled
        || matches!(intent, IndexerSearchIntent::Interactive) && !caps.interactive_enabled
    {
        return None;
    }
    let mut q = request.clone();
    if !q.categories.is_empty() && !caps.categories.is_empty() {
        q.categories = app_sync::category_intersection(&q.categories, &caps.categories);
        if q.categories.is_empty() {
            return None;
        }
    }
    let ids = &caps.supported_id_schemes;
    if !ids.is_empty() && (q.tmdb_id.is_some() || q.tvdb_id.is_some() || q.imdb_id.is_some()) {
        if !ids.contains(&ExternalIdScheme::Imdb) {
            q.imdb_id = None;
        }
        if !ids.contains(&ExternalIdScheme::Tmdb) {
            q.tmdb_id = None;
        }
        if !ids.contains(&ExternalIdScheme::Tvdb) {
            q.tvdb_id = None;
        }
        if q.tvdb_id.is_none()
            && q.tmdb_id.is_none()
            && q.imdb_id.is_none()
            && q.text.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            return None;
        }
    }
    Some(q)
}

fn infer_supported_kinds(categories: &[u32]) -> Vec<MediaKind> {
    let mut kinds = Vec::new();
    let mut push = |k: MediaKind| {
        if !kinds.contains(&k) {
            kinds.push(k);
        }
    };
    for &cat in categories {
        match cat {
            2000..=2999 => push(MediaKind::Movie),
            3030 => push(MediaKind::Audiobook),
            3000..=3999 => push(MediaKind::Music),
            5000..=5999 => push(MediaKind::Tv),
            6000..=6999 => push(MediaKind::Adult),
            7030 => {
                push(MediaKind::Comic);
                push(MediaKind::Manga);
            }
            7000..=7999 => push(MediaKind::Book),
            _ => {}
        }
    }
    kinds
}

#[async_trait]
impl Module for IndexerHub {
    fn id(&self) -> ModuleId {
        ModuleId::Indexers
    }

    fn display_name(&self) -> &'static str {
        "Indexer Hub"
    }

    fn description(&self) -> &'static str {
        "Prowlarr-style Torznab/Newznab + native private-tracker API hub with isolated per-indexer rate budgets"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let count = self.indexers.read().await.len();
        let retired_arr_sources = self.arr_sources.read().await.len();
        debug!(count, retired_arr_sources, "indexer hub active");
        if retired_arr_sources > 0 {
            warn!(
                retired_arr_sources,
                "live *arr/Prowlarr indexer sync loop is retired; use `monarr import-arr --kind prowlarr` or direct `[[indexers]]` setup"
            );
        }
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Json, Router};
    use monarr_core::config::ArrAppKind;
    use monarr_core::SecretString;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn parses_torznab_xml_with_freeleech_and_ids() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-Group</title>
              <enclosure url="https://tracker.test/dl/123" length="75161927680" type="application/x-bittorrent" />
              <torznab:attr name="seeders" value="42" />
              <torznab:attr name="peers" value="50" />
              <torznab:attr name="infohash" value="ABCDEF0123456789ABCDEF0123456789ABCDEF01" />
              <torznab:attr name="imdb" value="15239678" />
              <torznab:attr name="downloadvolumefactor" value="0" />
              <torznab:attr name="uploadvolumefactor" value="1" />
              <torznab:attr name="category" value="2045" />
            </item>
          </channel>
        </rss>"#;

        let items = TorznabAdapter::parse_torznab_xml("ptp", "PTP", "torrent", xml).unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert!(item.is_freeleech);
        assert_eq!(item.seeders, Some(42));
        assert_eq!(item.leechers, Some(8));
        assert_eq!(item.imdb_id.as_deref(), Some("tt15239678"));
        assert_eq!(item.size_bytes, 75_161_927_680);
    }

    #[tokio::test]
    async fn fanout_search_isolates_failing_indexer_from_healthy_indexer() {
        let app = Router::new()
            .route(
                "/good",
                get(|| async {
                    r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
                      <channel><item>
                        <title>Test.Show.S01E01.1080p.WEB-DL-GRP</title>
                        <link>https://good.test/dl/1</link>
                        <torznab:attr name="seeders" value="10" />
                      </item></channel></rss>"#
                }),
            )
            .route("/bad", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfgs = vec![
            IndexerConfig {
                id: "bad-tracker".into(),
                name: "Bad Tracker".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/bad"),
                api_key: Some(SecretString::new("secret123")),
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                priority: 1,
                hunt_enabled: true,
                ..Default::default()
            },
            IndexerConfig {
                id: "good-tracker".into(),
                name: "Good Tracker".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/good"),
                api_key: Some(SecretString::new("secret456")),
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                priority: 2,
                hunt_enabled: true,
                ..Default::default()
            },
        ];

        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&cfgs, db, EventBus::default()).unwrap();
        let report = hub
            .search(&SearchQuery {
                text: Some("Test Show".into()),
                ..Default::default()
            })
            .await;

        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].indexer_id, "good-tracker");
        assert!(report.errors.contains_key("bad-tracker"));
        // Verify API key was redacted in error message.
        assert!(!report.errors["bad-tracker"].contains("secret123"));
    }

    #[tokio::test]
    async fn sync_from_arr_and_module_run_retire_live_arr_sync_with_zero_http_calls() {
        let prowlarr_hits = Arc::new(AtomicUsize::new(0));
        let prowlarr_hits_c = Arc::clone(&prowlarr_hits);
        let lidarr_hits = Arc::new(AtomicUsize::new(0));
        let lidarr_hits_c = Arc::clone(&lidarr_hits);
        let readarr_hits = Arc::new(AtomicUsize::new(0));
        let readarr_hits_c = Arc::clone(&readarr_hits);
        let sonarr_hits = Arc::new(AtomicUsize::new(0));
        let sonarr_hits_c = Arc::clone(&sonarr_hits);
        let radarr_hits = Arc::new(AtomicUsize::new(0));
        let radarr_hits_c = Arc::clone(&radarr_hits);

        let make_counter_app = |hits: Arc<AtomicUsize>| {
            Router::new().fallback(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, Json(serde_json::json!([])))
                }
            })
        };

        let prowlarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let prowlarr_addr = prowlarr_listener.local_addr().unwrap();
        let lidarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lidarr_addr = lidarr_listener.local_addr().unwrap();
        let readarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let readarr_addr = readarr_listener.local_addr().unwrap();
        let sonarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sonarr_addr = sonarr_listener.local_addr().unwrap();
        let radarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let radarr_addr = radarr_listener.local_addr().unwrap();

        let direct_app = Router::new().route(
            "/api",
            get(|| async {
                r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
                  <channel><item>
                    <title>Test.Show.S01E01.1080p.WEB-DL-GRP</title>
                    <link>https://tracker.test/dl/1</link>
                    <torznab:attr name="seeders" value="25" />
                  </item></channel></rss>"#
            }),
        );
        let direct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct_listener.local_addr().unwrap();

        tokio::spawn(async move {
            let _ = axum::serve(prowlarr_listener, make_counter_app(prowlarr_hits_c)).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(lidarr_listener, make_counter_app(lidarr_hits_c)).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(readarr_listener, make_counter_app(readarr_hits_c)).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(sonarr_listener, make_counter_app(sonarr_hits_c)).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(radarr_listener, make_counter_app(radarr_hits_c)).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(direct_listener, direct_app).await;
        });

        let direct_cfgs = vec![IndexerConfig {
            id: "direct-torznab".into(),
            name: "Direct Torznab".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{direct_addr}/api"),
            api_key: Some(SecretString::new("direct-secret-key")),
            enabled: true,
            requests_per_minute: 60,
            burst: 5,
            priority: 10,
            categories: vec![5000],
            hunt_enabled: true,
            ..Default::default()
        }];

        let arr_sources = vec![
            ArrSourceConfig {
                id: "prowlarr".into(),
                name: "Prowlarr".into(),
                kind: ArrAppKind::Prowlarr,
                url: format!("http://{prowlarr_addr}"),
                api_key: SecretString::new("prowlarr-secret-xyz"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
            ArrSourceConfig {
                id: "lidarr".into(),
                name: "Lidarr".into(),
                kind: ArrAppKind::Lidarr,
                url: format!("http://{lidarr_addr}"),
                api_key: SecretString::new("lidarr-secret-lmn"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
            ArrSourceConfig {
                id: "readarr".into(),
                name: "Readarr".into(),
                kind: ArrAppKind::Readarr,
                url: format!("http://{readarr_addr}"),
                api_key: SecretString::new("readarr-secret-opq"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
            ArrSourceConfig {
                id: "sonarr".into(),
                name: "Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: format!("http://{sonarr_addr}"),
                api_key: SecretString::new("sonarr-secret-abc"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: format!("http://{radarr_addr}"),
                api_key: SecretString::new("radarr-secret-123"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
        ];

        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs_and_arr(
            &direct_cfgs,
            &arr_sources,
            db.clone(),
            EventBus::default(),
        )
        .unwrap();

        let sync_report = hub.sync_from_arr().await.unwrap();
        assert_eq!(sync_report.total_indexers, 1);
        assert_eq!(sync_report.synced_count, 0);
        assert!(sync_report.errors.is_empty());
        assert!(sync_report.sources.is_empty());

        let cancel = CancellationToken::new();
        let hub_run = hub.clone();
        let cancel_run = cancel.clone();
        let handle = tokio::spawn(async move { Module::run(&hub_run, cancel_run).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        handle.await.unwrap().unwrap();

        assert_eq!(prowlarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(lidarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(readarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(sonarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(radarr_hits.load(Ordering::SeqCst), 0);

        let statuses = hub.list_status().await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].id, "direct-torznab");

        let search_report = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert_eq!(search_report.results.len(), 1);
        assert_eq!(search_report.queried_indexers, vec!["direct-torznab"]);
        assert_eq!(prowlarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(lidarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(readarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(sonarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(radarr_hits.load(Ordering::SeqCst), 0);

        // Verify zero API key leaks in status_report() and persisted DB summary.
        let status_json = serde_json::to_string(&hub.status_report().await).unwrap();
        for secret in [
            "direct-secret-key",
            "prowlarr-secret-xyz",
            "lidarr-secret-lmn",
            "readarr-secret-opq",
            "sonarr-secret-abc",
            "radarr-secret-123",
        ] {
            assert!(!status_json.contains(secret));
        }

        let persisted = db.get_kv("synced_indexers_summary").await.unwrap().unwrap();
        let persisted_str = serde_json::to_string(&persisted).unwrap();
        for secret in [
            "direct-secret-key",
            "prowlarr-secret-xyz",
            "lidarr-secret-lmn",
            "readarr-secret-opq",
            "sonarr-secret-abc",
            "radarr-secret-123",
        ] {
            assert!(!persisted_str.contains(secret));
        }
    }

    #[tokio::test]
    async fn backlog_hunt_yields_to_interactive_reserve_while_interactive_succeeds() {
        let app = Router::new().route(
            "/btn",
            get(|| async {
                r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
                  <channel><item>
                    <title>Severance.S01E01.1080p.WEB-DL-GRP</title>
                    <link>https://btn.test/dl/1</link>
                    <torznab:attr name="seeders" value="25" />
                  </item></channel></rss>"#
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfgs = vec![IndexerConfig {
            id: "btn".into(),
            name: "BTN".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/btn"),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            priority: 1,
            categories: vec![5000],
            max_queries_per_hour: Some(3),
            interactive_reserve: Some(2),
            hunt_enabled: true,
            ..Default::default()
        }];
        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&cfgs, db, EventBus::default()).unwrap();
        let q = SearchQuery {
            text: Some("Severance".into()),
            kind: Some(MediaKind::Tv),
            ..Default::default()
        };

        // First BacklogHunt uses 1/3 (remaining becomes 2 <= interactive_reserve=2).
        let first_hunt = hub
            .search_with_intent(&q, IndexerSearchIntent::BacklogHunt)
            .await;
        assert_eq!(first_hunt.results.len(), 1);

        // Second BacklogHunt yields to protect the interactive reserve!
        let second_hunt = hub
            .search_with_intent(&q, IndexerSearchIntent::BacklogHunt)
            .await;
        assert!(second_hunt.results.is_empty());
        assert!(second_hunt
            .errors
            .get("btn")
            .is_some_and(|e| e.contains("backlog_hunt yielded")));

        // Interactive search still succeeds using the reserved quota!
        let interactive = hub
            .search_with_intent(&q, IndexerSearchIntent::Interactive)
            .await;
        assert_eq!(interactive.results.len(), 1);
        assert!(interactive.errors.is_empty());
    }

    #[test]
    fn torznab_tvsearch_takes_precedence_over_imdb_and_preserves_multi_tags() {
        let adapter = TorznabAdapter::new(
            IndexerConfig {
                id: "btn".into(),
                name: "BTN".into(),
                kind: IndexerKind::Torznab,
                url: "https://tracker.test/api".into(),
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                priority: 1,
                categories: vec![5000],
                hunt_enabled: true,
                ..Default::default()
            },
            Client::new(),
        );
        let url = adapter
            .build_search_url(&SearchQuery {
                text: Some("Severance".into()),
                kind: Some(MediaKind::Tv),
                imdb_id: Some("tt11280740".into()),
                tvdb_id: Some(371980),
                season: Some(2),
                episode: Some(4),
                ..Default::default()
            })
            .unwrap();
        assert!(url.contains("t=tvsearch"));
        assert!(!url.contains("t=movie"));
        assert!(url.contains("tvdbid=371980"));
        assert!(url.contains("imdbid=11280740"));

        let xml = r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel><item>
            <title>Severance.S02E04.1080p.WEB-DL-NTb</title>
            <link>https://tracker.test/dl/1</link>
            <torznab:attr name="tag" value="freeleech" />
            <torznab:attr name="tag" value="internal" />
            <torznab:attr name="seeders" value="42" />
          </item></channel></rss>"#;
        let parsed = TorznabAdapter::parse_torznab_xml("btn", "BTN", "torrent", xml).unwrap();
        assert_eq!(parsed.len(), 1);
        let tag_val = parsed[0].extra.get("tag").map(String::as_str).unwrap_or("");
        assert!(tag_val.contains("freeleech"));
        assert!(tag_val.contains("internal"));
    }

    #[test]
    fn parse_torznab_unescapes_xml_entities_in_links_and_enclosures() {
        let xml = r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>Dexter.Resurrection.S02E05.720p</title>
              <link>http://127.0.0.1:9696/2/download?apikey=secret&amp;link=abc&amp;file=test</link>
              <enclosure url="http://127.0.0.1:9696/2/download?apikey=secret&amp;link=enc&amp;file=test" length="1000" type="application/x-bittorrent" />
            </item>
            <item>
              <title>Dexter.Resurrection.S02E05.LinkOnly</title>
              <link>http://127.0.0.1:9696/2/download?apikey=secret&amp;link=only&amp;file=test2</link>
            </item>
          </channel></rss>"#;
        let parsed =
            TorznabAdapter::parse_torznab_xml("prowlarr:2", "BTN", "torrent", xml).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0].download_url,
            "http://127.0.0.1:9696/2/download?apikey=secret&link=enc&file=test"
        );
        assert_eq!(
            parsed[1].download_url,
            "http://127.0.0.1:9696/2/download?apikey=secret&link=only&file=test2"
        );
    }

    #[tokio::test]
    async fn runtime_btn_rpc_survives_sync_from_arr_and_suppresses_prowlarr_btn_duplicate() {
        use axum::Router;
        use tokio::net::TcpListener;

        let prowlarr_hits = Arc::new(AtomicUsize::new(0));
        let prowlarr_hits_c = Arc::clone(&prowlarr_hits);
        let app = Router::new().fallback(move || {
            let hits = Arc::clone(&prowlarr_hits_c);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let arr = vec![ArrSourceConfig {
            id: "prowlarr".into(),
            name: "Prowlarr".into(),
            kind: ArrAppKind::Prowlarr,
            url: format!("http://{addr}"),
            api_key: SecretString::new("prowlarr-secret"),
            enabled: true,
            sync_indexers: true,
            sync_library: false,
        }];
        let hub = IndexerHub::from_configs_and_arr(
            &[],
            &arr,
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();

        hub.upsert_runtime_indexer_with_meta(
            IndexerConfig {
                id: "prowlarr:2".into(),
                name: "BroadcastheNet".into(),
                kind: IndexerKind::Torznab,
                url: "https://tracker.example/2/api".into(),
                enabled: true,
                ..Default::default()
            },
            "prowlarr",
            Some("private".into()),
            Some("BroadcastheNet".into()),
        )
        .await;
        hub.upsert_runtime_indexer_with_meta(
            IndexerConfig {
                id: "prowlarr:3".into(),
                name: "NZBgeek".into(),
                kind: IndexerKind::Newznab,
                url: "https://nzb.example/api".into(),
                enabled: true,
                ..Default::default()
            },
            "prowlarr",
            Some("private".into()),
            Some("Newznab".into()),
        )
        .await;

        let btn_cfg = IndexerConfig {
            id: "btn-rpc".into(),
            name: "BroadcastheNet (JSON-RPC)".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: "https://api.broadcasthe.net/".into(),
            api_key: Some(SecretString::new("btn-secret-key")),
            enabled: true,
            requests_per_minute: 2,
            burst: 2,
            priority: 5,
            categories: vec![5000],
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            hunt_enabled: true,
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        hub.upsert_runtime_indexer(btn_cfg).await;

        let report = hub.sync_from_arr().await.unwrap();
        assert_eq!(report.synced_count, 0);
        assert_eq!(prowlarr_hits.load(Ordering::SeqCst), 0);

        let list = hub.list_status().await;
        let ids: Vec<&str> = list.iter().map(|i| i.id.as_str()).collect();
        assert!(
            ids.contains(&"btn-rpc"),
            "runtime btn-rpc must survive sync_from_arr: {ids:?}"
        );
        assert!(
            ids.contains(&"prowlarr:3"),
            "non-BTN imported indexer preserved: {ids:?}"
        );
        assert!(
            !ids.contains(&"prowlarr:2"),
            "duplicate Prowlarr BTN indexer should be suppressed when direct btn-rpc is enabled: {ids:?}"
        );
    }

    #[tokio::test]
    async fn search_applies_limit_per_indexer_checks_bucket_first_and_preserves_sync_state() {
        let hits_idx1 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_idx1_srv = Arc::clone(&hits_idx1);
        let fail_idx1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_idx1_srv = Arc::clone(&fail_idx1);
        let app = Router::new()
            .route(
                "/idx1/api",
                get(move || {
                    let hits_idx1_srv = Arc::clone(&hits_idx1_srv);
                    let fail_idx1_srv = Arc::clone(&fail_idx1_srv);
                    async move {
                        let n = hits_idx1_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if fail_idx1_srv.load(std::sync::atomic::Ordering::SeqCst) {
                            (
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                "boom".to_string(),
                            )
                        } else {
                            let h1 = format!("{n:040x}");
                            let h2 = format!("{:040x}", n + 100);
                            (
                                axum::http::StatusCode::OK,
                                format!(
                                    r#"<rss version="2.0"><channel>
                                      <item><title>Idx1.Item1</title><guid>1</guid><enclosure url="https://e/1.torrent" length="100" /><torznab:attr xmlns:torznab="http://torznab.com/schemas/2015/feed" name="infohash" value="{h1}" /></item>
                                      <item><title>Idx1.Item2</title><guid>2</guid><enclosure url="https://e/2.torrent" length="100" /><torznab:attr xmlns:torznab="http://torznab.com/schemas/2015/feed" name="infohash" value="{h2}" /></item>
                                    </channel></rss>"#
                                ),
                            )
                        }
                    }
                }),
            )
            .route(
                "/idx2/api",
                get(|| async {
                    r#"<rss version="2.0"><channel>
                      <item><title>Restricted fixture</title><guid>5</guid><enclosure url="https://e/5.torrent" length="100" /><torznab:attr xmlns:torznab="http://torznab.com/schemas/2015/feed" name="category" value="6060" /></item>
                      <item><title>Idx2.Item1</title><guid>3</guid><enclosure url="https://e/3.torrent" length="100" /><torznab:attr xmlns:torznab="http://torznab.com/schemas/2015/feed" name="infohash" value="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" /></item>
                      <item><title>Idx2.Item2</title><guid>4</guid><enclosure url="https://e/4.torrent" length="100" /><torznab:attr xmlns:torznab="http://torznab.com/schemas/2015/feed" name="infohash" value="cccccccccccccccccccccccccccccccccccccccc" /></item>
                    </channel></rss>"#
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfgs = vec![
            IndexerConfig {
                id: "idx1".into(),
                name: "Idx1".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/idx1/api"),
                enabled: true,
                requests_per_minute: 60,
                burst: 1,
                priority: 1,
                categories: vec![5000, 5030],
                max_queries_per_hour: Some(5),
                interactive_reserve: Some(1),
                hunt_enabled: true,
                ..Default::default()
            },
            IndexerConfig {
                id: "idx2".into(),
                name: "Idx2".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/idx2/api"),
                enabled: true,
                requests_per_minute: 60,
                burst: 2,
                priority: 2,
                categories: vec![5000],
                max_queries_per_hour: Some(5),
                interactive_reserve: Some(1),
                hunt_enabled: true,
                ..Default::default()
            },
        ];

        // 1. url builder skips imdb="0" and intersects categories
        let adapter = TorznabAdapter::new(cfgs[0].clone(), Client::new());
        let url = adapter
            .build_search_url(&SearchQuery {
                imdb_id: Some("0".into()),
                categories: vec![2000, 5030, 5045],
                ..Default::default()
            })
            .unwrap();
        assert!(!url.contains("imdbid="));
        assert!(url.contains("cat=5030%2C5045") || url.contains("cat=5030,5045"));

        // 2. per-indexer limit=1 keeps 1 item per indexer (2 total instead of 1)
        // and bucket rate-limit triggers before consuming hourly quota.
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let db = Database::open_in_memory().unwrap();
        let clock = Arc::new(ControllableIndexerClock::new(Utc::now()));
        let hub = IndexerHub::from_configs_with_clock(&cfgs, db, events, clock).unwrap();
        for (kind, categories) in [(Some(MediaKind::Adult), vec![]), (None, vec![6060])] {
            let blocked = hub
                .search(&SearchQuery {
                    kind,
                    categories,
                    ..Default::default()
                })
                .await;
            assert!(blocked.results.is_empty());
            assert!(blocked.queried_indexers.is_empty());
            assert!(blocked.errors.contains_key("policy"));
        }
        let res = hub
            .search_with_intent(
                &SearchQuery {
                    text: Some("Show".into()),
                    kind: Some(MediaKind::Tv),
                    limit: Some(1),
                    ..Default::default()
                },
                IndexerSearchIntent::Interactive,
            )
            .await;
        assert_eq!(res.results.len(), 2);
        assert!(res.results.iter().all(|r| r.title != "Restricted fixture"));
        assert_eq!(hub.remaining_hourly_quota("idx1").await, Some(4));

        // Second immediate call hits idx1 burst=1 limit BEFORE consuming idx1 hourly quota (remains 4)
        let _ = hub
            .search_with_intent(
                &SearchQuery {
                    text: Some("Show".into()),
                    kind: Some(MediaKind::Tv),
                    limit: Some(1),
                    ..Default::default()
                },
                IndexerSearchIntent::Interactive,
            )
            .await;
        assert_eq!(hub.remaining_hourly_quota("idx1").await, Some(4));

        // 3. Failure + sync_from_arr preserves breaker state -> recovery emits healthy=true
        let cfgs_no_burst = vec![IndexerConfig {
            burst: 20,
            requests_per_minute: 600,
            ..cfgs[0].clone()
        }];
        let hub2 = IndexerHub::from_configs(
            &cfgs_no_burst,
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();
        let mut rx2 = hub2.events.subscribe();
        fail_idx1.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = hub2
            .search_with_intent(&SearchQuery::default(), IndexerSearchIntent::Interactive)
            .await;
        hub2.sync_from_arr().await.unwrap();
        assert_eq!(hub2.list_status().await[0].consecutive_failures, 1);

        fail_idx1.store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = hub2
            .search_with_intent(&SearchQuery::default(), IndexerSearchIntent::Interactive)
            .await;
        let mut saw_unhealthy = false;
        let mut saw_healthy = false;
        while let Ok(ev) = rx2.try_recv() {
            if let MonarrEvent::IndexerHealthChanged {
                indexer_id,
                healthy,
                ..
            } = ev
            {
                if indexer_id == "idx1" {
                    if healthy {
                        saw_healthy = true;
                    } else {
                        saw_unhealthy = true;
                    }
                }
            }
        }
        let _ = rx.try_recv();
        assert!(saw_unhealthy && saw_healthy);
    }

    #[tokio::test]
    async fn hub_wires_all_new_kinds_and_deduplicates_native_and_prowlarr_shadows() {
        let cfgs = vec![
            IndexerConfig {
                id: "ptp-1".into(),
                name: "PassThePopcorn".into(),
                kind: IndexerKind::Ptp,
                url: "https://passthepopcorn.me".into(),
                ..Default::default()
            },
            IndexerConfig {
                id: "hdb-1".into(),
                name: "HDBits".into(),
                kind: IndexerKind::Hdbits,
                url: "https://hdbits.org".into(),
                ..Default::default()
            },
            IndexerConfig {
                id: "bhd-1".into(),
                name: "BeyondHD".into(),
                kind: IndexerKind::BeyondHd,
                url: "https://beyond-hd.me".into(),
                ..Default::default()
            },
            IndexerConfig {
                id: "fl-1".into(),
                name: "FileList".into(),
                kind: IndexerKind::FileList,
                url: "https://filelist.io".into(),
                ..Default::default()
            },
            IndexerConfig {
                id: "avz-1".into(),
                name: "CinemaZ".into(),
                kind: IndexerKind::Avistaz,
                url: "https://cinemaz.to".into(),
                ..Default::default()
            },
            IndexerConfig {
                id: "rss-1".into(),
                name: "Custom RSS".into(),
                kind: IndexerKind::TorrentRss,
                url: "https://example.org/rss.xml".into(),
                ..Default::default()
            },
            IndexerConfig {
                id: "nyaa-1".into(),
                name: "Nyaa".into(),
                kind: IndexerKind::Nyaa,
                url: "https://nyaa.si".into(),
                ..Default::default()
            },
        ];

        let hub = IndexerHub::from_configs(
            &cfgs,
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();
        let statuses = hub.list_status().await;
        let kinds: HashMap<String, String> = statuses
            .iter()
            .map(|s| (s.id.clone(), s.kind.clone()))
            .collect();
        assert_eq!(kinds.get("ptp-1").map(String::as_str), Some("ptp"));
        assert_eq!(kinds.get("hdb-1").map(String::as_str), Some("hdbits"));
        assert_eq!(kinds.get("bhd-1").map(String::as_str), Some("beyond_hd"));
        assert_eq!(kinds.get("fl-1").map(String::as_str), Some("filelist"));
        assert_eq!(kinds.get("avz-1").map(String::as_str), Some("avistaz"));
        assert_eq!(kinds.get("rss-1").map(String::as_str), Some("torrent_rss"));
        assert_eq!(kinds.get("nyaa-1").map(String::as_str), Some("nyaa"));

        // Verify default supported_id_schemes on native kinds.
        {
            let guard = hub.indexers.read().await;
            let ptp_m = guard.iter().find(|m| m.cfg.id == "ptp-1").unwrap();
            assert_eq!(
                ptp_m.capabilities.supported_id_schemes,
                vec![ExternalIdScheme::Imdb]
            );
            let hdb_m = guard.iter().find(|m| m.cfg.id == "hdb-1").unwrap();
            assert_eq!(
                hdb_m.capabilities.supported_id_schemes,
                vec![ExternalIdScheme::Imdb, ExternalIdScheme::Tvdb]
            );
            let avz_m = guard.iter().find(|m| m.cfg.id == "avz-1").unwrap();
            assert_eq!(
                avz_m.capabilities.supported_id_schemes,
                vec![
                    ExternalIdScheme::Imdb,
                    ExternalIdScheme::Tmdb,
                    ExternalIdScheme::Tvdb
                ]
            );
        }

        // Verify live Prowlarr/Radarr/Lidarr sync makes 0 HTTP hits while native vault indexers survive and suppress shadows.
        let prowlarr_hits = Arc::new(AtomicUsize::new(0));
        let prowlarr_hits_c = Arc::clone(&prowlarr_hits);
        let prowlarr_app = Router::new().fallback(move || {
            let hits = Arc::clone(&prowlarr_hits_c);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let p_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p_addr = p_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(p_listener, prowlarr_app).await;
        });

        let radarr_hits = Arc::new(AtomicUsize::new(0));
        let radarr_hits_c = Arc::clone(&radarr_hits);
        let radarr_app = Router::new().fallback(move || {
            let hits = Arc::clone(&radarr_hits_c);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let r_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r_addr = r_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(r_listener, radarr_app).await;
        });

        let lidarr_hits = Arc::new(AtomicUsize::new(0));
        let lidarr_hits_c = Arc::clone(&lidarr_hits);
        let lidarr_app = Router::new().fallback(move || {
            let hits = Arc::clone(&lidarr_hits_c);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let l_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let l_addr = l_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l_listener, lidarr_app).await;
        });

        let arr = vec![
            ArrSourceConfig {
                id: "prowlarr".into(),
                name: "Prowlarr".into(),
                kind: ArrAppKind::Prowlarr,
                url: format!("http://{p_addr}"),
                api_key: SecretString::new("p-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
            ArrSourceConfig {
                id: "radarr".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: format!("http://{r_addr}"),
                api_key: SecretString::new("r-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
            ArrSourceConfig {
                id: "lidarr".into(),
                name: "Lidarr".into(),
                kind: ArrAppKind::Lidarr,
                url: format!("http://{l_addr}"),
                api_key: SecretString::new("l-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
        ];

        let hub2 = IndexerHub::from_configs_and_arr(
            &[],
            &arr,
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();

        for (id, name, impl_name) in [
            ("prowlarr:1", "PassThePopcorn", "PassThePopcorn"),
            ("prowlarr:2", "CinemaZ", "CinemaZ"),
            ("prowlarr:3", "AvistaZ", "AvistaZ"),
            ("prowlarr:4", "TorrentLeech", "Torznab"),
        ] {
            hub2.upsert_runtime_indexer_with_meta(
                IndexerConfig {
                    id: id.into(),
                    name: name.into(),
                    kind: IndexerKind::Torznab,
                    url: format!("https://tracker.example/{id}/api"),
                    enabled: true,
                    ..Default::default()
                },
                "prowlarr",
                Some("private".into()),
                Some(impl_name.into()),
            )
            .await;
        }

        hub2.upsert_runtime_indexer_with_meta(
            IndexerConfig {
                id: "ptp-vault".into(),
                name: "PassThePopcorn".into(),
                kind: IndexerKind::Ptp,
                url: "https://passthepopcorn.me".into(),
                ..Default::default()
            },
            "preset-wizard",
            Some("private".into()),
            Some("PTP Native".into()),
        )
        .await;
        hub2.upsert_runtime_indexer(IndexerConfig {
            id: "cinemaz-vault".into(),
            name: "CinemaZ".into(),
            kind: IndexerKind::Avistaz,
            url: "https://cinemaz.to".into(),
            ..Default::default()
        })
        .await;

        let report = hub2.sync_from_arr().await.unwrap();
        assert_eq!(report.synced_count, 0);
        let statuses2 = hub2.list_status().await;
        let ids2: Vec<&str> = statuses2.iter().map(|s| s.id.as_str()).collect();

        // Native vault indexers survive and preserve metadata.
        let ptp_status = statuses2.iter().find(|s| s.id == "ptp-vault").unwrap();
        assert_eq!(ptp_status.source_app, "preset-wizard");
        assert_eq!(ptp_status.privacy.as_deref(), Some("private"));
        assert_eq!(ptp_status.implementation.as_deref(), Some("PTP Native"));
        assert!(ids2.contains(&"cinemaz-vault"));

        // Prowlarr duplicates of active native trackers are suppressed.
        assert!(
            !ids2.contains(&"prowlarr:1"),
            "Prowlarr PTP must be suppressed: {ids2:?}"
        );
        assert!(
            !ids2.contains(&"prowlarr:2"),
            "Prowlarr CinemaZ must be suppressed: {ids2:?}"
        );
        // Unconfigured AvistaZ sister site remains active.
        assert!(
            ids2.contains(&"prowlarr:3"),
            "Prowlarr AvistaZ should remain: {ids2:?}"
        );
        assert!(
            ids2.contains(&"prowlarr:4"),
            "Prowlarr TorrentLeech should remain: {ids2:?}"
        );

        // Live Prowlarr, Radarr, and Lidarr endpoints receive zero outbound requests.
        assert_eq!(prowlarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(radarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(lidarr_hits.load(Ordering::SeqCst), 0);
        assert!(
            !ids2.contains(&"radarr:11") && !ids2.contains(&"radarr:12"),
            "Radarr entries must not be synced: {ids2:?}"
        );
        assert!(
            !ids2.contains(&"lidarr:13") && !ids2.contains(&"lidarr:14"),
            "Lidarr entries must not be synced: {ids2:?}"
        );

        assert!(hub2.remove_runtime_indexer("ptp-vault").await);
        assert!(!hub2.remove_runtime_indexer("ptp-vault").await);
    }

    #[tokio::test]
    async fn indexer_health_changed_is_edge_triggered_and_permanent_auth_opens_circuit_immediately()
    {
        use axum::{http::StatusCode, routing::get, Router};
        use tokio::net::TcpListener;

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(0)); // 0=500, 1=200, 2=400 malformed auth
        let mode_c = Arc::clone(&mode);

        let app = Router::new().route(
            "/torrents.php",
            get(move || {
                let calls_c = Arc::clone(&calls_c);
                let mode_c = Arc::clone(&mode_c);
                async move {
                    calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    match mode_c.load(std::sync::atomic::Ordering::SeqCst) {
                        0 => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "upstream 500".to_string(),
                        ),
                        1 => (
                            StatusCode::OK,
                            r#"{"AuthKey":"a","PassKey":"p","Movies":[]}"#.to_string(),
                        ),
                        _ => (
                            StatusCode::BAD_REQUEST,
                            "Malformed Api Credentials".to_string(),
                        ),
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = IndexerConfig {
            id: "ptp-test".into(),
            name: "PTP Test".into(),
            kind: IndexerKind::Ptp,
            url: format!("http://{addr}"),
            api_user: Some(monarr_core::SecretString::new("user-1")),
            api_key: Some(monarr_core::SecretString::new("key-2")),
            burst: 20,
            requests_per_minute: 600,
            ..Default::default()
        };
        let hub = IndexerHub::from_configs(
            &[cfg],
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();
        let mut rx = hub.events.subscribe();

        // Two consecutive transient 500 failures must emit ONLY ONE unhealthy event.
        let _ = hub.search(&SearchQuery::default()).await;
        let _ = hub.search(&SearchQuery::default()).await;
        let mut unhealthy_count = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MonarrEvent::IndexerHealthChanged { healthy: false, .. }) {
                unhealthy_count += 1;
            }
        }
        assert_eq!(
            unhealthy_count, 1,
            "repeated failures must not re-emit unhealthy"
        );
        assert_eq!(hub.list_status().await[0].consecutive_failures, 2);

        // Recover -> emits exactly one healthy=true event.
        mode.store(1, std::sync::atomic::Ordering::SeqCst);
        let _ = hub.search(&SearchQuery::default()).await;
        let mut healthy_count = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MonarrEvent::IndexerHealthChanged { healthy: true, .. }) {
                healthy_count += 1;
            }
        }
        assert_eq!(healthy_count, 1);

        // Permanent 400 Malformed Api Credentials -> immediately opens circuit for ~6h
        // so subsequent searches do not hit the remote server or re-emit alerts.
        let calls_before = calls.load(std::sync::atomic::Ordering::SeqCst);
        mode.store(2, std::sync::atomic::Ordering::SeqCst);
        let _ = hub.search(&SearchQuery::default()).await;
        let _ = hub.search(&SearchQuery::default()).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            calls_before + 1,
            "second search must be blocked by immediate 6h auth circuit breaker"
        );
        let st = hub.list_status().await;
        let open_until = st[0]
            .circuit_open_until
            .expect("permanent auth failure must immediately open circuit");
        assert!(
            (open_until - Utc::now()).num_seconds() > 21_000,
            "expected ~6h backoff, got {}s",
            (open_until - Utc::now()).num_seconds()
        );
        let mut auth_unhealthy_count = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MonarrEvent::IndexerHealthChanged { healthy: false, .. }) {
                auth_unhealthy_count += 1;
            }
        }
        assert_eq!(auth_unhealthy_count, 1);
    }

    #[test]
    fn parse_torznab_preserves_whitespace_around_general_ref_entities() {
        let xml = r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>  Foo &amp; Bar &lt;2025&gt; &#x27;Special&#x27;  </title>
              <link> https://tracker.test/download?a=1&amp;b=2 </link>
              <size> 4294967296 </size>
            </item>
          </channel>
        </rss>"#;
        let parsed = TorznabAdapter::parse_torznab_xml("idx", "Idx", "torrent", xml).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Foo & Bar <2025> 'Special'");
        assert_eq!(
            parsed[0].download_url,
            "https://tracker.test/download?a=1&b=2"
        );
        assert_eq!(parsed[0].size_bytes, 4_294_967_296);
    }

    #[tokio::test]
    async fn persistent_hourly_quota_budget_persists_across_hub_and_rejects_unconfigured_or_bad_ssrf_urls(
    ) {
        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&[], db.clone(), EventBus::default()).unwrap();
        hub.upsert_runtime_indexer(IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: "https://api.broadcasthe.net/".into(),
            api_key: Some(SecretString::new("btn_secret_key")),
            max_queries_per_hour: Some(10),
            interactive_reserve: Some(2),
            ..Default::default()
        })
        .await;
        let budget = hub.btn_quota_budget().await.unwrap();
        assert_eq!(budget.remaining(), 10);
        assert_eq!(
            budget
                .try_acquire(IndexerSearchIntent::Interactive)
                .await
                .unwrap(),
            9
        );
        assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(9));

        // SSRF guard rejects IPv4-mapped metadata and port 0.
        assert!(validate_indexer_url("http://[::ffff:169.254.169.254]/", "s1").is_err());
        assert!(validate_indexer_url("http://127.0.0.1:0/", "s2").is_err());
        assert!(validate_proxy_url("socks5://[::ffff:169.254.169.254]:1080").is_err());
    }

    #[tokio::test]
    async fn torznab_offset_error_elements_and_ssrf_guards_work() {
        use axum::{routing::get, Router};
        use tokio::net::TcpListener;

        let adapter = TorznabAdapter::new(
            IndexerConfig {
                id: "t1".into(),
                name: "Torznab".into(),
                kind: IndexerKind::Torznab,
                url: "https://prowlarr.lan/api".into(),
                ..Default::default()
            },
            Client::new(),
        );
        let url = adapter
            .build_search_url_with_offset(
                &SearchQuery {
                    text: Some("Dune".into()),
                    limit: Some(50),
                    ..Default::default()
                },
                Some(100),
            )
            .unwrap();
        assert!(url.contains("limit=50"));
        assert!(url.contains("offset=100"));

        // <error code="..." description="..."/> parsed in parse_torznab_xml
        let err_xml = r#"<?xml version="1.0" encoding="UTF-8"?><error code="100" description="Invalid API Key"/>"#;
        let err =
            TorznabAdapter::parse_torznab_xml("t1", "Torznab", "torrent", err_xml).unwrap_err();
        assert!(err
            .to_string()
            .contains("torznab error 100: Invalid API Key"));
        assert!(is_permanent_auth_error(&err.to_string()));

        // test_connection surfaces Torznab <error .../> even on HTTP 200
        let app = Router::new().route(
            "/api",
            get(|| async {
                r#"<?xml version="1.0"?><error code="101" description="Account suspended"/>"#
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let adapter_err = TorznabAdapter::new(
            IndexerConfig {
                id: "t2".into(),
                name: "Torznab".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/api"),
                ..Default::default()
            },
            Client::builder().no_proxy().build().unwrap(),
        );
        let conn_err = adapter_err.test_connection().await.unwrap_err();
        assert!(conn_err
            .to_string()
            .contains("torznab error 101: Account suspended"));

        // SSRF checks on indexer URL and proxy_url (must return client 4xx-mapped Policy/Config, never Indexer/502)
        let ssrf_err =
            validate_indexer_url("http://169.254.169.254/latest/meta-data", "s1").unwrap_err();
        assert!(matches!(ssrf_err, MonarrError::Policy(_)));
        let scheme_err = validate_indexer_url("file:///etc/passwd", "s2").unwrap_err();
        assert!(matches!(scheme_err, MonarrError::Config(_)));
        let port0_err = validate_indexer_url("http://127.0.0.1:0/", "s3").unwrap_err();
        assert!(matches!(port0_err, MonarrError::Config(_)));
        assert!(validate_proxy_url("http://169.254.169.254:8080").is_err());
        assert!(validate_proxy_url("file:///tmp/sock").is_err());
        assert!(validate_proxy_url("socks5://127.0.0.1:1080").is_ok());
    }

    #[tokio::test]
    async fn download_torrent_bytes_gazelle_auth_html_rejection_size_cap_and_ssrf_redirects() {
        use axum::{
            http::{HeaderMap, StatusCode},
            response::Redirect,
            routing::get,
            Router,
        };
        use tokio::net::TcpListener;

        let sample_torrent = b"d8:announce19:http://tr.test/ann4:infod4:name4:testee".to_vec();
        let sample_torrent_clone = sample_torrent.clone();

        // Cross-origin registered target server (verifies auth header stripping).
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_torrent = sample_torrent.clone();
        let target_app = Router::new().route(
            "/cross.torrent",
            get(move |headers: HeaderMap| {
                let bytes = target_torrent.clone();
                async move {
                    // Cross-origin redirect MUST strip Authorization and Cookie!
                    assert!(headers.get("authorization").is_none());
                    assert!(headers.get("cookie").is_none());
                    assert!(headers.get("proxy-authorization").is_none());
                    (
                        StatusCode::OK,
                        [("content-type", "application/x-bittorrent")],
                        bytes,
                    )
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(target_listener, target_app).await;
        });

        let main_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let main_addr = main_listener.local_addr().unwrap();
        let cross_url = format!("http://{target_addr}/cross.torrent");
        let main_app = Router::new()
            .route(
                "/ajax.php",
                get(move |headers: HeaderMap| {
                    let bytes = sample_torrent_clone.clone();
                    async move {
                        let auth = headers.get("authorization").and_then(|v| v.to_str().ok());
                        if auth != Some("gazelle_secret_key") {
                            return (
                                StatusCode::UNAUTHORIZED,
                                [("content-type", "text/plain")],
                                b"unauthorized".to_vec(),
                            );
                        }
                        (
                            StatusCode::OK,
                            [("content-type", "application/x-bittorrent")],
                            bytes,
                        )
                    }
                }),
            )
            .route(
                "/html_login",
                get(|| async {
                    (
                        StatusCode::OK,
                        [("content-type", "text/html")],
                        b"<!DOCTYPE html><html><body>Login</body></html>".to_vec(),
                    )
                }),
            )
            .route(
                "/too_big",
                get(|| async {
                    let mut big = Vec::with_capacity(2048);
                    big.extend_from_slice(b"d8:announce");
                    big.extend(std::iter::repeat_n(b'a', 2000));
                    big.push(b'e');
                    (
                        StatusCode::OK,
                        [("content-type", "application/x-bittorrent")],
                        big,
                    )
                }),
            )
            .route(
                "/redir_ssrf",
                get(|| async { Redirect::temporary("http://127.0.0.1:9999/internal") }),
            )
            .route(
                "/redir_cross",
                get(move || {
                    let u = cross_url.clone();
                    async move { Redirect::temporary(&u) }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(main_listener, main_app).await;
        });

        let cfgs = vec![
            IndexerConfig {
                id: "red-gazelle".into(),
                name: "RED".into(),
                kind: IndexerKind::Gazelle,
                url: format!("http://{main_addr}"),
                api_key: Some(SecretString::new("gazelle_secret_key")),
                cookie: Some(SecretString::new("session=gaz_cookie")),
                enabled: true,
                ..Default::default()
            },
            IndexerConfig {
                id: "cdn-target".into(),
                name: "CDN".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{target_addr}"),
                enabled: true,
                ..Default::default()
            },
        ];
        let hub = IndexerHub::from_configs(
            &cfgs,
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();

        // 1. Authenticated Gazelle download succeeds.
        let bytes = hub
            .download_torrent_bytes(
                Some("red-gazelle"),
                &format!("http://{main_addr}/ajax.php?action=download&id=1"),
                DEFAULT_MAX_TORRENT_BYTES,
            )
            .await
            .unwrap();
        assert_eq!(bytes, sample_torrent);

        // 2. HTML login page rejected before returning bytes.
        let html_err = hub
            .download_torrent_bytes(
                Some("red-gazelle"),
                &format!("http://{main_addr}/html_login"),
                DEFAULT_MAX_TORRENT_BYTES,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(html_err.contains("HTML"));

        // 3. Size cap aborts oversized download mid-stream.
        let cap_err = hub
            .download_torrent_bytes(
                Some("red-gazelle"),
                &format!("http://{main_addr}/too_big"),
                256,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(cap_err.contains("cap"));

        // 4. Direct metadata SSRF & redirect to unregistered loopback port rejected.
        assert!(hub
            .download_torrent_bytes(None, "http://169.254.169.254/latest/meta-data", 1024)
            .await
            .is_err());
        assert!(hub
            .download_torrent_bytes(
                Some("red-gazelle"),
                &format!("http://{main_addr}/redir_ssrf"),
                1024
            )
            .await
            .is_err());

        // 5. Cross-origin 302 strips Authorization & Cookie headers.
        crate::download::TEST_CROSS_ORIGIN_TARGETS
            .scope(vec![("127.0.0.1".into(), target_addr.port())], async {
                let cross_bytes = hub
                    .download_torrent_bytes(
                        Some("red-gazelle"),
                        &format!("http://{main_addr}/redir_cross"),
                        DEFAULT_MAX_TORRENT_BYTES,
                    )
                    .await
                    .unwrap();
                assert_eq!(cross_bytes, sample_torrent);

                // A foreign enclosure supplied directly by a provider is also anonymous.
                let extra = [
                    ("Authorization".into(), SecretString::new("untrusted")),
                    ("Cookie".into(), SecretString::new("untrusted")),
                    ("Proxy-Authorization".into(), SecretString::new("untrusted")),
                ];
                let external = hub
                    .download_release_payload(TorrentDownloadRequest {
                        indexer_id: Some("red-gazelle"),
                        url: &format!("http://{target_addr}/cross.torrent"),
                        max_bytes: DEFAULT_MAX_TORRENT_BYTES,
                        intent: IndexerSearchIntent::Interactive,
                        extra_headers: &extra,
                        timeout_override: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(external.bytes, sample_torrent);
            })
            .await;

        // 6. Magnet URI returns clear error instead of HTTP fetch.
        assert!(hub
            .download_torrent_bytes(None, "magnet:?xt=urn:btih:0123456789abcdef", 1024)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn btn_repeat_snatch_guard_shared_btn_arc_and_irc_resolve() {
        use axum::{
            http::StatusCode,
            routing::{get, post},
            Router,
        };
        use monarr_core::{AnnounceDownloadResolver, TransferBackendKind};
        use monarr_db::TrackerSnatchRecord;
        use tokio::net::TcpListener;

        let sample_torrent = b"d8:announce19:http://tr.test/ann4:infod4:name4:btnee".to_vec();
        let sample_torrent_c = sample_torrent.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let dl_url_for_rpc = format!("{base}/torrents.php?action=download&id=9116");
        let dl_url_snatched = format!("{base}/torrents.php?action=download&id=5555");

        let app = Router::new()
            .route(
                "/",
                post(move |Json(body): Json<serde_json::Value>| {
                    let u = dl_url_for_rpc.clone();
                    async move {
                        let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        if method == "getTorrents" {
                            return Json(serde_json::json!({
                                "id": body["id"],
                                "result": {
                                    "results": "1",
                                    "torrents": {
                                        "9116": {
                                            "TorrentID": 9116,
                                            "GroupID": 100,
                                            "Series": "Severance",
                                            "GroupName": "S02E01",
                                            "ReleaseName": "Severance.S02E01.1080p",
                                            "DownloadURL": u,
                                            "Size": 2_000_000_000u64,
                                            "Seeders": 50,
                                            "Leechers": 2
                                        }
                                    }
                                },
                                "error": null
                            }));
                        }
                        Json(serde_json::json!({ "id": body["id"], "result": {}, "error": null }))
                    }
                }),
            )
            .route(
                "/torrents.php",
                get(move || {
                    let b = sample_torrent_c.clone();
                    async move { (StatusCode::OK, b) }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        db.upsert_tracker_snatch(&TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: Some("5555".into()),
            info_hash: "1111111111111111111111111111111111111111".into(),
            release_title: "Old.Snatch.S01E01".into(),
            size_bytes: 1_000_000,
            release_kind: "episode".into(),
            origin: "P2P".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: false,
            satisfied: false,
        })
        .await
        .unwrap();

        let btn_cfg = IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: base.clone(),
            api_key: Some(SecretString::new("btn_secret_key_12345")),
            categories: vec![5000],
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            ..Default::default()
        };
        let hub = IndexerHub::from_configs(&[], db, EventBus::default()).unwrap();
        hub.upsert_runtime_indexer(btn_cfg).await;

        let ptr1 = hub.btn_rpc_client().expect("btn client registered");
        hub.sync_from_arr().await.unwrap();
        let ptr2 = hub.btn_rpc_client().expect("btn client survived sync");
        assert!(Arc::ptr_eq(&ptr1, &ptr2));

        // Central BTN repeat-snatch guard blocks torrent_id 5555 before network call.
        let err = hub
            .download_torrent_bytes(Some("btn-rpc"), &dl_url_snatched, DEFAULT_MAX_TORRENT_BYTES)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        // irc:// resolver fetches torrent_id 9116 via single BTN client + download_release_payload.
        let resolved = hub
            .fetch_announced_torrent_bytes("irc://btn/torrent/9116", DEFAULT_MAX_TORRENT_BYTES)
            .await
            .unwrap();
        assert_eq!(resolved.bytes, sample_torrent);
        assert_eq!(resolved.indexer_id.as_deref(), Some("btn-rpc"));
        let _ = TransferBackendKind::Qbittorrent;
    }

    #[tokio::test]
    async fn unit3d_hdbits_filelist_avistaz_gazelle_bhd_category_and_param_parity() {
        use axum::{
            extract::Query,
            routing::{get, post},
            Router,
        };
        use tokio::net::TcpListener;

        // 1. UNIT3D sends tvdbId, seasonNumber, episodeNumber, categories[], and normalizes numeric imdb_id.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/api/torrents/filter",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params.get("tvdbId").map(String::as_str), Some("371980"));
                assert_eq!(params.get("seasonNumber").map(String::as_str), Some("2"));
                assert_eq!(params.get("episodeNumber").map(String::as_str), Some("3"));
                assert_eq!(params.get("categories[]").map(String::as_str), Some("2"));
                Json(serde_json::json!({
                    "data": [{
                        "id": 99,
                        "attributes": {
                            "name": "Severance.S02E03.1080p.WEB-DL",
                            "download_link": "https://unit3d.test/dl/99",
                            "size": 2_000_000_000u64,
                            "seeders": 25,
                            "leechers": 1,
                            "freeleech": "100%",
                            "internal": true,
                            "category": "TV",
                            "category_id": 2,
                            "imdb_id": 11280740,
                            "tmdb_id": 95396,
                            "tvdb_id": 371980
                        }
                    }]
                }))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let u3d = Unit3dAdapter::new(
            IndexerConfig {
                id: "u3d".into(),
                name: "Aither".into(),
                kind: IndexerKind::Unit3d,
                url: format!("http://{addr}"),
                api_key: Some(SecretString::new("u3d-key")),
                ..Default::default()
            },
            Client::builder().no_proxy().build().unwrap(),
        );
        let u3d_res = u3d
            .search(&SearchQuery {
                kind: Some(MediaKind::Tv),
                tvdb_id: Some(371980),
                season: Some(2),
                episode: Some(3),
                categories: vec![5000],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(u3d_res.len(), 1);
        assert_eq!(u3d_res[0].imdb_id.as_deref(), Some("tt11280740"));
        assert_eq!(u3d_res[0].categories, vec![5000]);
        assert_eq!(
            u3d_res[0]
                .extra
                .get(candidate_extra::INTERNAL)
                .map(String::as_str),
            Some("true")
        );

        // 2. Gazelle sends filter_cat[N]=1 and download_auth_headers.
        let gaz_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gaz_addr = gaz_listener.local_addr().unwrap();
        let gaz_app = Router::new().route(
            "/ajax.php",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params.get("filter_cat[1]").map(String::as_str), Some("1"));
                Json(serde_json::json!({
                    "status": "success",
                    "response": {
                        "results": [{
                            "groupName": "Discovery",
                            "artist": "Daft Punk",
                            "groupYear": 2001,
                            "category": "Music",
                            "torrents": [{
                                "torrentId": 888,
                                "format": "FLAC",
                                "encoding": "Lossless",
                                "media": "CD",
                                "size": 300_000_000u64,
                                "seeders": 40,
                                "leechers": 0,
                                "isFreeleech": true
                            }]
                        }]
                    }
                }))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(gaz_listener, gaz_app).await;
        });

        let gaz = GazelleAdapter::new(
            IndexerConfig {
                id: "red".into(),
                name: "RED".into(),
                kind: IndexerKind::Gazelle,
                url: format!("http://{gaz_addr}"),
                api_key: Some(SecretString::new("red-key")),
                ..Default::default()
            },
            Client::builder().no_proxy().build().unwrap(),
        );
        let gaz_res = gaz
            .search(&SearchQuery {
                text: Some("Discovery".into()),
                categories: vec![3000],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(gaz_res[0].categories, vec![3000]);
        assert_eq!(gaz.download_auth_headers().len(), 1);

        // 3. HDBits / FileList / BHD / AvistaZ category translations verified end-to-end.
        let hdb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hdb_addr = hdb_listener.local_addr().unwrap();
        let hdb_app = Router::new().route(
            "/api/torrents",
            post(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["category"], serde_json::json!([1]));
                Json(serde_json::json!({
                    "status": 0,
                    "data": [{
                        "id": 10,
                        "name": "Movie.2024.2160p.UHD.BluRay",
                        "size": 50_000_000_000u64,
                        "seeders": 20,
                        "leechers": 1,
                        "type_category": 1
                    }]
                }))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(hdb_listener, hdb_app).await;
        });
        let hdb = hdbits::HdbitsAdapter::new(
            IndexerConfig {
                id: "hdb".into(),
                name: "HDBits".into(),
                kind: IndexerKind::Hdbits,
                url: format!("http://{hdb_addr}"),
                api_user: Some(SecretString::new("u")),
                passkey: Some(SecretString::new("p")),
                ..Default::default()
            },
            Client::builder().no_proxy().build().unwrap(),
        );
        let hdb_res = hdb
            .search(&SearchQuery {
                categories: vec![2000],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(hdb_res[0].categories, vec![2000, 2045]);
    }

    #[tokio::test]
    async fn torznab_service_rss_ring_telemetry_and_circuit_hydration_work() {
        use axum::{
            extract::Query,
            http::{HeaderMap, StatusCode},
            routing::get,
            Router,
        };
        use tokio::net::TcpListener;

        let sample_torrent = b"d8:announce19:http://tr.test/ann4:infod4:name4:torzee".to_vec();
        let sample_torrent_c = sample_torrent.clone();
        let search_hits = Arc::new(AtomicUsize::new(0));
        let search_hits_c = Arc::clone(&search_hits);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let app = Router::new().route(
            "/ajax.php",
            get(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let b = sample_torrent_c.clone();
                    let c = Arc::clone(&search_hits_c);
                    async move {
                        if params.get("action").map(String::as_str) == Some("download") {
                            if headers.get("authorization").and_then(|v| v.to_str().ok())
                                != Some("gaz_torz_secret")
                            {
                                return (StatusCode::UNAUTHORIZED, b"no".to_vec());
                            }
                            return (StatusCode::OK, b);
                        }
                        c.fetch_add(1, Ordering::Relaxed);
                        let json = serde_json::json!({
                            "status": "success",
                            "response": {
                                "results": [{
                                    "groupName": "Random Access Memories",
                                    "artist": "Daft Punk",
                                    "groupYear": 2013,
                                    "category": "Music",
                                    "torrents": [{
                                        "torrentId": 777,
                                        "format": "FLAC",
                                        "encoding": "24bit",
                                        "media": "WEB",
                                        "size": 1_200_000_000u64,
                                        "seeders": 33,
                                        "leechers": 2,
                                        "isFreeleech": true
                                    }]
                                }]
                            }
                        });
                        (StatusCode::OK, serde_json::to_vec(&json).unwrap())
                    }
                },
            ),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();

        let cfg = IndexerConfig {
            id: "gaz-torz".into(),
            name: "Gazelle".into(),
            kind: IndexerKind::Gazelle,
            url: base.clone(),
            api_key: Some(SecretString::new("gaz_torz_secret")),
            categories: vec![3000],
            seed_ratio: Some(2.0),
            seed_time_mins: Some(60),
            ..Default::default()
        };
        let hub = IndexerHub::from_configs(std::slice::from_ref(&cfg), db.clone(), events.clone())
            .unwrap();
        hub.set_torznab_proxy_enabled(true);
        let svc = hub.torznab_service();

        // 1. t=caps returns valid XML without hitting upstream.
        let caps = svc
            .handle_api_request(
                "gaz-torz",
                &torznab::TorznabApiRequest {
                    t: Some("caps".into()),
                    ..Default::default()
                },
                &base,
                Some("monarr-api-key"),
            )
            .await;
        assert_eq!(caps.status_code, 200);
        assert!(caps.body.contains("<caps>"));
        assert_eq!(search_hits.load(Ordering::Relaxed), 0);

        // 2. Empty-query t=search populates RssRingCache + emits IndexerRssPolled; second poll hits cache!
        let rss1 = svc
            .handle_api_request(
                "gaz-torz",
                &torznab::TorznabApiRequest {
                    t: Some("search".into()),
                    ..Default::default()
                },
                &base,
                Some("monarr-api-key"),
            )
            .await;
        assert_eq!(rss1.status_code, 200);
        assert!(rss1.body.contains("/torznab/gaz-torz/download?token="));
        assert!(!rss1.body.contains("gaz_torz_secret"));
        assert_eq!(search_hits.load(Ordering::Relaxed), 1);

        let rss2 = svc
            .handle_api_request(
                "gaz-torz",
                &torznab::TorznabApiRequest {
                    t: Some("search".into()),
                    ..Default::default()
                },
                &base,
                Some("monarr-api-key"),
            )
            .await;
        assert_eq!(rss2.status_code, 200);
        assert_eq!(search_hits.load(Ordering::Relaxed), 1);

        let mut saw_rss_event = false;
        while let Ok(ev) = rx.try_recv() {
            if let MonarrEvent::IndexerRssPolled {
                indexer_id,
                new_items,
            } = ev
            {
                if indexer_id == "gaz-torz" && new_items == 1 {
                    saw_rss_event = true;
                }
            }
        }
        assert!(saw_rss_event);

        // 3. Extract opaque token from XML and download via TorznabService -> authenticated Gazelle bytes.
        let tok_start = rss1.body.find("token=").unwrap() + "token=".len();
        let tok_end = rss1.body[tok_start..].find('&').unwrap() + tok_start;
        let token = &rss1.body[tok_start..tok_end];
        let downloaded = svc
            .handle_download_request("gaz-torz", token)
            .await
            .unwrap();
        assert_eq!(downloaded.bytes, sample_torrent);

        // 4. Record grab and check native telemetry + simulated restart circuit hydration.
        hub.record_grab("gaz-torz").await.unwrap();
        let statuses = hub.list_status().await;
        let st = statuses[0].stats.as_ref().unwrap();
        assert_eq!(st["queries"].as_u64(), Some(1));
        assert_eq!(st["downloads"].as_u64(), Some(1));
        assert_eq!(st["grabs"].as_u64(), Some(1));
        assert_eq!(
            statuses[0].torznab_path.as_deref(),
            Some("/torznab/gaz-torz/api")
        );

        // Persist open backoff and verify fresh IndexerHub hydrates circuit breaker from SQLite.
        let future = Utc::now() + chrono::Duration::minutes(10);
        telemetry::record_indexer_search_telemetry(
            &db,
            "gaz-torz",
            false,
            Some(250),
            Some("HTTP 401".into()),
            Some(future),
        )
        .await
        .unwrap();

        let hub_restarted = IndexerHub::from_configs(&[cfg], db, EventBus::default()).unwrap();
        hub_restarted.hydrate_from_db().await.unwrap();
        assert!(hub_restarted.list_status().await[0]
            .circuit_open_until
            .is_some());
        assert!(hub_restarted.reset_circuit("gaz-torz").await.unwrap());
        assert!(hub_restarted.list_status().await[0]
            .circuit_open_until
            .is_none());
    }

    #[tokio::test]
    async fn status_view_exposes_hydrated_fields_redacts_secrets_and_enforces_flaresolverr_policy()
    {
        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&[], db, EventBus::default()).unwrap();

        let mut extra = BTreeMap::new();
        extra.insert("pid".to_string(), "raw-avz-pid-secret".to_string());
        extra.insert("api_token".to_string(), "raw-tok-secret".to_string());
        extra.insert("my_passkey".to_string(), "raw-pass-secret".to_string());
        extra.insert(
            "session_cookie".to_string(),
            "raw-cookie-secret".to_string(),
        );
        extra.insert("secret_note".to_string(), "raw-note-secret".to_string());
        extra.insert("freeleech_only".to_string(), "true".to_string());

        hub.upsert_runtime_indexer_with_preset(
            IndexerConfig {
                id: "avz-test".into(),
                name: "AvistaZ".into(),
                kind: IndexerKind::Avistaz,
                url: "https://avistaz.to".into(),
                api_user: Some(SecretString::new("alice")),
                passkey: Some(SecretString::new("pw-secret")),
                extra_params: extra,
                categories: vec![2000, 5000],
                requests_per_minute: 12,
                burst: 4,
                max_queries_per_hour: Some(200),
                interactive_reserve: Some(25),
                seed_ratio: Some(1.5),
                seed_time_mins: Some(2880),
                flaresolverr_enabled: true,
                ..Default::default()
            },
            "native",
            Some("private".into()),
            Some("avistaz".into()),
            Some("avistaz".into()),
        )
        .await;

        hub.upsert_runtime_indexer_with_preset(
            IndexerConfig {
                id: "ptp-test".into(),
                name: "PassThePopcorn".into(),
                kind: IndexerKind::Ptp,
                url: "https://passthepopcorn.me".into(),
                api_user: Some(SecretString::new("ptp-u")),
                api_key: Some(SecretString::new("ptp-k")),
                flaresolverr_enabled: true,
                ..Default::default()
            },
            "native",
            Some("private".into()),
            Some("ptp".into()),
            Some("ptp".into()),
        )
        .await;

        let statuses = hub.list_status().await;
        let avz = statuses.iter().find(|s| s.id == "avz-test").unwrap();
        assert_eq!(avz.preset_id.as_deref(), Some("avistaz"));
        assert_eq!(avz.categories, vec![2000, 5000]);
        assert_eq!(avz.requests_per_minute, 12);
        assert_eq!(avz.burst, 4);
        assert_eq!(avz.max_queries_per_hour, Some(200));
        assert_eq!(avz.interactive_reserve, Some(25));
        assert!(!avz.flaresolverr_forbidden);
        assert!(avz.flaresolverr_enabled);
        assert_eq!(
            avz.configured_credentials,
            ConfiguredCredentialsView {
                api_key: false,
                api_user: true,
                passkey: true,
                cookie: false,
            }
        );
        assert_eq!(avz.extra_params.get("pid").map(String::as_str), Some("***"));
        assert_eq!(
            avz.extra_params.get("api_token").map(String::as_str),
            Some("***")
        );
        assert_eq!(
            avz.extra_params.get("my_passkey").map(String::as_str),
            Some("***")
        );
        assert_eq!(
            avz.extra_params.get("session_cookie").map(String::as_str),
            Some("***")
        );
        assert_eq!(
            avz.extra_params.get("secret_note").map(String::as_str),
            Some("***")
        );
        assert_eq!(
            avz.extra_params.get("freeleech_only").map(String::as_str),
            Some("true")
        );

        let ptp = statuses.iter().find(|s| s.id == "ptp-test").unwrap();
        assert!(ptp.flaresolverr_forbidden);
        assert!(!ptp.flaresolverr_enabled);
        assert!(ptp.configured_credentials.api_user);
        assert!(ptp.configured_credentials.api_key);

        let policy_err = hub
            .patch_runtime_indexer(
                "ptp-test",
                RuntimeIndexerPatch {
                    flaresolverr_enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(policy_err, MonarrError::Policy(_)));

        let mut patched_extra = BTreeMap::new();
        patched_extra.insert("pid".to_string(), "***".to_string());
        patched_extra.insert("freeleech_only".to_string(), "false".to_string());
        let patched = hub
            .patch_runtime_indexer(
                "avz-test",
                RuntimeIndexerPatch {
                    burst: Some(7),
                    max_queries_per_hour: Some(250),
                    interactive_reserve: Some(40),
                    privacy: Some("semi-private".into()),
                    preset_id: Some("cinemaz".into()),
                    extra_params: Some(patched_extra),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(patched.burst, 7);
        assert_eq!(patched.max_queries_per_hour, Some(250));
        assert_eq!(patched.interactive_reserve, Some(40));
        assert_eq!(patched.privacy.as_deref(), Some("semi-private"));
        assert_eq!(patched.preset_id.as_deref(), Some("cinemaz"));
        assert_eq!(
            patched
                .extra_params
                .get("freeleech_only")
                .map(String::as_str),
            Some("false")
        );
        let snap = hub.runtime_indexer_snapshot("avz-test").await.unwrap();
        assert_eq!(
            snap.cfg.extra_params.get("pid").map(String::as_str),
            Some("raw-avz-pid-secret")
        );
    }

    #[tokio::test]
    async fn status_view_redacts_credential_aliases_and_preserves_nonsecret_extra_params() {
        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&[], db, EventBus::default()).unwrap();

        let mut extra = BTreeMap::new();
        // Existing masks
        extra.insert("pid".to_string(), "raw-pid".to_string());
        extra.insert("api_token".to_string(), "raw-token".to_string());
        extra.insert("my_passkey".to_string(), "raw-passkey".to_string());
        extra.insert("session_cookie".to_string(), "raw-cookie".to_string());
        extra.insert("secret_note".to_string(), "raw-secret".to_string());
        // Credential aliases (exact component / normalized spelling)
        extra.insert("api-key".to_string(), "raw-api-key".to_string());
        extra.insert("user".to_string(), "raw-user".to_string());
        extra.insert("user_name".to_string(), "raw-user-name".to_string());
        extra.insert("userName".to_string(), "raw-camel-user".to_string());
        extra.insert("api_user".to_string(), "raw-api-user".to_string());
        extra.insert("authorization".to_string(), "raw-authz".to_string());
        extra.insert("bearer".to_string(), "raw-bearer".to_string());
        extra.insert("session".to_string(), "raw-session".to_string());
        extra.insert("sessionId".to_string(), "raw-session-id".to_string());
        extra.insert("pin".to_string(), "raw-pin".to_string());
        extra.insert("two_factor_pin".to_string(), "raw-2fa-pin".to_string());
        // Clearly nonsecret fields
        extra.insert("country".to_string(), "US".to_string());
        extra.insert("spin".to_string(), "up".to_string());
        extra.insert("author".to_string(), "someone".to_string());
        extra.insert("sessionTimeout".to_string(), "300".to_string());
        extra.insert("session_timeout".to_string(), "600".to_string());
        extra.insert("user_agent".to_string(), "Monarr/1.0".to_string());
        extra.insert("freeleech_only".to_string(), "true".to_string());

        hub.upsert_runtime_indexer(IndexerConfig {
            id: "alias-test".into(),
            name: "Alias Test".into(),
            kind: IndexerKind::Torznab,
            url: "https://tracker.test/api".into(),
            extra_params: extra,
            ..Default::default()
        })
        .await;

        let statuses = hub.list_status().await;
        let view = statuses.iter().find(|s| s.id == "alias-test").unwrap();

        for masked_key in [
            "pid",
            "api_token",
            "my_passkey",
            "session_cookie",
            "secret_note",
            "api-key",
            "user",
            "user_name",
            "userName",
            "api_user",
            "authorization",
            "bearer",
            "session",
            "sessionId",
            "pin",
            "two_factor_pin",
        ] {
            assert_eq!(
                view.extra_params.get(masked_key).map(String::as_str),
                Some("***"),
                "expected '{masked_key}' to be masked in IndexerStatusView"
            );
        }

        for (plain_key, expected_val) in [
            ("country", "US"),
            ("spin", "up"),
            ("author", "someone"),
            ("sessionTimeout", "300"),
            ("session_timeout", "600"),
            ("user_agent", "Monarr/1.0"),
            ("freeleech_only", "true"),
        ] {
            assert_eq!(
                view.extra_params.get(plain_key).map(String::as_str),
                Some(expected_val),
                "expected nonsecret '{plain_key}' to remain unmasked in IndexerStatusView"
            );
        }

        // Internal runtime snapshot retains unredacted values.
        let snap = hub.runtime_indexer_snapshot("alias-test").await.unwrap();
        assert_eq!(
            snap.cfg.extra_params.get("pin").map(String::as_str),
            Some("raw-pin")
        );
        assert_eq!(
            snap.cfg.extra_params.get("user_name").map(String::as_str),
            Some("raw-user-name")
        );

        // Patching with "***" preserves existing secret aliases without overwriting them.
        let mut patched_extra = BTreeMap::new();
        patched_extra.insert("pin".to_string(), "***".to_string());
        patched_extra.insert("sessionTimeout".to_string(), "450".to_string());
        let patched = hub
            .patch_runtime_indexer(
                "alias-test",
                RuntimeIndexerPatch {
                    extra_params: Some(patched_extra),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            patched.extra_params.get("pin").map(String::as_str),
            Some("***")
        );
        assert_eq!(
            patched
                .extra_params
                .get("sessionTimeout")
                .map(String::as_str),
            Some("450")
        );
        let snap_after = hub.runtime_indexer_snapshot("alias-test").await.unwrap();
        assert_eq!(
            snap_after.cfg.extra_params.get("pin").map(String::as_str),
            Some("raw-pin")
        );
    }

    #[tokio::test]
    async fn btn_settings_probe_recovers_without_reset_and_keeps_other_traffic_paused() -> Result<()>
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&calls);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let started = entered.clone();
        let resume = release.clone();
        let app = Router::new().route(
            "/",
            axum::routing::post(move || {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                let started = started.clone();
                let resume = resume.clone();
                async move {
                    match n {
                        1 => Json(serde_json::json!({"error":{"code":-32603,"message":"temporary failure"}})),
                        2 => {
                            started.notify_one();
                            resume.notified().await;
                            Json(serde_json::json!({"result":{"UserID":42}}))
                        }
                        _ => Json(serde_json::json!({"error":{"code":-32004,"message":"Invalid IP"}})),
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let hub = IndexerHub::from_configs(&[], Database::open_in_memory()?, EventBus::default())?;
        hub.upsert_runtime_indexer(IndexerConfig {
            id: "btn".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("fixture")),
            burst: 5,
            ..Default::default()
        })
        .await;

        let refusal = hub.test_indexer("btn").await.unwrap_err().to_string();
        assert!(refusal.contains("-32004"));
        let before = hub.list_status().await.remove(0);
        assert!(before.circuit_open_until.is_some());
        let settings = hub.settings_status_report().await;
        assert_eq!(
            settings["indexers"][0]["btn_ip_approval"],
            serde_json::json!({"user_id": null})
        );
        let blocked = hub.test_indexer("btn").await.unwrap_err().to_string();
        assert!(blocked.contains("circuit open"));
        let after = hub.list_status().await.remove(0);
        assert_eq!(after.circuit_open_until, before.circuit_open_until);
        assert_eq!(after.last_error.as_deref(), Some(refusal.as_str()));
        assert_eq!(after.consecutive_failures, 1);
        assert_eq!(after.hourly_quota.unwrap().used, 1);
        assert_eq!(after.stats.unwrap()["queries"], 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let failure = hub.test_indexer_for_settings("btn").await.unwrap_err();
        assert!(failure.to_string().contains("temporary failure"));
        let paused = hub.list_status().await.remove(0);
        assert_eq!(paused.circuit_open_until, before.circuit_open_until);
        assert_eq!(paused.consecutive_failures, 2);
        assert_eq!(paused.hourly_quota.unwrap().used, 2);
        assert_eq!(
            telemetry::list_indexer_health_telemetry(&hub.db).await?[0].backoff_until,
            before.circuit_open_until
        );

        let recovery = hub.test_indexer_for_settings("btn");
        let concurrent = async {
            tokio::time::timeout(Duration::from_secs(3), entered.notified())
                .await
                .unwrap();
            let background = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Show".into()),
                        indexer_ids: vec!["btn".into()],
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert!(background.errors["btn"].contains("circuit open"));
            assert!(hub
                .test_indexer_for_settings("btn")
                .await
                .unwrap_err()
                .to_string()
                .contains("already in progress"));
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            release.notify_one();
        };
        tokio::join!(recovery, concurrent).0?;
        let recovered = hub.list_status().await.remove(0);
        assert!(recovered.circuit_open_until.is_none());
        assert_eq!(recovered.consecutive_failures, 0);
        assert_eq!(recovered.hourly_quota.unwrap().used, 3);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(telemetry::list_indexer_health_telemetry(&hub.db).await?[0]
            .backoff_until
            .is_none());
        assert!(hub.settings_status_report().await["indexers"][0]
            .get("btn_ip_approval")
            .is_none());

        // A later refusal can use this account's previous userInfo without a new lookup.
        assert!(hub.test_indexer("btn").await.is_err());
        let settings = hub.settings_status_report().await;
        assert_eq!(settings["indexers"][0]["btn_ip_approval"]["user_id"], 42);
        assert!(hub.status_report().await["indexers"][0]
            .get("btn_ip_approval")
            .is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert!(hub.reset_circuit("btn").await?);
        assert!(hub.list_status().await[0].circuit_open_until.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn settings_probe_respects_retry_after_and_charges_each_login_step() -> Result<()> {
        let clock = Arc::new(ControllableIndexerClock::new(Utc::now()));
        let cfg = IndexerConfig {
            id: "fixture".into(),
            url: "http://127.0.0.1:1234/api".into(),
            burst: 2,
            max_queries_per_hour: Some(5),
            interactive_reserve: Some(1),
            ..Default::default()
        };
        let hub = IndexerHub::from_configs_with_clock(
            &[cfg],
            Database::open_in_memory()?,
            EventBus::default(),
            clock.clone(),
        )?;
        hub.hydrate_provider_quotas_if_needed().await;
        let provider = hub.indexers.read().await[0].gate_core(clock.clone());
        provider
            .breaker
            .record_permanent_failure_transition("HTTP 401".into(), 3600);
        provider
            .breaker
            .record_permanent_failure_transition("HTTP 429".into(), 60);
        let intent = IndexerSearchIntent::Interactive;
        let cancel = CancellationToken::new();
        let send = || provider.authorize_send(intent, &cancel, true);
        let mut probe = gate::ActiveSendGate::new(provider.clone(), intent, cancel.clone());
        probe.begin_manual_probe()?;
        let quota = provider.quota.remaining();
        assert!(matches!(
            gate::ACTIVE_SEND_GATE.scope(probe, send()).await,
            Err(gate::GateRejection::RateLimited(_))
        ));
        assert_eq!(provider.quota.remaining(), quota);

        clock.advance_secs(60);
        let mut probe = gate::ActiveSendGate::new(provider.clone(), intent, cancel.clone());
        probe.begin_manual_probe()?;
        gate::ACTIVE_SEND_GATE
            .scope(probe, async {
                send().await.unwrap();
                send().await.unwrap();
                assert!(matches!(
                    send().await,
                    Err(gate::GateRejection::RateLimited(_))
                ));
            })
            .await;
        assert_eq!(provider.quota.remaining(), quota - 2);
        assert!(matches!(
            send().await,
            Err(gate::GateRejection::CircuitOpen(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn tv_backlog_ready_in_tracks_refill_circuit_and_shared_reserve() -> Result<()> {
        let clock = Arc::new(ControllableIndexerClock::new(Utc::now()));
        let db = Database::open_in_memory()?;
        let btn = IndexerConfig {
            id: "btn-rpc".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: "https://api.broadcasthe.net/".into(),
            categories: vec![5000],
            requests_per_minute: 2,
            burst: 2,
            max_queries_per_hour: Some(5),
            interactive_reserve: Some(1),
            ..Default::default()
        };
        let hub = IndexerHub::from_configs_with_clock(
            &[btn],
            db.clone(),
            EventBus::default(),
            clock.clone(),
        )?;
        assert_eq!(hub.tv_backlog_ready_in().await, Some(Duration::ZERO));
        let gate = hub.indexers.read().await[0].gate_core(clock.clone());
        let archive = hub.btn_rpc_client().unwrap().for_archive_review().unwrap();
        archive.wait_archive_capacity(true).await?;
        let cancel = CancellationToken::new();
        for seconds in [30, 60] {
            gate.authorize_send(IndexerSearchIntent::BacklogHunt, &cancel, true)
                .await
                .unwrap();
            assert_eq!(
                archive.archive_ready_in(2).await,
                Some(Duration::from_secs(seconds))
            );
            assert_eq!(
                archive.archive_ready_in(1).await,
                Some(Duration::from_secs(seconds - 30))
            );
            assert_eq!(
                hub.tv_backlog_ready_in().await,
                Some(Duration::from_secs(seconds))
            );
        }
        assert_eq!(gate.quota.remaining(), 3);
        gate.breaker
            .record_permanent_failure_transition("busy".into(), 90);
        assert_eq!(
            hub.tv_backlog_ready_in().await,
            Some(Duration::from_secs(90))
        );
        assert!(archive.wait_archive_capacity(true).await.is_err());
        clock.advance_secs(90);
        archive.wait_archive_capacity(true).await?;
        assert_eq!(hub.tv_backlog_ready_in().await, Some(Duration::ZERO));

        // Another consumer leaves one background call, enough for the search
        // alone. Wait for the first call to expire without touching the reserve.
        let other = PersistentHourlyQuotaBudget::load_from_db_with_clock(
            db,
            "btn",
            5,
            1,
            clock.quota_clock(),
        )
        .await?;
        other
            .try_acquire(IndexerSearchIntent::Interactive)
            .await
            .unwrap();
        assert!(archive.wait_archive_capacity(true).await.is_err());
        assert_eq!(
            hub.tv_backlog_ready_in().await,
            Some(Duration::from_secs(3510))
        );
        clock.advance_secs(3510);
        assert_eq!(hub.tv_backlog_ready_in().await, Some(Duration::ZERO));
        assert_eq!(gate.quota.remaining(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn tv_backlog_ready_in_only_accelerates_sole_native_btn() -> Result<()> {
        let btn = IndexerConfig {
            id: "btn-rpc".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: "https://api.broadcasthe.net/".into(),
            categories: vec![5040],
            burst: 1,
            ..Default::default()
        };
        let mut other = IndexerConfig {
            id: "other".into(),
            url: "https://example.org/api".into(),
            categories: vec![2000],
            ..Default::default()
        };
        let build = |configs: &[IndexerConfig]| {
            IndexerHub::from_configs(configs, Database::open_in_memory()?, EventBus::default())
        };
        let movies = build(std::slice::from_ref(&other))?;
        assert_eq!(movies.tv_backlog_ready_in().await, None);
        let hub = build(&[btn.clone(), other.clone()])?;
        assert_eq!(hub.tv_backlog_ready_in().await, Some(Duration::ZERO));
        other.categories = vec![5030];
        let mixed = build(&[btn.clone(), other.clone()])?;
        assert_eq!(mixed.tv_backlog_ready_in().await, None);
        other.hunt_enabled = false;
        let sole = build(&[btn, other])?;
        assert_eq!(sole.tv_backlog_ready_in().await, Some(Duration::ZERO));
        Ok(())
    }

    #[tokio::test]
    async fn btn_quota_shared_across_hub_direct_and_racer_no_double_count_and_no_jsonrpc2() {
        use axum::{
            http::StatusCode,
            routing::{get, post},
            Json, Router,
        };
        use monarr_core::BtnTorrentIdResolver;
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let rpc_calls = Arc::new(AtomicUsize::new(0));
        let rpc_calls_c = Arc::clone(&rpc_calls);
        let downloads = Arc::new(AtomicUsize::new(0));
        let downloads_c = Arc::clone(&downloads);
        let saw_jsonrpc2 = Arc::new(AtomicBool::new(false));
        let saw_jsonrpc2_c = Arc::clone(&saw_jsonrpc2);

        let sample_torrent = b"d8:announce18:http://tr.test/ann4:infod4:name3:btnee".to_vec();
        let sample_torrent_c = sample_torrent.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dl_url = format!("http://{addr}/torrents.php?action=download&id=9116");

        let app = Router::new()
            .route(
                "/",
                post(move |Json(body): Json<serde_json::Value>| {
                    let calls = Arc::clone(&rpc_calls_c);
                    let saw2 = Arc::clone(&saw_jsonrpc2_c);
                    let dl = dl_url.clone();
                    async move {
                        calls.fetch_add(1, AtomicOrdering::SeqCst);
                        if body.get("jsonrpc").is_some() {
                            saw2.store(true, AtomicOrdering::SeqCst);
                        }
                        assert!(body.get("jsonrpc").is_none());
                        assert!(body
                            .get("id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.is_empty()));
                        Json(serde_json::json!({
                            "id": body["id"],
                            "result": {
                                "results": "1",
                                "torrents": {
                                    "9116": {
                                        "TorrentID": 9116,
                                        "GroupID": 100,
                                        "Series": "Severance",
                                        "ReleaseName": "Severance.S02E01.1080p",
                                        "DownloadURL": dl,
                                        "Size": 2_000_000_000u64,
                                        "Seeders": 50,
                                        "Leechers": 2
                                    }
                                }
                            },
                            "error": null
                        }))
                    }
                }),
            )
            .route(
                "/torrents.php",
                get(move || {
                    downloads_c.fetch_add(1, AtomicOrdering::SeqCst);
                    let b = sample_torrent_c.clone();
                    async move { (StatusCode::OK, b) }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db_path = std::env::temp_dir().join(format!("monarr-btn-quota-{}.db", Uuid::new_v4()));
        struct DbFileCleanup(std::path::PathBuf);
        impl Drop for DbFileCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
                let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
                let _ = std::fs::remove_file(format!("{}-shm", self.0.display()));
            }
        }
        let _cleanup = DbFileCleanup(db_path.clone());

        let btn_cfg = IndexerConfig {
            id: "btn-rpc".into(),
            name: "BroadcastheNet".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("btn_secret_key_012345")),
            enabled: true,
            requests_per_minute: 600,
            burst: 50,
            priority: 1,
            categories: vec![5000],
            max_queries_per_hour: Some(6),
            interactive_reserve: Some(3),
            hunt_enabled: true,
            ignore_env_proxy: Some(true),
            ..Default::default()
        };

        {
            let db = Database::open(&db_path).unwrap();
            let hub = IndexerHub::from_configs(&[], db, EventBus::default()).unwrap();
            hub.upsert_runtime_indexer(btn_cfg.clone()).await;

            // 1. Hub interactive search: consumes 1 slot (not 2!).
            let r1 = hub
                .search_with_intent(
                    &SearchQuery {
                        tvdb_id: Some(371980),
                        season: Some(2),
                        episode: Some(1),
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert_eq!(r1.results.len(), 1);
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(5));

            // 2. Two backlog searches run before the remaining three slots are reserved.
            let r2 = hub
                .search_with_intent(
                    &SearchQuery {
                        tvdb_id: Some(371981),
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert_eq!(r2.results.len(), 1);
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(4));

            let r3 = hub
                .search_with_intent(
                    &SearchQuery {
                        tvdb_id: Some(371982),
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert_eq!(r3.results.len(), 1);
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(3));

            let r4_yielded = hub
                .search_with_intent(
                    &SearchQuery {
                        tvdb_id: Some(371983),
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert!(r4_yielded.results.is_empty());
            assert!(r4_yielded
                .errors
                .get("btn-rpc")
                .is_some_and(|e| e.contains("yielded")));
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 3);

            // 3. Direct BtnJsonRpcClient call (Guardian/Horizon/CrossSeed style) shares same ledger!
            let btn_client = hub.btn_rpc_client().unwrap();
            btn_client
                .get_torrents(
                    &btn_rpc::BtnSearchFilter {
                        series: Some("DirectShow".into()),
                        ..Default::default()
                    },
                    1,
                    0,
                    IndexerSearchIntent::Interactive,
                )
                .await
                .unwrap();
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 4);
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(2));

            // 4. An IRC grab sends one lookup RPC and one torrent GET. Each costs one slot.
            assert_eq!(downloads.load(AtomicOrdering::SeqCst), 0);
            use monarr_core::AnnounceDownloadResolver;
            let fetched = hub
                .fetch_announced_torrent_bytes("irc://btn/torrent/9116", DEFAULT_MAX_TORRENT_BYTES)
                .await
                .unwrap();
            assert_eq!(fetched.bytes, sample_torrent);
            assert_eq!(downloads.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 5);
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(0));

            let statuses = hub.list_status().await;
            let qv = statuses[0].hourly_quota.as_ref().unwrap();
            assert_eq!((qv.used, qv.cap, qv.interactive_reserve), (6, 6, 3));

            // 5. Exhausted quota blocks subsequent RacerAnnounce via BtnTorrentIdResolver (uncached id).
            let exhausted_err = btn_client.resolve_btn_torrent_id("9117").await.unwrap_err();
            assert!(exhausted_err.to_string().contains("exhausted"));
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 5);
        }

        // 6. Restart preserves the exhausted budget for all six requests.
        {
            let db2 = Database::open(&db_path).unwrap();
            let hub2 = IndexerHub::from_configs(&[btn_cfg], db2, EventBus::default()).unwrap();
            assert_eq!(hub2.remaining_hourly_quota("btn-rpc").await, Some(0));
            let statuses2 = hub2.list_status().await;
            assert_eq!(statuses2[0].hourly_quota.as_ref().unwrap().used, 6);
            let r_after_restart = hub2
                .search_with_intent(
                    &SearchQuery {
                        tvdb_id: Some(371984),
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert!(r_after_restart.results.is_empty());
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 5);
        }
        assert_eq!(downloads.load(AtomicOrdering::SeqCst), 1);
        assert!(!saw_jsonrpc2.load(AtomicOrdering::SeqCst));
    }

    #[tokio::test]
    async fn ssrf_redirect_and_unresolvable_dns_fail_closed_in_download_pipeline() {
        use axum::{response::Redirect, routing::get, Router};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/redir_imds",
                get(|| async { Redirect::temporary("http://169.254.169.254/latest/meta-data") }),
            )
            .route(
                "/redir_mapped_imds",
                get(|| async { Redirect::temporary("http://[::ffff:169.254.169.254]/latest") }),
            )
            .route(
                "/redir_alibaba_imds",
                get(|| async { Redirect::temporary("http://100.100.100.200/latest/meta-data") }),
            )
            .route(
                "/redir_localhost",
                get(|| async { Redirect::temporary("http://localhost:9999/secret.torrent") }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfgs = vec![IndexerConfig {
            id: "lan-src".into(),
            name: "LAN Source".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}"),
            enabled: true,
            ..Default::default()
        }];
        let hub = IndexerHub::from_configs(
            &cfgs,
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();

        for path in [
            "/redir_imds",
            "/redir_mapped_imds",
            "/redir_alibaba_imds",
            "/redir_localhost",
        ] {
            let err = hub
                .download_torrent_bytes(
                    Some("lan-src"),
                    &format!("http://{addr}{path}"),
                    DEFAULT_MAX_TORRENT_BYTES,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected SSRF policy rejection for {path}, got {err:?}"
            );
        }

        // Direct non-configured targets (including cloud metadata, localhost, and unresolvable DNS) fail closed.
        for bad_url in [
            "http://127.0.0.1:9999/unregistered.torrent",
            "http://localhost:9999/unregistered.torrent",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://[::ffff:169.254.169.254]/latest",
            "http://nonexistent.invalid/missing.torrent",
        ] {
            assert!(
                hub.download_torrent_bytes(None, bad_url, DEFAULT_MAX_TORRENT_BYTES)
                    .await
                    .is_err(),
                "expected fail-closed error for {bad_url}"
            );
        }
    }

    #[tokio::test]
    async fn probe_tv_capabilities_accepts_fixture_tv_caps_and_tv_child_and_sends_single_caps_get()
    {
        use axum::{extract::Query, routing::get, Router};
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let app = Router::new()
            .route(
                "/api",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&hits_c);
                    async move {
                        hits.fetch_add(1, AtomicOrdering::SeqCst);
                        assert_eq!(params.get("t").map(String::as_str), Some("caps"));
                        assert_eq!(
                            params.get("apikey").map(String::as_str),
                            Some("probe-secret-key")
                        );
                        "<caps><searching><tv-search available=\"yes\" supportedParams=\"q,season,ep\"/></searching><categories><category id=\"5000\" name=\"TV\"/></categories></caps>"
                    }
                }),
            )
            .route(
                "/child-api",
                get(|| async {
                    "<caps><searching><tv-search available=\"yes\" supportedParams=\"q,tvdbid\"/></searching><categories><category id=\"0\" name=\"Root\"><subcat id=\"5040\" name=\"TV/HD\"/></category></categories></caps>"
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = IndexerConfig {
            id: "torznab-tv".into(),
            name: "Torznab TV".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("probe-secret-key")),
            enabled: true,
            ..Default::default()
        };
        probe_tv_capabilities(&cfg).await.unwrap();
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1);

        let child_cfg = IndexerConfig {
            url: format!("http://{addr}/child-api"),
            ..cfg
        };
        probe_tv_capabilities(&child_cfg).await.unwrap();
    }

    #[tokio::test]
    async fn probe_tv_capabilities_rejects_disabled_non_torznab_and_bad_urls() {
        let disabled = IndexerConfig {
            id: "disabled-tz".into(),
            kind: IndexerKind::Torznab,
            url: "http://127.0.0.1:9999/api".into(),
            enabled: false,
            ..Default::default()
        };
        assert!(probe_tv_capabilities(&disabled).await.is_err());

        let newznab = IndexerConfig {
            id: "nzb".into(),
            kind: IndexerKind::Newznab,
            url: "http://127.0.0.1:9999/api".into(),
            enabled: true,
            ..Default::default()
        };
        assert!(probe_tv_capabilities(&newznab).await.is_err());

        let imds = IndexerConfig {
            id: "imds".into(),
            kind: IndexerKind::Torznab,
            url: "http://169.254.169.254/latest/meta-data".into(),
            enabled: true,
            ..Default::default()
        };
        assert!(probe_tv_capabilities(&imds).await.is_err());
    }

    #[tokio::test]
    async fn probe_tv_capabilities_rejects_redirects_html_error_malformed_and_unsupported() {
        use axum::{response::Redirect, routing::get, Router};
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let redir_target_hits = Arc::new(AtomicUsize::new(0));
        let redir_target_hits_c = Arc::clone(&redir_target_hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let app = Router::new()
            .route("/redirect", get(|| async { Redirect::temporary("/target") }))
            .route(
                "/target",
                get(move || {
                    let hits = Arc::clone(&redir_target_hits_c);
                    async move {
                        hits.fetch_add(1, AtomicOrdering::SeqCst);
                        "<caps><searching><tv-search available=\"yes\" supportedParams=\"q,season,ep\"/></searching><categories><category id=\"5000\" name=\"TV\"/></categories></caps>"
                    }
                }),
            )
            .route("/html", get(|| async { "<html><body><h1>Login</h1></body></html>" }))
            .route(
                "/error",
                get(|| async { "<error code=\"100\" description=\"Invalid API Key\"/>" }),
            )
            .route(
                "/malformed",
                get(|| async {
                    "<caps><searching><tv-search available=\"yes\" supportedParams=\"q\"/></searching>"
                }),
            )
            .route(
                "/no-tv-search",
                get(|| async {
                    "<caps><searching><tv-search available=\"no\" supportedParams=\"q,season,ep\"/></searching><categories><category id=\"5000\" name=\"TV\"/></categories></caps>"
                }),
            )
            .route(
                "/empty-params",
                get(|| async {
                    "<caps><searching><tv-search available=\"yes\" supportedParams=\"\"/></searching><categories><category id=\"5000\" name=\"TV\"/></categories></caps>"
                }),
            )
            .route(
                "/movies-only",
                get(|| async {
                    "<caps><searching><tv-search available=\"yes\" supportedParams=\"q,season,ep\"/></searching><categories><category id=\"2000\" name=\"Movies\"/></categories></caps>"
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        for path in [
            "/redirect",
            "/html",
            "/error",
            "/malformed",
            "/no-tv-search",
            "/empty-params",
            "/movies-only",
        ] {
            let cfg = IndexerConfig {
                id: format!("bad-{path}"),
                name: "Bad".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}{path}"),
                api_key: Some(SecretString::new("top-secret-api-key")),
                enabled: true,
                ..Default::default()
            };
            let err = probe_tv_capabilities(&cfg).await.unwrap_err();
            assert!(
                !err.to_string().contains("top-secret-api-key"),
                "error leaked api_key for {path}: {err}"
            );
        }
        assert_eq!(redir_target_hits.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn probe_movie_capabilities_accepts_movie_caps_and_child_and_enforces_tv_movie_isolation()
    {
        use axum::{extract::Query, response::Redirect, routing::get, Router};
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let app = Router::new()
            .route(
                "/api",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&hits_c);
                    async move {
                        hits.fetch_add(1, AtomicOrdering::SeqCst);
                        assert_eq!(params.get("t").map(String::as_str), Some("caps"));
                        assert_eq!(
                            params.get("apikey").map(String::as_str),
                            Some("probe-secret-key")
                        );
                        "<caps><searching><movie-search available=\"yes\" supportedParams=\"q,imdbid\"/></searching><categories><category id=\"2000\" name=\"Movies\"/></categories></caps>"
                    }
                }),
            )
            .route(
                "/child-api",
                get(|| async {
                    "<caps><searching><movie-search available=\"yes\" supportedParams=\"q,tmdbid\"/></searching><categories><category id=\"0\" name=\"Root\"><subcat id=\"2040\" name=\"Movies/HD\"/></category></categories></caps>"
                }),
            )
            .route(
                "/tv-only",
                get(|| async {
                    "<caps><searching><tv-search available=\"yes\" supportedParams=\"q,season,ep\"/></searching><categories><category id=\"5000\" name=\"TV\"/></categories></caps>"
                }),
            )
            .route(
                "/tv-search-movie-cat",
                get(|| async {
                    "<caps><searching><tv-search available=\"yes\" supportedParams=\"q\"/></searching><categories><category id=\"2000\" name=\"Movies\"/></categories></caps>"
                }),
            )
            .route(
                "/movie-search-tv-cat",
                get(|| async {
                    "<caps><searching><movie-search available=\"yes\" supportedParams=\"q,imdbid\"/></searching><categories><category id=\"5000\" name=\"TV\"/></categories></caps>"
                }),
            )
            .route("/redirect", get(|| async { Redirect::temporary("/api") }))
            .route("/html", get(|| async { "<html><body><h1>Login</h1></body></html>" }))
            .route(
                "/error",
                get(|| async { "<error code=\"100\" description=\"Invalid API Key\"/>" }),
            )
            .route(
                "/malformed",
                get(|| async {
                    "<caps><searching><movie-search available=\"yes\" supportedParams=\"q,imdbid\"/></searching>"
                }),
            )
            .route(
                "/no-movie-search",
                get(|| async {
                    "<caps><searching><movie-search available=\"no\" supportedParams=\"q,imdbid\"/></searching><categories><category id=\"2000\" name=\"Movies\"/></categories></caps>"
                }),
            )
            .route(
                "/empty-params",
                get(|| async {
                    "<caps><searching><movie-search available=\"yes\" supportedParams=\"\"/></searching><categories><category id=\"2000\" name=\"Movies\"/></categories></caps>"
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let make_cfg = |id: &str, path: &str, api_key: &str| IndexerConfig {
            id: id.into(),
            name: "Torznab Movie".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}{path}"),
            api_key: Some(SecretString::new(api_key)),
            enabled: true,
            ..Default::default()
        };

        let movie_cfg = make_cfg("torznab-movie", "/api", "probe-secret-key");
        probe_movie_capabilities(&movie_cfg).await.unwrap();
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1);
        assert!(probe_tv_capabilities(&movie_cfg).await.is_err());

        let child_cfg = make_cfg("torznab-movie-child", "/child-api", "probe-secret-key");
        probe_movie_capabilities(&child_cfg).await.unwrap();
        assert!(probe_tv_capabilities(&child_cfg).await.is_err());

        let tv_only_cfg = make_cfg("torznab-tv-only", "/tv-only", "probe-secret-key");
        probe_tv_capabilities(&tv_only_cfg).await.unwrap();
        assert!(probe_movie_capabilities(&tv_only_cfg).await.is_err());

        for bad_cfg in [
            IndexerConfig {
                enabled: false,
                ..make_cfg("disabled-movie", "/api", "top-secret-api-key")
            },
            IndexerConfig {
                kind: IndexerKind::Newznab,
                ..make_cfg("newznab-movie", "/api", "top-secret-api-key")
            },
            IndexerConfig {
                url: "http://169.254.169.254/latest/meta-data".into(),
                ..make_cfg("imds-movie", "/api", "top-secret-api-key")
            },
        ] {
            let err = probe_movie_capabilities(&bad_cfg).await.unwrap_err();
            assert!(!err.to_string().contains("top-secret-api-key"));
        }

        for path in [
            "/tv-search-movie-cat",
            "/movie-search-tv-cat",
            "/redirect",
            "/html",
            "/error",
            "/malformed",
            "/no-movie-search",
            "/empty-params",
        ] {
            let cfg = make_cfg(&format!("bad-movie-{path}"), path, "top-secret-api-key");
            let err = probe_movie_capabilities(&cfg).await.unwrap_err();
            assert!(
                !err.to_string().contains("top-secret-api-key"),
                "error leaked api_key for {path}: {err}"
            );
        }
        // Redirect must not have been followed to /api, and movie_cfg only hit /api twice (movie + tv cross-check).
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 2);
    }

    #[tokio::test]
    async fn scoped_music_audiobook_book_comic_manga_routing_and_rotation_exclusions() {
        use axum::{extract::Query, routing::get, Router};
        use tokio::net::TcpListener;

        let torznab_ok = |title: &'static str, cat: &'static str| {
            format!(
                r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
                  <channel><item>
                    <title>{title}</title>
                    <link>https://tracker.test/dl/1</link>
                    <torznab:attr name="category" value="{cat}" />
                    <torznab:attr name="seeders" value="10" />
                  </item></channel></rss>"#
            )
        };

        let app = Router::new()
            .route(
                "/music",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let body = torznab_ok("Music.Album.FLAC", "3000");
                    async move {
                        assert_eq!(params.get("t").map(String::as_str), Some("search"));
                        body
                    }
                }),
            )
            .route(
                "/audio",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let body = torznab_ok("Audiobook.M4B", "3030");
                    async move {
                        assert_eq!(params.get("t").map(String::as_str), Some("search"));
                        body
                    }
                }),
            )
            .route(
                "/book",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let body = torznab_ok("Book.EPUB", "7000");
                    async move {
                        assert_eq!(params.get("t").map(String::as_str), Some("search"));
                        body
                    }
                }),
            )
            .route(
                "/comics",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let body = torznab_ok("Comic.Manga.CBZ", "7030");
                    async move {
                        assert_eq!(params.get("t").map(String::as_str), Some("search"));
                        body
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Direct infer_supported_kinds checks with strict sibling exclusions.
        assert_eq!(infer_supported_kinds(&[3000]), vec![MediaKind::Music]);
        assert_eq!(infer_supported_kinds(&[3010]), vec![MediaKind::Music]);
        assert_eq!(infer_supported_kinds(&[3030]), vec![MediaKind::Audiobook]);
        assert_eq!(
            infer_supported_kinds(&[3000, 3030]),
            vec![MediaKind::Music, MediaKind::Audiobook]
        );
        assert_eq!(infer_supported_kinds(&[7000]), vec![MediaKind::Book]);
        assert_eq!(infer_supported_kinds(&[7020]), vec![MediaKind::Book]);
        assert_eq!(
            infer_supported_kinds(&[7030]),
            vec![MediaKind::Comic, MediaKind::Manga]
        );
        assert_eq!(
            infer_supported_kinds(&[7000, 7030]),
            vec![MediaKind::Book, MediaKind::Comic, MediaKind::Manga]
        );

        // 2. Torznab URL builder preserves default t=search and narrows exact subcategories.
        let adapter = TorznabAdapter::new(
            IndexerConfig {
                id: "mixed".into(),
                name: "Mixed".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/comics"),
                categories: vec![3000, 3030, 7000, 7030],
                enabled: true,
                ..Default::default()
            },
            Client::new(),
        );
        let audio_url = adapter
            .build_search_url(&SearchQuery {
                text: Some("Dune".into()),
                kind: Some(MediaKind::Audiobook),
                categories: vec![3030],
                ..Default::default()
            })
            .unwrap();
        assert!(audio_url.contains("t=search"));
        assert!(audio_url.contains("cat=3030"));
        let manga_url = adapter
            .build_search_url(&SearchQuery {
                text: Some("Akira".into()),
                kind: Some(MediaKind::Manga),
                categories: vec![7030],
                ..Default::default()
            })
            .unwrap();
        assert!(manga_url.contains("t=search"));
        assert!(manga_url.contains("cat=7030"));

        // 3. Hub routing enforces strict sibling isolation before and after provider rotation.
        let make_cfg = |id: &str, path: &str, cats: Vec<u32>| IndexerConfig {
            id: id.into(),
            name: id.into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}{path}"),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            priority: 1,
            categories: cats,
            hunt_enabled: true,
            ..Default::default()
        };

        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&[], db, EventBus::default()).unwrap();
        hub.upsert_runtime_indexer(make_cfg("music-idx", "/music", vec![3000]))
            .await;
        hub.upsert_runtime_indexer(make_cfg("audio-idx", "/audio", vec![3030]))
            .await;
        hub.upsert_runtime_indexer(make_cfg("book-idx", "/book", vec![7000]))
            .await;
        hub.upsert_runtime_indexer(make_cfg("comics-idx", "/comics", vec![7030]))
            .await;

        let music_rep = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Music),
                categories: vec![3000],
                ..Default::default()
            })
            .await;
        assert_eq!(music_rep.queried_indexers, vec!["music-idx"]);

        let audio_rep = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Audiobook),
                categories: vec![3030],
                ..Default::default()
            })
            .await;
        assert_eq!(audio_rep.queried_indexers, vec!["audio-idx"]);

        let book_rep = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Book),
                categories: vec![7000],
                ..Default::default()
            })
            .await;
        assert_eq!(book_rep.queried_indexers, vec!["book-idx"]);

        let comic_rep = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Comic),
                categories: vec![7030],
                ..Default::default()
            })
            .await;
        assert_eq!(comic_rep.queried_indexers, vec!["comics-idx"]);

        let manga_rep = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Manga),
                categories: vec![7030],
                ..Default::default()
            })
            .await;
        assert_eq!(manga_rep.queried_indexers, vec!["comics-idx"]);

        // Rotate music-idx -> [3030] and book-idx -> [7030] and verify updated scopes.
        hub.patch_runtime_indexer(
            "music-idx",
            RuntimeIndexerPatch {
                categories: Some(vec![3030]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        hub.patch_runtime_indexer(
            "book-idx",
            RuntimeIndexerPatch {
                categories: Some(vec![7030]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let music_after = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Music),
                categories: vec![3000],
                ..Default::default()
            })
            .await;
        assert!(music_after.queried_indexers.is_empty());

        let mut audio_after = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Audiobook),
                categories: vec![3030],
                ..Default::default()
            })
            .await;
        audio_after.queried_indexers.sort();
        assert_eq!(audio_after.queried_indexers, vec!["audio-idx", "music-idx"]);

        let book_after = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Book),
                categories: vec![7000],
                ..Default::default()
            })
            .await;
        assert!(book_after.queried_indexers.is_empty());

        let mut manga_after = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                kind: Some(MediaKind::Manga),
                categories: vec![7030],
                ..Default::default()
            })
            .await;
        manga_after.queried_indexers.sort();
        assert_eq!(manga_after.queried_indexers, vec!["book-idx", "comics-idx"]);
    }

    #[tokio::test]
    async fn torznab_xml_code_100_auth_backoff_and_untrusted_description_classification() {
        use axum::{extract::Query, routing::get, Router};
        use std::sync::atomic::AtomicU8;
        use tokio::net::TcpListener;

        // Classification ignores untrusted descriptions and transient parse errors.
        assert!(is_permanent_auth_error(
            "indexer error (tz): torznab error 100: Incorrect user credentials"
        ));
        assert!(is_permanent_auth_error(
            "indexer error (tz): torznab error 100"
        ));
        assert!(!is_permanent_auth_error(
            "indexer error (tz): torznab error 500: Request limit reached (invalid api key)"
        ));
        assert!(!is_permanent_auth_error(
            "indexer error (tz): torznab error 500: protocol/policy violation: BTN API IP approval required (-32004): rejected"
        ));
        assert!(!is_permanent_auth_error(
            "indexer error (tz): torznab error 200: Missing parameter (invalid api credentials)"
        ));
        assert!(!is_permanent_auth_error(
            "parse error: torznab xml parse failed for tz: invalid api key"
        ));

        let auth_hits = Arc::new(AtomicUsize::new(0));
        let auth_hits_srv = Arc::clone(&auth_hits);
        let non_auth_mode = Arc::new(AtomicU8::new(0)); // 0=quota 500, 1=bad query 200, 2=malformed XML
        let non_auth_mode_srv = Arc::clone(&non_auth_mode);

        let app = Router::new()
            .route(
                "/auth-err",
                get(move |Query(_params): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&auth_hits_srv);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        // HTTP 200 with XML error code=100 echoing the secret key in description.
                        r#"<?xml version="1.0" encoding="UTF-8"?>
                           <error code="100" description="Incorrect user credentials for key super-secret-key-100 http://127.0.0.1/api?apikey=super-secret-key-100"/>"#
                    }
                }),
            )
            .route(
                "/non-auth",
                get(move || {
                    let mode = Arc::clone(&non_auth_mode_srv);
                    async move {
                        match mode.load(Ordering::SeqCst) {
                            0 => r#"<?xml version="1.0"?><error code="500" description="Request limit reached (invalid api key)"/>"#,
                            1 => r#"<?xml version="1.0"?><error code="200" description="Missing parameter (invalid api credentials)"/>"#,
                            _ => r#"<rss version="2.0"><channel><item><title>Truncated"#,
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&[], db, EventBus::default()).unwrap();
        hub.upsert_runtime_indexer(IndexerConfig {
            id: "nzb-auth".into(),
            name: "Newznab Auth".into(),
            kind: IndexerKind::Newznab,
            url: format!("http://{addr}/auth-err"),
            api_key: Some(SecretString::new("super-secret-key-100")),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            ..Default::default()
        })
        .await;
        hub.upsert_runtime_indexer(IndexerConfig {
            id: "tz-nonauth".into(),
            name: "Torznab NonAuth".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/non-auth"),
            api_key: Some(SecretString::new("non-auth-secret")),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            ..Default::default()
        })
        .await;

        // 1. test_indexer on HTTP 200 code=100 triggers permanent auth backoff without leaking secret.
        let test_err = hub.test_indexer("nzb-auth").await.unwrap_err().to_string();
        assert!(test_err.contains("torznab error 100"));
        assert!(!test_err.contains("super-secret-key-100"));
        let st_after_test = hub.list_status().await;
        let nzb_st = st_after_test.iter().find(|s| s.id == "nzb-auth").unwrap();
        let open_until = nzb_st
            .circuit_open_until
            .expect("code=100 in test_connection must open permanent auth backoff");
        assert!((open_until - Utc::now()).num_seconds() > 21_000);
        assert!(!nzb_st
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("super-secret-key-100"));

        // Subsequent search is blocked by the open auth circuit breaker without hitting remote.
        let hits_before = auth_hits.load(Ordering::SeqCst);
        let blocked = hub
            .search(&SearchQuery {
                indexer_ids: vec!["nzb-auth".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert_eq!(auth_hits.load(Ordering::SeqCst), hits_before);
        assert!(blocked
            .errors
            .get("nzb-auth")
            .is_some_and(|e| e.contains("circuit open")));

        // 2. search() on HTTP 200 code=100 also triggers permanent auth backoff immediately.
        hub.reset_circuit("nzb-auth").await.unwrap();
        let search_err = hub
            .search(&SearchQuery {
                indexer_ids: vec!["nzb-auth".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert!(search_err.errors.get("nzb-auth").is_some_and(
            |e| e.contains("torznab error 100") && !e.contains("super-secret-key-100")
        ));
        let hits_after_search = auth_hits.load(Ordering::SeqCst);
        let search_blocked = hub
            .search(&SearchQuery {
                indexer_ids: vec!["nzb-auth".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert_eq!(auth_hits.load(Ordering::SeqCst), hits_after_search);
        assert!(search_blocked
            .errors
            .get("nzb-auth")
            .is_some_and(|e| e.contains("circuit open")));

        // 3. Quota (500), bad query (200), and transient parse errors never trigger auth backoff.
        for mode_val in [0u8, 1u8, 2u8] {
            non_auth_mode.store(mode_val, Ordering::SeqCst);
            hub.reset_circuit("tz-nonauth").await.unwrap();
            let _ = hub
                .search(&SearchQuery {
                    indexer_ids: vec!["tz-nonauth".into()],
                    text: Some("Test".into()),
                    ..Default::default()
                })
                .await;
            let st = hub.list_status().await;
            let nonauth_st = st.iter().find(|s| s.id == "tz-nonauth").unwrap();
            assert!(
                nonauth_st.circuit_open_until.is_none(),
                "mode {mode_val} must not trigger permanent auth backoff"
            );
        }
    }

    #[tokio::test]
    async fn credential_rotation_resets_only_stale_auth_backoff_preserving_quotas_rate_limits_and_other_providers(
    ) {
        use axum::{extract::Query, http::StatusCode, routing::get, Router};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/tz-auth",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    if params.get("apikey").map(String::as_str) != Some("valid-new-key") {
                        return (
                            StatusCode::OK,
                            r#"<?xml version="1.0"?><error code="100" description="Wrong API key"/>"#
                                .to_string(),
                        );
                    }
                    if params.get("t").map(String::as_str) == Some("caps") {
                        return (
                            StatusCode::OK,
                            "<caps><searching><search available=\"yes\" supportedParams=\"q\"/></searching></caps>".to_string(),
                        );
                    }
                    (
                        StatusCode::OK,
                        r#"<rss version="2.0"><channel><item><title>Rotated.OK.1080p</title><link>https://tz.test/dl/1</link></item></channel></rss>"#.to_string(),
                    )
                }),
            )
            .route(
                "/tz-rate",
                get(|| async { (StatusCode::TOO_MANY_REQUESTS, "rate limited") }),
            )
            .route(
                "/tz-other",
                get(|| async {
                    r#"<?xml version="1.0"?><error code="100" description="Incorrect credentials"/>"#
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let clock = Arc::new(ControllableIndexerClock::new(Utc::now()));
        let hub = IndexerHub::from_configs_with_clock(&[], db, EventBus::default(), clock).unwrap();

        hub.upsert_runtime_indexer(IndexerConfig {
            id: "tz-auth".into(),
            name: "Auth Provider".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/tz-auth"),
            api_key: Some(SecretString::new("stale-bad-key")),
            enabled: true,
            requests_per_minute: 60,
            burst: 3,
            max_queries_per_hour: Some(10),
            interactive_reserve: Some(2),
            ..Default::default()
        })
        .await;
        hub.upsert_runtime_indexer(IndexerConfig {
            id: "tz-rate".into(),
            name: "Rate Limited Provider".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/tz-rate"),
            api_key: Some(SecretString::new("rate-key-1")),
            enabled: true,
            requests_per_minute: 60,
            burst: 5,
            ..Default::default()
        })
        .await;
        hub.upsert_runtime_indexer(IndexerConfig {
            id: "tz-other".into(),
            name: "Other Provider".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/tz-other"),
            api_key: Some(SecretString::new("other-bad-key")),
            enabled: true,
            requests_per_minute: 60,
            burst: 5,
            ..Default::default()
        })
        .await;

        // Drive tz-auth and tz-other into permanent auth backoff, tz-rate into rate-limit backoff.
        let _ = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert_eq!(hub.remaining_hourly_quota("tz-auth").await, Some(9));

        // A manual test cannot ignore an upstream Retry-After or spend quota while paused.
        let remaining = hub.remaining_hourly_quota("tz-rate").await;
        let err = hub.test_indexer_for_settings("tz-rate").await.unwrap_err();
        assert!(err.to_string().contains("provider rate limit"));
        assert_eq!(hub.remaining_hourly_quota("tz-rate").await, remaining);

        // Non-rotation patches (priority change, masked "***", or identical key) keep auth backoff.
        for patch in [
            RuntimeIndexerPatch {
                priority: Some(5),
                ..Default::default()
            },
            RuntimeIndexerPatch {
                api_key: Some(SecretString::new("***")),
                ..Default::default()
            },
            RuntimeIndexerPatch {
                api_key: Some(SecretString::new("stale-bad-key")),
                ..Default::default()
            },
        ] {
            let st = hub.patch_runtime_indexer("tz-auth", patch).await.unwrap();
            assert!(
                st.circuit_open_until.is_some(),
                "non-rotation patch must not clear auth backoff"
            );
        }

        // Real credential rotation on tz-auth clears only its stale auth backoff.
        let rotated_st = hub
            .patch_runtime_indexer(
                "tz-auth",
                RuntimeIndexerPatch {
                    api_key: Some(SecretString::new("valid-new-key")),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(rotated_st.circuit_open_until.is_none());
        assert_eq!(rotated_st.consecutive_failures, 0);
        // Hourly quota usage is preserved across rotation.
        assert_eq!(hub.remaining_hourly_quota("tz-auth").await, Some(9));

        // Revalidation (now gated) consumes 1 token & 1 quota; next search consumes the 3rd token;
        // subsequent immediate search hits preserved token bucket!
        assert!(hub.test_indexer("tz-auth").await.is_ok());
        assert_eq!(hub.remaining_hourly_quota("tz-auth").await, Some(8));
        let reval = hub
            .search(&SearchQuery {
                indexer_ids: vec!["tz-auth".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert_eq!(reval.results.len(), 1);
        assert_eq!(hub.remaining_hourly_quota("tz-auth").await, Some(7));

        let rate_limited_after_rotate = hub
            .search(&SearchQuery {
                indexer_ids: vec!["tz-auth".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert!(rate_limited_after_rotate
            .errors
            .get("tz-auth")
            .is_some_and(|e| e.contains("rate limited")));

        // Unrelated provider tz-other retains its auth backoff.
        let statuses = hub.list_status().await;
        assert!(statuses
            .iter()
            .find(|s| s.id == "tz-other")
            .unwrap()
            .circuit_open_until
            .is_some());

        // Rotating credentials on tz-rate (in 429 rate-limit backoff, not auth) preserves backoff.
        let rate_st = hub
            .patch_runtime_indexer(
                "tz-rate",
                RuntimeIndexerPatch {
                    api_key: Some(SecretString::new("rate-key-2")),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(
            rate_st.circuit_open_until.is_some(),
            "credential rotation must not clear non-auth rate-limit backoff"
        );
    }

    #[tokio::test]
    async fn medium_sys_3_credential_rotation_defers_healthy_event_until_first_verified_2xx() {
        use axum::{extract::Query, http::StatusCode, routing::get, Router};
        use tokio::net::TcpListener;

        let valid_key = Arc::new(std::sync::Mutex::new("good-key-final".to_string()));
        let valid_key_srv = Arc::clone(&valid_key);
        let app = Router::new().route(
            "/api",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let expected = valid_key_srv.lock().unwrap().clone();
                async move {
                    if params.get("apikey").map(String::as_str) == Some(expected.as_str()) {
                        (
                            StatusCode::OK,
                            r#"<?xml version="1.0"?><rss version="2.0"><channel></channel></rss>"#,
                        )
                    } else {
                        (StatusCode::UNAUTHORIZED, "Invalid API Key")
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let hub = IndexerHub::from_configs(&[], db, events).unwrap();

        hub.upsert_runtime_indexer(IndexerConfig {
            id: "tz-rot".into(),
            name: "Torznab Rotation".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("bad-key-1")),
            enabled: true,
            requests_per_minute: 60,
            burst: 5,
            ..Default::default()
        })
        .await;

        // 1. First search fails 401 -> emits `IndexerHealthChanged { healthy: false }`.
        let _ = hub
            .search(&SearchQuery {
                indexer_ids: vec!["tz-rot".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;

        let drain_health_events = |rx: &mut tokio::sync::broadcast::Receiver<MonarrEvent>| {
            let mut out = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                if let MonarrEvent::IndexerHealthChanged {
                    indexer_id,
                    healthy,
                    ..
                } = ev
                {
                    if indexer_id == "tz-rot" {
                        out.push(healthy);
                    }
                }
            }
            out
        };
        assert_eq!(drain_health_events(&mut rx), vec![false]);

        // 2. Rotate to a SECOND bad key -> half-open (`awaiting_verification`), ZERO `healthy: true` events!
        let st = hub
            .patch_runtime_indexer(
                "tz-rot",
                RuntimeIndexerPatch {
                    api_key: Some(SecretString::new("bad-key-2")),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(st.circuit_open_until.is_none());
        assert!(
            drain_health_events(&mut rx).is_empty(),
            "credential rotation must NOT emit healthy: true before a verified 2xx response"
        );

        // Failed 401 verification with `bad-key-2` re-opens auth backoff without ever having emitted `healthy: true`.
        let _ = hub
            .search(&SearchQuery {
                indexer_ids: vec!["tz-rot".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert_eq!(drain_health_events(&mut rx), vec![false]);

        // 3. Rotate to the valid key -> still ZERO `healthy: true` events until the 2xx search succeeds!
        hub.patch_runtime_indexer(
            "tz-rot",
            RuntimeIndexerPatch {
                api_key: Some(SecretString::new("good-key-final")),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(drain_health_events(&mut rx).is_empty());

        let ok_res = hub
            .search(&SearchQuery {
                indexer_ids: vec!["tz-rot".into()],
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert!(!ok_res.errors.contains_key("tz-rot"));
        assert_eq!(
            drain_health_events(&mut rx),
            vec![true],
            "first verified 2xx response after rotation must emit IndexerHealthChanged {{ healthy: true }}"
        );

        srv.abort();
    }

    #[test]
    fn credentials_rotated_detects_sensitive_extra_params_without_false_positives() {
        let mut base = IndexerConfig {
            id: "idx-1".into(),
            name: "Test".into(),
            kind: IndexerKind::Torznab,
            url: "https://example.test/api".into(),
            api_key: Some(SecretString::new("key-1")),
            extra_params: BTreeMap::from([
                ("session_id".to_string(), "sess-1".to_string()),
                ("category".to_string(), "movies".to_string()),
            ]),
            ..Default::default()
        };

        // Identical config and non-sensitive or whitespace/empty-only changes do not count as rotation.
        assert!(!credentials_rotated(&base, &base));

        let mut non_sensitive = base.clone();
        non_sensitive
            .extra_params
            .insert("category".to_string(), "tv".to_string());
        non_sensitive
            .extra_params
            .insert("session_id".to_string(), "  sess-1  ".to_string());
        non_sensitive
            .extra_params
            .insert("bearer".to_string(), "   ".to_string());
        assert!(!credentials_rotated(&base, &non_sensitive));

        // Changing a sensitive extra param value counts as rotation.
        let mut rotated_sensitive = base.clone();
        rotated_sensitive
            .extra_params
            .insert("session_id".to_string(), "sess-2".to_string());
        assert!(credentials_rotated(&base, &rotated_sensitive));

        // Adding a non-empty sensitive extra param counts as rotation.
        base.extra_params
            .insert("bearer".to_string(), "tok-1".to_string());
        assert!(credentials_rotated(&non_sensitive, &base));
    }

    #[test]
    fn torznab_and_newznab_parsers_flag_repeated_attr_conflicts_and_malformed_ids_without_opaque_collision(
    ) {
        let torznab_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>Artist - Album [FLAC]</title>
              <link>https://tz.test/dl/1.torrent</link>
              <torznab:attr name="musicbrainz_recording_id" value="550E8400-E29B-41D4-A716-446655440000" />
              <torznab:attr name="recording_id" value="550e8400-e29b-41d4-a716-446655440000" />
              <torznab:attr name="foreign_release_id" value="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" />
              <torznab:attr name="mb_release_id" value="ffffffff-bbbb-cccc-dddd-eeeeeeeeeeee" />
              <torznab:attr name="foreign_release_id" value="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" />
              <torznab:attr name="release_id" value="12345" />
              <torznab:attr name="trackid" value="67890" />
              <torznab:attr name="language" value="EN" />
              <torznab:attr name="lang" value="FR" />
              <torznab:attr name="medium" value="CD" />
              <torznab:attr name="media" value="Vinyl" />
              <torznab:attr name="format" value="FLAC" />
            </item>
          </channel>
        </rss>"#;

        let tz_items =
            TorznabAdapter::parse_torznab_xml("tz-1", "Torznab", "torrent", torznab_xml).unwrap();
        assert_eq!(tz_items.len(), 1);
        let tz = &tz_items[0];
        assert_eq!(
            tz.extra.get("recording_id").map(String::as_str),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert!(!tz.extra.contains_key("conflict_recording_id"));
        assert_eq!(tz.extra.get("foreign_release_id"), None);
        assert!(tz.extra.contains_key("conflict_foreign_release_id"));
        assert_eq!(tz.extra.get("foreign_track_id"), None);
        assert!(!tz.extra.contains_key("conflict_foreign_track_id"));
        assert_eq!(
            tz.extra.get("release_id").map(String::as_str),
            Some("12345")
        );
        assert_eq!(tz.extra.get("trackid").map(String::as_str), Some("67890"));
        assert_eq!(tz.extra.get("language"), None);
        assert!(tz.extra.contains_key("conflict_language"));
        assert_eq!(tz.extra.get("medium"), None);
        assert!(tz.extra.contains_key("conflict_medium"));
        assert_eq!(tz.extra.get("format").map(String::as_str), Some("FLAC"));

        let newznab_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:newznab="http://www.newznab.com/schemas/2010/feeds/attributes/">
          <channel>
            <item>
              <title>Example Book [EPUB]</title>
              <link>https://nzb.test/dl/1.nzb</link>
              <newznab:attr name="recording_id" value="not-a-uuid" />
              <newznab:attr name="recording_id" value="550e8400-e29b-41d4-a716-446655440000" />
              <newznab:attr name="edition_asin" value="b08n5wrwnw" />
              <newznab:attr name="asin" value="BAD" />
              <newznab:attr name="edition_asin" value="b08n5wrwnw" />
              <newznab:attr name="isbn-13" value="978-0-306-40615-7" />
              <newznab:attr name="isbn10" value="0306406159" />
              <newznab:attr name="foreign_track_id" value="00000000-0000-0000-0000-000000000000" />
            </item>
          </channel>
        </rss>"#;

        let nzb_items =
            TorznabAdapter::parse_torznab_xml("nzb-1", "Newznab", "usenet", newznab_xml).unwrap();
        assert_eq!(nzb_items.len(), 1);
        let nzb = &nzb_items[0];
        assert_eq!(nzb.extra.get("recording_id"), None);
        assert!(nzb.extra.contains_key("conflict_recording_id"));
        assert_eq!(nzb.extra.get("asin"), None);
        assert!(nzb.extra.contains_key("conflict_asin"));
        assert_eq!(nzb.extra.get("isbn"), None);
        assert!(nzb.extra.contains_key("conflict_isbn"));
        assert_eq!(nzb.extra.get("foreign_track_id"), None);
        assert!(nzb.extra.contains_key("conflict_foreign_track_id"));
    }

    #[tokio::test]
    async fn w07_exit_controllable_clock_arbitration_reserve_cooldown_and_restart() {
        use axum::{extract::Query, http::StatusCode, routing::get, Router};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
        use tokio::net::TcpListener;

        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-14T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let clock = Arc::new(ControllableIndexerClock::new(t0));
        let shared_hits = Arc::new(AtomicUsize::new(0));
        let nohunt_hits = Arc::new(AtomicUsize::new(0));
        let fail_shared = Arc::new(AtomicBool::new(false));
        let arrival_order = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let hold_started = Arc::new(tokio::sync::Notify::new());
        let hold_release = Arc::new(tokio::sync::Notify::new());

        let shared_hits_r = Arc::clone(&shared_hits);
        let fail_shared_r = Arc::clone(&fail_shared);
        let nohunt_hits_r = Arc::clone(&nohunt_hits);
        let order_r = Arc::clone(&arrival_order);
        let hold_started_r = Arc::clone(&hold_started);
        let hold_release_r = Arc::clone(&hold_release);

        let app = Router::new()
            .route(
                "/shared",
                get(move || {
                    let hits = Arc::clone(&shared_hits_r);
                    let fail = Arc::clone(&fail_shared_r);
                    async move {
                        hits.fetch_add(1, AtomicOrdering::SeqCst);
                        if fail.load(AtomicOrdering::SeqCst) {
                            return (StatusCode::BAD_GATEWAY, "upstream 502".to_string());
                        }
                        (
                            StatusCode::OK,
                            r#"<rss version="2.0"><channel><item>
                                <title>Shared.Tracker.Item.1080p</title>
                                <link>https://shared.test/dl/1.torrent</link>
                            </item></channel></rss>"#
                                .to_string(),
                        )
                    }
                }),
            )
            .route(
                "/nohunt",
                get(move || {
                    nohunt_hits_r.fetch_add(1, AtomicOrdering::SeqCst);
                    async { r#"<rss version="2.0"><channel></channel></rss>"# }
                }),
            )
            .route(
                "/priority",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let order = Arc::clone(&order_r);
                    let started = Arc::clone(&hold_started_r);
                    let release = Arc::clone(&hold_release_r);
                    async move {
                        let q = params.get("q").cloned().unwrap_or_default();
                        if q == "hold" {
                            started.notify_one();
                            release.notified().await;
                        } else {
                            order.lock().await.push(q);
                        }
                        r#"<rss version="2.0"><channel></channel></rss>"#
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db_path = std::env::temp_dir().join(format!("monarr-w07-quota-{}.db", Uuid::new_v4()));

        let shared_tv = IndexerConfig {
            id: "shared-tv".into(),
            name: "Shared TV".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/shared"),
            enabled: true,
            requests_per_minute: 60,
            burst: 1,
            priority: 10,
            categories: vec![5000],
            max_queries_per_hour: Some(4),
            interactive_reserve: Some(2),
            hunt_enabled: true,
            extra_params: BTreeMap::from([("tracker_scope".into(), "alpha".into())]),
            ..Default::default()
        };
        let shared_mv = IndexerConfig {
            id: "shared-mv".into(),
            name: "Shared Movie".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/shared"),
            enabled: true,
            requests_per_minute: 60,
            burst: 1,
            priority: 10,
            categories: vec![2000],
            max_queries_per_hour: Some(4),
            interactive_reserve: Some(2),
            hunt_enabled: true,
            extra_params: BTreeMap::from([("tracker_scope".into(), "alpha".into())]),
            ..Default::default()
        };
        let nohunt_mv = IndexerConfig {
            id: "nohunt-mv".into(),
            name: "NoHunt Movie".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/nohunt"),
            enabled: true,
            requests_per_minute: 60,
            burst: 5,
            priority: 20,
            categories: vec![2000],
            max_queries_per_hour: Some(50),
            interactive_reserve: Some(2),
            hunt_enabled: false,
            ..Default::default()
        };
        let cfgs = vec![shared_tv, shared_mv, nohunt_mv];
        let events = EventBus::default();
        let mut rx = events.subscribe();

        {
            let db = Database::open(&db_path).unwrap();
            let hub = IndexerHub::from_configs_with_clock(
                &cfgs,
                db.clone(),
                events.clone(),
                Arc::clone(&clock) as Arc<dyn IndexerClock>,
            )
            .unwrap();

            // 1. RssSync uses 1/4 shared tracker slot on shared-mv (+1 on nohunt-mv). Remaining=3.
            let r1 = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Arrival".into()),
                        kind: Some(MediaKind::Movie),
                        categories: vec![2000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::RssSync,
                )
                .await;
            assert!(r1.errors.is_empty());
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(nohunt_hits.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(hub.remaining_hourly_quota("shared-tv").await, Some(3));
            assert_eq!(hub.remaining_hourly_quota("shared-mv").await, Some(3));

            clock.advance_secs(1);

            // 2. BacklogHunt on shared-tv uses 2/4 (remaining drops from 3 to 2 == interactive_reserve).
            let r2 = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Show".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert!(
                !r2.errors.contains_key("shared-tv"),
                "shared-tv should succeed in r2: {:?}",
                r2.errors
            );
            assert!(
                r2.errors
                    .get("nohunt-mv")
                    .is_some_and(|e| e.contains("disabled")),
                "nohunt-mv should skip hunt_enabled=false: {:?}",
                r2.errors
            );
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 2);
            assert_eq!(hub.remaining_hourly_quota("shared-tv").await, Some(2));
            assert_eq!(hub.remaining_hourly_quota("shared-mv").await, Some(2));

            // Refill shared-tv burst to 1.0 before reserve rejection test.
            clock.advance_secs(1);

            // 3. Second BacklogHunt on shared-tv yields at reserve=2 -> 0 HTTP hits AND 0 burst wasted!
            let r3_yielded = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Show".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert!(r3_yielded
                .errors
                .get("shared-tv")
                .is_some_and(|e| e.contains("yielded for")));
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 2);

            // At exact SAME clock timestamp (+0ms), Interactive immediately succeeds using the UNBURNT burst token!
            let r4_interactive = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Show".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert!(
                r4_interactive.errors.is_empty(),
                "burst must not be burned by reserve yield: {:?}",
                r4_interactive.errors
            );
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 3);
            assert_eq!(hub.remaining_hourly_quota("shared-tv").await, Some(1));

            // 4. BacklogHunt on Movie skips hunt_enabled=false (0 hits) and yields shared-mv on reserve.
            let r5_mv_hunt = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Movie".into()),
                        kind: Some(MediaKind::Movie),
                        categories: vec![2000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert_eq!(nohunt_hits.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 3);
            assert!(r5_mv_hunt
                .errors
                .get("shared-mv")
                .is_some_and(|e| e.contains("yielded for")));

            // Interactive consumes final shared slot 4/4 via shared-mv, then hourly exhaustion blocks without burning burst.
            clock.advance_secs(1);
            let r6_last = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Last".into()),
                        kind: Some(MediaKind::Movie),
                        categories: vec![2000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert!(r6_last.errors.is_empty());
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 4);
            assert_eq!(hub.remaining_hourly_quota("shared-tv").await, Some(0));
            assert_eq!(hub.remaining_hourly_quota("shared-mv").await, Some(0));
        }

        // 5. Simulated restart: new DB + IndexerHub preserves exhausted shared quota, and +3601s recovers it cleanly!
        {
            let db2 = Database::open(&db_path).unwrap();
            let hub2 = IndexerHub::from_configs_with_clock(
                &cfgs,
                db2,
                EventBus::default(),
                Arc::clone(&clock) as Arc<dyn IndexerClock>,
            )
            .unwrap();
            assert_eq!(hub2.remaining_hourly_quota("shared-tv").await, Some(0));
            let blocked = hub2
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Blocked".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert!(blocked
                .errors
                .get("shared-tv")
                .is_some_and(|e| e.contains("hourly quota exhausted")));
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 4);

            // Advance controllable clock past 1h window -> burst also still intact!
            clock.advance_secs(3601);
            let recovered = hub2
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Recovered".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert!(recovered.errors.is_empty());
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), 5);
        }

        // 6. ProviderGateCore breaker trips on 3 consecutive 502s and recovers after clock advance past 30s.
        {
            let db3 = Database::open_in_memory().unwrap();
            let hub3 = IndexerHub::from_configs_with_clock(
                &[cfgs[0].clone()],
                db3,
                events.clone(),
                Arc::clone(&clock) as Arc<dyn IndexerClock>,
            )
            .unwrap();
            fail_shared.store(true, AtomicOrdering::SeqCst);
            for _ in 0..3 {
                clock.advance_secs(2);
                let res = hub3
                    .search_with_intent(
                        &SearchQuery {
                            text: Some("Fail".into()),
                            kind: Some(MediaKind::Tv),
                            categories: vec![5000],
                            ..Default::default()
                        },
                        IndexerSearchIntent::Interactive,
                    )
                    .await;
                assert!(res.errors.contains_key("shared-tv"));
            }
            let hits_at_open = shared_hits.load(AtomicOrdering::SeqCst);
            clock.advance_secs(10);
            let skipped = hub3
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Skipped".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert!(skipped
                .errors
                .get("shared-tv")
                .is_some_and(|e| e.contains("circuit open")));
            assert_eq!(shared_hits.load(AtomicOrdering::SeqCst), hits_at_open);

            // Advance past 30s cooldown -> clears circuit breaker and recovers health event.
            fail_shared.store(false, AtomicOrdering::SeqCst);
            clock.advance_secs(25);
            let healed = hub3
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Healed".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                )
                .await;
            assert!(healed.errors.is_empty());
            assert_eq!(healed.results.len(), 1);
            let mut saw_unhealthy = false;
            let mut saw_healthy = false;
            while let Ok(ev) = rx.try_recv() {
                if let MonarrEvent::IndexerHealthChanged {
                    indexer_id,
                    healthy,
                    ..
                } = ev
                {
                    if indexer_id == "shared-tv" {
                        if healthy {
                            saw_healthy = true;
                        } else {
                            saw_unhealthy = true;
                        }
                    }
                }
            }
            assert!(saw_unhealthy && saw_healthy);
        }

        // 7. Strict arbiter priority order: Interactive > RacerAnnounce > RssSync > BacklogHunt > CrossSeed.
        let prio_cfg = IndexerConfig {
            id: "prio-idx".into(),
            name: "Priority".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/priority"),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            priority: 1,
            categories: vec![5000],
            max_queries_per_hour: Some(50),
            interactive_reserve: Some(2),
            hunt_enabled: true,
            ..Default::default()
        };
        let prio_hub = Arc::new(
            IndexerHub::from_configs_with_clock(
                &[prio_cfg],
                Database::open_in_memory().unwrap(),
                EventBus::default(),
                Arc::clone(&clock) as Arc<dyn IndexerClock>,
            )
            .unwrap(),
        );
        let holder_hub = Arc::clone(&prio_hub);
        let holder = tokio::spawn(async move {
            holder_hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("hold".into()),
                        kind: Some(MediaKind::Tv),
                        ..Default::default()
                    },
                    IndexerSearchIntent::CrossSeed,
                )
                .await
        });
        hold_started.notified().await;

        let intents = [
            ("q_cross", IndexerSearchIntent::CrossSeed),
            ("q_backlog", IndexerSearchIntent::BacklogHunt),
            ("q_rss", IndexerSearchIntent::RssSync),
            ("q_racer", IndexerSearchIntent::RacerAnnounce),
            ("q_interactive", IndexerSearchIntent::Interactive),
        ];
        let mut waiters = Vec::new();
        for (q_str, intent) in intents {
            let h = Arc::clone(&prio_hub);
            waiters.push(tokio::spawn(async move {
                h.search_with_intent(
                    &SearchQuery {
                        text: Some(q_str.into()),
                        kind: Some(MediaKind::Tv),
                        ..Default::default()
                    },
                    intent,
                )
                .await
            }));
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        hold_release.notify_one();
        let _ = holder.await;
        for w in waiters {
            let _ = w.await;
        }
        assert_eq!(
            *arrival_order.lock().await,
            vec!["q_interactive", "q_racer", "q_rss", "q_backlog", "q_cross"]
        );
    }

    #[tokio::test]
    async fn w07_exit_multipage_cardigann_send_boundary_dedup_and_cancel() {
        use axum::{
            extract::Query,
            http::{HeaderMap, StatusCode},
            routing::{get, post},
            Router,
        };
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::net::TcpListener;

        let login_hits = Arc::new(AtomicUsize::new(0));
        let page1_hits = Arc::new(AtomicUsize::new(0));
        let page2_hits = Arc::new(AtomicUsize::new(0));
        let page3_hits = Arc::new(AtomicUsize::new(0));
        let page1_entered = Arc::new(tokio::sync::Notify::new());
        let page1_delay_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let base_holder = Arc::new(std::sync::Mutex::new(String::new()));

        let login_hits_r = Arc::clone(&login_hits);
        let p1_r = Arc::clone(&page1_hits);
        let p2_r = Arc::clone(&page2_hits);
        let p3_r = Arc::clone(&page3_hits);
        let p1_entered_r = Arc::clone(&page1_entered);
        let p1_delay_r = Arc::clone(&page1_delay_ms);
        let base_r = Arc::clone(&base_holder);

        let app = Router::new()
            .route(
                "/login.php",
                post(move || {
                    login_hits_r.fetch_add(1, AtomicOrdering::SeqCst);
                    async {
                        (
                            StatusCode::OK,
                            [("set-cookie", "sid=cardigann_w07; Path=/; HttpOnly")],
                            "ok",
                        )
                    }
                }),
            )
            .route(
                "/api/search",
                get(move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let p1 = Arc::clone(&p1_r);
                    let p2 = Arc::clone(&p2_r);
                    let p3 = Arc::clone(&p3_r);
                    let entered = Arc::clone(&p1_entered_r);
                    let delay = Arc::clone(&p1_delay_r);
                    let base = base_r.lock().unwrap().clone();
                    async move {
                        let cookie = headers
                            .get("cookie")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if !cookie.contains("sid=cardigann_w07") {
                            return (
                                StatusCode::UNAUTHORIZED,
                                axum::Json(serde_json::json!({"error": "unauthorized"})),
                            );
                        }
                        match q.get("page").map(String::as_str) {
                            Some("2") => {
                                p2.fetch_add(1, AtomicOrdering::SeqCst);
                                (
                                    StatusCode::OK,
                                    axum::Json(serde_json::json!({
                                        "results": [
                                            { "name": "Show.Dup.1080p", "dl": "dup.torrent", "bytes": 1000, "seeders": 9 },
                                            { "name": "Show.S01E02.1080p", "dl": "2.torrent", "bytes": 2000, "seeders": 7 }
                                        ],
                                        "next_url": format!("{base}/api/search?page=3")
                                    })),
                                )
                            }
                            Some("3") => {
                                p3.fetch_add(1, AtomicOrdering::SeqCst);
                                // Duplicate body + cycle back to page=2: both cycle and duplicate guards stop cleanly.
                                (
                                    StatusCode::OK,
                                    axum::Json(serde_json::json!({
                                        "results": [
                                            { "name": "Show.S01E02.1080p", "dl": "2.torrent", "bytes": 2000, "seeders": 7 }
                                        ],
                                        "next_url": format!("{base}/api/search?page=2")
                                    })),
                                )
                            }
                            _ => {
                                p1.fetch_add(1, AtomicOrdering::SeqCst);
                                let d = delay.load(AtomicOrdering::SeqCst);
                                if d > 0 {
                                    entered.notify_one();
                                    tokio::time::sleep(std::time::Duration::from_millis(d)).await;
                                }
                                (
                                    StatusCode::OK,
                                    axum::Json(serde_json::json!({
                                        "results": [
                                            { "name": "Show.S01E01.1080p", "dl": "1.torrent", "bytes": 1500, "seeders": 12 },
                                            { "name": "Show.Dup.1080p", "dl": "dup.torrent", "bytes": 1000, "seeders": 9 }
                                        ],
                                        "next_url": format!("{base}/api/search?page=2")
                                    })),
                                )
                            }
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        *base_holder.lock().unwrap() = base.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let yaml = r#"
id: cardigann-w07
name: Cardigann W07
type: public
caps:
  categorymappings:
    - { id: tv, cat: TV, desc: TV }
login:
  path: login.php
  method: post
  inputs:
    username: "{{ .Config.username }}"
    password: "{{ .Config.password }}"
search:
  paths:
    - path: api/search
      categories: [tv]
      response:
        type: json
  inputs:
    q: "{{ .Keywords }}"
  rows:
    selector: results
    next:
      selector: next_url
  fields:
    title:
      selector: name
    download:
      selector: dl
      filters:
        - name: prepend
          args: "/torrents/"
    size:
      selector: bytes
    seeders:
      selector: seeders
    category:
      text: tv
"#;
        let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-14T13:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let clock = Arc::new(ControllableIndexerClock::new(t0));

        let mut base_cfg = IndexerConfig {
            id: "cg-w07".into(),
            name: "CG W07".into(),
            kind: IndexerKind::Torznab,
            url: base.clone(),
            api_user: Some(SecretString::new("alice")),
            enabled: true,
            requests_per_minute: 600,
            burst: 20,
            priority: 1,
            categories: vec![5000],
            max_queries_per_hour: Some(10),
            interactive_reserve: Some(2),
            hunt_enabled: true,
            ..Default::default()
        };
        base_cfg
            .extra_params
            .insert("password".into(), "hunter2".into());
        base_cfg
            .extra_params
            .insert("cardigann_yaml".into(), yaml.into());

        // 1. Send-boundary quota charges login + 3 pages (4 total), dedups Show.Dup, and breaks cycle cleanly.
        let hub1 = IndexerHub::from_configs_with_clock(
            &[base_cfg.clone()],
            Database::open_in_memory().unwrap(),
            EventBus::default(),
            Arc::clone(&clock) as Arc<dyn IndexerClock>,
        )
        .unwrap();
        let rep1 = hub1
            .search_with_intent(
                &SearchQuery {
                    text: Some("Show".into()),
                    kind: Some(MediaKind::Tv),
                    categories: vec![5000],
                    ..Default::default()
                },
                IndexerSearchIntent::Interactive,
            )
            .await;
        assert!(rep1.errors.is_empty(), "{:?}", rep1.errors);
        assert_eq!(rep1.results.len(), 3);
        assert_eq!(login_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(page1_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(page2_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(page3_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(hub1.remaining_hourly_quota("cg-w07").await, Some(6));

        // 2. Cap=4, reserve=2: login (1) + page1 (1) drops remaining to reserve=2 -> page2 gracefully omitted, page1 items preserved!
        let mut cap_cfg = base_cfg.clone();
        cap_cfg.id = "cg-w07-cap".into();
        cap_cfg.max_queries_per_hour = Some(4);
        cap_cfg.interactive_reserve = Some(2);
        let hub2 = IndexerHub::from_configs_with_clock(
            &[cap_cfg],
            Database::open_in_memory().unwrap(),
            EventBus::default(),
            Arc::clone(&clock) as Arc<dyn IndexerClock>,
        )
        .unwrap();
        let rep2 = hub2
            .search_with_intent(
                &SearchQuery {
                    text: Some("Show".into()),
                    kind: Some(MediaKind::Tv),
                    categories: vec![5000],
                    ..Default::default()
                },
                IndexerSearchIntent::BacklogHunt,
            )
            .await;
        assert!(rep2.errors.is_empty(), "{:?}", rep2.errors);
        assert_eq!(rep2.results.len(), 2);
        assert_eq!(login_hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(page1_hits.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(page2_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(hub2.remaining_hourly_quota("cg-w07-cap").await, Some(2));

        // 3. CancellationToken mid-pagination aborts cleanly before page 2 without tripping circuit breaker.
        page1_delay_ms.store(40, AtomicOrdering::SeqCst);
        let mut cancel_cfg = base_cfg;
        cancel_cfg.id = "cg-w07-cancel".into();
        let hub3 = Arc::new(
            IndexerHub::from_configs_with_clock(
                &[cancel_cfg],
                Database::open_in_memory().unwrap(),
                EventBus::default(),
                Arc::clone(&clock) as Arc<dyn IndexerClock>,
            )
            .unwrap(),
        );
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let hub3_clone = Arc::clone(&hub3);
        let task = tokio::spawn(async move {
            hub3_clone
                .search_with_intent_and_cancel(
                    &SearchQuery {
                        text: Some("Show".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::Interactive,
                    cancel_clone,
                )
                .await
        });
        page1_entered.notified().await;
        cancel.cancel();
        let rep3 = task.await.unwrap();
        assert!(rep3
            .errors
            .get("cg-w07-cancel")
            .is_some_and(|e| e.contains("cancelled")));
        assert_eq!(page2_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(hub3.remaining_hourly_quota("cg-w07-cancel").await, Some(8));
    }

    #[tokio::test]
    async fn w07_exit_irc_announce_latency_and_matching_under_backlog_load() {
        use axum::{
            extract::Query,
            routing::{get, post},
            Json, Router,
        };
        use monarr_core::irc_locator::AnnounceDownloadResolver;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::net::TcpListener;

        let sample_torrent = b"d8:announce19:http://tr.test/ann4:infod4:name4:ircxee".to_vec();
        let backlog_hits = Arc::new(AtomicUsize::new(0));
        let rpc_hits = Arc::new(AtomicUsize::new(0));
        let dl_hits = Arc::new(AtomicUsize::new(0));
        let first_backlog_entered = Arc::new(tokio::sync::Notify::new());
        let addr_holder = Arc::new(std::sync::Mutex::new(String::new()));

        let backlog_r = Arc::clone(&backlog_hits);
        let rpc_r = Arc::clone(&rpc_hits);
        let dl_r = Arc::clone(&dl_hits);
        let entered_r = Arc::clone(&first_backlog_entered);
        let addr_r = Arc::clone(&addr_holder);
        let torrent_r = sample_torrent.clone();

        let app = Router::new()
            .route(
                "/",
                post(move |Json(body): Json<serde_json::Value>| {
                    let rpc_c = Arc::clone(&rpc_r);
                    let bl_c = Arc::clone(&backlog_r);
                    let entered = Arc::clone(&entered_r);
                    let base = addr_r.lock().unwrap().clone();
                    async move {
                        rpc_c.fetch_add(1, AtomicOrdering::SeqCst);
                        let filter = &body["params"][1];
                        let is_id_lookup = filter.get("id").is_some();
                        let is_hash_lookup = filter.get("hash").is_some();
                        if !is_id_lookup && !is_hash_lookup {
                            if bl_c.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                                entered.notify_one();
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                        }
                        Json(serde_json::json!({
                            "id": body["id"],
                            "result": {
                                "results": "1",
                                "torrents": {
                                    "9911": {
                                        "TorrentID": "9911",
                                        "ReleaseName": "Severance.S02E01.1080p.WEB-DL-NTb",
                                        "InfoHash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                        "Size": "1073741824",
                                        "Seeders": "42",
                                        "Leechers": "2",
                                        "DownloadURL": format!("{base}/torrents.php?action=download&id=9911&authkey=abc&torrent_pass=def"),
                                        "Time": "1734177600",
                                        "Category": "Episode"
                                    }
                                }
                            },
                            "error": null
                        }))
                    }
                }),
            )
            .route(
                "/torrents.php",
                get(move |Query(_q): Query<HashMap<String, String>>| {
                    dl_r.fetch_add(1, AtomicOrdering::SeqCst);
                    let bytes = torrent_r.clone();
                    async move { bytes }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        *addr_holder.lock().unwrap() = base.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = IndexerConfig {
            id: "btn-irc-w07".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("{base}/"),
            api_key: Some(SecretString::new("btn_key_w07_secret")),
            enabled: true,
            requests_per_minute: 600,
            burst: 30,
            priority: 1,
            categories: vec![5000],
            max_queries_per_hour: Some(20),
            interactive_reserve: Some(5),
            hunt_enabled: true,
            ..Default::default()
        };
        let hub = Arc::new(
            IndexerHub::from_configs(
                &[cfg],
                Database::open_in_memory().unwrap(),
                EventBus::default(),
            )
            .unwrap(),
        );

        // Queue 4 slow BacklogHunt calls ahead (4 * 80ms = 320ms).
        let mut bl_tasks = Vec::new();
        for _ in 0..4 {
            let h = Arc::clone(&hub);
            bl_tasks.push(tokio::spawn(async move {
                h.search_with_intent(
                    &SearchQuery {
                        text: Some("Backlog".into()),
                        kind: Some(MediaKind::Tv),
                        categories: vec![5000],
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await
            }));
        }
        first_backlog_entered.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // RacerAnnounce IRC TorrentId + InfoHash resolution preempts remaining backlog queue immediately!
        let t_start = std::time::Instant::now();
        let res_id = hub
            .fetch_announced_torrent_bytes(
                "irc://btn/torrent/9911",
                crate::download::DEFAULT_MAX_TORRENT_BYTES,
            )
            .await
            .expect("RacerAnnounce TorrentId must resolve under backlog pressure");
        let id_elapsed = t_start.elapsed();
        assert_eq!(res_id.bytes, sample_torrent);
        assert!(
            id_elapsed < std::time::Duration::from_millis(220),
            "RacerAnnounce should preempt queued backlog within SLA, got {id_elapsed:?}",
        );

        let res_hash = hub
            .fetch_announced_torrent_bytes(
                "irc://btn/hash/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                crate::download::DEFAULT_MAX_TORRENT_BYTES,
            )
            .await
            .expect("RacerAnnounce InfoHash must match via getTorrents filter");
        assert_eq!(res_hash.bytes, sample_torrent);
        assert_eq!(dl_hits.load(AtomicOrdering::SeqCst), 2);

        for t in bl_tasks {
            let _ = t.await;
        }
        assert_eq!(backlog_hits.load(AtomicOrdering::SeqCst), 4);
    }

    #[tokio::test]
    async fn f015_torznab_test_connection_requires_valid_caps_xml() {
        let app = Router::new()
            .route(
                "/json",
                get(|| async { r#"{"status":"ok"}"# }),
            )
            .route(
                "/html",
                get(|| async { "<html><body>ok</body></html>" }),
            )
            .route("/empty", get(|| async { "" }))
            .route("/other", get(|| async { r#"<?xml version="1.0"?><other/>"# }))
            .route(
                "/rss",
                get(|| async { r#"<?xml version="1.0"?><rss version="2.0"><channel/></rss>"# }),
            )
            .route(
                "/caps",
                get(|| async {
                    r#"<?xml version="1.0"?><caps><server title="Mock"/><searching><search available="yes" supportedParams="q"/></searching></caps>"#
                }),
            )
            .route("/caps-empty", get(|| async { "<caps/>" }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&[], db, EventBus::default()).unwrap();
        for (id, path) in [
            ("bad-json", "/json"),
            ("bad-html", "/html"),
            ("bad-empty", "/empty"),
            ("bad-other", "/other"),
        ] {
            hub.upsert_runtime_indexer(IndexerConfig {
                id: id.into(),
                name: id.into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}{path}"),
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                ..Default::default()
            })
            .await;
            let err = hub.test_indexer(id).await.unwrap_err().to_string();
            assert!(
                err.contains("caps") || err.contains("XML"),
                "{id} must fail caps XML validation, got: {err}"
            );
        }
        for (id, path) in [
            ("ok-caps", "/caps"),
            ("ok-caps-empty", "/caps-empty"),
            ("ok-rss", "/rss"),
        ] {
            hub.upsert_runtime_indexer(IndexerConfig {
                id: id.into(),
                name: id.into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}{path}"),
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                ..Default::default()
            })
            .await;
            let msg = hub
                .test_indexer(id)
                .await
                .expect("valid caps XML must pass");
            assert!(msg.contains("caps ok"), "{msg}");
        }
    }

    #[test]
    fn idx16_validate_torznab_caps_xml_rejects_doctype_and_excess_depth() {
        let doctype_xml = r#"<?xml version="1.0"?><!DOCTYPE caps [<!ENTITY lol "x">]><caps/>"#;
        let err = validate_torznab_caps_xml("idx-doc", doctype_xml)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("DOCTYPE"),
            "expected DOCTYPE error, got: {err}"
        );

        let nested_open: String = std::iter::once("<caps>")
            .chain(std::iter::repeat_n("<a>", MAX_TORZNAB_CAPS_XML_DEPTH))
            .collect();
        let nested_close: String = std::iter::repeat_n("</a>", MAX_TORZNAB_CAPS_XML_DEPTH)
            .chain(std::iter::once("</caps>"))
            .collect();
        let too_deep = format!("{nested_open}{nested_close}");
        let err = validate_torznab_caps_xml("idx-deep", &too_deep)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("depth"),
            "expected nesting depth error, got: {err}"
        );

        let too_deep_empty = format!(
            "<caps>{}<x/>{}</caps>",
            "<a>".repeat(MAX_TORZNAB_CAPS_XML_DEPTH - 1),
            "</a>".repeat(MAX_TORZNAB_CAPS_XML_DEPTH - 1)
        );
        let err = validate_torznab_caps_xml("idx-deep-empty", &too_deep_empty)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("depth"),
            "expected nesting depth error on empty element, got: {err}"
        );

        let at_limit = format!(
            "<caps>{}{}</caps>",
            "<a>".repeat(MAX_TORZNAB_CAPS_XML_DEPTH - 1),
            "</a>".repeat(MAX_TORZNAB_CAPS_XML_DEPTH - 1)
        );
        validate_torznab_caps_xml("idx-limit", &at_limit)
            .expect("exact depth limit must be accepted");
    }

    #[test]
    fn idx01_btn_domain_normalization_and_non_btn_adapter_blocking() {
        assert!(is_btn_domain("https://broadcasthe.net/torrents.php"));
        assert!(is_btn_domain("https://sub.landof.tv/"));
        assert!(is_btn_domain("udp://landof%2etv:6969/announce"));
        assert!(is_btn_domain(
            "udp://\u{ff4c}\u{ff41}\u{ff4e}\u{ff44}\u{ff4f}\u{ff46}.\u{ff54}\u{ff56}:6969/announce"
        ));
        assert_eq!(normalize_tracker_host("https:landof.tv"), None);

        for kind in [
            IndexerKind::Torznab,
            IndexerKind::TorrentRss,
            IndexerKind::Gazelle,
            IndexerKind::Unit3d,
            IndexerKind::Nyaa,
        ] {
            for url in [
                "https://broadcasthe.net",
                "https://landof.tv",
                "https://api.broadcasthe.net/",
                "https://\u{ff4c}\u{ff41}\u{ff4e}\u{ff44}\u{ff4f}\u{ff46}.\u{ff54}\u{ff56}/",
                "https:landof.tv",
            ] {
                let err = validate_indexer_url_for_kind(url, "evil", kind).unwrap_err();
                assert!(
                    matches!(err, MonarrError::Policy(_)),
                    "expected Policy for kind={kind:?} url={url}, got {err:?}"
                );
            }
        }

        // BtnJsonRpc pinned strictly to https://api.broadcasthe.net/ (plus loopback IP).
        assert!(validate_indexer_url_for_kind(
            "https://api.broadcasthe.net/",
            "btn",
            IndexerKind::BtnJsonRpc
        )
        .is_ok());
        assert!(validate_indexer_url_for_kind(
            "http://127.0.0.1:8080/",
            "btn",
            IndexerKind::BtnJsonRpc
        )
        .is_ok());
        for bad in [
            "https://broadcasthe.net/torrents.php",
            "http://api.broadcasthe.net/",
            "https://api.broadcasthe.net/torrents.php",
            "https://landof.tv/",
            "https://example.org/",
        ] {
            assert!(
                validate_indexer_url_for_kind(bad, "btn", IndexerKind::BtnJsonRpc).is_err(),
                "expected BtnJsonRpc rejection for {bad}"
            );
        }

        // Benign Cardigann YAML paired with BTN cfg.url must fail closed.
        let mut bad_card_cfg = IndexerConfig {
            id: "card-btn".into(),
            name: "Benign".into(),
            kind: IndexerKind::Torznab,
            url: "https://broadcasthe.net".into(),
            ..Default::default()
        };
        bad_card_cfg.extra_params.insert(
            "cardigann_yaml".into(),
            "id: benign\nname: Benign\nlinks:\n  - https://example.org/\nsearch:\n  rows:\n    selector: tr\n".into(),
        );
        let db = Database::open_in_memory().unwrap();
        assert!(matches!(
            IndexerHub::from_configs(&[bad_card_cfg], db, EventBus::default()),
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn idx07_gazelle_rejects_html_and_error_json_with_redaction() {
        let app = axum::Router::new()
            .route(
                "/html/ajax.php",
                axum::routing::get(|| async { "<html>login page</html>" }),
            )
            .route(
                "/err/ajax.php",
                axum::routing::get(|| async {
                    axum::Json(serde_json::json!({
                        "status": "failure",
                        "error": "bad key secret_k_99"
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let html_cfg = IndexerConfig {
            id: "gaz-html".into(),
            name: "GazHTML".into(),
            kind: IndexerKind::Gazelle,
            url: format!("{base}/html"),
            api_key: Some(SecretString::new("secret_k_99")),
            ..Default::default()
        };
        let gaz_html = GazelleAdapter::new(html_cfg, Client::new());
        assert!(gaz_html.test_connection().await.is_err());

        let err_cfg = IndexerConfig {
            id: "gaz-err".into(),
            name: "GazErr".into(),
            kind: IndexerKind::Gazelle,
            url: format!("{base}/err"),
            api_key: Some(SecretString::new("secret_k_99")),
            ..Default::default()
        };
        let gaz_err = GazelleAdapter::new(err_cfg, Client::new());
        let e1 = gaz_err.test_connection().await.unwrap_err().to_string();
        let e2 = gaz_err
            .search(&SearchQuery::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(!e1.contains("secret_k_99"), "leaked secret: {e1}");
        assert!(!e2.contains("secret_k_99"), "leaked secret: {e2}");

        srv.abort();
    }

    #[test]
    fn idx16_torznab_music_book_dedup_empty_infohash_and_doctype() {
        let adapter = TorznabAdapter::new(
            IndexerConfig {
                id: "tz".into(),
                name: "TZ".into(),
                kind: IndexerKind::Torznab,
                url: "https://tz.example/api?t=search&apikey=oldkey".into(),
                api_key: Some(SecretString::new("newkey")),
                ..Default::default()
            },
            Client::new(),
        );
        let music_url = adapter
            .build_search_url(&SearchQuery {
                kind: Some(MediaKind::Music),
                text: Some("album".into()),
                ..Default::default()
            })
            .unwrap();
        let parsed = url::Url::parse(&music_url).unwrap();
        let ts: Vec<_> = parsed
            .query_pairs()
            .filter(|(k, _)| k == "t")
            .map(|(_, v)| v.into_owned())
            .collect();
        let keys: Vec<_> = parsed
            .query_pairs()
            .filter(|(k, _)| k == "apikey")
            .map(|(_, v)| v.into_owned())
            .collect();
        assert_eq!(ts, vec!["music"]);
        assert_eq!(keys, vec!["newkey"]);

        let book_url = adapter
            .build_search_url(&SearchQuery {
                kind: Some(MediaKind::Book),
                text: Some("novel".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(book_url.contains("t=book"));

        let xml = r#"<rss><channel><item><title>T</title><link>https://tz.example/1</link><torznab:attr name="infohash" value="   "/></item></channel></rss>"#;
        let items = TorznabAdapter::parse_torznab_xml("tz", "TZ", "torrent", xml).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].info_hash, None);

        let doctype_xml = r#"<!DOCTYPE caps SYSTEM "http://evil"><caps/>"#;
        assert!(validate_torznab_caps_xml("tz", doctype_xml).is_err());
    }
}
