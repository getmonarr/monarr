pub mod app_sync;
pub mod avistaz;
pub mod bhd;
pub mod btn_rpc;
pub mod cardigann;
pub mod categories;
pub mod download;
pub mod filelist;
pub mod flaresolverr;
pub mod hdbits;
pub mod irc_resolve;
pub mod presets;
pub mod ptp;
pub mod rss;
pub mod telemetry;
pub mod torznab;

pub type IndexerRegistry = IndexerHub;
pub use download::{
    DownloadedReleasePayload, TorrentDownloadRequest, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_DOWNLOAD_TIMEOUT, DEFAULT_MAX_TORRENT_BYTES,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::future::join_all;
use monarr_core::config::{
    ArrAppKind, ArrSourceConfig, IndexerConfig, IndexerKind, IndexersProxyConfig,
};
use monarr_core::net::{is_ip_blocked, is_restricted_hostname, IpScopePolicy};
use monarr_core::{
    candidate_extra, redact_url_secrets, EventBus, ExternalIdScheme, GrabHistoryRecord,
    IndexerCapabilities, IndexerClient, IndexerSearchIntent, MediaKind, Module, ModuleId,
    MonarrError, MonarrEvent, ReleaseCandidate, ResolvedDownloadSpec, Result, SearchQuery,
    SecretString,
};
use monarr_db::{Database, PersistentHourlyQuotaBudget};
use monarr_kernel::http::{validate_http_url_with_policy, HttpClientPool, SsrfValidatingResolver};
use monarr_kernel::{CircuitBreaker, TokenBucket};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use reqwest::redirect::Policy;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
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

/// Maximum number of cached per-proxy `reqwest::Client` instances held by `IndexerHub`.
pub(crate) const MAX_CACHED_PROXY_CLIENTS: usize = 16;

pub(crate) async fn read_bounded_text(resp: reqwest::Response, max_bytes: usize) -> Result<String> {
    let bytes = monarr_kernel::http::read_bounded_bytes(resp, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Circuit-breaker backoff applied immediately when an indexer returns a
/// permanent authentication/credential rejection (e.g. HTTP 400 malformed
/// credentials, 401/403, or identical PTP ApiUser/ApiKey) so Monarr does not
/// hammer private trackers on every RSS interval.
const PERMANENT_AUTH_BACKOFF_SECS: i64 = 6 * 3600;

/// Returns `true` when an indexer error indicates bad/misconfigured credentials
/// or permanent authorization failure rather than a transient network/5xx fault.
pub fn is_permanent_auth_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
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

pub fn validate_indexer_url(raw: &str, indexer_id: &str) -> Result<url::Url> {
    validate_http_url_with_policy(raw, IpScopePolicy::AllowPrivateButBlockMetadata).map_err(|e| {
        MonarrError::Indexer {
            indexer: indexer_id.to_string(),
            message: e.to_string(),
        }
    })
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
        let mut parsed = validate_indexer_url(&self.cfg.url, &self.cfg.id)?;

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
        } else {
            "search"
        };

        {
            let mut qp = parsed.query_pairs_mut();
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

    pub fn parse_torznab_xml(
        indexer_id: &str,
        indexer_name: &str,
        protocol: &str,
        xml: &str,
    ) -> Result<Vec<ReleaseCandidate>> {
        if let Some((code, desc)) = Self::extract_torznab_error(xml) {
            return Err(MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: format!("torznab error {code}: {desc}"),
            });
        }
        let mut reader = Reader::from_str(xml);

        let mut results = Vec::new();
        let mut in_item = false;
        let mut current_tag = String::new();
        let mut cur_title = String::new();
        let mut cur_link = String::new();
        let mut cur_link_tag = String::new();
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
                          extra: &mut BTreeMap<String, String>| {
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
                    );
                }
                Ok(XmlEvent::Text(ref e)) if in_item => {
                    let text = e
                        .decode()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).into_owned());
                    match current_tag.as_str() {
                        "title" => cur_title.push_str(&text),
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
                            "link" => cur_link_tag.push_str(&resolved),
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::CData(ref e)) if in_item => {
                    let text = String::from_utf8_lossy(e.as_ref()).into_owned();
                    match current_tag.as_str() {
                        "title" => cur_title.push_str(&text),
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
                            results.push(ReleaseCandidate {
                                id: Uuid::new_v4().to_string(),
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
                    k_name = v.to_ascii_lowercase();
                } else if k == "value" {
                    k_val = v;
                }
            }
            match k_name.as_str() {
                "seeders" => *cur_seeders = k_val.parse().ok(),
                "peers" => *cur_peers = k_val.parse().ok(),
                "size" => {
                    if let Ok(sz) = k_val.parse::<u64>() {
                        *cur_size = sz;
                    }
                }
                "infohash" => *cur_info_hash = Some(k_val.to_ascii_lowercase()),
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
                    if let Some(existing) = cur_extra.get_mut("tag") {
                        if !k_val.is_empty() {
                            existing.push(',');
                            existing.push_str(&k_val);
                        }
                    } else if !k_val.is_empty() {
                        cur_extra.insert("tag".into(), k_val);
                    }
                }
                other => {
                    cur_extra.insert(other.to_string(), k_val);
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
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("request failed ({}): {e}", redact_url_secrets(&url)),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(&url)),
            });
        }
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
            })?;
        let proto = if self.cfg.kind == IndexerKind::Newznab {
            "usenet"
        } else {
            "torrent"
        };
        Self::parse_torznab_xml(&self.cfg.id, &self.cfg.name, proto, &body)
    }

    async fn test_connection(&self) -> Result<String> {
        let mut parsed = validate_indexer_url(&self.cfg.url, &self.cfg.id)?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("t", "caps");
            if let Some(key) = &self.cfg.api_key {
                qp.append_pair("apikey", key.expose_secret());
            }
        }
        let url = parsed.to_string();
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("caps check failed ({}): {e}", redact_url_secrets(&url)),
            })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {status}"),
            });
        }
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("caps body read failed: {e}"),
            })?;
        if let Some((code, desc)) = Self::extract_torznab_error(&body) {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("torznab error {code}: {desc}"),
            });
        }
        Ok(format!("caps ok (HTTP {})", status.as_u16()))
    }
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
                .map(|s| s.to_ascii_lowercase());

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
        let base = self.cfg.url.trim_end_matches('/');
        let mut parsed = url::Url::parse(&format!("{base}/api/torrents/filter")).map_err(|e| {
            MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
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
        let resp = req.send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!(
                "request failed ({}): {e}",
                redact_url_secrets(parsed.as_str())
            ),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {}", resp.status()),
            });
        }
        let json: serde_json::Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: e.to_string(),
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
        let base = self.cfg.url.trim_end_matches('/');
        let mut parsed =
            url::Url::parse(&format!("{base}/ajax.php")).map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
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
        let resp = req.send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!(
                "request failed ({}): {e}",
                redact_url_secrets(parsed.as_str())
            ),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {}", resp.status()),
            });
        }
        let json: serde_json::Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: e.to_string(),
                })?;
        Ok(Self::parse_gazelle_json_with_categories(
            &self.cfg.id,
            &self.cfg.name,
            base,
            &self.cfg.categories,
            &json,
        ))
    }

    async fn test_connection(&self) -> Result<String> {
        let base = self.cfg.url.trim_end_matches('/');
        let url = format!("{base}/ajax.php?action=index");
        let mut req = self.http.get(&url);
        if let Some(key) = &self.cfg.api_key {
            req = req.header("Authorization", key.expose_secret());
        }
        if let Some(cookie) = &self.cfg.cookie {
            req = req.header("Cookie", cookie.expose_secret());
        }
        let resp = req.send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: e.to_string(),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {}", resp.status()),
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
    let url_low = cfg.url.to_ascii_lowercase();
    let name_low = cfg.name.to_ascii_lowercase();
    let impl_low = meta_impl.map(str::to_ascii_lowercase).unwrap_or_default();
    cfg.kind == IndexerKind::BtnJsonRpc
        || name_low.contains("broadcasthenet")
        || name_low.contains("btn")
        || impl_low.contains("broadcasthenet")
        || impl_low.contains("btn")
        || url_low.contains("broadcasthe.net")
        || url_low.contains("landof.tv")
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
    pub(crate) cfg: IndexerConfig,
    pub(crate) client: Arc<dyn IndexerClient>,
    pub(crate) btn_rpc: Option<Arc<btn_rpc::BtnJsonRpcClient>>,
    pub(crate) client_enforces_quota: bool,
    pub(crate) bucket: TokenBucket,
    pub(crate) breaker: CircuitBreaker,
    pub(crate) quota: Arc<PersistentHourlyQuotaBudget>,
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

pub fn is_sensitive_extra_param_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.contains("pass")
        || k.contains("key")
        || k.contains("token")
        || k.contains("secret")
        || k.contains("cookie")
        || k.contains("pid")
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

#[derive(Debug, Clone, Serialize)]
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
    pub(crate) proxy_router: Arc<RwLock<flaresolverr::IndexerProxyRouter>>,
    pub(crate) proxy_clients: Arc<RwLock<HashMap<String, Client>>>,
    pub(crate) cardigann: cardigann::CardigannRegistry,
    btn_client: Arc<std::sync::RwLock<Option<Arc<btn_rpc::BtnJsonRpcClient>>>>,
    btn_budget_state: Arc<tokio::sync::Mutex<BtnBudgetState>>,
    btn_static_needs_db_hydrate: Arc<AtomicBool>,
    enable_torznab_proxy: Arc<AtomicBool>,
    runtime_configs: Arc<RwLock<HashMap<String, RuntimeIndexerEntry>>>,
    pub(crate) indexers: Arc<RwLock<Vec<ManagedIndexer>>>,
    last_synced_at: Arc<RwLock<Option<DateTime<Utc>>>>,
    last_sync_sources: Arc<RwLock<Vec<ArrIndexerSourceSummary>>>,
    pub(crate) db: Database,
    events: EventBus,
}

