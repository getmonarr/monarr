//! Unified authenticated `.torrent` / `.nzb` downloader with SSRF protection,
//! manual redirect validation, cross-origin auth stripping, 8 MiB streaming cap,
//! `.no_proxy()` private-tracker isolation, and BTN repeat-snatch enforcement.

use crate::btn_rpc::assert_safe_btn_download_url;
use crate::flaresolverr::{is_cloudflare_challenge, is_flaresolverr_forbidden};
use crate::telemetry::{
    is_btn_torrent_already_snatched, record_indexer_download_telemetry, LatencyWindow,
};
use crate::{is_permanent_auth_error, IndexerHub, ManagedIndexer, PERMANENT_AUTH_BACKOFF_SECS};
use monarr_core::config::IndexerKind;
use monarr_core::{
    is_immutable_btn_tracker_domain, prowlarr_stable_id, redact_url_secrets, IndexerSearchIntent,
    MonarrError, Result, SecretString,
};
use monarr_kernel::http::{read_bounded_bytes, validate_http_url_with_policy, IpScopePolicy};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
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

#[cfg(test)]
tokio::task_local! {
    /// Loopback external-CDN origin allowlist restricted strictly to explicit
    /// cross-origin redirect/enclosure test fixtures. Production builds always
    /// enforce strict `IpScopePolicy::PublicOnly` outside `matched`.
    pub(crate) static TEST_CROSS_ORIGIN_TARGETS: Vec<(String, u16)>;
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
    #[cfg(test)]
    let allow_private = allow_private
        || TEST_CROSS_ORIGIN_TARGETS
            .try_with(|targets| {
                targets
                    .iter()
                    .any(|(h, p)| h == &host_pre && (*p == 0 || *p == port_pre))
            })
            .unwrap_or(false);
    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let parsed = validate_http_url_with_policy(raw_url, policy)
        .map_err(|e| MonarrError::Policy(redact_url_secrets(&e.to_string())))?;
    Ok((parsed, allow_private))
}

fn sanitize_download_filename(raw: Option<&str>, is_nzb: bool) -> String {
    let ext = if is_nzb { ".nzb" } else { ".torrent" };
    let cleaned = raw
        .map(str::trim)
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                .collect::<String>()
        })
        .unwrap_or_default();
    let base = cleaned.trim_matches('.');
    if base.is_empty() {
        return format!("release{ext}");
    }
    let lowered = base.to_ascii_lowercase();
    if lowered.ends_with(".torrent") || lowered.ends_with(".nzb") {
        let stem = base
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(base)
            .trim_matches('.');
        if stem.is_empty() {
            format!("release{ext}")
        } else {
            format!("{stem}{ext}")
        }
    } else {
        format!("{base}{ext}")
    }
}

fn is_btn_target(resolved_is_btn: bool, url: &Url) -> bool {
    if resolved_is_btn {
        return true;
    }
    url.host_str().is_some_and(is_immutable_btn_tracker_domain)
        || crate::is_btn_domain(url.as_str())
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
    let mut torrent_id = None;
    let mut fallback_id = None;
    for (k, v) in url.query_pairs() {
        if k.eq_ignore_ascii_case("torrentid") {
            if let Some(id) = v.trim().parse::<u64>().ok().filter(|&id| id > 0) {
                torrent_id = Some(id);
            }
        } else if k.eq_ignore_ascii_case("id") && fallback_id.is_none() {
            fallback_id = v.trim().parse::<u64>().ok().filter(|&id| id > 0);
        }
    }
    torrent_id.or(fallback_id)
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

fn looks_like_html_or_challenge(bytes: &[u8]) -> bool {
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

/// Inspect the bounded body independently of the URL and untrusted headers.
/// Full metainfo and article validation remains with the selected downloader.
pub fn validate_torrent_or_nzb_payload(
    bytes: &[u8],
    _content_type: Option<&str>,
    _url: &str,
) -> std::result::Result<(), String> {
    if bytes.is_empty() {
        return Err("downloaded payload is empty".into());
    }
    if looks_like_html_or_challenge(bytes) {
        return Err(
            "tracker returned HTML/Cloudflare interstitial instead of torrent payload".into(),
        );
    }
    let trimmed = bytes.trim_ascii_end();
    if trimmed.first() == Some(&b'd')
        && trimmed.get(1).is_some_and(u8::is_ascii_digit)
        && trimmed.last() == Some(&b'e')
    {
        return Ok(());
    }
    let mut reader = quick_xml::Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);
    loop {
        use quick_xml::events::Event;
        match reader.read_event() {
            Ok(Event::Decl(_) | Event::DocType(_) | Event::Comment(_) | Event::PI(_)) => {}
            Ok(Event::Start(root) | Event::Empty(root)) if root.local_name().as_ref() == b"nzb" => {
                return Ok(())
            }
            _ => {
                return Err(
                    "downloaded payload has neither a torrent dictionary nor an NZB root".into(),
                )
            }
        }
    }
}

async fn read_body_capped(
    resp: reqwest::Response,
    cap: usize,
    _url_for_err: &str,
) -> Result<Vec<u8>> {
    read_bounded_bytes(resp, cap).await
}

pub(crate) fn managed_requires_no_proxy(m: &ManagedIndexer) -> bool {
    crate::private_transport(&m.cfg, m.privacy.as_deref(), m.implementation.as_deref())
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

fn unique_owner<'a>(
    mut candidates: impl Iterator<Item = &'a ManagedIndexer>,
) -> Result<Option<&'a ManagedIndexer>> {
    let owner = candidates.next();
    if candidates.next().is_some() {
        return Err(MonarrError::Policy(
            "ambiguous download provider, supply a unique indexer ID".into(),
        ));
    }
    Ok(owner)
}

/// An unscoped announce URL carries no provider identity. Never borrow a
/// proxy, quota or credentials from a sibling port or a related domain.
fn download_owner<'a>(
    providers: &'a [ManagedIndexer],
    hint: Option<&str>,
    raw_url: &str,
) -> Result<Option<&'a ManagedIndexer>> {
    if let Some(hint) = hint.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(owner) = unique_owner(
            providers
                .iter()
                .filter(|m| m.cfg.id.eq_ignore_ascii_case(hint)),
        )? {
            return Ok(Some(owner));
        }
        let alias = hint.to_ascii_lowercase();
        if let Some(owner) = unique_owner(providers.iter().filter(|m| {
            m.cfg.name.eq_ignore_ascii_case(hint)
                || tracker_aliases_for_managed(m).contains(&alias.as_str())
        }))? {
            return Ok(Some(owner));
        }
    }
    let Ok(url) = Url::parse(raw_url.trim()) else {
        return Ok(None);
    };
    let origin = origin_key(&url);
    unique_owner(providers.iter().filter(|m| {
        m.cfg.enabled
            && m.searchable
            && Url::parse(m.cfg.url.trim()).is_ok_and(|u| origin_key(&u) == origin)
    }))
}

