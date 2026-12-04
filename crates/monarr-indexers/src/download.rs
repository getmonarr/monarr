//! Unified authenticated `.torrent` / `.nzb` downloader with SSRF protection,
//! manual redirect validation, cross-origin auth stripping, 8 MiB streaming cap,
//! `.no_proxy()` private-tracker isolation, and BTN repeat-snatch enforcement.

use crate::flaresolverr::{is_cloudflare_challenge, is_flaresolverr_forbidden};
use crate::telemetry::{
    is_btn_torrent_already_snatched, record_indexer_download_telemetry, LatencyWindow,
};
use crate::{is_permanent_auth_error, validate_proxy_url, IndexerHub, ManagedIndexer, PERMANENT_AUTH_BACKOFF_SECS};
use monarr_core::config::IndexerKind;
use monarr_core::{redact_url_secrets, IndexerSearchIntent, MonarrError, Result, SecretString};
use monarr_kernel::http::validate_http_url;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::redirect::Policy;
use reqwest::Client;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use url::Url;

pub const DEFAULT_MAX_TORRENT_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_CONCURRENT_DOWNLOADS: usize = 4;
pub const MAX_REDIRECT_HOPS: usize = 3;

#[derive(Debug, Clone)]
pub struct TorrentDownloadRequest<'a> {
    pub indexer_id: Option<&'a str>,
    pub url: &'a str,
    pub max_bytes: usize,
    pub intent: IndexerSearchIntent,
    pub extra_headers: &'a [(String, SecretString)],
    pub timeout_override: Option<Duration>,
}

impl<'a> TorrentDownloadRequest<'a> {
    pub fn simple(indexer_id: Option<&'a str>, url: &'a str) -> Self {
        Self {
            indexer_id,
            url,
            max_bytes: DEFAULT_MAX_TORRENT_BYTES,
            intent: IndexerSearchIntent::Interactive,
            extra_headers: &[],
            timeout_override: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadedReleasePayload {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
    pub filename: Option<String>,
    pub resolved_indexer_id: Option<String>,
}

#[derive(Clone)]
pub(crate) struct DownloadClientPool {
    pub standard: Client,
    pub no_proxy: Client,
}

impl DownloadClientPool {
    pub fn new() -> Result<Self> {
        let standard = Client::builder()
            .user_agent("Monarr/0.1.0")
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .timeout(DEFAULT_DOWNLOAD_TIMEOUT)
            .redirect(Policy::none())
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| MonarrError::Network(format!("build download http client: {e}")))?;

        let no_proxy = Client::builder()
            .user_agent("Monarr/0.1.0")
            .no_proxy()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .timeout(DEFAULT_DOWNLOAD_TIMEOUT)
            .redirect(Policy::none())
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| MonarrError::Network(format!("build download no_proxy client: {e}")))?;

        Ok(Self { standard, no_proxy })
    }
}

pub fn is_magnet_uri(raw: &str) -> bool {
    raw.trim()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
}

fn origin_key(url: &Url) -> (String, String, u16) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default().unwrap_or(0),
    )
}

fn is_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64;
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_cgnat
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_restricted_ip(IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local
        }
    }
}

/// Validate URL scheme, literal IP/host restrictions, and pre-connect DNS resolution.
async fn validate_ssrf_target(
    raw_url: &str,
    configured_origins: &[(String, u16)],
) -> Result<(Url, bool)> {
    let parsed_pre = Url::parse(raw_url.trim()).map_err(|e| {
        MonarrError::Policy(format!(
            "invalid download url '{}': {e}",
            redact_url_secrets(raw_url)
        ))
    })?;
    let host_pre = parsed_pre
        .host_str()
        .unwrap_or_default()
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    let port_pre = parsed_pre.port_or_known_default().unwrap_or(0);
    let allow_private = configured_origins
        .iter()
        .any(|(h, p)| h == &host_pre && (*p == 0 || *p == port_pre));

    let parsed = validate_http_url(raw_url, allow_private)?;
    if !allow_private {
        let host = parsed
            .host_str()
            .unwrap_or_default()
            .trim_matches(['[', ']'])
            .to_string();
        let port = parsed.port_or_known_default().unwrap_or(80);
        if let Ok(ip) = host.parse::<IpAddr>() {
            if is_restricted_ip(ip) {
                return Err(MonarrError::Policy(format!(
                    "refusing non-public download target IP '{ip}'"
                )));
            }
        } else if let Ok(addrs) = tokio::net::lookup_host((host.as_str(), port)).await {
            for addr in addrs {
                if is_restricted_ip(addr.ip()) {
                    return Err(MonarrError::Policy(format!(
                        "refusing download host '{}' resolving to non-public IP '{}'",
                        host,
                        addr.ip()
                    )));
                }
            }
        }
    }

    Ok((parsed, allow_private))
}

