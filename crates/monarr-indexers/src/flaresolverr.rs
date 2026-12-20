//! Optional external FlareSolverr / Byparr HTTP v1 bridge and per-tag proxy routing.
//!
//! Keeps headless browsers strictly outside the 256 MiB static musl container and
//! enforces a hard compliance block preventing FlareSolverr usage on BTN and PTP.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::{IndexerConfig, IndexerKind, IndexersProxyConfig};
use monarr_core::{redact_url_secrets, MonarrError, Result, SecretString};
use monarr_kernel::http::{validate_http_url_with_policy, IpScopePolicy};
use monarr_kernel::LruCache;
use reqwest::header::HeaderMap;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

pub const MAX_CF_CLEARANCE_DOMAINS: usize = 16;
pub const CF_CLEARANCE_TTL_MINS: i64 = 25;

#[derive(Clone)]
pub struct CfClearanceEntry {
    pub domain: String,
    pub cookie_header: SecretString,
    pub user_agent: String,
    pub expires_at: DateTime<Utc>,
}

/// Bounded 16-domain, 25-minute TTL cache storing `cf_clearance` cookies and User-Agent.
#[derive(Clone)]
pub struct CfClearanceCache {
    inner: Arc<Mutex<LruCache<String, CfClearanceEntry>>>,
}