/// The provider generation that authorized a download. Waiting on the
/// semaphore, quota, rate bucket or a redirect must not outlive it.
struct DownloadBinding {
    id: String,
    client: std::sync::Weak<dyn monarr_core::IndexerClient>,
    active: bool,
    scoped: bool,
}

impl IndexerHub {
    /// Runtime disable and delete do not move the DB proxy revision, so check
    /// the live adapter immediately before every request. The read lock is
    /// released before the caller performs any I/O.
    async fn ensure_download_binding_current(
        &self,
        revision: u64,
        binding: Option<&DownloadBinding>,
    ) -> Result<()> {
        let Some(binding) = binding else {
            return Ok(());
        };
        let live = self.routing_revision() == revision
            && self.db.ensure_indexer_revision(revision).await.is_ok()
            && {
                let guard = self.indexers.read().await;
                guard.iter().any(|m| {
                    m.cfg.id == binding.id
                        && binding.client.ptr_eq(&Arc::downgrade(&m.client))
                        && (!binding.active || (m.cfg.enabled && m.searchable))
                })
            };
        if live {
            Ok(())
        } else if binding.scoped {
            Err(MonarrError::NotFound("expired download reference".into()))
        } else {
            Err(MonarrError::Indexer {
                indexer: binding.id.clone(),
                message: "indexer was changed, disabled or removed during download".into(),
            })
        }
    }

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

    /// Resolve an indexer ID only when one active provider owns this origin.
    pub async fn resolve_indexer_for_url(&self, url: &str) -> Option<String> {
        let guard = self.indexers.read().await;
        download_owner(&guard, None, url)
            .ok()
            .flatten()
            .map(|m| m.cfg.id.clone())
    }

    /// Unified authenticated `.torrent` / `.nzb` byte fetcher with default 8 MiB max cap.
    pub async fn download_torrent_bytes(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        self.download_torrent_bytes_with_intent(
            indexer_id,
            download_url,
            max_bytes,
            IndexerSearchIntent::Interactive,
        )
        .await
    }

