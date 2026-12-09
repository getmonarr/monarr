//! Unified authenticated `.torrent` / `.nzb` downloader with SSRF protection,
//! manual redirect validation, cross-origin auth stripping, 8 MiB streaming cap,
//! `.no_proxy()` private-tracker isolation, and BTN repeat-snatch enforcement.

use crate::btn_rpc::assert_safe_btn_download_url;
use crate::flaresolverr::{is_cloudflare_challenge, is_flaresolverr_forbidden};
use crate::telemetry::{
    is_btn_torrent_already_snatched, record_indexer_download_telemetry, LatencyWindow,
};
use crate::{
    is_permanent_auth_error, validate_proxy_url, IndexerHub, ManagedIndexer,
    MAX_CACHED_PROXY_CLIENTS, PERMANENT_AUTH_BACKOFF_SECS,
};
use monarr_core::config::IndexerKind;
use monarr_core::{
    is_immutable_btn_tracker_domain, redact_url_secrets, IndexerSearchIntent, MonarrError, Result,
    SecretString,
};
use monarr_kernel::http::{
    read_bounded_bytes, validate_http_url_with_policy, IpScopePolicy, SsrfValidatingResolver,
};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::redirect::Policy;
use reqwest::Client;
use std::collections::HashMap;
use std::sync::Arc;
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

/// Validate URL scheme and literal IP/host restrictions against `configured_origins`.
/// DNS resolution validation occurs fail-closed at connect time via `HttpClientPool`'s
/// `SsrfValidatingResolver`.
fn validate_ssrf_target(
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
    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let parsed = validate_http_url_with_policy(raw_url, policy)?;
    Ok((parsed, allow_private))
}

fn is_btn_target(resolved_is_btn: bool, url: &Url) -> bool {
    if resolved_is_btn {
        return true;
    }
    url.host_str().is_some_and(is_immutable_btn_tracker_domain)
}

async fn enforce_btn_hop_guards(
    db: &monarr_db::Database,
    resolved_is_btn: bool,
    url: &Url,
) -> Result<()> {
    if !is_btn_target(resolved_is_btn, url) {
        return Ok(());
    }
    // Always enforce canonical URL check (handles BTN hosts + /torrents.php query rules).
    assert_safe_btn_download_url(url.as_str())?;
    // When the resolved indexer itself is BTN (even on custom/loopback URLs), require exact
    // `/torrents.php` with `action=download` and no conflicting `action` values before GET.
    let has_valid_path = url.path() == "/torrents.php";
    let mut saw_download = false;
    let mut conflicting_action = false;
    for (k, v) in url.query_pairs() {
        if k.eq_ignore_ascii_case("action") {
            if v.eq_ignore_ascii_case("download") {
                saw_download = true;
            } else {
                conflicting_action = true;
            }
        }
    }
    if !has_valid_path || !saw_download || conflicting_action {
        return Err(MonarrError::Policy(
            "BTN anti-scraping guard: refusing non-download BTN HTML URL".into(),
        ));
    }
    if let Some(tid) = extract_btn_torrent_id(url) {
        if is_btn_torrent_already_snatched(db, tid).await? {
            return Err(MonarrError::Policy(format!(
                "BTN repeat-snatch blocked (rules.php 1.11) for torrent_id {tid}"
            )));
        }
    }
    Ok(())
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
        return Err(
            "tracker returned HTML/Cloudflare interstitial instead of torrent payload".to_string(),
        );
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
    if is_nzb_ct
        || is_nzb_url
        || prefix_trim.starts_with("<?xml")
        || prefix_trim.starts_with("<nzb")
    {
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
        return Err("downloaded payload is not a valid bencoded .torrent dictionary".to_string());
    }

    Ok(())
}