impl Default for CfClearanceCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CfClearanceCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LruCache::new(MAX_CF_CLEARANCE_DOMAINS))),
        }
    }

    pub fn get(&self, domain: &str) -> Option<CfClearanceEntry> {
        let key = domain.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(&key)?.clone();
        if Utc::now() >= entry.expires_at {
            guard.remove(&key);
            return None;
        }
        Some(entry)
    }

    pub fn insert(&self, domain: &str, cookie_header: SecretString, user_agent: String) {
        let key = domain.trim().to_ascii_lowercase();
        if key.is_empty() || cookie_header.is_empty() {
            return;
        }
        let entry = CfClearanceEntry {
            domain: key.clone(),
            cookie_header,
            user_agent,
            expires_at: Utc::now() + ChronoDuration::minutes(CF_CLEARANCE_TTL_MINS),
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(key, entry);
    }

    pub fn invalidate(&self, domain: &str) {
        let key = domain.trim().to_ascii_lowercase();
        if !key.is_empty() {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&key);
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Hard compliance block: FlareSolverr is strictly forbidden for BTN and PTP.
pub fn is_flaresolverr_forbidden(kind: IndexerKind, url: &str, name: &str) -> bool {
    if matches!(kind, IndexerKind::BtnJsonRpc | IndexerKind::Ptp) {
        return true;
    }
    let u = url.to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    crate::is_btn_domain(url)
        || crate::is_btn_name_word(name)
        || u.contains("broadcasthe.net")
        || u.contains("landof.tv")
        || u.contains("passthepopcorn.me")
        || n.contains("passthepopcorn")
}

/// Detect Cloudflare / anti-bot interstitial challenges in HTTP responses.
pub fn is_cloudflare_challenge(status: u16, headers: &HeaderMap, body_snippet: &str) -> bool {
    if !matches!(status, 403 | 503 | 429) {
        return false;
    }
    if headers
        .get("cf-mitigated")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("challenge"))
    {
        return true;
    }
    let low = body_snippet.to_ascii_lowercase();
    low.contains("just a moment...")
        || low.contains("cf_chl_opt")
        || low.contains("cf-browser-verification")
        || low.contains("attention required! | cloudflare")
        || low.contains("challenge-platform")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlareSolverrSolution {
    pub url: String,
    pub status: Option<u16>,
    pub cookie_header: SecretString,
    pub user_agent: String,
    pub response_body: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FlareSolverrWireResponse {
    status: Option<String>,
    solution: Option<FlareSolverrWireSolution>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FlareSolverrWireSolution {
    url: Option<String>,
    status: Option<u16>,
    #[serde(default)]
    cookies: Vec<FlareSolverrWireCookie>,
    user_agent: Option<String>,
    response: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FlareSolverrWireCookie {
    name: String,
    value: String,
}

#[derive(Clone)]
pub struct FlareSolverrClient {
    config: IndexersProxyConfig,
    http: Client,
    cache: CfClearanceCache,
    domain_locks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
}

impl FlareSolverrClient {
    pub fn new(config: IndexersProxyConfig, http: Client) -> Self {
        Self {
            config,
            http,
            cache: CfClearanceCache::new(),
            domain_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.config
            .flaresolverr_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
    }

    pub fn endpoint_url(&self) -> Option<&str> {
        self.config
            .flaresolverr_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.config.flaresolverr_timeout_secs.clamp(5, 90))
    }

    pub fn cache(&self) -> &CfClearanceCache {
        &self.cache
    }

    pub fn cached_clearance_for_url(&self, target_url: &str) -> Option<CfClearanceEntry> {
        let origin = Url::parse(target_url).ok()?.origin().ascii_serialization();
        self.cache.get(&origin)
    }

    pub fn invalidate_for_url(&self, target_url: &str) {
        if let Ok(parsed) = Url::parse(target_url) {
            self.cache
                .invalidate(&parsed.origin().ascii_serialization());
        }
    }

    fn lock_for_domain(&self, domain: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.domain_locks.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 64 && !guard.contains_key(domain) {
            guard.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        Arc::clone(
            guard
                .entry(domain.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    pub async fn solve_get(
        &self,
        cfg: &IndexerConfig,
        target_url: &str,
        proxy_url: Option<&str>,
    ) -> Result<FlareSolverrSolution> {
        self.solve_request(cfg, "request.get", target_url, None, proxy_url)
            .await
    }

    pub async fn solve_post(
        &self,
        cfg: &IndexerConfig,
        target_url: &str,
        post_data: &str,
        proxy_url: Option<&str>,
    ) -> Result<FlareSolverrSolution> {
        self.solve_request(cfg, "request.post", target_url, Some(post_data), proxy_url)
            .await
    }

    async fn solve_request(
        &self,
        cfg: &IndexerConfig,
        cmd: &str,
        target_url: &str,
        post_data: Option<&str>,
        proxy_url: Option<&str>,
    ) -> Result<FlareSolverrSolution> {
        if is_flaresolverr_forbidden(cfg.kind, &cfg.url, &cfg.name)
            || is_flaresolverr_forbidden(cfg.kind, target_url, &cfg.name)
        {
            return Err(MonarrError::Policy(format!(
                "FlareSolverr is strictly forbidden for private compliance tracker '{}'",
                cfg.id
            )));
        }
        if !cfg.flaresolverr_enabled {
            return Err(MonarrError::Policy(format!(
                "FlareSolverr is not enabled for indexer '{}'",
                cfg.id
            )));
        }
        let endpoint = self.endpoint_url().ok_or_else(|| {
            MonarrError::Config("indexers_proxy.flaresolverr_url is not configured".to_string())
        })?;
        // Allow private LAN/Docker host for configured FlareSolverr sidecar, reject non-HTTP schemes and metadata.
        let _ =
            validate_http_url_with_policy(endpoint, IpScopePolicy::AllowPrivateButBlockMetadata)?;
        let parsed_target = validate_http_url_with_policy(target_url, IpScopePolicy::PublicOnly)
            .map_err(|e| match e {
                MonarrError::Policy(msg) => MonarrError::Policy(format!(
                    "FlareSolverr target url blocked '{}': {}",
                    redact_url_secrets(target_url),
                    monarr_core::redact_embedded_urls(&msg)
                )),
                other => MonarrError::Indexer {
                    indexer: cfg.id.clone(),
                    message: format!(
                        "invalid FlareSolverr target url '{}': {}",
                        redact_url_secrets(target_url),
                        monarr_core::redact_embedded_urls(&other.to_string())
                    ),
                },
            })?;
        // A browser sidecar is a separate credential boundary. Never send
        // it proxy credentials or reuse a clearance across egress routes.
        let configured = cfg
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let proxy_url = proxy_url.map(str::trim).filter(|v| !v.is_empty());
        if configured.is_some() && proxy_url.is_some() && configured != proxy_url {
            return Err(MonarrError::Policy(
                "conflicting solver proxy routes".into(),
            ));
        }
        let proxy_url = configured.or(proxy_url);
        if let Some(proxy) = proxy_url {
            let endpoint = crate::validate_proxy_url(proxy).map_err(MonarrError::Policy)?;
            if !endpoint.username().is_empty() || endpoint.password().is_some() {
                return Err(MonarrError::Policy(
                    "authenticated proxy cannot be delegated to FlareSolverr".into(),
                ));
            }
        }
        let domain = parsed_target.origin().ascii_serialization();

        let domain_lock = self.lock_for_domain(&domain);
        let _single_flight = domain_lock.lock().await;

        if proxy_url.is_none() && cmd == "request.get" {
            if let Some(cached) = self.cache.get(&domain) {
                return Ok(FlareSolverrSolution {
                    url: target_url.to_string(),
                    status: Some(200),
                    cookie_header: cached.cookie_header,
                    user_agent: cached.user_agent,
                    response_body: None,
                });
            }
        }

        let timeout = self.timeout();
        let max_timeout_ms = timeout.as_millis() as u64;
        let mut payload = serde_json::json!({
            "cmd": cmd,
            "url": target_url,
            "maxTimeout": max_timeout_ms,
        });
        if let Some(data) = post_data {
            payload["postData"] = serde_json::Value::String(data.to_string());
        }
        if let Some(purl) = proxy_url {
            payload["proxy"] = serde_json::json!({ "url": purl });
        }

        let resp = self
            .http
            .post(endpoint)
            .timeout(timeout + Duration::from_secs(5))
            .json(&payload)
            .send()
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: cfg.id.clone(),
                message: format!("FlareSolverr request failed: {}", e.without_url()),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: cfg.id.clone(),
                message: format!("FlareSolverr returned HTTP {}", resp.status()),
            });
        }

        let wire: FlareSolverrWireResponse =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|_| MonarrError::Indexer {
                    indexer: cfg.id.clone(),
                    message: "FlareSolverr invalid JSON response".into(),
                })?;
        if !wire
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("ok"))
        {
            return Err(MonarrError::Indexer {
                indexer: cfg.id.clone(),
                // Solver errors can echo the credential-bearing request URL.
                message: "FlareSolverr solve failed".into(),
            });
        }
        let sol = wire.solution.ok_or_else(|| MonarrError::Indexer {
            indexer: cfg.id.clone(),
            message: "FlareSolverr returned ok without solution".into(),
        })?;
        if let Some(final_url) = &sol.url {
            if !Url::parse(final_url).is_ok_and(|url| url.origin() == parsed_target.origin()) {
                return Err(MonarrError::Policy(
                    "FlareSolverr returned an invalid or cross-origin solution".into(),
                ));
            }
        }
        let cookie_pairs: Vec<String> = sol
            .cookies
            .into_iter()
            .filter(|c| !c.name.trim().is_empty())
            .map(|c| format!("{}={}", c.name.trim(), c.value.trim()))
            .collect();
        let cookie_header = SecretString::new(cookie_pairs.join("; "));
        let user_agent = sol
            .user_agent
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Mozilla/5.0".to_string());

        if proxy_url.is_none() && !cookie_header.is_empty() && !domain.is_empty() {
            self.cache
                .insert(&domain, cookie_header.clone(), user_agent.clone());
        }

        Ok(FlareSolverrSolution {
            url: sol.url.unwrap_or_else(|| target_url.to_string()),
            status: sol.status,
            cookie_header,
            user_agent,
            response_body: sol.response,
        })
    }
}

// ---- Per-Tag / Per-Indexer Proxy Routing ----

#[derive(Clone, Serialize, Deserialize)]
pub struct IndexerProxyRule {
    pub id: String,
    pub name: String,
    pub proxy_url: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl std::fmt::Debug for IndexerProxyRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexerProxyRule")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("tags", &self.tags)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

fn default_true() -> bool {
    true
}

/// Routes outbound indexer HTTP calls through configured HTTP/SOCKS proxies by indexer tag,
/// while strictly preserving `.no_proxy()` for private trackers without an explicit `proxy_url`.
#[derive(Debug, Clone, Default)]
pub struct IndexerProxyRouter {
    rules: Vec<IndexerProxyRule>,
}

impl IndexerProxyRouter {
    pub fn new(rules: Vec<IndexerProxyRule>) -> Self {
        Self { rules }
    }

    pub fn rules(&self) -> &[IndexerProxyRule] {
        &self.rules
    }

    pub fn upsert_rule(&mut self, rule: IndexerProxyRule) {
        self.rules.retain(|r| r.id != rule.id);
        self.rules.push(rule);
    }

    pub fn remove_rule(&mut self, id: &str) -> bool {
        let before = self.rules.len();
        self.rules.retain(|r| r.id != id);
        self.rules.len() != before
    }

    /// Resolve effective proxy URL for an indexer given its config and tag list.
    /// Never routes private indexers through shared tag proxies.
    pub fn resolve_proxy_for_indexer<'a>(
        &'a self,
        cfg: &'a IndexerConfig,
        indexer_tags: &[String],
    ) -> Option<&'a str> {
        if let Some(direct) = cfg
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(direct);
        }
        if crate::private_transport(cfg, None, None) {
            return None;
        }
        for rule in &self.rules {
            if !rule.enabled || rule.proxy_url.trim().is_empty() {
                continue;
            }
            if rule.tags.is_empty()
                || rule
                    .tags
                    .iter()
                    .any(|rt| indexer_tags.iter().any(|it| it.eq_ignore_ascii_case(rt)))
            {
                return Some(rule.proxy_url.trim());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use reqwest::header::HeaderValue;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn detects_cloudflare_markers_and_enforces_btn_ptp_compliance_block() {
        let mut h = HeaderMap::new();
        h.insert("cf-mitigated", HeaderValue::from_static("challenge"));
        assert!(is_cloudflare_challenge(403, &h, ""));
        assert!(!is_cloudflare_challenge(200, &h, "Just a moment..."));
        assert!(is_cloudflare_challenge(
            503,
            &HeaderMap::new(),
            "<html><title>Just a moment...</title></html>"
        ));

        assert!(is_flaresolverr_forbidden(
            IndexerKind::BtnJsonRpc,
            "https://api.broadcasthe.net/",
            "BTN"
        ));
        assert!(is_flaresolverr_forbidden(
            IndexerKind::Ptp,
            "https://passthepopcorn.me",
            "PTP"
        ));
        assert!(is_flaresolverr_forbidden(
            IndexerKind::Torznab,
            "https://landof.tv/api",
            "MyTracker"
        ));
        assert!(!is_flaresolverr_forbidden(
            IndexerKind::Unit3d,
            "https://aither.cc",
            "Aither"
        ));
    }

    #[tokio::test]
    async fn flaresolverr_solves_once_and_caches_cf_clearance_cookie() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);

        let app = Router::new().route(
            "/v1",
            post(move |Json(body): Json<serde_json::Value>| {
                let c = Arc::clone(&hits_c);
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(body["cmd"], "request.get");
                    if body["url"] == "https://tracker.example:8443/error" {
                        return Json(serde_json::json!({
                            "status":"error","message":"unable to solve ?apikey=provider-token"
                        }));
                    }
                    let final_url = if body["url"] == "https://tracker.example:8443/redirect" {
                        serde_json::json!("https://tracker.example/?apikey=provider-token")
                    } else {
                        body["url"].clone()
                    };
                    Json(serde_json::json!({
                        "status": "ok",
                        "message": "Challenge solved!",
                        "solution": {
                            "url": final_url,
                            "status": 200,
                            "userAgent": "Mozilla/5.0 TestAgent",
                            "cookies": [
                                { "name": "cf_clearance", "value": "cf_secret_cookie_value" },
                                { "name": "__cf_bm", "value": "bm_val" }
                            ]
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

        let client = FlareSolverrClient::new(
            IndexersProxyConfig {
                flaresolverr_url: Some(format!("http://{addr}/v1")),
                flaresolverr_timeout_secs: 30,
            },
            Client::builder().no_proxy().build().unwrap(),
        );

        let btn_cfg = IndexerConfig {
            id: "btn".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: "https://api.broadcasthe.net/".into(),
            flaresolverr_enabled: true,
            ..Default::default()
        };
        assert!(client
            .solve_get(&btn_cfg, "https://api.broadcasthe.net/", None)
            .await
            .is_err());

        let pub_cfg = IndexerConfig {
            id: "pub".into(),
            name: "PublicTracker".into(),
            kind: IndexerKind::Unit3d,
            url: "https://tracker.example".into(),
            flaresolverr_enabled: true,
            ..Default::default()
        };
        let sol1 = client
            .solve_get(&pub_cfg, "https://tracker.example/api", None)
            .await
            .unwrap();
        assert!(sol1
            .cookie_header
            .expose_secret()
            .contains("cf_clearance=cf_secret_cookie_value"));
        let sol2 = client
            .solve_get(&pub_cfg, "https://tracker.example/other", None)
            .await
            .unwrap();
        assert_eq!(sol2.user_agent, "Mozilla/5.0 TestAgent");
        // Second call hit the 25m CfClearanceCache without calling FlareSolverr again.
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        assert!(client
            .cached_clearance_for_url("https://tracker.example:8443/api")
            .is_none());
        let authenticated = IndexerConfig {
            proxy_url: Some("socks5h://alice:proxy-secret@127.0.0.1:1080".into()),
            ..pub_cfg.clone()
        };
        let err = client
            .solve_get(&authenticated, &authenticated.url, None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!err.to_string().contains("proxy-secret"));
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        for route in ["http://127.0.0.1:3128", "http://127.0.0.1:3129"] {
            client
                .solve_get(&pub_cfg, &pub_cfg.url, Some(route))
                .await
                .unwrap();
        }
        assert_eq!(hits.load(Ordering::Relaxed), 3);
        for (path, reason) in [("redirect", "cross-origin"), ("error", "solve failed")] {
            let target = format!("https://tracker.example:8443/{path}");
            let err = client.solve_get(&pub_cfg, &target, None).await.unwrap_err();
            assert!(err.to_string().contains(reason));
            assert!(!err.to_string().contains("provider-token"));
            assert!(client.cached_clearance_for_url(&target).is_none());
        }
        assert_eq!(hits.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn proxy_router_respects_tags_and_private_isolation() {
        let router = IndexerProxyRouter::new(vec![IndexerProxyRule {
            id: "socks1".into(),
            name: "SocksProxy".into(),
            proxy_url: "socks5h://proxy.internal:1080".into(),
            tags: vec!["public".into()],
            enabled: true,
        }]);
        let pub_cfg = IndexerConfig {
            id: "nyaa".into(),
            kind: IndexerKind::Nyaa,
            url: "https://nyaa.si".into(),
            ..Default::default()
        };
        assert_eq!(
            router.resolve_proxy_for_indexer(&pub_cfg, &["public".into()]),
            Some("socks5h://proxy.internal:1080")
        );
        assert_eq!(
            router.resolve_proxy_for_indexer(&pub_cfg, &["private".into()]),
            None
        );

        let btn_cfg = IndexerConfig {
            id: "btn".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: "https://api.broadcasthe.net/".into(),
            ..Default::default()
        };
        assert_eq!(
            router.resolve_proxy_for_indexer(&btn_cfg, &["public".into()]),
            None
        );
        let mut private = IndexerConfig {
            id: "private".into(),
            kind: IndexerKind::Torznab,
            url: "https://api.hdbits.org/api".into(),
            ..Default::default()
        };
        assert_eq!(
            router.resolve_proxy_for_indexer(&private, &["public".into()]),
            None
        );
        private.proxy_url = Some("http://specific.internal:3128".into());
        assert_eq!(
            router.resolve_proxy_for_indexer(&private, &["public".into()]),
            Some("http://specific.internal:3128")
        );
    }

    #[tokio::test]
    async fn idx06_flaresolverr_blocks_btn_name_and_ssrf_targets() {
        assert!(is_flaresolverr_forbidden(
            IndexerKind::Torznab,
            "https://proxy.local",
            "BTN"
        ));
        assert!(is_flaresolverr_forbidden(
            IndexerKind::Torznab,
            "https://landof.tv/api",
            "Generic"
        ));
        assert!(is_flaresolverr_forbidden(
            IndexerKind::Torznab,
            "https://proxy.local",
            "my-btn-proxy"
        ));
        assert!(!is_flaresolverr_forbidden(
            IndexerKind::Torznab,
            "https://obtain.example",
            "ObtainTracker"
        ));

        let fs = FlareSolverrClient::new(
            IndexersProxyConfig {
                flaresolverr_url: Some("http://127.0.0.1:8191/v1".into()),
                ..Default::default()
            },
            Client::new(),
        );
        let cfg = IndexerConfig {
            id: "pub".into(),
            name: "Public".into(),
            kind: IndexerKind::Torznab,
            url: "https://example.org".into(),
            flaresolverr_enabled: true,
            ..Default::default()
        };
        assert!(fs
            .solve_get(&cfg, "file:///etc/passwd", None)
            .await
            .is_err());
        assert!(fs
            .solve_get(&cfg, "http://169.254.169.254/latest/meta-data", None)
            .await
            .is_err());
    }

    #[test]
    fn idx17_lock_for_domain_preserves_active_locks_on_eviction() {
        let fs = FlareSolverrClient::new(IndexersProxyConfig::default(), Client::new());
        let held = fs.lock_for_domain("domain-0.example");
        for i in 1..=70 {
            let _ = fs.lock_for_domain(&format!("domain-{i}.example"));
        }
        let re_acquired = fs.lock_for_domain("domain-0.example");
        assert!(
            Arc::ptr_eq(&held, &re_acquired),
            "active domain lock must not be evicted while held"
        );
    }
}