fn is_btn_target(resolved_is_btn: bool, url: &Url) -> bool {
    if resolved_is_btn {
        return true;
    }
    url.host_str().is_some_and(|h| {
        let low = h.to_ascii_lowercase();
        low == "broadcasthe.net"
            || low.ends_with(".broadcasthe.net")
            || low == "landof.tv"
            || low.ends_with(".landof.tv")
    })
}

fn extract_btn_torrent_id(url: &Url) -> Option<u64> {
    url.query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("id"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        .filter(|&id| id > 0)
}

fn parse_content_disposition_filename(header_val: Option<&str>) -> Option<String> {
    let raw = header_val?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed
            .strip_prefix("filename=")
            .or_else(|| trimmed.strip_prefix("FILENAME="))
        {
            let cleaned = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn looks_like_html_or_challenge(bytes: &[u8], content_type: Option<&str>) -> bool {
    if let Some(ct) = content_type {
        let ct_l = ct.to_ascii_lowercase();
        if ct_l.contains("text/html") || ct_l.contains("application/xhtml") {
            return true;
        }
    }
    let sample_len = bytes.len().min(2048);
    let sample = String::from_utf8_lossy(&bytes[..sample_len]);
    let trimmed = sample.trim_start().to_ascii_lowercase();
    trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html")
        || trimmed.starts_with("<head")
        || trimmed.starts_with("<script")
        || trimmed.contains("just a moment...")
        || trimmed.contains("cf_chl_opt")
        || trimmed.contains("attention required! | cloudflare")
}

/// Sanity-check that fetched bytes are either valid `.nzb` XML or a bencoded `.torrent` dictionary (`d...e`).
pub fn validate_torrent_or_nzb_payload(
    bytes: &[u8],
    content_type: Option<&str>,
    url: &str,
) -> std::result::Result<(), String> {
    if bytes.is_empty() {
        return Err("downloaded payload is empty".to_string());
    }
    if looks_like_html_or_challenge(bytes, content_type) {
        return Err("tracker returned HTML/Cloudflare interstitial instead of torrent payload".to_string());
    }

    let is_nzb_ct = content_type.is_some_and(|ct| {
        let l = ct.to_ascii_lowercase();
        l.contains("nzb") || l.contains("application/xml") || l.contains("text/xml")
    });
    let is_nzb_url = url
        .split('?')
        .next()
        .is_some_and(|p| p.to_ascii_lowercase().ends_with(".nzb"));
    let prefix = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
    let prefix_trim = prefix.trim_start();
    if is_nzb_ct || is_nzb_url || prefix_trim.starts_with("<?xml") || prefix_trim.starts_with("<nzb") {
        let sample = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
        if sample.contains("<nzb") {
            return Ok(());
        }
        return Err("XML response is not a valid NZB document".to_string());
    }

    // Strict bencode dictionary root sanity check (`d<len>:<key>...e`).
    if bytes.first() != Some(&b'd')
        || !bytes.get(1).is_some_and(u8::is_ascii_digit)
        || bytes.last() != Some(&b'e')
    {
        return Err(
            "downloaded payload is not a valid bencoded .torrent dictionary".to_string(),
        );
    }

    Ok(())
}

async fn read_body_capped(
    mut resp: reqwest::Response,
    cap: usize,
    url_for_err: &str,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > cap as u64 {
            return Err(MonarrError::Policy(format!(
                "download payload Content-Length ({len} bytes) exceeds {} byte cap for {}",
                cap,
                redact_url_secrets(url_for_err)
            )));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(cap))
        .unwrap_or(16 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        MonarrError::Network(format!(
            "streaming download failed ({}): {e}",
            redact_url_secrets(url_for_err)
        ))
    })? {
        if buf.len().saturating_add(chunk.len()) > cap {
            return Err(MonarrError::Policy(format!(
                "download payload exceeded {} byte streaming cap for {}",
                cap,
                redact_url_secrets(url_for_err)
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn is_sensitive_auth_header(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "authorization" | "cookie" | "apiuser" | "apikey" | "x-api-key"
    )
}

pub(crate) fn managed_requires_no_proxy(m: &ManagedIndexer) -> bool {
    let url_low = m.cfg.url.to_ascii_lowercase();
    let is_strict = matches!(
        m.cfg.kind,
        IndexerKind::BtnJsonRpc
            | IndexerKind::Ptp
            | IndexerKind::Hdbits
            | IndexerKind::BeyondHd
            | IndexerKind::FileList
            | IndexerKind::Avistaz
    ) || url_low.contains("broadcasthe.net")
        || url_low.contains("landof.tv")
        || url_low.contains("passthepopcorn.me")
        || url_low.contains("hdbits.org")
        || url_low.contains("beyond-hd.me")
        || url_low.contains("filelist.io")
        || url_low.contains("avistaz.to")
        || url_low.contains("cinemaz.to")
        || url_low.contains("privatehd.to")
        || url_low.contains("exoticaz.to")
        || url_low.contains("animez.to");
    (is_strict || m.cfg.ignore_env_proxy == Some(true) || m.privacy.as_deref() == Some("private"))
        && m.cfg.ignore_env_proxy != Some(false)
}

pub(crate) fn extract_domain(raw_url: &str) -> Option<String> {
    let parsed = Url::parse(raw_url.trim()).ok()?;
    let host = parsed.host_str()?.trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

fn tracker_aliases_for_managed(m: &ManagedIndexer) -> Vec<&'static str> {
    match m.cfg.kind {
        IndexerKind::BtnJsonRpc => vec!["btn", "broadcasthenet"],
        IndexerKind::Ptp => vec!["ptp", "passthepopcorn"],
        IndexerKind::Hdbits => vec!["hdb", "hdbits"],
        IndexerKind::BeyondHd => vec!["bhd", "beyondhd", "beyond-hd"],
        IndexerKind::FileList => vec!["fl", "filelist"],
        IndexerKind::Avistaz => vec!["avistaz", "cinemaz", "privatehd", "exoticaz", "animez"],
        _ => Vec::new(),
    }
}

impl IndexerHub {
    /// Return a map of `indexer_id -> domain` across all currently registered indexers.
    pub async fn indexer_domains(&self) -> HashMap<String, String> {
        let guard = self.indexers.read().await;
        let mut out = HashMap::new();
        for m in guard.iter() {
            if let Some(dom) = extract_domain(&m.cfg.url) {
                out.insert(m.cfg.id.clone(), dom);
            }
        }
        out
    }

    /// Resolve an `indexer_id` whose configured base URL domain matches `url`.
    pub async fn resolve_indexer_for_url(&self, url: &str) -> Option<String> {
        let target_host = extract_domain(url)?;
        let guard = self.indexers.read().await;
        // Prefer exact host match, then subdomain suffix match.
        for m in guard.iter() {
            if let Some(dom) = extract_domain(&m.cfg.url) {
                if dom == target_host {
                    return Some(m.cfg.id.clone());
                }
            }
        }
        for m in guard.iter() {
            if let Some(dom) = extract_domain(&m.cfg.url) {
                if target_host.ends_with(&format!(".{dom}"))
                    || dom.ends_with(&format!(".{target_host}"))
                {
                    return Some(m.cfg.id.clone());
                }
            }
        }
        None
    }

    /// Unified authenticated `.torrent` / `.nzb` byte fetcher with default 8 MiB max cap.
    pub async fn download_torrent_bytes(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let res = self
            .download_release_payload(TorrentDownloadRequest {
                indexer_id,
                url: download_url,
                max_bytes,
                intent: IndexerSearchIntent::Interactive,
                extra_headers: &[],
                timeout_override: None,
            })
            .await?;
        Ok(res.bytes)
    }

    /// Execute the full guarded `.torrent` / `.nzb` download pipeline.
    pub async fn download_release_payload(
        &self,
        req: TorrentDownloadRequest<'_>,
    ) -> Result<DownloadedReleasePayload> {
        if req.max_bytes == 0 {
            return Err(MonarrError::Policy("max_bytes must be > 0".into()));
        }
        if is_magnet_uri(req.url) {
            return Err(MonarrError::Indexer {
                indexer: req.indexer_id.unwrap_or("unknown").to_string(),
                message:
                    "magnet URI does not return HTTP .torrent bytes; pass magnet URI directly to transfer backend"
                        .to_string(),
            });
        }
        let cap = req.max_bytes.min(DEFAULT_MAX_TORRENT_BYTES);
        let timeout = req.timeout_override.unwrap_or(DEFAULT_DOWNLOAD_TIMEOUT);

        // Snapshot configured origins (for safe local Torznab/Prowlarr allowance) & resolve indexer.
        struct ResolvedMeta {
            id: String,
            cfg: monarr_core::config::IndexerConfig,
            auth_headers: Vec<(String, SecretString)>,
            no_proxy: bool,
            is_btn: bool,
            bucket: monarr_kernel::TokenBucket,
            breaker: monarr_kernel::CircuitBreaker,
            quota: crate::HourlyQuotaBudget,
            latency: LatencyWindow,
        }

        let (configured_origins, resolved): (Vec<(String, u16)>, Option<ResolvedMeta>) = {
            let target_host = extract_domain(req.url);
            let guard = self.indexers.read().await;
            let mut origins = Vec::new();
            for m in guard.iter() {
                if let Ok(u) = Url::parse(m.cfg.url.trim()) {
                    if let Some(h) = u.host_str() {
                        origins.push((
                            h.trim_matches(['[', ']']).to_ascii_lowercase(),
                            u.port_or_known_default().unwrap_or(0),
                        ));
                    }
                }
            }
            let arr_sources = self.arr_sources.read().await.clone();
            for src in arr_sources.iter() {
                if let Ok(u) = Url::parse(src.url.trim()) {
                    if let Some(h) = u.host_str() {
                        origins.push((
                            h.trim_matches(['[', ']']).to_ascii_lowercase(),
                            u.port_or_known_default().unwrap_or(0),
                        ));
                    }
                }
            }

            let find_by_hint = |hint: &str| -> Option<&ManagedIndexer> {
                let hint_l = hint.trim().to_ascii_lowercase();
                if hint_l.is_empty() {
                    return None;
                }
                guard
                    .iter()
                    .find(|m| m.cfg.id.eq_ignore_ascii_case(&hint_l))
                    .or_else(|| {
                        guard.iter().find(|m| {
                            m.cfg.name.eq_ignore_ascii_case(&hint_l)
                                || tracker_aliases_for_managed(m).contains(&hint_l.as_str())
                        })
                    })
            };

            let matched = req
                .indexer_id
                .and_then(find_by_hint)
                .or_else(|| {
                    target_host.as_ref().and_then(|th| {
                        guard.iter().find(|m| {
                            extract_domain(&m.cfg.url).is_some_and(|dom| {
                                dom == *th
                                    || th.ends_with(&format!(".{dom}"))
                                    || dom.ends_with(&format!(".{th}"))
                            })
                        })
                    })
                });

            let meta = matched.map(|m| ResolvedMeta {
                id: m.cfg.id.clone(),
                cfg: m.cfg.clone(),
                auth_headers: m.client.download_auth_headers(),
                no_proxy: managed_requires_no_proxy(m),
                is_btn: m.cfg.kind == IndexerKind::BtnJsonRpc
                    || m.cfg.url.to_ascii_lowercase().contains("broadcasthe.net"),
                bucket: m.bucket.clone(),
                breaker: m.breaker.clone(),
                quota: m.quota.clone(),
                latency: m.latency.clone(),
            });
            (origins, meta)
        };

        // 1. Validate initial URL against SSRF & DNS rebinding before touching network.
        let (initial_url, initial_allow_private) =
            validate_ssrf_target(req.url, &configured_origins).await?;

        // 2. Central BTN repeat-snatch enforcement (`rules.php 1.11`).
        let resolved_is_btn = resolved.as_ref().is_some_and(|m| m.is_btn);
        if is_btn_target(resolved_is_btn, &initial_url) {
            if let Some(tid) = extract_btn_torrent_id(&initial_url) {
                if is_btn_torrent_already_snatched(&self.db, tid).await? {
                    return Err(MonarrError::Policy(format!(
                        "BTN repeat-snatch blocked (rules.php 1.11) for torrent_id {tid}"
                    )));
                }
            }
        }

        // 3. Concurrency semaphore + breaker + rate bucket + hourly quota.
        let _permit = self
            .download_semaphore
            .acquire()
            .await
            .map_err(|_| MonarrError::Internal("download semaphore closed".into()))?;

        if let Some(ref m) = resolved {
            if let Err(until) = m.breaker.check_ready() {
                return Err(MonarrError::Indexer {
                    indexer: m.id.clone(),
                    message: format!(
                        "circuit breaker open until {}",
                        until.format("%H:%M:%S UTC")
                    ),
                });
            }
            if let Err(_msg) = m.quota.try_acquire(req.intent) {
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 60_000,
                });
            }
            tokio::time::timeout(timeout, m.bucket.acquire())
                .await
                .map_err(|_| MonarrError::RateLimited {
                    retry_after_ms: 5_000,
                })?;
        }

        // Select HTTP client (no_proxy for private trackers & local targets, optional custom proxy).
        let custom_proxy_client = if let Some(ref m) = resolved {
            let proxy_router = self.proxy_router.read().await;
            let effective_proxy = proxy_router.resolve_proxy_for_indexer(&m.cfg, &[]);
            if let Some(purl) = effective_proxy {
                validate_proxy_url(purl).map_err(|msg| MonarrError::Indexer {
                    indexer: m.id.clone(),
                    message: msg,
                })?;
                let proxy = reqwest::Proxy::all(purl).map_err(|e| MonarrError::Indexer {
                    indexer: m.id.clone(),
                    message: format!("invalid proxy '{purl}': {e}"),
                })?;
                Some(
                    Client::builder()
                        .user_agent("Monarr/0.1.0")
                        .proxy(proxy)
                        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
                        .timeout(timeout)
                        .redirect(Policy::none())
                        .build()
                        .map_err(|e| MonarrError::Network(format!("proxy client build: {e}")))?,
                )
            } else {
                None
            }
        } else {
            None
        };

        let use_no_proxy = initial_allow_private || resolved.as_ref().is_some_and(|m| m.no_proxy);
        let client = custom_proxy_client.as_ref().unwrap_or(if use_no_proxy {
            &self.download_clients.no_proxy
        } else {
            &self.download_clients.standard
        });

        let started = Instant::now();
        let flaresolverr_guard = self.flaresolverr.read().await.clone();
        let mut cf_override: Option<(SecretString, String)> = if let (Some(ref m), Some(ref fs)) =
            (&resolved, &flaresolverr_guard)
        {
            if m.cfg.flaresolverr_enabled
                && !is_flaresolverr_forbidden(m.cfg.kind, &m.cfg.url, &m.cfg.name)
            {
                fs.cached_clearance_for_url(initial_url.as_str())
                    .map(|c| (c.cookie_header, c.user_agent))
            } else {
                None
            }
        } else {
            None
        };

        let mut solved_cf_once = false;

        let fetch_result: Result<DownloadedReleasePayload> = 'attempt: loop {
            let mut current_url = initial_url.clone();
            let initial_origin = origin_key(&initial_url);

            for hop in 0..=MAX_REDIRECT_HOPS {
                let same_origin = origin_key(&current_url) == initial_origin;
                let mut builder = client.get(current_url.as_str()).timeout(timeout);

                if same_origin {
                    if let Some(ref m) = resolved {
                        for (k, v) in &m.auth_headers {
                            builder = builder.header(k.as_str(), v.expose_secret());
                        }
                    }
                    for (k, v) in req.extra_headers {
                        builder = builder.header(k.as_str(), v.expose_secret());
                    }
                    if let Some((ref cf_cookie, ref cf_ua)) = cf_override {
                        builder = builder
                            .header("Cookie", cf_cookie.expose_secret())
                            .header("User-Agent", cf_ua.as_str());
                    }
                } else {
                    // Explicit defense-in-depth: never forward extra non-sensitive headers with auth.
                    for (k, v) in req.extra_headers {
                        if !is_sensitive_auth_header(k) {
                            builder = builder.header(k.as_str(), v.expose_secret());
                        }
                    }
                }

                let resp = match builder.send().await {
                    Ok(r) => r,
                    Err(e) => {
                        break 'attempt Err(MonarrError::Network(format!(
                            "download request failed ({}): {e}",
                            redact_url_secrets(current_url.as_str())
                        )));
                    }
                };

                let status = resp.status();
                if status.is_redirection() {
                    if hop >= MAX_REDIRECT_HOPS {
                        break 'attempt Err(MonarrError::Indexer {
                            indexer: resolved
                                .as_ref()
                                .map(|m| m.id.clone())
                                .unwrap_or_else(|| "download".into()),
                            message: format!(
                                "too many redirects (> {MAX_REDIRECT_HOPS}) fetching {}",
                                redact_url_secrets(current_url.as_str())
                            ),
                        });
                    }
                    let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok())
                    else {
                        break 'attempt Err(MonarrError::Indexer {
                            indexer: "download".into(),
                            message: format!("HTTP {status} redirect missing Location header"),
                        });
                    };
                    let next_url = match current_url.join(loc.trim()) {
                        Ok(u) => u,
                        Err(e) => {
                            break 'attempt Err(MonarrError::Policy(format!(
                                "invalid redirect location: {e}"
                            )));
                        }
                    };
                    if let Err(e) = validate_ssrf_target(next_url.as_str(), &configured_origins).await
                    {
                        break 'attempt Err(e);
                    }
                    current_url = next_url;
                    continue;
                }

                let content_type = resp
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.trim().to_string());
                let filename = parse_content_disposition_filename(
                    resp.headers()
                        .get(CONTENT_DISPOSITION)
                        .and_then(|v| v.to_str().ok()),
                );
                let headers_clone = resp.headers().clone();

                if !status.is_success() {
                    let snippet_bytes = read_body_capped(resp, 32 * 1024, current_url.as_str())
                        .await
                        .unwrap_or_default();
                    let snippet = String::from_utf8_lossy(&snippet_bytes);

                    if !solved_cf_once
                        && is_cloudflare_challenge(status.as_u16(), &headers_clone, &snippet)
                    {
                        if let (Some(ref m), Some(ref fs)) = (&resolved, &flaresolverr_guard) {
                            if m.cfg.flaresolverr_enabled
                                && !is_flaresolverr_forbidden(
                                    m.cfg.kind,
                                    &m.cfg.url,
                                    &m.cfg.name,
                                )
                                && fs.is_configured()
                            {
                                fs.invalidate_for_url(initial_url.as_str());
                                let sol = fs
                                    .solve_get(&m.cfg, initial_url.as_str(), m.cfg.proxy_url.as_deref())
                                    .await?;
                                cf_override = Some((sol.cookie_header, sol.user_agent));
                                solved_cf_once = true;
                                continue 'attempt;
                            }
                        }
                    }

                    break 'attempt Err(MonarrError::Indexer {
                        indexer: resolved
                            .as_ref()
                            .map(|m| m.id.clone())
                            .unwrap_or_else(|| "download".into()),
                        message: format!(
                            "download failed with HTTP {} ({})",
                            status,
                            redact_url_secrets(current_url.as_str())
                        ),
                    });
                }

                // Enforce Content-Length upfront before streaming.
                if let Some(cl) = resp
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<usize>().ok())
                {
                    if cl > cap {
                        break 'attempt Err(MonarrError::Policy(format!(
                            "download Content-Length ({cl} bytes) exceeds {} byte cap",
                            cap
                        )));
                    }
                }

                let bytes = match read_body_capped(resp, cap, current_url.as_str()).await {
                    Ok(b) => b,
                    Err(e) => break 'attempt Err(e),
                };

                if let Err(reason) =
                    validate_torrent_or_nzb_payload(&bytes, content_type.as_deref(), current_url.as_str())
                {
                    break 'attempt Err(MonarrError::Indexer {
                        indexer: resolved
                            .as_ref()
                            .map(|m| m.id.clone())
                            .unwrap_or_else(|| "download".into()),
                        message: format!(
                            "{reason} ({})",
                            redact_url_secrets(current_url.as_str())
                        ),
                    });
                }

                break 'attempt Ok(DownloadedReleasePayload {
                    bytes,
                    content_type,
                    filename,
                    resolved_indexer_id: resolved.as_ref().map(|m| m.id.clone()),
                });
            }

            break 'attempt Err(MonarrError::Indexer {
                indexer: "download".into(),
                message: "redirect loop terminated unexpectedly".into(),
            });
        };

        let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        if let Some(ref m) = resolved {
            m.latency.record(elapsed_ms);
            match &fetch_result {
                Ok(_) => {
                    m.breaker.record_success();
                    let _ =
                        record_indexer_download_telemetry(&self.db, &m.id, true, elapsed_ms, None)
                            .await;
                }
                Err(e) => {
                    let msg = e.to_string();
                    if is_permanent_auth_error(&msg) {
                        let _ = m.breaker.record_permanent_failure_transition(
                            msg.clone(),
                            PERMANENT_AUTH_BACKOFF_SECS,
                        );
                    }
                    let _ = record_indexer_download_telemetry(
                        &self.db,
                        &m.id,
                        false,
                        elapsed_ms,
                        Some(&msg),
                    )
                    .await;
                }
            }
        }

        fetch_result
    }
}