impl IndexerHub {
    pub fn from_configs(configs: &[IndexerConfig], db: Database, events: EventBus) -> Result<Self> {
        Self::from_configs_and_arr(configs, &[], db, events)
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

    pub fn from_configs_and_arr_with_proxy(
        configs: &[IndexerConfig],
        arr_sources: &[ArrSourceConfig],
        proxy_cfg: &IndexersProxyConfig,
        enable_torznab_proxy: bool,
        db: Database,
        events: EventBus,
    ) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .redirect(Policy::none())
            .dns_resolver(Arc::new(
                SsrfValidatingResolver::allow_private_block_metadata(),
            ))
            .build()
            .map_err(|e| MonarrError::Network(format!("http client build failed: {e}")))?;
        let http_no_proxy = btn_rpc::build_no_proxy_http_client("indexer_hub")?;
        let http_pool = HttpClientPool::shared().clone();

        let static_btn_budget = configs
            .iter()
            .find(|c| is_btn_indexer_config(c, None))
            .map(|c| {
                let (cap, reserve) = btn_cap_and_reserve(c);
                Arc::new(PersistentHourlyQuotaBudget::in_memory("btn", cap, reserve))
            });
        let has_static_btn = static_btn_budget.is_some();
        let mut list = Self::build_static_managed_with_budget(
            &http,
            &http_no_proxy,
            configs,
            static_btn_budget.clone(),
        );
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
            proxy_router: Arc::new(RwLock::new(flaresolverr::IndexerProxyRouter::default())),
            proxy_clients: Arc::new(RwLock::new(HashMap::new())),
            cardigann: cardigann::CardigannRegistry::new(),
            btn_client: Arc::new(std::sync::RwLock::new(initial_btn)),
            btn_budget_state: Arc::new(tokio::sync::Mutex::new(BtnBudgetState {
                budget: static_btn_budget,
                loaded_from_db: false,
            })),
            btn_static_needs_db_hydrate: Arc::new(AtomicBool::new(has_static_btn)),
            enable_torznab_proxy: Arc::new(AtomicBool::new(enable_torznab_proxy)),
            runtime_configs: Arc::new(RwLock::new(HashMap::new())),
            indexers: Arc::new(RwLock::new(list)),
            last_synced_at: Arc::new(RwLock::new(None)),
            last_sync_sources: Arc::new(RwLock::new(Vec::new())),
            db,
            events,
        })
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
        let budget = match PersistentHourlyQuotaBudget::load_from_db(
            self.db.clone(),
            "btn",
            norm_cap,
            norm_reserve,
        )
        .await
        {
            Ok(b) => Arc::new(b),
            Err(e) => {
                warn!(error = %e, "failed loading persistent BTN hourly quota; using in-memory fallback");
                Arc::new(PersistentHourlyQuotaBudget::in_memory(
                    "btn",
                    norm_cap,
                    norm_reserve,
                ))
            }
        };
        state.budget = Some(Arc::clone(&budget));
        state.loaded_from_db = true;
        self.btn_static_needs_db_hydrate
            .store(false, AtomicOrdering::Release);
        budget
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
        let mut guard = self.indexers.write().await;
        let mut rebuilt_btn_slot = false;
        for m in guard.iter_mut() {
            if is_btn_indexer_config(&m.cfg, m.implementation.as_deref()) {
                m.quota = Arc::clone(&db_budget);
                if m.cfg.kind == IndexerKind::BtnJsonRpc && m.btn_rpc.is_some() {
                    let active_http = self.active_http_for_config(&m.cfg);
                    let c = Arc::new(btn_rpc::BtnJsonRpcClient::from_parts_with_budget(
                        &m.cfg,
                        active_http,
                        Arc::clone(&db_budget),
                    ));
                    m.btn_rpc = Some(Arc::clone(&c));
                    m.client = c as Arc<dyn IndexerClient>;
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

    fn active_http_for_config(&self, cfg: &IndexerConfig) -> Client {
        let is_btn = is_btn_indexer_config(cfg, None);
        let is_native_private = matches!(
            cfg.kind,
            IndexerKind::BtnJsonRpc
                | IndexerKind::Ptp
                | IndexerKind::Hdbits
                | IndexerKind::BeyondHd
                | IndexerKind::FileList
                | IndexerKind::Avistaz
        );
        let url_low = cfg.url.to_ascii_lowercase();
        let is_private = is_btn
            || is_native_private
            || cfg.ignore_env_proxy == Some(true)
            || url_low.contains("passthepopcorn.me")
            || url_low.contains("hdbits.org")
            || url_low.contains("beyond-hd.me")
            || url_low.contains("filelist.io")
            || url_low.contains("avistaz.to")
            || url_low.contains("cinemaz.to")
            || url_low.contains("privatehd.to")
            || url_low.contains("exoticaz.to")
            || url_low.contains("animez.to");
        let use_no_proxy = is_private && cfg.ignore_env_proxy != Some(false);
        Self::custom_proxy_client(cfg).unwrap_or_else(|| {
            if use_no_proxy {
                self.http_no_proxy.clone()
            } else {
                self.http.clone()
            }
        })
    }

    fn custom_proxy_client(cfg: &IndexerConfig) -> Option<Client> {
        cfg.proxy_url.as_deref().and_then(|purl| {
            let trimmed = purl.trim();
            if trimmed.is_empty() {
                None
            } else if let Err(reason) = validate_proxy_url(trimmed) {
                warn!(indexer = %cfg.id, error = %reason, "rejected unsafe indexer proxy_url");
                None
            } else {
                reqwest::Proxy::all(trimmed).ok().and_then(|p| {
                    Client::builder()
                        .proxy(p)
                        .redirect(Policy::none())
                        .dns_resolver(Arc::new(
                            SsrfValidatingResolver::allow_private_block_metadata(),
                        ))
                        .timeout(Duration::from_secs(20))
                        .user_agent("Monarr/0.1.0")
                        .build()
                        .ok()
                })
            }
        })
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
    ) -> ManagedIndexer {
        let url_low = cfg.url.to_ascii_lowercase();
        let is_btn = is_btn_indexer_config(&cfg, meta.implementation.as_deref());
        let is_native_private = matches!(
            cfg.kind,
            IndexerKind::BtnJsonRpc
                | IndexerKind::Ptp
                | IndexerKind::Hdbits
                | IndexerKind::BeyondHd
                | IndexerKind::FileList
                | IndexerKind::Avistaz
        );
        let is_private = is_btn
            || is_native_private
            || cfg.ignore_env_proxy == Some(true)
            || meta
                .privacy
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("private"))
            || url_low.contains("passthepopcorn.me")
            || url_low.contains("hdbits.org")
            || url_low.contains("beyond-hd.me")
            || url_low.contains("filelist.io")
            || url_low.contains("avistaz.to")
            || url_low.contains("cinemaz.to")
            || url_low.contains("privatehd.to")
            || url_low.contains("exoticaz.to")
            || url_low.contains("animez.to");
        let use_no_proxy = is_private && cfg.ignore_env_proxy != Some(false);
        let custom_proxy_http = Self::custom_proxy_client(&cfg);
        let active_http =
            custom_proxy_http
                .as_ref()
                .unwrap_or(if use_no_proxy { http_no_proxy } else { http });
        if is_btn || is_native_private {
            let active_proxies = btn_rpc::detect_active_env_proxies();
            if !active_proxies.is_empty() && use_no_proxy && custom_proxy_http.is_none() {
                warn!(
                    indexer = %cfg.id,
                    env_vars = ?active_proxies,
                    "BTN/private indexer ignoring proxy env vars via .no_proxy()"
                );
            }
        }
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
                Arc::new(PersistentHourlyQuotaBudget::in_memory(
                    "btn", max_qph, reserve,
                ))
            })
        } else {
            Arc::new(PersistentHourlyQuotaBudget::in_memory(
                &cfg.id, max_qph, reserve,
            ))
        };

        let mut btn_rpc: Option<Arc<btn_rpc::BtnJsonRpcClient>> = None;
        let mut client_enforces_quota = false;
        let client: Arc<dyn IndexerClient> = if let Some(yaml) =
            cfg.extra_params.get("cardigann_yaml")
        {
            match cardigann::parse_cardigann_yaml(yaml) {
                Ok(def) => Arc::new(cardigann::CardigannAdapter::new(
                    cfg.clone(),
                    def,
                    active_http.clone(),
                )),
                Err(e) => {
                    warn!(indexer = %cfg.id, error = %e, "invalid cardigann_yaml; falling back to TorznabAdapter");
                    Arc::new(TorznabAdapter::new(cfg.clone(), active_http.clone()))
                }
            }
        } else {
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
                    let c = Arc::new(btn_rpc::BtnJsonRpcClient::from_parts_with_budget(
                        &cfg,
                        active_http.clone(),
                        Arc::clone(&quota),
                    ));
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
                IndexerKind::Unit3d => {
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
            bucket: TokenBucket::new(cfg.requests_per_minute, cfg.burst),
            breaker: CircuitBreaker::new(3, 30, 3600),
            quota,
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
                Self::build_managed_indexer(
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
                )
            })
            .collect()
    }

    fn build_runtime_managed(
        http: &Client,
        http_no_proxy: &Client,
        entry: RuntimeIndexerEntry,
        shared_btn_budget: Option<Arc<PersistentHourlyQuotaBudget>>,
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
            | IndexerKind::Gazelle => Some("private".to_string()),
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
            _ => None,
        };
        let categories_count = cfg.categories.len();
        let impl_opt = entry.implementation.or(default_impl);
        let btn_budget_arg = if is_btn_indexer_config(&cfg, impl_opt.as_deref()) {
            shared_btn_budget
        } else {
            None
        };
        Self::build_managed_indexer(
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

    fn arr_kind_label(kind: ArrAppKind) -> &'static str {
        match kind {
            ArrAppKind::Prowlarr => "prowlarr",
            ArrAppKind::Sonarr => "sonarr",
            ArrAppKind::Radarr => "radarr",
            ArrAppKind::Lidarr => "lidarr",
            ArrAppKind::Readarr => "readarr",
            ArrAppKind::Bazarr => "bazarr",
            ArrAppKind::Chaptarr => "chaptarr",
            ArrAppKind::Kapowarr => "kapowarr",
            ArrAppKind::Whisparr => "whisparr",
            ArrAppKind::Seerr => "seerr",
            ArrAppKind::Maintainerr => "maintainerr",
            ArrAppKind::Tautulli => "tautulli",
            ArrAppKind::Tdarr => "tdarr",
            ArrAppKind::Recyclarr => "recyclarr",
        }
    }

    fn conservative_rate_limit(name: &str, implementation: Option<&str>) -> (u32, u32) {
        let name_l = name.to_ascii_lowercase();
        let impl_l = implementation.unwrap_or_default().to_ascii_lowercase();
        if name_l.contains("broadcasthenet")
            || name_l.contains("btn")
            || impl_l.contains("broadcasthenet")
            || impl_l.contains("btn")
        {
            (2, 2)
        } else {
            (10, 3)
        }
    }

    async fn fetch_arr_json(
        http: &Client,
        url: &str,
        api_key: &str,
    ) -> std::result::Result<serde_json::Value, String> {
        let resp = http
            .get(url)
            .header("X-Api-Key", api_key)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| format!("request failed ({}): {e}", redact_url_secrets(url)))?;
        if !resp.status().is_success() {
            return Err(format!(
                "HTTP {} from {}",
                resp.status(),
                redact_url_secrets(url)
            ));
        }
        resp.json::<serde_json::Value>()
            .await
            .map_err(|e| format!("invalid JSON from {}: {e}", redact_url_secrets(url)))
    }

    fn extract_prowlarr_categories(item: &serde_json::Value) -> Vec<u32> {
        let mut cats = Vec::new();
        let mut seen = HashSet::new();
        let Some(arr) = item
            .pointer("/capabilities/categories")
            .and_then(|v| v.as_array())
        else {
            return cats;
        };
        for entry in arr {
            if let Some(id) = entry
                .as_u64()
                .or_else(|| entry.get("id").and_then(|v| v.as_u64()))
            {
                let id_u32 = id as u32;
                if seen.insert(id_u32) {
                    cats.push(id_u32);
                }
            }
            if let Some(subs) = entry.get("subCategories").and_then(|v| v.as_array()) {
                for sub in subs {
                    if let Some(id) = sub
                        .as_u64()
                        .or_else(|| sub.get("id").and_then(|v| v.as_u64()))
                    {
                        let id_u32 = id as u32;
                        if seen.insert(id_u32) {
                            cats.push(id_u32);
                        }
                    }
                }
            }
        }
        cats
    }

    fn extract_prowlarr_search_params(item: &serde_json::Value) -> Vec<ExternalIdScheme> {
        let mut params = Vec::new();
        for ptr in [
            "/capabilities/searchParams",
            "/capabilities/tvSearchParams",
            "/capabilities/movieSearchParams",
        ] {
            if let Some(arr) = item.pointer(ptr).and_then(|v| v.as_array()) {
                for entry in arr {
                    if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        let scheme = match s.to_ascii_lowercase().as_str() {
                            "imdb" | "imdbid" => Some(ExternalIdScheme::Imdb),
                            "tmdb" | "tmdbid" => Some(ExternalIdScheme::Tmdb),
                            "tvdb" | "tvdbid" => Some(ExternalIdScheme::Tvdb),
                            "tvmaze" | "tvmazeid" => Some(ExternalIdScheme::TvMaze),
                            "anilist" | "anilistid" => Some(ExternalIdScheme::AniList),
                            "mal" | "malid" => Some(ExternalIdScheme::Mal),
                            "anidb" | "anidbid" => Some(ExternalIdScheme::AniDb),
                            _ => None,
                        };
                        if let Some(sc) = scheme {
                            if !params.contains(&sc) {
                                params.push(sc);
                            }
                        }
                    }
                }
            }
        }
        params
    }

    fn extract_prowlarr_flags(item: &serde_json::Value) -> Option<Vec<String>> {
        let mut out = Vec::new();
        if let Some(arr) = item
            .pointer("/capabilities/flags")
            .or_else(|| item.get("flags"))
            .and_then(|v| v.as_array())
        {
            for entry in arr {
                if let Some(s) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    out.push(s.to_string());
                } else if let Some(n) = entry.get("name").and_then(|v| v.as_str()) {
                    out.push(n.to_string());
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }

    async fn fetch_prowlarr_indexers(
        http: &Client,
        http_no_proxy: &Client,
        src: &ArrSourceConfig,
    ) -> std::result::Result<Vec<ManagedIndexer>, String> {
        let base = src.url.trim_end_matches('/');
        let api_key = src.api_key.expose_secret();
        let list_url = format!("{base}/api/v1/indexer");
        let raw = Self::fetch_arr_json(http, &list_url, api_key).await?;
        let items = raw
            .as_array()
            .ok_or_else(|| format!("expected JSON array from {}", redact_url_secrets(&list_url)))?;

        let status_url = format!("{base}/api/v1/indexerstatus");
        let stats_url = format!("{base}/api/v1/indexerstats");
        let (status_res, stats_res) = tokio::join!(
            Self::fetch_arr_json(http, &status_url, api_key),
            Self::fetch_arr_json(http, &stats_url, api_key),
        );

        let mut status_map: HashMap<u64, String> = HashMap::new();
        if let Ok(val) = status_res {
            if let Some(arr) = val.as_array() {
                for entry in arr {
                    if let Some(id) = entry.get("indexerId").and_then(|v| v.as_u64()) {
                        if let Some(disabled_till) = entry
                            .get("disabledTill")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            status_map.insert(id, disabled_till.to_string());
                        }
                    }
                }
            }
        }

        let mut stats_map: HashMap<u64, (u64, u64, u64)> = HashMap::new();
        if let Ok(val) = stats_res {
            let entries = val
                .get("indexers")
                .and_then(|v| v.as_array())
                .or_else(|| val.as_array());
            if let Some(arr) = entries {
                for entry in arr {
                    if let Some(id) = entry
                        .get("indexerId")
                        .or_else(|| entry.get("id"))
                        .and_then(|v| v.as_u64())
                    {
                        let queries = entry
                            .get("numberOfQueries")
                            .or_else(|| entry.get("queries"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let grabs = entry
                            .get("numberOfGrabs")
                            .or_else(|| entry.get("grabs"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let failed_queries = entry
                            .get("numberOfFailedQueries")
                            .or_else(|| entry.get("failedQueries"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        stats_map.insert(id, (queries, grabs, failed_queries));
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(idx_id) = item.get("id").and_then(|v| v.as_u64()) else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_string();
            let protocol = item
                .get("protocol")
                .and_then(|v| v.as_str())
                .unwrap_or("torrent")
                .to_ascii_lowercase();
            let implementation = item
                .get("implementationName")
                .or_else(|| item.get("implementation"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let privacy = item
                .get("privacy")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let enabled = item.get("enable").and_then(|v| v.as_bool()).unwrap_or(true);
            let priority = item.get("priority").and_then(|v| v.as_i64()).unwrap_or(25) as i32;
            let categories = Self::extract_prowlarr_categories(item);
            let categories_count = categories.len();
            let supported_id_schemes = Self::extract_prowlarr_search_params(item);
            let flags = Self::extract_prowlarr_flags(item);
            let (rpm, burst) = Self::conservative_rate_limit(&name, implementation.as_deref());

            let stats = match (
                stats_map.get(&idx_id),
                status_map.get(&idx_id),
                flags.as_ref(),
            ) {
                (None, None, None) => None,
                (stat_opt, disabled_opt, flags_opt) => {
                    let mut obj = serde_json::Map::new();
                    if let Some((queries, grabs, failed_queries)) = stat_opt {
                        obj.insert("queries".to_string(), serde_json::json!(queries));
                        obj.insert("grabs".to_string(), serde_json::json!(grabs));
                        obj.insert(
                            "failedQueries".to_string(),
                            serde_json::json!(failed_queries),
                        );
                    }
                    if let Some(disabled_till) = disabled_opt {
                        obj.insert("disabledTill".to_string(), serde_json::json!(disabled_till));
                    }
                    if let Some(fl) = flags_opt {
                        obj.insert("flags".to_string(), serde_json::json!(fl));
                    }
                    Some(serde_json::Value::Object(obj))
                }
            };

            let cfg = IndexerConfig {
                id: format!("{}:{}", src.id, idx_id),
                name,
                kind: if protocol == "usenet" {
                    IndexerKind::Newznab
                } else {
                    IndexerKind::Torznab
                },
                url: format!("{base}/{idx_id}/api"),
                api_key: Some(src.api_key.clone()),
                enabled,
                requests_per_minute: rpm,
                burst,
                priority,
                categories,
                hunt_enabled: true,
                ..Default::default()
            };

            out.push(Self::build_managed_indexer(
                http,
                http_no_proxy,
                cfg,
                IndexerMeta {
                    source_app: src.id.clone(),
                    protocol,
                    privacy,
                    implementation,
                    preset_id: None,
                    categories_count,
                    stats,
                    searchable: true,
                    supported_id_schemes,
                },
                None,
            ));
        }

        Ok(out)
    }

    async fn fetch_arr_app_indexers(
        http: &Client,
        http_no_proxy: &Client,
        src: &ArrSourceConfig,
    ) -> std::result::Result<Vec<ManagedIndexer>, String> {
        let base = src.url.trim_end_matches('/');
        let api_path = match src.kind {
            ArrAppKind::Sonarr | ArrAppKind::Radarr => "/api/v3/indexer",
            ArrAppKind::Lidarr | ArrAppKind::Readarr => "/api/v1/indexer",
            _ => return Ok(Vec::new()),
        };
        let list_url = format!("{base}{api_path}");
        let raw = Self::fetch_arr_json(http, &list_url, src.api_key.expose_secret()).await?;
        let items = raw
            .as_array()
            .ok_or_else(|| format!("expected JSON array from {}", redact_url_secrets(&list_url)))?;

        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(idx_id) = item.get("id").and_then(|v| v.as_u64()) else {
                continue;
            };
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_string();
            let protocol = item
                .get("protocol")
                .and_then(|v| v.as_str())
                .unwrap_or("torrent")
                .to_ascii_lowercase();
            let implementation = item
                .get("implementationName")
                .or_else(|| item.get("implementation"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let privacy = item
                .get("privacy")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let priority = item.get("priority").and_then(|v| v.as_i64()).unwrap_or(25) as i32;

            let enable_rss = item.get("enableRss").and_then(|v| v.as_bool());
            let enable_auto = item.get("enableAutomaticSearch").and_then(|v| v.as_bool());
            let enable_inter = item
                .get("enableInteractiveSearch")
                .and_then(|v| v.as_bool());
            let enabled = if enable_rss.is_some() || enable_auto.is_some() || enable_inter.is_some()
            {
                enable_rss.unwrap_or(false)
                    || enable_auto.unwrap_or(false)
                    || enable_inter.unwrap_or(false)
            } else {
                item.get("enable").and_then(|v| v.as_bool()).unwrap_or(true)
            };

            let mut base_url: Option<String> = None;
            let mut categories = Vec::new();
            if let Some(fields) = item.get("fields").and_then(|v| v.as_array()) {
                for field in fields {
                    let fname = field
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    if fname == "baseUrl" {
                        if let Some(val) = field
                            .get("value")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            base_url = Some(val.to_string());
                        }
                    } else if fname == "categories" {
                        if let Some(arr) = field.get("value").and_then(|v| v.as_array()) {
                            for c in arr {
                                if let Some(id) = c.as_u64() {
                                    categories.push(id as u32);
                                }
                            }
                        }
                    }
                }
            }
            let categories_count = categories.len();

            let cfg = IndexerConfig {
                id: format!("{}:{}", src.id, idx_id),
                name,
                kind: if protocol == "usenet" {
                    IndexerKind::Newznab
                } else {
                    IndexerKind::Torznab
                },
                url: base_url.unwrap_or_else(|| base.to_string()),
                enabled,
                requests_per_minute: 10,
                burst: 3,
                priority,
                categories,
                hunt_enabled: true,
                ..Default::default()
            };

            out.push(Self::build_managed_indexer(
                http,
                http_no_proxy,
                cfg,
                IndexerMeta {
                    source_app: src.id.clone(),
                    protocol,
                    privacy,
                    implementation,
                    preset_id: None,
                    categories_count,
                    stats: None,
                    searchable: false,
                    supported_id_schemes: Vec::new(),
                },
                None,
            ));
        }

        Ok(out)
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
                TokenBucket,
                CircuitBreaker,
                Arc<PersistentHourlyQuotaBudget>,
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
        let mut new_list = Self::build_static_managed_with_budget(
            &self.http,
            &self.http_no_proxy,
            &self.static_configs,
            static_btn_budget,
        );
        let mut sources = Vec::new();
        let mut errors = BTreeMap::new();
        let mut synced_count = 0usize;

        let arr_sources = self.arr_sources.read().await.clone();
        for src in arr_sources.iter() {
            if !src.enabled || !src.sync_indexers || src.kind == ArrAppKind::Bazarr {
                continue;
            }
            let fetched = match src.kind {
                ArrAppKind::Prowlarr => {
                    Self::fetch_prowlarr_indexers(&self.http, &self.http_no_proxy, src).await
                }
                ArrAppKind::Sonarr
                | ArrAppKind::Radarr
                | ArrAppKind::Lidarr
                | ArrAppKind::Readarr
                | ArrAppKind::Chaptarr
                | ArrAppKind::Whisparr => {
                    Self::fetch_arr_app_indexers(&self.http, &self.http_no_proxy, src).await
                }
                ArrAppKind::Bazarr
                | ArrAppKind::Kapowarr
                | ArrAppKind::Seerr
                | ArrAppKind::Maintainerr
                | ArrAppKind::Tautulli
                | ArrAppKind::Tdarr
                | ArrAppKind::Recyclarr => Ok(Vec::new()),
            };

            match fetched {
                Ok(items) => {
                    let count = items.len();
                    synced_count += count;
                    sources.push(ArrIndexerSourceSummary {
                        id: src.id.clone(),
                        name: src.name.clone(),
                        kind: Self::arr_kind_label(src.kind).to_string(),
                        reachable: true,
                        indexer_count: count,
                        error: None,
                    });
                    new_list.extend(items);
                }
                Err(err) => {
                    warn!(source = %src.id, error = %err, "arr indexer sync failed (isolated)");
                    errors.insert(src.id.clone(), err.clone());
                    sources.push(ArrIndexerSourceSummary {
                        id: src.id.clone(),
                        name: src.name.clone(),
                        kind: Self::arr_kind_label(src.kind).to_string(),
                        reachable: false,
                        indexer_count: 0,
                        error: Some(err),
                    });
                }
            }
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
            ));
        }
        Self::retain_active_indexers(&mut new_list);
        for m in &mut new_list {
            if is_btn_indexer_config(&m.cfg, m.implementation.as_deref()) && m.btn_rpc.is_none() {
                let (cap, reserve) = btn_cap_and_reserve(&m.cfg);
                m.quota = self.ensure_btn_budget(cap, reserve).await;
            }
            if let Some((old_cfg, old_bucket, old_breaker, old_quota, old_latency, old_btn)) =
                prev_state.get(&m.cfg.id)
            {
                m.breaker = old_breaker.clone();
                m.latency = old_latency.clone();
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
            }
        }
        let caps_to_persist: Vec<IndexerCapabilities> = new_list
            .iter()
            .filter(|m| m.searchable)
            .map(|m| m.capabilities.clone())
            .collect();
        let total_indexers = new_list.len();
        let synced_at = Utc::now();

        self.refresh_btn_client_slot(&new_list);
        *self.indexers.write().await = new_list;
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

        let mut guard = self.indexers.write().await;
        for m in guard.iter_mut() {
            if let Some(h) = health_map.get(&m.cfg.id) {
                telemetry::hydrate_circuit_breaker(&m.breaker, h);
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
        let mut managed =
            Self::build_runtime_managed(&self.http, &self.http_no_proxy, entry, shared_btn_budget);

        if let Ok(rows) = telemetry::list_indexer_health_telemetry(&self.db).await {
            if let Some(h) = rows.iter().find(|r| r.indexer_id == id) {
                telemetry::hydrate_circuit_breaker(&managed.breaker, h);
            }
        }

        let mut guard = self.indexers.write().await;
        if let Some(prev) = guard.iter().find(|m| m.cfg.id == id) {
            if prev.cfg.max_queries_per_hour == managed.cfg.max_queries_per_hour
                && prev.cfg.interactive_reserve == managed.cfg.interactive_reserve
                && Arc::ptr_eq(&prev.quota, &managed.quota)
                && prev.cfg.kind == IndexerKind::BtnJsonRpc
                && prev.cfg.api_key == managed.cfg.api_key
            {
                if let Some(ref btn_arc) = prev.btn_rpc {
                    managed.btn_rpc = Some(Arc::clone(btn_arc));
                    managed.client = Arc::clone(btn_arc) as Arc<dyn IndexerClient>;
                    managed.client_enforces_quota = true;
                }
            }
            managed.latency = prev.latency.clone();
        }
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
                cfg: m.cfg.clone(),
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
                    cfg: m.cfg.clone(),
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
            validate_indexer_url(&url, id)?;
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
        self.hydrate_btn_budget_from_db_if_needed().await;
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

        let guard = self.indexers.read().await;
        guard
            .iter()
            .map(|m| {
                let (mut fails, mut open_until, mut last_error) = m.breaker.snapshot();
                let health_row = health_map.get(&m.cfg.id);
                if fails == 0 {
                    if let Some(h) = health_row {
                        if open_until.is_none()
                            && h.backoff_until.is_some_and(|u| u > Utc::now())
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
        let avg_response_ms = if latency_count == 0 {
            0
        } else {
            (latency_sum / latency_count) as u32
        };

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
        let indexers = self.list_status().await;
        let arr_sources = self.last_sync_sources.read().await.clone();
        let last_synced_at = *self.last_synced_at.read().await;
        serde_json::json!({
            "indexers": indexers,
            "arr_sources": arr_sources,
            "last_synced_at": last_synced_at,
        })
    }

    pub async fn test_indexer(&self, id: &str) -> Result<String> {
        let (client, breaker, latency, searchable, url, proxy_url) = {
            let guard = self.indexers.read().await;
            let target = guard
                .iter()
                .find(|m| m.cfg.id == id)
                .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id}' not found")))?;
            (
                Arc::clone(&target.client),
                target.breaker.clone(),
                target.latency.clone(),
                target.searchable,
                target.cfg.url.clone(),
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
        validate_indexer_url(&url, id)?;
        if let Some(ref purl) = proxy_url {
            let trimmed = purl.trim();
            if !trimmed.is_empty() {
                validate_proxy_url(trimmed).map_err(|msg| MonarrError::Indexer {
                    indexer: id.to_string(),
                    message: msg,
                })?;
            }
        }
        let started = Instant::now();
        let res = client.test_connection().await;
        let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        latency.record(elapsed_ms);
        match &res {
            Ok(_) => {
                let recovered = breaker.record_success_changed();
                let _ = telemetry::record_indexer_search_telemetry(
                    &self.db,
                    id,
                    true,
                    Some(elapsed_ms),
                    None,
                    None,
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
                let msg = e.to_string();
                let backoff = if is_permanent_auth_error(&msg) {
                    Some(
                        breaker
                            .record_permanent_failure_transition(
                                msg.clone(),
                                PERMANENT_AUTH_BACKOFF_SECS,
                            )
                            .0,
                    )
                } else {
                    breaker.record_failure(msg.clone())
                };
                let _ = telemetry::record_indexer_search_telemetry(
                    &self.db,
                    id,
                    false,
                    Some(elapsed_ms),
                    Some(msg),
                    backoff,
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
    /// Enforces per-indexer `TokenBucket`, `CircuitBreaker`, capability kind/category matching,
    /// and `PersistentHourlyQuotaBudget` interactive reserve so `BacklogHunt` yields before starving interactive searches.
    pub async fn search_with_intent(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
    ) -> FanoutSearchReport {
        self.hydrate_btn_budget_from_db_if_needed().await;
        enum IndexerTaskOutcome {
            Ok(Vec<ReleaseCandidate>),
            Failed(String),
            SkippedCircuitOpen(String),
        }

        struct SearchTarget {
            id: String,
            url: String,
            proxy_url: Option<String>,
            client: Arc<dyn IndexerClient>,
            btn_rpc: Option<Arc<btn_rpc::BtnJsonRpcClient>>,
            client_enforces_quota: bool,
            bucket: TokenBucket,
            breaker: CircuitBreaker,
            quota: Arc<PersistentHourlyQuotaBudget>,
            latency: telemetry::LatencyWindow,
        }

        let mut skipped_errors = BTreeMap::new();
        let candidates: Vec<SearchTarget> = {
            let guard = self.indexers.read().await;
            let mut out = Vec::new();
            for m in guard.iter() {
                if !m.cfg.enabled || !m.searchable {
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
                out.push(SearchTarget {
                    id: m.cfg.id.clone(),
                    url: m.cfg.url.clone(),
                    proxy_url: m.cfg.proxy_url.clone(),
                    client: Arc::clone(&m.client),
                    btn_rpc: m.btn_rpc.clone(),
                    client_enforces_quota: m.client_enforces_quota,
                    bucket: m.bucket.clone(),
                    breaker: m.breaker.clone(),
                    quota: Arc::clone(&m.quota),
                    latency: m.latency.clone(),
                });
            }
            out
        };

        let mut tasks = Vec::with_capacity(candidates.len());
        for target in candidates {
            let id = target.id;
            let target_url = target.url;
            let target_proxy = target.proxy_url;
            let client = target.client;
            let btn_rpc = target.btn_rpc;
            let client_enforces_quota = target.client_enforces_quota;
            let bucket = target.bucket;
            let breaker = target.breaker;
            let quota = target.quota;
            let latency = target.latency;
            let db = self.db.clone();
            let events = self.events.clone();
            let rss_ring = self.rss_ring.clone();
            let q = query.clone();

            tasks.push(async move {
                if let Err(e) = validate_indexer_url(&target_url, &id) {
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
                if let Err(until) = breaker.check_ready() {
                    return (
                        id,
                        IndexerTaskOutcome::SkippedCircuitOpen(format!(
                            "circuit open until {}",
                            until.format("%H:%M:%S UTC")
                        )),
                    );
                }
                if let Err(wait) = bucket.try_acquire() {
                    return (
                        id,
                        IndexerTaskOutcome::Failed(format!(
                            "rate limited (retry in {}ms)",
                            wait.as_millis()
                        )),
                    );
                }
                if !client_enforces_quota {
                    if let Err(msg) = quota.try_acquire(intent).await {
                        return (id, IndexerTaskOutcome::Failed(msg));
                    }
                }

                let started = Instant::now();
                let outcome = if let Some(ref btn) = btn_rpc {
                    tokio::time::timeout(
                        Duration::from_secs(15),
                        btn.search_with_intent(&q, intent),
                    )
                    .await
                } else {
                    tokio::time::timeout(Duration::from_secs(15), client.search(&q)).await
                };
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                latency.record(elapsed_ms);

                match outcome {
                    Ok(Ok(items)) => {
                        let recovered = breaker.record_success_changed();
                        let _ = telemetry::record_indexer_search_telemetry(
                            &db,
                            &id,
                            true,
                            Some(elapsed_ms),
                            None,
                            None,
                        )
                        .await;
                        if recovered {
                            events.publish(MonarrEvent::IndexerHealthChanged {
                                indexer_id: id.clone(),
                                healthy: true,
                                reason: None,
                                at: Utc::now(),
                            });
                        }
                        if intent == IndexerSearchIntent::RssSync {
                            let (new_items, authkey_rotated) = rss_ring.record_poll(&id, &items);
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
                        let msg = e.to_string();
                        let lower = msg.to_ascii_lowercase();
                        let is_rate = lower.contains("429") || lower.contains("rate limit");
                        let (backoff, became_unhealthy) = if is_permanent_auth_error(&msg) {
                            let (until, transitioned) = breaker
                                .record_permanent_failure_transition(
                                    msg.clone(),
                                    PERMANENT_AUTH_BACKOFF_SECS,
                                );
                            (Some(until), transitioned)
                        } else if is_rate {
                            let (fails, _, _) = breaker.snapshot();
                            let secs = telemetry::compute_adaptive_backoff_secs(
                                fails.saturating_add(1),
                                false,
                                true,
                            )
                            .unwrap_or(120);
                            let (until, transitioned) =
                                breaker.record_permanent_failure_transition(msg.clone(), secs);
                            (Some(until), transitioned)
                        } else {
                            breaker.record_failure_transition(msg.clone())
                        };
                        let _ = telemetry::record_indexer_search_telemetry(
                            &db,
                            &id,
                            false,
                            Some(elapsed_ms),
                            Some(msg.clone()),
                            backoff,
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
                        let _ = telemetry::record_indexer_search_telemetry(
                            &db,
                            &id,
                            false,
                            Some(elapsed_ms),
                            Some(msg.clone()),
                            backoff,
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
        let mut seen_hashes = HashSet::new();

        for (id, outcome) in outcomes {
            queried.push(id.clone());
            match outcome {
                IndexerTaskOutcome::Ok(items) => {
                    for item in items.into_iter().take(query.limit.unwrap_or(usize::MAX)) {
                        if let Some(ref h) = item.info_hash {
                            if !seen_hashes.insert(format!("{}:{h}", item.indexer_id)) {
                                continue;
                            }
                        }
                        results.push(item);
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

    pub async fn remaining_hourly_quota(&self, indexer_id: &str) -> Option<u32> {
        self.hydrate_btn_budget_from_db_if_needed().await;
        let guard = self.indexers.read().await;
        guard
            .iter()
            .find(|m| m.cfg.id == indexer_id)
            .map(|m| m.quota.remaining())
    }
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
            7030 => push(MediaKind::Comic),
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
        let arr_count = self.arr_sources.read().await.len();
        debug!(count, arr_sources = arr_count, "indexer hub active");

        if arr_count == 0 {
            cancel.cancelled().await;
            return Ok(());
        }

        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }

        if let Err(e) = self.sync_from_arr().await {
            warn!(error = %e, "initial arr indexer sync failed");
        }

        let mut interval = tokio::time::interval(Duration::from_secs(1800));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Err(e) = self.sync_from_arr().await {
                        warn!(error = %e, "periodic arr indexer sync failed");
                    }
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
        routing::get,
        Json, Router,
    };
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
    async fn syncs_prowlarr_sonarr_and_radarr_indexers_without_leaking_keys() {
        let forbidden_search_hits = Arc::new(AtomicUsize::new(0));
        let hits_sonarr = Arc::clone(&forbidden_search_hits);
        let hits_radarr = Arc::clone(&forbidden_search_hits);

        let prowlarr_app = Router::new()
            .route(
                "/api/v1/indexer",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok())
                        != Some("prowlarr-secret-xyz")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([])));
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!([
                            {
                                "id": 1,
                                "name": "BroadcastheNet",
                                "protocol": "torrent",
                                "implementationName": "Gazelle",
                                "privacy": "private",
                                "enable": true,
                                "priority": 10,
                                "capabilities": {
                                    "categories": [
                                        { "id": 5000, "name": "TV" },
                                        { "id": 5040, "name": "TV/HD" }
                                    ]
                                }
                            },
                            {
                                "id": 2,
                                "name": "TorrentLeech",
                                "protocol": "torrent",
                                "implementationName": "Torznab",
                                "privacy": "private",
                                "enable": true,
                                "priority": 20,
                                "capabilities": {
                                    "categories": [
                                        { "id": 2000, "name": "Movies" }
                                    ]
                                }
                            }
                        ])),
                    )
                }),
            )
            .route(
                "/api/v1/indexerstatus",
                get(|| async {
                    Json(serde_json::json!([
                        { "indexerId": 2, "disabledTill": "2026-12-03T00:00:00Z" }
                    ]))
                }),
            )
            .route(
                "/api/v1/indexerstats",
                get(|| async {
                    Json(serde_json::json!({
                        "indexers": [
                            {
                                "indexerId": 1,
                                "numberOfQueries": 15,
                                "numberOfGrabs": 4,
                                "numberOfFailedQueries": 1
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/1/api",
                get(|| async {
                    r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
                      <channel><item>
                        <title>Test.Show.S01E01.1080p.WEB-DL-BTN</title>
                        <link>https://btn.test/dl/1</link>
                        <torznab:attr name="seeders" value="25" />
                      </item></channel></rss>"#
                }),
            )
            .route(
                "/2/api",
                get(|| async {
                    r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
                      <channel><item>
                        <title>Test.Movie.2024.1080p.BluRay-TL</title>
                        <link>https://tl.test/dl/2</link>
                        <torznab:attr name="seeders" value="12" />
                      </item></channel></rss>"#
                }),
            );

        let sonarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sonarr_addr = sonarr_listener.local_addr().unwrap();
        let sonarr_app = Router::new()
            .route(
                "/api/v3/indexer",
                get(move |headers: HeaderMap| async move {
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok())
                        != Some("sonarr-secret-abc")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([])));
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!([
                            {
                                "id": 10,
                                "name": "BTN (Prowlarr)",
                                "protocol": "torrent",
                                "implementationName": "Torznab",
                                "enableRss": true,
                                "enableAutomaticSearch": false,
                                "enableInteractiveSearch": false,
                                "priority": 25,
                                "fields": [
                                    {
                                        "name": "baseUrl",
                                        "value": format!("http://{sonarr_addr}/forbidden-sonarr-search")
                                    }
                                ]
                            }
                        ])),
                    )
                }),
            )
            .route(
                "/forbidden-sonarr-search",
                get(move || async move {
                    hits_sonarr.fetch_add(1, Ordering::SeqCst);
                    StatusCode::INTERNAL_SERVER_ERROR
                }),
            );

        let radarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let radarr_addr = radarr_listener.local_addr().unwrap();
        let radarr_app = Router::new()
            .route(
                "/api/v3/indexer",
                get(move |headers: HeaderMap| async move {
                    if headers.get("x-api-key").and_then(|v| v.to_str().ok())
                        != Some("radarr-secret-123")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([])));
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!([
                            {
                                "id": 20,
                                "name": "NZBgeek (Prowlarr)",
                                "protocol": "usenet",
                                "implementationName": "Newznab",
                                "enableRss": false,
                                "enableAutomaticSearch": false,
                                "enableInteractiveSearch": false,
                                "priority": 30,
                                "fields": [
                                    {
                                        "name": "baseUrl",
                                        "value": format!("http://{radarr_addr}/forbidden-radarr-search")
                                    }
                                ]
                            }
                        ])),
                    )
                }),
            )
            .route(
                "/forbidden-radarr-search",
                get(move || async move {
                    hits_radarr.fetch_add(1, Ordering::SeqCst);
                    StatusCode::INTERNAL_SERVER_ERROR
                }),
            );

        let prowlarr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let prowlarr_addr = prowlarr_listener.local_addr().unwrap();

        tokio::spawn(async move {
            let _ = axum::serve(prowlarr_listener, prowlarr_app).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(sonarr_listener, sonarr_app).await;
        });
        tokio::spawn(async move {
            let _ = axum::serve(radarr_listener, radarr_app).await;
        });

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
        let hub =
            IndexerHub::from_configs_and_arr(&[], &arr_sources, db.clone(), EventBus::default())
                .unwrap();

        let sync_report = hub.sync_from_arr().await.unwrap();
        assert_eq!(sync_report.total_indexers, 4);
        assert_eq!(sync_report.synced_count, 4);
        assert!(sync_report.errors.is_empty());
        assert_eq!(sync_report.sources.len(), 3);
        assert!(sync_report.sources.iter().all(|s| s.reachable));

        let statuses = hub.list_status().await;
        assert_eq!(statuses.len(), 4);

        let btn = statuses.iter().find(|s| s.id == "prowlarr:1").unwrap();
        assert_eq!(btn.source_app, "prowlarr");
        assert_eq!(btn.protocol, "torrent");
        assert_eq!(btn.privacy.as_deref(), Some("private"));
        assert_eq!(btn.implementation.as_deref(), Some("Gazelle"));
        assert_eq!(btn.categories_count, 2);
        assert!(btn.searchable);
        assert_eq!(
            btn.stats
                .as_ref()
                .and_then(|v| v.get("queries"))
                .and_then(|v| v.as_u64()),
            Some(15)
        );
        assert_eq!(
            btn.stats
                .as_ref()
                .and_then(|v| v.get("grabs"))
                .and_then(|v| v.as_u64()),
            Some(4)
        );
        assert_eq!(
            btn.stats
                .as_ref()
                .and_then(|v| v.get("failedQueries"))
                .and_then(|v| v.as_u64()),
            Some(1)
        );

        let tl = statuses.iter().find(|s| s.id == "prowlarr:2").unwrap();
        assert_eq!(
            tl.stats
                .as_ref()
                .and_then(|v| v.get("disabledTill"))
                .and_then(|v| v.as_str()),
            Some("2026-12-03T00:00:00Z")
        );

        let sonarr_idx = statuses.iter().find(|s| s.id == "sonarr:10").unwrap();
        assert_eq!(sonarr_idx.source_app, "sonarr");
        assert!(sonarr_idx.enabled);
        assert!(!sonarr_idx.searchable);

        let radarr_idx = statuses.iter().find(|s| s.id == "radarr:20").unwrap();
        assert_eq!(radarr_idx.source_app, "radarr");
        assert_eq!(radarr_idx.protocol, "usenet");
        assert_eq!(radarr_idx.kind, "newznab");
        assert!(!radarr_idx.enabled);
        assert!(!radarr_idx.searchable);

        // Searchable isolation: fan-out queries only Prowlarr indexers, never Sonarr/Radarr.
        let search_report = hub
            .search(&SearchQuery {
                text: Some("Test".into()),
                ..Default::default()
            })
            .await;
        assert_eq!(search_report.results.len(), 2);
        assert!(!search_report
            .queried_indexers
            .iter()
            .any(|id| id == "sonarr:10" || id == "radarr:20"));
        assert_eq!(forbidden_search_hits.load(Ordering::SeqCst), 0);

        // Verify conservative BTN rate limit (burst: 2, rpm: 2):
        // BTN was queried once above; 2nd query succeeds, 3rd is rate-limited.
        let btn_q = SearchQuery {
            text: Some("Test".into()),
            indexer_ids: vec!["prowlarr:1".into()],
            ..Default::default()
        };
        let r2 = hub.search(&btn_q).await;
        assert_eq!(r2.results.len(), 1);
        assert!(r2.errors.is_empty());

        let r3 = hub.search(&btn_q).await;
        assert!(r3.results.is_empty());
        assert!(r3
            .errors
            .get("prowlarr:1")
            .map(|e| e.contains("rate limited"))
            .unwrap_or(false));

        // Verify zero API key leaks in status_report() and persisted DB summary.
        let status_json = serde_json::to_string(&hub.status_report().await).unwrap();
        assert!(!status_json.contains("prowlarr-secret-xyz"));
        assert!(!status_json.contains("sonarr-secret-abc"));
        assert!(!status_json.contains("radarr-secret-123"));

        let persisted = db.get_kv("synced_indexers_summary").await.unwrap().unwrap();
        let persisted_str = serde_json::to_string(&persisted).unwrap();
        assert!(!persisted_str.contains("prowlarr-secret-xyz"));
        assert!(!persisted_str.contains("sonarr-secret-abc"));
        assert!(!persisted_str.contains("radarr-secret-123"));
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
        use axum::{routing::get, Json, Router};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route(
                "/api/v1/indexer",
                get(|| async {
                    Json(serde_json::json!([
                        {
                            "id": 2,
                            "name": "BroadcastheNet",
                            "protocol": "torrent",
                            "implementationName": "BroadcastheNet",
                            "privacy": "private",
                            "priority": 25,
                            "enable": true,
                            "fields": []
                        },
                        {
                            "id": 3,
                            "name": "NZBgeek",
                            "protocol": "usenet",
                            "implementationName": "Newznab",
                            "privacy": "private",
                            "priority": 25,
                            "enable": true,
                            "fields": []
                        }
                    ]))
                }),
            )
            .route(
                "/api/v1/indexerstats",
                get(|| async { Json(serde_json::json!({ "indexers": [] })) }),
            );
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

        hub.sync_from_arr().await.unwrap();
        let list = hub.list_status().await;
        let ids: Vec<&str> = list.iter().map(|i| i.id.as_str()).collect();
        assert!(
            ids.contains(&"btn-rpc"),
            "runtime btn-rpc must survive sync_from_arr: {ids:?}"
        );
        assert!(
            ids.contains(&"prowlarr:3"),
            "non-BTN synced indexer preserved: {ids:?}"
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
        let hub = IndexerHub::from_configs(&cfgs, db, events).unwrap();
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

        // Now test Prowlarr + Radarr shadow dedup + native suppression.
        let prowlarr_app = Router::new()
            .route(
                "/api/v1/indexer",
                get(|| async {
                    Json(serde_json::json!([
                        {
                            "id": 1,
                            "name": "PassThePopcorn",
                            "protocol": "torrent",
                            "implementationName": "PassThePopcorn",
                            "privacy": "private",
                            "enable": true,
                            "priority": 25
                        },
                        {
                            "id": 2,
                            "name": "CinemaZ",
                            "protocol": "torrent",
                            "implementationName": "CinemaZ",
                            "privacy": "private",
                            "enable": true,
                            "priority": 25
                        },
                        {
                            "id": 3,
                            "name": "AvistaZ",
                            "protocol": "torrent",
                            "implementationName": "AvistaZ",
                            "privacy": "private",
                            "enable": true,
                            "priority": 25
                        },
                        {
                            "id": 4,
                            "name": "TorrentLeech",
                            "protocol": "torrent",
                            "implementationName": "Torznab",
                            "privacy": "private",
                            "enable": true,
                            "priority": 25
                        }
                    ]))
                }),
            )
            .route(
                "/api/v1/indexerstats",
                get(|| async { Json(serde_json::json!({ "indexers": [] })) }),
            );
        let p_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p_addr = p_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(p_listener, prowlarr_app).await;
        });

        let radarr_app = Router::new().route(
            "/api/v3/indexer",
            get(move || async move {
                Json(serde_json::json!([
                    {
                        "id": 11,
                        "name": "PassThePopcorn (Prowlarr)",
                        "protocol": "torrent",
                        "implementationName": "Torznab",
                        "enableRss": true,
                        "priority": 25,
                        "fields": [{ "name": "baseUrl", "value": format!("http://{p_addr}/1/") }]
                    },
                    {
                        "id": 12,
                        "name": "TorrentLeech (Prowlarr)",
                        "protocol": "torrent",
                        "implementationName": "Torznab",
                        "enableRss": true,
                        "priority": 25,
                        "fields": [{ "name": "baseUrl", "value": format!("http://{p_addr}/4/") }]
                    }
                ]))
            }),
        );
        let r_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let r_addr = r_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(r_listener, radarr_app).await;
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
        ];

        let hub2 = IndexerHub::from_configs_and_arr(
            &[],
            &arr,
            Database::open_in_memory().unwrap(),
            EventBus::default(),
        )
        .unwrap();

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

        hub2.sync_from_arr().await.unwrap();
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

        // Radarr shadow entries proxying Prowlarr base URL paths are suppressed.
        assert!(
            !ids2.contains(&"radarr:11"),
            "Radarr PTP shadow must be suppressed: {ids2:?}"
        );
        assert!(
            !ids2.contains(&"radarr:12"),
            "Radarr TorrentLeech shadow must be suppressed: {ids2:?}"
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

        // SSRF checks on indexer URL and proxy_url
        assert!(validate_indexer_url("http://169.254.169.254/latest/meta-data", "s1").is_err());
        assert!(validate_indexer_url("file:///etc/passwd", "s2").is_err());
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
        let cross_bytes = hub
            .download_torrent_bytes(
                Some("red-gazelle"),
                &format!("http://{main_addr}/redir_cross"),
                DEFAULT_MAX_TORRENT_BYTES,
            )
            .await
            .unwrap();
        assert_eq!(cross_bytes, sample_torrent);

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
        let hub = IndexerHub::from_configs(&[cfg.clone()], db.clone(), events.clone()).unwrap();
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
        let saw_jsonrpc2 = Arc::new(AtomicBool::new(false));
        let saw_jsonrpc2_c = Arc::clone(&saw_jsonrpc2);

        let sample_torrent = b"d8:announce19:http://tr.test/ann4:infod4:name4:btnee".to_vec();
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
            max_queries_per_hour: Some(5),
            interactive_reserve: Some(2),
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
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(4));

            // 2. Hub BacklogHunt forwards BacklogHunt intent (consumes 2nd and 3rd slots, then yields at reserve=2).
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
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(3));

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
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(2));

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
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(1));

            // 4. RacerAnnounce via BtnTorrentIdResolver (Racer style) + torrent fetch uses 1 slot total (no double-count!).
            use monarr_core::AnnounceDownloadResolver;
            let fetched = hub
                .fetch_announced_torrent_bytes("irc://btn/torrent/9116", DEFAULT_MAX_TORRENT_BYTES)
                .await
                .unwrap();
            assert_eq!(fetched.bytes, sample_torrent);
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 5);
            assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(0));

            let statuses = hub.list_status().await;
            let qv = statuses[0].hourly_quota.as_ref().unwrap();
            assert_eq!((qv.used, qv.cap, qv.interactive_reserve), (5, 5, 2));

            // 5. Exhausted quota blocks subsequent RacerAnnounce via BtnTorrentIdResolver (uncached id).
            let exhausted_err = btn_client.resolve_btn_torrent_id("9117").await.unwrap_err();
            assert!(exhausted_err.to_string().contains("exhausted"));
            assert_eq!(rpc_calls.load(AtomicOrdering::SeqCst), 5);
        }

        // 6. Restart with same DB path preserves 5/5 exhausted BTN quota across static or runtime hub reload.
        {
            let db2 = Database::open(&db_path).unwrap();
            let hub2 = IndexerHub::from_configs(&[btn_cfg], db2, EventBus::default()).unwrap();
            assert_eq!(hub2.remaining_hourly_quota("btn-rpc").await, Some(0));
            let statuses2 = hub2.list_status().await;
            assert_eq!(statuses2[0].hourly_quota.as_ref().unwrap().used, 5);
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
}