async fn read_body_capped(
    resp: reqwest::Response,
    cap: usize,
    _url_for_err: &str,
) -> Result<Vec<u8>> {
    read_bounded_bytes(resp, cap).await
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
    let host = parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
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
        self.hydrate_btn_budget_from_db_if_needed().await;

        // Snapshot configured origins (for safe local Torznab/Prowlarr allowance) & resolve indexer.
        struct ResolvedMeta {
            id: String,
            cfg: monarr_core::config::IndexerConfig,
            auth_headers: Vec<(String, SecretString)>,
            is_btn: bool,
            bucket: monarr_kernel::TokenBucket,
            breaker: monarr_kernel::CircuitBreaker,
            quota: Arc<monarr_db::PersistentHourlyQuotaBudget>,
            client_enforces_quota: bool,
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

            let matched = req.indexer_id.and_then(find_by_hint).or_else(|| {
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
                is_btn: m.cfg.kind == IndexerKind::BtnJsonRpc
                    || m.cfg.url.to_ascii_lowercase().contains("broadcasthe.net"),
                bucket: m.bucket.clone(),
                breaker: m.breaker.clone(),
                quota: Arc::clone(&m.quota),
                client_enforces_quota: m.client_enforces_quota,
                latency: m.latency.clone(),
            });
            (origins, meta)
        };

        // 1. Validate initial URL against SSRF before touching network (DNS resolved at connect time).
        let (initial_url, initial_allow_private) =
            validate_ssrf_target(req.url, &configured_origins)?;

        // 2. Central BTN zero-HTML-crawl & repeat-snatch enforcement (`rules.php 1.11`) pre-flight.
        let resolved_is_btn = resolved.as_ref().is_some_and(|m| m.is_btn);
        enforce_btn_hop_guards(&self.db, resolved_is_btn, &initial_url).await?;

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
            if !m.client_enforces_quota {
                if let Err(_msg) = m.quota.try_acquire(req.intent).await {
                    return Err(MonarrError::RateLimited {
                        retry_after_ms: 60_000,
                    });
                }
            }
            tokio::time::timeout(timeout, m.bucket.acquire())
                .await
                .map_err(|_| MonarrError::RateLimited {
                    retry_after_ms: 5_000,
                })?;
        }

        // Select optional cached custom proxy HTTP client (built with SsrfValidatingResolver + Policy::none()).
        let custom_proxy_client = if let Some(ref m) = resolved {
            let effective_proxy = {
                let proxy_router = self.proxy_router.read().await;
                proxy_router
                    .resolve_proxy_for_indexer(&m.cfg, &[])
                    .map(str::to_string)
            };
            if let Some(purl) = effective_proxy {
                validate_proxy_url(&purl).map_err(|msg| MonarrError::Indexer {
                    indexer: m.id.clone(),
                    message: msg,
                })?;
                let cached = self.proxy_clients.read().await.get(&purl).cloned();
                if let Some(client) = cached {
                    Some(client)
                } else {
                    let proxy = reqwest::Proxy::all(&purl).map_err(|e| MonarrError::Indexer {
                        indexer: m.id.clone(),
                        message: format!("invalid proxy '{}': {e}", redact_url_secrets(&purl)),
                    })?;
                    let built = Client::builder()
                        .user_agent("Monarr/0.1.0")
                        .proxy(proxy)
                        .dns_resolver(Arc::new(
                            SsrfValidatingResolver::allow_private_block_metadata(),
                        ))
                        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
                        .timeout(DEFAULT_DOWNLOAD_TIMEOUT)
                        .redirect(Policy::none())
                        .build()
                        .map_err(|e| MonarrError::Network(format!("proxy client build: {e}")))?;
                    let mut cache = self.proxy_clients.write().await;
                    if cache.len() >= MAX_CACHED_PROXY_CLIENTS && !cache.contains_key(&purl) {
                        if let Some(evict_key) = cache.keys().next().cloned() {
                            cache.remove(&evict_key);
                        }
                    }
                    cache.insert(purl, built.clone());
                    Some(built)
                }
            } else {
                None
            }
        } else {
            None
        };

        let started = Instant::now();
        let flaresolverr_guard = self.flaresolverr.read().await.clone();
        let mut cf_override: Option<(SecretString, String)> =
            if let (Some(ref m), Some(ref fs)) = (&resolved, &flaresolverr_guard) {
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
            // Single unified manual redirect loop enforcing SSRF scope, cross-origin auth stripping,
            // BTN zero-HTML-crawl URL guard, and BTN repeat-snatch ledger check on EVERY hop.
            let (resp, current_url): (reqwest::Response, Url) = {
                let mut current_url = initial_url.clone();
                let initial_origin = origin_key(&initial_url);
                let mut allow_private_hop = initial_allow_private;
                let mut final_pair: Option<(reqwest::Response, Url)> = None;

                for hop in 0..=MAX_REDIRECT_HOPS {
                    let client = custom_proxy_client.as_ref().unwrap_or_else(|| {
                        if allow_private_hop {
                            self.http_pool.no_redirect_lan_safe()
                        } else {
                            self.http_pool.no_redirect_ssrf()
                        }
                    });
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
                        let Some(loc) =
                            resp.headers().get("location").and_then(|v| v.to_str().ok())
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
                        let validated_next = if allow_private_hop {
                            match validate_ssrf_target(next_url.as_str(), &configured_origins) {
                                Ok((validated, next_allow_private)) => {
                                    allow_private_hop = next_allow_private;
                                    validated
                                }
                                Err(e) => break 'attempt Err(e),
                            }
                        } else {
                            match validate_http_url_with_policy(
                                next_url.as_str(),
                                IpScopePolicy::PublicOnly,
                            ) {
                                Ok(validated) => validated,
                                Err(e) => break 'attempt Err(e),
                            }
                        };
                        // Re-enforce BTN zero-HTML-crawl & repeat-snatch checks on redirect targets!
                        if let Err(e) =
                            enforce_btn_hop_guards(&self.db, resolved_is_btn, &validated_next).await
                        {
                            break 'attempt Err(e);
                        }
                        current_url = validated_next;
                        continue;
                    }

                    final_pair = Some((resp, current_url));
                    break;
                }

                match final_pair {
                    Some(pair) => pair,
                    None => {
                        break 'attempt Err(MonarrError::Indexer {
                            indexer: "download".into(),
                            message: "redirect loop terminated unexpectedly".into(),
                        });
                    }
                }
            };

            let status = resp.status();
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
                            && !is_flaresolverr_forbidden(m.cfg.kind, &m.cfg.url, &m.cfg.name)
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
                        "download Content-Length ({cl} bytes) exceeds {cap} byte cap"
                    )));
                }
            }

            let bytes = match read_body_capped(resp, cap, current_url.as_str()).await {
                Ok(b) => b,
                Err(e) => break 'attempt Err(e),
            };

            if let Err(reason) = validate_torrent_or_nzb_payload(
                &bytes,
                content_type.as_deref(),
                current_url.as_str(),
            ) {
                break 'attempt Err(MonarrError::Indexer {
                    indexer: resolved
                        .as_ref()
                        .map(|m| m.id.clone())
                        .unwrap_or_else(|| "download".into()),
                    message: format!("{reason} ({})", redact_url_secrets(current_url.as_str())),
                });
            }

            break 'attempt Ok(DownloadedReleasePayload {
                bytes,
                content_type,
                filename,
                resolved_indexer_id: resolved.as_ref().map(|m| m.id.clone()),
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
                    } else if matches!(e, MonarrError::Network(_))
                        || msg.contains("HTTP 5")
                        || msg.contains("HTTP 429")
                        || msg.contains("timed out")
                    {
                        m.breaker.record_failure(msg.clone());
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, StatusCode};
    use axum::response::Response;
    use axum::routing::get;
    use axum::Router;
    use monarr_core::config::IndexerConfig;
    use monarr_core::EventBus;
    use monarr_db::Database;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn download_blocks_btn_html_before_http_and_rechecks_redirects_and_trips_breaker_on_5xx()
    {
        let btn_hits = Arc::new(AtomicUsize::new(0));
        let btn_hits_c = Arc::clone(&btn_hits);
        let redir_html_hits = Arc::new(AtomicUsize::new(0));
        let redir_html_hits_c = Arc::clone(&redir_html_hits);
        let redir_snatch_hits = Arc::new(AtomicUsize::new(0));
        let redir_snatch_hits_c = Arc::clone(&redir_snatch_hits);
        let bad_gw_hits = Arc::new(AtomicUsize::new(0));
        let bad_gw_hits_c = Arc::clone(&bad_gw_hits);

        let app = Router::new()
            .route(
                "/series.php",
                get(move || {
                    let c = Arc::clone(&btn_hits_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        "<html>btn series page</html>"
                    }
                }),
            )
            .route(
                "/torrents.php",
                get(move |axum::extract::RawQuery(q): axum::extract::RawQuery| {
                    let html_c = Arc::clone(&redir_html_hits_c);
                    let snatch_c = Arc::clone(&redir_snatch_hits_c);
                    async move {
                        let q_str = q.unwrap_or_default();
                        if q_str.contains("id=1001") {
                            Response::builder()
                                .status(StatusCode::FOUND)
                                .header(header::LOCATION, "/series.php?id=9")
                                .body(Body::empty())
                                .unwrap()
                        } else if q_str.contains("id=1002") {
                            Response::builder()
                                .status(StatusCode::FOUND)
                                .header(header::LOCATION, "/torrents.php?action=download&id=777777")
                                .body(Body::empty())
                                .unwrap()
                        } else if q_str.contains("id=777777") {
                            snatch_c.fetch_add(1, Ordering::SeqCst);
                            Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from(b"d4:infod1:ai1eee".as_slice()))
                                .unwrap()
                        } else {
                            html_c.fetch_add(1, Ordering::SeqCst);
                            Response::builder()
                                .status(StatusCode::OK)
                                .body(Body::from("<html>details</html>"))
                                .unwrap()
                        }
                    }
                }),
            )
            .route(
                "/flaky.torrent",
                get(move || {
                    let c = Arc::clone(&bad_gw_hits_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Response::builder()
                            .status(StatusCode::BAD_GATEWAY)
                            .body(Body::from("upstream 502"))
                            .unwrap()
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        // Record torrent_id 777777 as already snatched in persistent BTN ledger (rules.php 1.11).
        db.upsert_tracker_snatch(&monarr_db::TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: Some("777777".into()),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            release_title: "Already.Snatched.S01E01".into(),
            size_bytes: 1024,
            release_kind: "episode".into(),
            origin: "test".into(),
            snatched_at: chrono::Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: true,
            satisfied: false,
        })
        .await
        .unwrap();

        let btn_cfg = IndexerConfig {
            id: "btn".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("test-btn-key")),
            enabled: true,
            ..Default::default()
        };
        let torznab_cfg = IndexerConfig {
            id: "flaky-tz".into(),
            name: "Flaky Torznab".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("tz-key")),
            enabled: true,
            ..Default::default()
        };

        let hub = IndexerHub::from_configs(&[btn_cfg, torznab_cfg], db, EventBus::new(16)).unwrap();

        // 1. Direct BTN HTML URLs blocked BEFORE issuing any HTTP request (0 server hits).
        for bad in [
            format!("http://{addr}/series.php?id=1"),
            format!("http://{addr}/torrents.php?id=55"),
            format!("http://{addr}/torrents.php?x=action=download&id=55"),
        ] {
            let err = hub
                .download_torrent_bytes(Some("btn"), &bad, DEFAULT_MAX_TORRENT_BYTES)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy block for {bad}, got {err:?}"
            );
        }
        assert_eq!(btn_hits.load(Ordering::SeqCst), 0);
        assert_eq!(redir_html_hits.load(Ordering::SeqCst), 0);

        // 2. Redirect from /torrents.php?action=download&id=1001 -> /series.php?id=9 blocked before 2nd GET.
        let err_redir_html = hub
            .download_torrent_bytes(
                Some("btn"),
                &format!("http://{addr}/torrents.php?action=download&id=1001"),
                DEFAULT_MAX_TORRENT_BYTES,
            )
            .await
            .unwrap_err();
        assert!(matches!(err_redir_html, MonarrError::Policy(_)));
        assert_eq!(btn_hits.load(Ordering::SeqCst), 0);

        // 3. Redirect to already-snatched BTN torrent_id 777777 blocked before fetching target.
        let err_redir_snatch = hub
            .download_torrent_bytes(
                Some("btn"),
                &format!("http://{addr}/torrents.php?action=download&id=1002"),
                DEFAULT_MAX_TORRENT_BYTES,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_redir_snatch, MonarrError::Policy(_))
                && err_redir_snatch.to_string().contains("777777"),
            "expected repeat-snatch block, got {err_redir_snatch:?}"
        );
        assert_eq!(redir_snatch_hits.load(Ordering::SeqCst), 0);

        // 4. Consecutive transient HTTP 502 download failures trip the circuit breaker.
        let mut tripped = false;
        for _ in 0..8 {
            let err = hub
                .download_torrent_bytes(
                    Some("flaky-tz"),
                    &format!("http://{addr}/flaky.torrent"),
                    DEFAULT_MAX_TORRENT_BYTES,
                )
                .await
                .unwrap_err();
            if err.to_string().contains("circuit breaker open") {
                tripped = true;
                break;
            }
        }
        assert!(
            tripped,
            "expected repeated HTTP 502s to trip circuit breaker"
        );
        assert!(
            bad_gw_hits.load(Ordering::SeqCst) < 8,
            "open breaker should short-circuit subsequent requests"
        );

        srv.abort();
    }
}