    /// Unified authenticated `.torrent` / `.nzb` byte fetcher with explicit `IndexerSearchIntent`.
    pub async fn download_torrent_bytes_with_intent(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
        intent: IndexerSearchIntent,
    ) -> Result<Vec<u8>> {
        let res = self
            .download_release_payload(TorrentDownloadRequest {
                indexer_id,
                url: download_url,
                max_bytes,
                intent,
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
        self.download_bound_release_payload(req, None).await
    }

    /// Guarded Prowlarr v1 `/api/v1/indexer/{id}/download` helper.
    ///
    /// Resolves `indexer_id` strictly against enabled searchable providers (by canonical ID
    /// or unique positive numeric Prowlarr ID), binds the download to that live provider's
    /// adapter and revision, enforces owning-origin SSRF + redirect + payload verification,
    /// records audit telemetry, and classifies MIME/filename from verified bytes.
    pub async fn download_prowlarr_indexer_link(
        &self,
        indexer_id: &str,
        raw_link: &str,
        filename_hint: Option<&str>,
    ) -> Result<(Vec<u8>, String, String)> {
        let trimmed_id = indexer_id.trim();
        let trimmed_link = raw_link.trim();
        if trimmed_id.is_empty() {
            return Err(MonarrError::Policy("indexer ID is required".into()));
        }
        if trimmed_link.is_empty() || trimmed_link.chars().any(char::is_control) {
            return Err(MonarrError::Policy("invalid download link".into()));
        }
        if is_magnet_uri(trimmed_link) {
            return Err(MonarrError::Policy(
                "magnet URI is not supported for binary download".into(),
            ));
        }

        let (resolved_id, scope) = {
            let guard = self.indexers.read().await;
            let revision = self.routing_revision();
            let numeric_id = trimmed_id.parse::<i64>().ok().filter(|&n| n > 0);
            let mut matched = guard.iter().filter(|m| {
                m.cfg.enabled
                    && m.searchable
                    && (m.cfg.id.eq_ignore_ascii_case(trimmed_id)
                        || numeric_id.is_some_and(|n| prowlarr_stable_id(&m.cfg.id) == n))
            });
            let Some(owner) = matched.next() else {
                return Err(MonarrError::NotFound(
                    "unknown or disabled indexer".to_string(),
                ));
            };
            if matched.next().is_some() {
                return Err(MonarrError::Policy("ambiguous indexer ID".to_string()));
            }
            (
                owner.cfg.id.clone(),
                crate::torznab::DownloadScope {
                    revision,
                    client: Arc::downgrade(&owner.client),
                },
            )
        };

        let payload = self
            .download_bound_release_payload(
                TorrentDownloadRequest::simple(Some(&resolved_id), trimmed_link),
                Some(&scope),
            )
            .await?;

        let is_torrent = payload.bytes.first() == Some(&b'd');
        let content_type = if is_torrent {
            "application/x-bittorrent".to_string()
        } else {
            "application/x-nzb".to_string()
        };
        let filename = sanitize_download_filename(
            filename_hint
                .filter(|s| !s.trim().is_empty())
                .or(payload.filename.as_deref()),
            !is_torrent,
        );
        Ok((payload.bytes, content_type, filename))
    }

    pub(super) async fn download_bound_release_payload(
        &self,
        req: TorrentDownloadRequest<'_>,
        scope: Option<&crate::torznab::DownloadScope>,
    ) -> Result<DownloadedReleasePayload> {
        if req.max_bytes == 0 {
            return Err(MonarrError::Policy("max_bytes must be > 0".into()));
        }
        if let Some(digest) = req
            .url
            .strip_prefix("monarr-swarm+https://swarm.local/manifests/")
        {
            let id = req
                .indexer_id
                .ok_or_else(|| MonarrError::Policy("missing Mycelium indexer".into()))?;
            if scope.is_some()
                || !req.extra_headers.is_empty()
                || digest.len() != 64
                || !digest.bytes().all(|b| b.is_ascii_hexdigit())
                || !self.indexers.read().await.iter().any(|m| {
                    m.cfg.id == id
                        && m.cfg.enabled
                        && m.searchable
                        && m.cfg.kind == monarr_core::config::IndexerKind::MonarrSwarm
                })
            {
                return Err(MonarrError::Policy(
                    "invalid Mycelium download binding".into(),
                ));
            }
            let provider = self
                .current_swarm_provider()
                .ok_or_else(|| MonarrError::ModuleUnavailable("Mycelium disabled".into()))?;
            let bytes = provider.fetch_torrent(digest).await?;
            if bytes.is_empty() || bytes.len() > req.max_bytes.min(DEFAULT_MAX_TORRENT_BYTES) {
                return Err(MonarrError::Policy("invalid Mycelium payload size".into()));
            }
            return Ok(DownloadedReleasePayload {
                bytes,
                content_type: Some("application/x-bittorrent".into()),
                filename: None,
                resolved_indexer_id: Some(id.into()),
            });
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
        self.hydrate_provider_quotas_if_needed().await;

        // Snapshot configured direct indexer origins (for safe local Torznab/Newznab allowance) & resolve indexer.
        struct ResolvedMeta {
            id: String,
            cfg: monarr_core::config::IndexerConfig,
            proxy_http: Option<Client>,
            auth_headers: Vec<(String, SecretString)>,
            is_btn: bool,
            bucket: crate::gate::ClockRateBucket,
            breaker: crate::gate::ClockCircuitBreaker,
            quota: Arc<monarr_db::PersistentHourlyQuotaBudget>,
            arbiter: Arc<crate::gate::ProviderArbiter>,
            latency: LatencyWindow,
            binding: DownloadBinding,
        }

        let (configured_origins, resolved, revision) = {
            let guard = self.indexers.read().await;
            let matched = download_owner(&guard, req.indexer_id, req.url)?;

            // Scope private/local origin allowance strictly to the owning enabled
            // provider. Never allow one indexer (or a redirect from it) to borrow a
            // sibling or disabled provider's private/loopback origin.
            let mut origins = Vec::new();
            if let Some(m) = matched.filter(|m| m.cfg.enabled) {
                if let Ok(u) = Url::parse(m.cfg.url.trim()) {
                    if let Some(h) = u.host_str() {
                        origins.push((
                            h.trim_matches(['[', ']']).to_ascii_lowercase(),
                            u.port_or_known_default().unwrap_or(0),
                        ));
                    }
                }
            }

            // Check the exact adapter under the same lock as the credential
            // snapshot. A previously issued link cannot use a replacement
            // provider, alias, or a different proxy configuration.
            let revision = self.routing_revision();
            if let Some(scope) = scope {
                if revision != scope.revision
                    || !matched.is_some_and(|m| {
                        m.cfg.enabled
                            && m.searchable
                            && req.indexer_id == Some(m.cfg.id.as_str())
                            && scope.client.ptr_eq(&Arc::downgrade(&m.client))
                    })
                {
                    return Err(MonarrError::NotFound("expired download reference".into()));
                }
            }
            self.db.ensure_indexer_revision(revision).await?;
            let meta = matched.map(|m| ResolvedMeta {
                id: m.cfg.id.clone(),
                cfg: m.cfg.clone(),
                proxy_http: m.proxy_http.clone(),
                auth_headers: m.client.download_auth_headers(),
                is_btn: m.cfg.kind == IndexerKind::BtnJsonRpc || crate::is_btn_domain(&m.cfg.url),
                bucket: m.bucket.clone(),
                breaker: m.breaker.clone(),
                quota: Arc::clone(&m.quota),
                arbiter: Arc::clone(&m.arbiter),
                latency: m.latency.clone(),
                binding: DownloadBinding {
                    id: m.cfg.id.clone(),
                    client: Arc::downgrade(&m.client),
                    active: m.cfg.enabled && m.searchable,
                    scoped: scope.is_some(),
                },
            });
            (origins, meta, revision)
        };

        // 1. Validate initial URL against SSRF before touching network (DNS resolved at connect time).
        let (initial_url, initial_allow_private) =
            validate_ssrf_target(req.url, &configured_origins)?;
        // A provider can return an external CDN URL even without redirecting.
        // Download it anonymously, just like a cross-origin redirect.
        let initial_origin = origin_key(&initial_url);
        let provider_origin = resolved.as_ref().is_none_or(|m| {
            Url::parse(m.cfg.url.trim()).is_ok_and(|url| origin_key(&url) == initial_origin)
        });
        let custom_proxy_client = resolved.as_ref().and_then(|m| m.proxy_http.as_ref());
        if let Some(m) = &resolved {
            if custom_proxy_client.is_none()
                && m.cfg
                    .proxy_url
                    .as_deref()
                    .is_some_and(|p| !p.trim().is_empty())
            {
                return Err(MonarrError::Indexer {
                    indexer: m.id.clone(),
                    message: "required indexer proxy is unavailable".into(),
                });
            }
        }

        // 2. Central BTN zero-HTML-crawl & repeat-snatch enforcement (`rules.php 1.11`) pre-flight.
        let resolved_is_btn = resolved.as_ref().is_some_and(|m| m.is_btn);
        enforce_btn_hop_guards(&self.db, resolved_is_btn, &initial_url).await?;

        // 3. Concurrency semaphore; actual breaker + arbiter + quota + rate bucket gate each attempt at send time.
        let _permit = self
            .download_semaphore
            .acquire()
            .await
            .map_err(|_| MonarrError::Internal("download semaphore closed".into()))?;
        // The provider may have been disabled or removed while this request
        // waited for a permit. Never spend its quota on a stale snapshot.
        let binding = resolved.as_ref().map(|m| &m.binding);
        self.ensure_download_binding_current(revision, binding)
            .await?;

        let started = Instant::now();
        let flaresolverr_guard = self.flaresolverr.read().await.clone();
        let mut cf_override: Option<(SecretString, String)> =
            if let (Some(ref m), Some(ref fs)) = (&resolved, &flaresolverr_guard) {
                if custom_proxy_client.is_none()
                    && provider_origin
                    && m.cfg.flaresolverr_enabled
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
        let mut upstream_429_retry_ms: Option<u64> = None;
        let cancel_token = tokio_util::sync::CancellationToken::new();

        let fetch_result: Result<DownloadedReleasePayload> = 'attempt: loop {
            // Single unified manual redirect loop enforcing SSRF scope, cross-origin auth stripping,
            // BTN zero-HTML-crawl URL guard, and BTN repeat-snatch ledger check on EVERY hop.
            let (resp, current_url): (reqwest::Response, Url) = {
                let mut current_url = initial_url.clone();
                let mut allow_private_hop = initial_allow_private;
                let mut final_pair: Option<(reqwest::Response, Url)> = None;

                for hop in 0..=MAX_REDIRECT_HOPS {
                    let client = custom_proxy_client.unwrap_or_else(|| {
                        if allow_private_hop {
                            self.http_pool.no_redirect_lan_safe()
                        } else {
                            self.http_pool.no_redirect_ssrf()
                        }
                    });
                    // reqwest promotes URL userinfo to Basic credentials when
                    // building a request. A release link or Location must never
                    // supply its own credentials, even on the first hop.
                    if !current_url.username().is_empty() || current_url.password().is_some() {
                        break 'attempt Err(MonarrError::Policy(
                            "download URL contains embedded credentials".into(),
                        ));
                    }
                    let same_origin = origin_key(&current_url) == initial_origin;
                    let mut builder = client.get(current_url.as_str()).timeout(timeout);

                    if provider_origin && same_origin {
                        let auth = resolved
                            .as_ref()
                            .map(|m| m.auth_headers.as_slice())
                            .unwrap_or_default();
                        let mut merged_cookie = String::new();
                        for (k, v) in auth.iter().chain(req.extra_headers) {
                            if k.eq_ignore_ascii_case("proxy-authorization") {
                                continue;
                            }
                            if k.eq_ignore_ascii_case("cookie") {
                                merged_cookie =
                                    crate::merge_cookie_headers(&merged_cookie, v.expose_secret());
                            } else {
                                builder = builder.header(k.as_str(), v.expose_secret());
                            }
                        }
                        if let Some((ref cf_cookie, ref cf_ua)) = cf_override {
                            merged_cookie = crate::merge_cookie_headers(
                                &merged_cookie,
                                cf_cookie.expose_secret(),
                            );
                            builder = builder.header("User-Agent", cf_ua.as_str());
                        }
                        if !merged_cookie.is_empty() {
                            builder = builder.header("Cookie", merged_cookie);
                        }
                    }

                    // This is a direct HTTP send, including for adapters that
                    // account for their own RPCs. A redirect is another request.
                    let _arbiter_permit = if let Some(m) = &resolved {
                        let permit = match tokio::time::timeout(
                            timeout,
                            m.arbiter.acquire(req.intent, &cancel_token),
                        )
                        .await
                        {
                            Ok(Ok(permit)) => permit,
                            Ok(Err(rej)) => {
                                break 'attempt Err(MonarrError::Indexer {
                                    indexer: m.id.clone(),
                                    message: rej.message(),
                                });
                            }
                            Err(_) => {
                                break 'attempt Err(MonarrError::RateLimited {
                                    retry_after_ms: 5_000,
                                });
                            }
                        };
                        if let Err(until) = m.breaker.check_ready() {
                            break 'attempt Err(MonarrError::Indexer {
                                indexer: m.id.clone(),
                                message: format!(
                                    "circuit breaker open until {}",
                                    until.format("%H:%M:%S UTC")
                                ),
                            });
                        }
                        if m.quota.can_acquire(req.intent).await.is_err() {
                            break 'attempt Err(MonarrError::RateLimited {
                                retry_after_ms: 60_000,
                            });
                        }
                        if tokio::time::timeout(timeout, m.bucket.wait_ready_for_intent(req.intent))
                            .await
                            .is_err()
                        {
                            break 'attempt Err(MonarrError::RateLimited {
                                retry_after_ms: 5_000,
                            });
                        }
                        Some(permit)
                    } else {
                        None
                    };
                    // A proxy may have been revoked while waiting on quota or a redirect.
                    self.ensure_download_binding_current(revision, binding)
                        .await?;
                    self.db.ensure_indexer_revision(revision).await?;
                    if let Some(m) = &resolved {
                        if m.bucket.try_acquire_for_intent(req.intent).is_err() {
                            break 'attempt Err(MonarrError::RateLimited {
                                retry_after_ms: 5_000,
                            });
                        }
                        if m.quota.try_acquire(req.intent).await.is_err() {
                            break 'attempt Err(MonarrError::RateLimited {
                                retry_after_ms: 60_000,
                            });
                        }
                    }
                    let proxy = resolved.as_ref().and_then(|m| m.cfg.proxy_url.as_deref());
                    let resp = match crate::proxy_ipv6::send(builder, proxy).await {
                        Ok(r) => r,
                        Err(e) => {
                            break 'attempt Err(MonarrError::Network(format!(
                                "download request failed: {}",
                                redact_url_secrets(&e.to_string())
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
                                    "invalid redirect location: {}",
                                    redact_url_secrets(&e.to_string())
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
                                Err(e) => {
                                    break 'attempt Err(MonarrError::Policy(redact_url_secrets(
                                        &e.to_string(),
                                    )))
                                }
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
                        if provider_origin
                            && origin_key(&current_url) == initial_origin
                            && m.cfg.flaresolverr_enabled
                            && !is_flaresolverr_forbidden(m.cfg.kind, &m.cfg.url, &m.cfg.name)
                            && fs.is_configured()
                        {
                            self.ensure_download_binding_current(revision, binding)
                                .await?;
                            self.db.ensure_indexer_revision(revision).await?;
                            if custom_proxy_client.is_none() {
                                fs.invalidate_for_url(initial_url.as_str());
                            }
                            let sol = fs
                                .solve_get(&m.cfg, initial_url.as_str(), m.cfg.proxy_url.as_deref())
                                .await?;
                            cf_override = Some((sol.cookie_header, sol.user_agent));
                            solved_cf_once = true;
                            continue 'attempt;
                        }
                    }
                }

                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    let retry_after_ms =
                        crate::parse_retry_after_ms(&headers_clone).unwrap_or(120_000);
                    upstream_429_retry_ms = Some(retry_after_ms);
                    break 'attempt Err(MonarrError::RateLimited { retry_after_ms });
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
                    let msg = monarr_core::redact_embedded_urls(&e.to_string());
                    if is_permanent_auth_error(&msg) {
                        let _ = m.breaker.record_permanent_failure_transition(
                            msg.clone(),
                            PERMANENT_AUTH_BACKOFF_SECS,
                        );
                    } else if let Some(retry_after_ms) = upstream_429_retry_ms {
                        let secs = (retry_after_ms.div_ceil(1000) as i64).max(1);
                        let _ = m
                            .breaker
                            .record_permanent_failure_transition(msg.clone(), secs);
                    } else if msg.contains("HTTP 429") {
                        let _ = m
                            .breaker
                            .record_permanent_failure_transition(msg.clone(), 120);
                    } else if matches!(e, MonarrError::Network(_))
                        || msg.contains("HTTP 5")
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
    async fn crossseed_download_requires_a_unique_origin_or_provider_id() -> Result<()> {
        let sibling = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", server.local_addr()?);
        let url = format!("{base}/file?apikey=private-link");
        let requests = Arc::new(AtomicUsize::new(0));
        let hits = requests.clone();
        let app = Router::new().route(
            "/file",
            get(move |headers: axum::http::HeaderMap| {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    assert!(headers
                        .get("authorization")
                        .is_some_and(|h| h == "right-key"));
                    b"d4:infod1:ai1eee".to_vec()
                }
            }),
        );
        let injected = url.replacen("http://", "http://test:private-password@", 1);
        let redirect_link = injected.clone();
        let app = app.route(
            "/redirect",
            get(move || async move {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, redirect_link)
                    .body(Body::empty())
                    .unwrap()
            }),
        );
        let task = tokio::spawn(async move { axum::serve(server, app).await.unwrap() });
        let cfg = |id: &str, origin: String, key: &str| IndexerConfig {
            id: id.to_owned(),
            name: "shared".into(),
            url: origin,
            kind: IndexerKind::Gazelle,
            api_key: Some(SecretString::new(key)),
            ..Default::default()
        };
        let sibling_cfg = cfg(
            "sibling",
            format!("http://{}", sibling.local_addr()?),
            "wrong-key",
        );
        let right = cfg("right", base.clone(), "right-key");
        let collision = cfg("other", format!("{base}/alt"), "other-key");
        let db = Database::open_in_memory()?;
        let start = |configs: &[IndexerConfig]| {
            IndexerHub::from_configs(configs, db.clone(), EventBus::default())
        };
        let hub = start(&[sibling_cfg, right.clone()])?;
        assert_eq!(
            hub.resolve_indexer_for_url(&url).await.as_deref(),
            Some("right")
        );
        // CrossSeedEngine passes no indexer ID for an HTTP announce.
        let bytes = hub.download_torrent_bytes(None, &url, 1024).await?;
        assert_eq!(bytes, b"d4:infod1:ai1eee");
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        for link in [injected, format!("{base}/redirect")] {
            let err = hub
                .download_torrent_bytes(Some("right"), &link, 1024)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)), "{err}");
            assert!(!err.to_string().contains("private-"));
            assert_eq!(requests.load(Ordering::SeqCst), 1);
        }

        let ambiguous = start(&[right, collision])?;
        assert_eq!(ambiguous.resolve_indexer_for_url(&url).await, None);
        for hint in [None, Some("shared")] {
            let err = ambiguous
                .download_torrent_bytes(hint, &url, 1024)
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert!(err.to_string().contains("ambiguous"));
            assert!(!err.to_string().contains("private-link"));
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let explicit = ambiguous
            .download_torrent_bytes(Some("right"), &url, 1024)
            .await?;
        assert_eq!(explicit, bytes);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn w07_redirects_charge_each_send_and_preserve_interactive_reserve() -> Result<()> {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", server.local_addr()?);
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = hits.clone();
        let app = Router::new().fallback(move |uri: axum::http::Uri| {
            let requests = requests.clone();
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                if uri.path() == "/start" {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(header::LOCATION, "/file")
                        .body(Body::empty())
                        .unwrap()
                } else {
                    Response::new(Body::from("d4:infod1:ai1eee"))
                }
            }
        });
        let task = tokio::spawn(async move { axum::serve(server, app).await.unwrap() });
        let provider = IndexerConfig {
            id: "redirect".into(),
            name: "redirect".into(),
            url: base.clone(),
            kind: IndexerKind::Gazelle,
            max_queries_per_hour: Some(3),
            interactive_reserve: Some(2),
            burst: 10,
            ..Default::default()
        };
        let db = Database::open_in_memory()?;
        let start = || {
            IndexerHub::from_configs(
                std::slice::from_ref(&provider),
                db.clone(),
                EventBus::default(),
            )
        };
        let hub = start()?;
        let url = format!("{base}/start");
        let err = hub
            .download_torrent_bytes_with_intent(
                Some("redirect"),
                &url,
                1024,
                IndexerSearchIntent::BacklogHunt,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::RateLimited { .. }), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            hub.download_torrent_bytes(Some("redirect"), &url, 1024)
                .await?,
            b"d4:infod1:ai1eee"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        drop(hub);
        assert!(matches!(
            start()?
                .download_torrent_bytes(Some("redirect"), &url, 1024)
                .await,
            Err(MonarrError::RateLimited { .. })
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn queued_scoped_download_rechecks_disabled_or_removed_provider() -> Result<()> {
        use monarr_core::{IndexerResource, IndexerResourceAction, SecretVault};
        use serde_json::json;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let app = Router::new().route(
            "/file",
            get(move || {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    b"d4:infod1:ai1eee".to_vec()
                }
            }),
        );
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let proxy_port = proxy_listener.local_addr()?.port();
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_counter = Arc::clone(&proxy_hits);
        let proxy_app = Router::new().fallback(move || {
            let proxy_counter = Arc::clone(&proxy_counter);
            async move {
                proxy_counter.fetch_add(1, Ordering::SeqCst);
                StatusCode::BAD_GATEWAY
            }
        });
        let proxy_srv =
            tokio::spawn(async move { axum::serve(proxy_listener, proxy_app).await.unwrap() });

        let cfg = IndexerConfig {
            id: "queued".into(),
            name: "Queued".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("tz-key")),
            enabled: true,
            ..Default::default()
        };
        let url = format!("http://{addr}/file?apikey=private-link");
        let vault = SecretVault::from_raw_key([21; 32]);

        #[derive(Clone, Copy, Debug)]
        enum WaitMutation {
            Disable,
            Remove,
            RotateSourceCredential,
            RotateProxyCredential,
            RotateProxyCredentialViaDb,
        }

        for mutation in [
            WaitMutation::Disable,
            WaitMutation::Remove,
            WaitMutation::RotateSourceCredential,
            WaitMutation::RotateProxyCredential,
            WaitMutation::RotateProxyCredentialViaDb,
        ] {
            let db = Database::open_in_memory()?;
            let hub = IndexerHub::from_configs(
                std::slice::from_ref(&cfg),
                db.clone(),
                EventBus::default(),
            )?;
            let mut proxy_row = None;
            if matches!(
                mutation,
                WaitMutation::RotateProxyCredential | WaitMutation::RotateProxyCredentialViaDb
            ) {
                hub.indexer_resource(
                    &vault,
                    IndexerResource::Tag,
                    IndexerResourceAction::Create(json!({
                        "label": "proxied",
                        "indexerIds": ["queued"]
                    })),
                )
                .await?;
                let row = hub
                    .indexer_resource(
                        &vault,
                        IndexerResource::Proxy,
                        IndexerResourceAction::Create(json!({
                            "name": "gateway",
                            "implementation": "Http",
                            "tags": [1],
                            "fields": [
                                {"name": "host", "value": "127.0.0.1"},
                                {"name": "port", "value": proxy_port},
                                {"name": "username", "value": "alice"},
                                {"name": "password", "value": "initial-proxy-pass"}
                            ]
                        })),
                    )
                    .await?;
                proxy_row = Some(row);
            }

            let (scope, quota) = {
                let guard = hub.indexers.read().await;
                let m = guard
                    .iter()
                    .find(|m| m.cfg.id == "queued")
                    .expect("provider registered");
                let scope = crate::torznab::DownloadScope {
                    revision: hub.routing_revision(),
                    client: Arc::downgrade(&m.client),
                };
                (scope, Arc::clone(&m.quota))
            };
            let baseline = Arc::strong_count(&quota);
            // Hold every permit so the authorized request must queue.
            let permits = Arc::clone(&hub.download_semaphore)
                .acquire_many_owned(MAX_CONCURRENT_DOWNLOADS as u32)
                .await
                .expect("download semaphore open");
            let task = tokio::spawn({
                let hub = hub.clone();
                let url = url.clone();
                async move {
                    hub.download_bound_release_payload(
                        TorrentDownloadRequest::simple(Some("queued"), &url),
                        Some(&scope),
                    )
                    .await
                }
            });
            // The authorized snapshot clones the quota handle after the scope
            // check and before the permit wait, with no network I/O between.
            tokio::time::timeout(Duration::from_secs(10), async {
                while Arc::strong_count(&quota) == baseline {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("scoped download authorized and queued on the semaphore");

            match mutation {
                WaitMutation::Disable => {
                    hub.upsert_runtime_indexer(IndexerConfig {
                        enabled: false,
                        ..cfg.clone()
                    })
                    .await;
                }
                WaitMutation::Remove => {
                    assert!(hub.remove_runtime_indexer("queued").await);
                }
                WaitMutation::RotateSourceCredential => {
                    hub.upsert_runtime_indexer(IndexerConfig {
                        api_key: Some(SecretString::new("rotated-tz-key")),
                        ..cfg.clone()
                    })
                    .await;
                }
                WaitMutation::RotateProxyCredential => {
                    let mut row = proxy_row.take().expect("proxy created");
                    let id = row["id"].as_i64().unwrap();
                    row["fields"][3]["value"] = json!("rotated-proxy-pass");
                    hub.indexer_resource(
                        &vault,
                        IndexerResource::Proxy,
                        IndexerResourceAction::Replace(id, row),
                    )
                    .await?;
                }
                WaitMutation::RotateProxyCredentialViaDb => {
                    let mut row = proxy_row.take().expect("proxy created");
                    let id = row["id"].as_i64().unwrap();
                    row["fields"][3]["value"] = json!("rotated-proxy-pass");
                    let other = IndexerHub::from_configs(
                        std::slice::from_ref(&cfg),
                        db.clone(),
                        EventBus::default(),
                    )?;
                    other
                        .indexer_resource(
                            &vault,
                            IndexerResource::Proxy,
                            IndexerResourceAction::Replace(id, row),
                        )
                        .await?;
                }
            }
            drop(permits);

            let err = tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("queued download finished")
                .expect("download task joined")
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::NotFound(_)),
                "{mutation:?}: {err:?}"
            );
            let msg = err.to_string();
            for secret in [
                "private-link",
                "tz-key",
                "rotated-tz-key",
                "initial-proxy-pass",
                "rotated-proxy-pass",
            ] {
                assert!(!msg.contains(secret), "{mutation:?}: leaked {secret}");
            }
            assert_eq!(hits.load(Ordering::SeqCst), 0, "{mutation:?}");
            assert_eq!(proxy_hits.load(Ordering::SeqCst), 0, "{mutation:?}");
        }
        proxy_srv.abort();
        srv.abort();
        Ok(())
    }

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

    #[tokio::test]
    async fn retired_arr_sources_grant_no_private_origin_download_authority() -> Result<()> {
        use monarr_core::config::{ArrAppKind, ArrSourceConfig, IndexerConfig};

        let sonarr_hits = Arc::new(AtomicUsize::new(0));
        let sonarr_hits_c = Arc::clone(&sonarr_hits);
        let radarr_hits = Arc::new(AtomicUsize::new(0));
        let radarr_hits_c = Arc::clone(&radarr_hits);
        let prowlarr_hits = Arc::new(AtomicUsize::new(0));
        let prowlarr_hits_c = Arc::clone(&prowlarr_hits);
        let lidarr_hits = Arc::new(AtomicUsize::new(0));
        let lidarr_hits_c = Arc::clone(&lidarr_hits);
        let direct_hits = Arc::new(AtomicUsize::new(0));
        let direct_hits_c = Arc::clone(&direct_hits);

        let sonarr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let sonarr_addr = sonarr_listener.local_addr()?;
        let sonarr_app = Router::new().fallback(move || {
            let c = Arc::clone(&sonarr_hits_c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                b"d4:infod1:ai1eee".to_vec()
            }
        });
        let sonarr_srv =
            tokio::spawn(async move { axum::serve(sonarr_listener, sonarr_app).await.unwrap() });

        let radarr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let radarr_addr = radarr_listener.local_addr()?;
        let radarr_app = Router::new().fallback(move || {
            let c = Arc::clone(&radarr_hits_c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                b"d4:infod1:ai1eee".to_vec()
            }
        });
        let radarr_srv =
            tokio::spawn(async move { axum::serve(radarr_listener, radarr_app).await.unwrap() });

        let prowlarr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let prowlarr_addr = prowlarr_listener.local_addr()?;
        let prowlarr_app = Router::new().route(
            "/1/download",
            get(move || {
                let c = Arc::clone(&prowlarr_hits_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    b"d4:infod1:ai1eee".to_vec()
                }
            }),
        );
        let prowlarr_srv =
            tokio::spawn(
                async move { axum::serve(prowlarr_listener, prowlarr_app).await.unwrap() },
            );

        let lidarr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let lidarr_addr = lidarr_listener.local_addr()?;
        let lidarr_app = Router::new().fallback(move || {
            let c = Arc::clone(&lidarr_hits_c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                b"d4:infod1:ai1eee".to_vec()
            }
        });
        let lidarr_srv =
            tokio::spawn(async move { axum::serve(lidarr_listener, lidarr_app).await.unwrap() });

        let direct_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let direct_addr = direct_listener.local_addr()?;
        let direct_app = Router::new().route(
            "/dl/1.torrent",
            get(move || {
                let c = Arc::clone(&direct_hits_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    b"d4:infod1:ai1eee".to_vec()
                }
            }),
        );
        let direct_srv =
            tokio::spawn(async move { axum::serve(direct_listener, direct_app).await.unwrap() });

        let direct_cfgs = vec![IndexerConfig {
            id: "direct-torznab".into(),
            name: "Direct Torznab".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{direct_addr}/api"),
            enabled: true,
            ..Default::default()
        }];

        let arr_sources = vec![
            ArrSourceConfig {
                id: "sonarr-legacy".into(),
                name: "Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: format!("http://{sonarr_addr}"),
                api_key: SecretString::new("sonarr-legacy-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr-legacy".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: format!("http://{radarr_addr}"),
                api_key: SecretString::new("radarr-legacy-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "prowlarr".into(),
                name: "Prowlarr".into(),
                kind: ArrAppKind::Prowlarr,
                url: format!("http://{prowlarr_addr}"),
                api_key: SecretString::new("prowlarr-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
            ArrSourceConfig {
                id: "lidarr-legacy".into(),
                name: "Lidarr".into(),
                kind: ArrAppKind::Lidarr,
                url: format!("http://{lidarr_addr}"),
                api_key: SecretString::new("lidarr-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: false,
            },
        ];

        let hub = IndexerHub::from_configs_and_arr(
            &direct_cfgs,
            &arr_sources,
            Database::open_in_memory()?,
            EventBus::default(),
        )?;

        for blocked_url in [
            format!("http://{sonarr_addr}/release.torrent"),
            format!("http://{radarr_addr}/release.torrent"),
            format!("http://{prowlarr_addr}/1/download"),
            format!("http://{lidarr_addr}/release.torrent"),
        ] {
            let err = hub
                .download_torrent_bytes(None, &blocked_url, 1024)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy SSRF refusal for {blocked_url}, got {err:?}"
            );
        }
        assert_eq!(sonarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(radarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(prowlarr_hits.load(Ordering::SeqCst), 0);
        assert_eq!(lidarr_hits.load(Ordering::SeqCst), 0);

        let bytes = hub
            .download_torrent_bytes(None, &format!("http://{direct_addr}/dl/1.torrent"), 1024)
            .await?;
        assert_eq!(bytes, b"d4:infod1:ai1eee");
        assert_eq!(direct_hits.load(Ordering::SeqCst), 1);

        sonarr_srv.abort();
        radarr_srv.abort();
        prowlarr_srv.abort();
        lidarr_srv.abort();
        direct_srv.abort();
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_indexer_download_enforces_ownership_ssrf_redirect_isolation_and_no_secret_leak(
    ) -> Result<()> {
        let sibling_hits = Arc::new(AtomicUsize::new(0));
        let sibling_hits_c = Arc::clone(&sibling_hits);
        let sibling_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let sibling_addr = sibling_listener.local_addr()?;
        let sibling_app = Router::new().fallback(move || {
            let c = Arc::clone(&sibling_hits_c);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                b"d4:infod1:ai1eee".to_vec()
            }
        });
        let sibling_srv =
            tokio::spawn(async move { axum::serve(sibling_listener, sibling_app).await.unwrap() });

        let owner_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let owner_addr = owner_listener.local_addr()?;
        let redir_sibling = format!("http://{sibling_addr}/stolen.torrent?passkey=sibling-secret");
        let owner_app = Router::new()
            .route(
                "/good.torrent",
                get(|| async {
                    (
                        [(
                            header::CONTENT_DISPOSITION,
                            "attachment; filename=\"My.Show.S01E01.torrent\"",
                        )],
                        b"d4:infod1:ai1eee".to_vec(),
                    )
                }),
            )
            .route("/good.nzb", get(|| async { "<nzb><file/></nzb>" }))
            .route(
                "/redir-sibling",
                get(move || {
                    let target = redir_sibling.clone();
                    async move {
                        Response::builder()
                            .status(StatusCode::FOUND)
                            .header(header::LOCATION, target)
                            .body(Body::empty())
                            .unwrap()
                    }
                }),
            )
            .route(
                "/redir-metadata",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(
                            header::LOCATION,
                            "http://169.254.169.254/latest/meta-data?passkey=meta-secret",
                        )
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(
                "/redir-rfc1918",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(
                            header::LOCATION,
                            "http://10.20.30.40/a.torrent?apikey=rfc-secret",
                        )
                        .body(Body::empty())
                        .unwrap()
                }),
            );
        let owner_srv =
            tokio::spawn(async move { axum::serve(owner_listener, owner_app).await.unwrap() });

        let owner_cfg = IndexerConfig {
            id: "owner-ix".into(),
            name: "Owner".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{owner_addr}/api"),
            api_key: Some(SecretString::new("owner-secret-key")),
            enabled: true,
            ..Default::default()
        };
        let sibling_cfg = IndexerConfig {
            id: "sibling-ix".into(),
            name: "Sibling".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{sibling_addr}/api"),
            api_key: Some(SecretString::new("sibling-secret-key")),
            enabled: true,
            ..Default::default()
        };
        let disabled_cfg = IndexerConfig {
            id: "disabled-ix".into(),
            name: "Disabled".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{owner_addr}/api"),
            enabled: false,
            ..Default::default()
        };

        let db = Database::open_in_memory()?;
        let hub = IndexerHub::from_configs(
            &[owner_cfg, sibling_cfg, disabled_cfg],
            db.clone(),
            EventBus::default(),
        )?;

        // 1. Valid `.torrent` fetch by canonical ID and numeric Prowlarr ID.
        let (t_bytes, t_mime, t_name) = hub
            .download_prowlarr_indexer_link(
                "owner-ix",
                &format!("http://{owner_addr}/good.torrent?passkey=owner-pass"),
                None,
            )
            .await?;
        assert_eq!(t_bytes, b"d4:infod1:ai1eee");
        assert_eq!(t_mime, "application/x-bittorrent");
        assert_eq!(t_name, "My.Show.S01E01.torrent");

        let stable = prowlarr_stable_id("owner-ix").to_string();
        let (n_bytes, n_mime, n_name) = hub
            .download_prowlarr_indexer_link(
                &stable,
                &format!("http://{owner_addr}/good.nzb"),
                Some("Episode.01"),
            )
            .await?;
        assert_eq!(n_bytes, b"<nzb><file/></nzb>");
        assert_eq!(n_mime, "application/x-nzb");
        assert_eq!(n_name, "Episode.01.nzb");

        // 2. Unknown / disabled indexer rejected fail-closed.
        for bad_id in ["unknown-ix", "disabled-ix"] {
            let err = hub
                .download_prowlarr_indexer_link(
                    bad_id,
                    &format!("http://{owner_addr}/good.torrent"),
                    None,
                )
                .await
                .unwrap_err();
            assert!(matches!(err, MonarrError::NotFound(_)), "{bad_id}: {err:?}");
        }

        // 3. Cross-indexer private-origin SSRF and bad redirects all blocked without leaking secrets.
        for bad_link in [
            format!("http://{sibling_addr}/stolen.torrent?passkey=direct-secret"),
            format!("http://{owner_addr}/redir-sibling?passkey=owner-secret"),
            format!("http://{owner_addr}/redir-metadata?passkey=owner-secret"),
            format!("http://{owner_addr}/redir-rfc1918?passkey=owner-secret"),
            "http://169.254.169.254/latest/meta-data?apikey=meta-direct".to_string(),
            "http://192.168.1.50/a.torrent?passkey=lan-secret".to_string(),
            format!("http://user:cred-secret@{owner_addr}/good.torrent"),
            "file:///etc/passwd".to_string(),
        ] {
            let err = hub
                .download_prowlarr_indexer_link("owner-ix", &bad_link, None)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy refusal for {bad_link}, got {err:?}"
            );
            let msg = err.to_string();
            for secret in [
                "direct-secret",
                "owner-secret",
                "sibling-secret",
                "meta-secret",
                "rfc-secret",
                "meta-direct",
                "lan-secret",
                "cred-secret",
            ] {
                assert!(!msg.contains(secret), "leaked {secret} in {msg}");
            }
        }
        assert_eq!(sibling_hits.load(Ordering::SeqCst), 0);

        let health = crate::telemetry::list_indexer_health_telemetry(&db).await?;
        let owner_health = health
            .iter()
            .find(|h| h.indexer_id == "owner-ix")
            .expect("owner-ix download telemetry recorded");
        assert!(owner_health.total_downloads >= 2);
        if let Some(ref last_err) = owner_health.last_error {
            for secret in [
                "owner-secret",
                "sibling-secret",
                "meta-secret",
                "rfc-secret",
                "cred-secret",
            ] {
                assert!(!last_err.contains(secret), "telemetry leaked {secret}");
            }
        }

        owner_srv.abort();
        sibling_srv.abort();
        Ok(())
    }

    #[test]
    fn idx05_extract_btn_torrent_id_prefers_torrentid_and_recognizes_landof() {
        let u =
            Url::parse("https://broadcasthe.net/torrents.php?id=100&action=download&torrentid=999")
                .unwrap();
        assert_eq!(extract_btn_torrent_id(&u), Some(999));

        let landof = Url::parse("https://landof.tv/torrents.php?action=download&id=42").unwrap();
        assert!(is_btn_target(false, &landof));
    }

    #[test]
    fn idx11_validate_torrent_accepts_trailing_whitespace() {
        let body = b"d8:announce15:https://a.test/e\r\n";
        assert!(validate_torrent_or_nzb_payload(body, None, "https://a.test/1.torrent").is_ok());
    }

    #[tokio::test]
    async fn idx08_http_429_retry_after_trips_breaker_immediately() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/dl/1.torrent",
            get(|| async {
                Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header("retry-after", "120")
                    .body(Body::from("slow down"))
                    .unwrap()
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let hub = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "rate-dl".into(),
                name: "RateDL".into(),
                kind: IndexerKind::Torznab,
                url: base.clone(),
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                ..Default::default()
            }],
            db,
            EventBus::default(),
        )?;

        let err = hub
            .download_release_payload(TorrentDownloadRequest {
                indexer_id: Some("rate-dl"),
                url: &format!("{base}/dl/1.torrent"),
                max_bytes: 64 * 1024,
                intent: IndexerSearchIntent::Interactive,
                extra_headers: &[],
                timeout_override: None,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                MonarrError::RateLimited {
                    retry_after_ms: 120_000
                }
            ),
            "expected RateLimited(120_000), got: {err:?}"
        );

        let breaker_open = {
            let guard = hub.indexers.read().await;
            let m = guard.iter().find(|m| m.cfg.id == "rate-dl").unwrap();
            let (_, open_until, _) = m.breaker.snapshot();
            open_until.expect("breaker must trip on first 429")
        };
        assert!(
            (breaker_open - chrono::Utc::now()).num_seconds() >= 115,
            "expected breaker cooldown >= 115s, got {breaker_open}"
        );

        srv.abort();
        Ok(())
    }

    #[tokio::test]
    async fn idx15_merges_cookies_and_checks_bucket_before_quota() -> Result<()> {
        let seen_cookies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_cookies);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/dl/1.torrent",
            get(move |headers: axum::http::HeaderMap| {
                let sc = Arc::clone(&seen_clone);
                async move {
                    let vals: Vec<String> = headers
                        .get_all(header::COOKIE)
                        .iter()
                        .filter_map(|v| v.to_str().ok())
                        .map(ToString::to_string)
                        .collect();
                    *sc.lock().unwrap() = vals;
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from(&b"d8:announce15:https://a.test/e"[..]))
                        .unwrap()
                }
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let hub = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "ck-idx".into(),
                name: "CookieIdx".into(),
                kind: IndexerKind::Gazelle,
                url: base.clone(),
                cookie: Some(SecretString::new("sid=1")),
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                max_queries_per_hour: Some(5),
                interactive_reserve: Some(1),
                ..Default::default()
            }],
            db,
            EventBus::default(),
        )?;

        hub.download_release_payload(TorrentDownloadRequest {
            indexer_id: Some("ck-idx"),
            url: &format!("{base}/dl/1.torrent"),
            max_bytes: 64 * 1024,
            intent: IndexerSearchIntent::Interactive,
            extra_headers: &[("Cookie".to_string(), SecretString::new("cf=2"))],
            timeout_override: None,
        })
        .await?;

        let vals = seen_cookies.lock().unwrap().clone();
        assert_eq!(
            vals.len(),
            1,
            "expected single merged Cookie header: {vals:?}"
        );
        assert!(vals[0].contains("sid=1") && vals[0].contains("cf=2"));

        srv.abort();
        Ok(())
    }
}
