use crate::definitions::{shared_definitions, DefinitionRegistry};
use async_trait::async_trait;
use monarr_core::irc_locator::{
    AnnounceDownloadResolver, BtnTorrentIdResolver, IrcAnnounceLocator, ResolvedDownloadSpec,
    ResolvedTorrentBytes,
};
use monarr_core::policy::{
    assert_safe_btn_download_url, host_matches_domain, is_immutable_btn_tracker_domain,
    is_immutable_ptp_tracker_domain,
};
use monarr_core::{
    redact_embedded_urls, redact_url_secrets, IndexerSearchIntent, MonarrError, Result,
    SecretString, SecretVault, DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_db::{Database, PersistentHourlyQuotaBudget};
use monarr_kernel::http::{
    read_bounded_json, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use monarr_kernel::memory::LruCache;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const ANNOUNCE_SECRET_CACHE_CAP: usize = 256;
pub const ANNOUNCE_SECRET_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct StagedDownloadSpec {
    pub indexer_id: Option<String>,
    pub tracker_key: String,
    pub download_url: SecretString,
    pub extra_headers: Vec<(String, SecretString)>,
    pub no_proxy: bool,
    pub inserted_at: Instant,
}

/// Bounded 256-entry LRU cache (5-minute TTL) holding raw signed download specs keyed by `announce_id`
/// so `EventBus` and SQLite `racer_announces` never carry passkeys/authkeys.
/// `SecretString` zeroizes memory automatically on drop/eviction.
#[derive(Debug)]
pub struct AnnounceSecretCache {
    inner: Mutex<LruCache<String, StagedDownloadSpec>>,
    ttl: Duration,
}

impl Default for AnnounceSecretCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AnnounceSecretCache {
    pub fn new() -> Self {
        Self::with_capacity_and_ttl(ANNOUNCE_SECRET_CACHE_CAP, ANNOUNCE_SECRET_TTL)
    }

    pub fn with_capacity_and_ttl(cap: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(LruCache::new(cap.clamp(1, ANNOUNCE_SECRET_CACHE_CAP))),
            ttl,
        }
    }

    pub fn stage(&self, announce_id: &str, mut spec: StagedDownloadSpec) -> String {
        let id = announce_id.trim().to_string();
        spec.inserted_at = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(id.clone(), spec);
        IrcAnnounceLocator::Staged { announce_id: id }.to_uri()
    }

    pub fn stage_url(
        &self,
        announce_id: &str,
        tracker_key: impl Into<String>,
        download_url: SecretString,
        no_proxy: bool,
    ) -> String {
        self.stage(
            announce_id,
            StagedDownloadSpec {
                indexer_id: None,
                tracker_key: tracker_key.into(),
                download_url,
                extra_headers: Vec::new(),
                no_proxy,
                inserted_at: Instant::now(),
            },
        )
    }

    pub fn resolve(&self, announce_id: &str) -> Option<StagedDownloadSpec> {
        let key = announce_id.trim().to_string();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let expired = guard
            .peek(&key)
            .is_some_and(|entry| entry.inserted_at.elapsed() >= self.ttl);
        if expired {
            let _ = guard.remove(&key);
            return None;
        }
        guard.get(&key).cloned()
    }

    pub fn remove(&self, announce_id: &str) -> Option<StagedDownloadSpec> {
        let key = announce_id.trim().to_string();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[async_trait]
pub trait TrackerSecretProvider: Send + Sync {
    async fn get_secret(&self, key: &str) -> Result<Option<SecretString>>;
}

/// In-memory secret provider for unit/integration tests and ephemeral setups.
#[derive(Debug, Default)]
pub struct InMemorySecretProvider {
    secrets: RwLock<HashMap<String, SecretString>>,
}

impl InMemorySecretProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, key: impl Into<String>, val: impl Into<SecretString>) {
        self.secrets
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.into(), val.into());
    }
}

#[async_trait]
impl TrackerSecretProvider for InMemorySecretProvider {
    async fn get_secret(&self, key: &str) -> Result<Option<SecretString>> {
        Ok(self
            .secrets
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned())
    }
}

/// Vault-backed secret provider reading encrypted `vault_secrets` rows from `monarr_db::Database`.
pub struct VaultSecretProvider {
    db: Arc<Database>,
    vault: Arc<SecretVault>,
}

impl VaultSecretProvider {
    pub fn new(db: Arc<Database>, vault: Arc<SecretVault>) -> Self {
        Self { db, vault }
    }
}

#[async_trait]
impl TrackerSecretProvider for VaultSecretProvider {
    async fn get_secret(&self, key: &str) -> Result<Option<SecretString>> {
        let Some(blob) = self.db.get_vault_secret_blob(key).await? else {
            return Ok(None);
        };
        let plain = self.vault.open(key, &blob.ciphertext, &blob.nonce)?;
        Ok(Some(plain))
    }
}

pub type BtnTorrentIdResolverSlot = Arc<tokio::sync::RwLock<Option<Arc<dyn BtnTorrentIdResolver>>>>;

/// Standalone `AnnounceDownloadResolver` for `monarr-racer`, resolving:
/// - `irc://staged/<announce_id>` from `AnnounceSecretCache`
/// - `irc://<tracker_key>/torrent/<id>[?slug=...]` from Vault/definitions/BTN JSON-RPC
/// - `irc://<tracker_key>/hash/<ih>` from templates
/// - `http(s)://...` direct URLs (SSRF-checked)
///
/// Enforces `.no_proxy()`, `DEFAULT_MAX_TORRENT_BYTES` (8 MiB), HTML/non-bencode rejection,
/// secret redaction on errors, and zero BTN HTML scraping.
pub struct RacerAnnounceResolver {
    secret_cache: Arc<AnnounceSecretCache>,
    http: HttpClientPool,
    secrets: Option<Arc<dyn TrackerSecretProvider>>,
    db: Option<Arc<Database>>,
    definitions: Arc<DefinitionRegistry>,
    allow_private_urls: bool,
    btn_rpc_endpoint: String,
    btn_rpc_slot: Option<BtnTorrentIdResolverSlot>,
    btn_budget: Option<Arc<PersistentHourlyQuotaBudget>>,
    next_rpc_id: Arc<AtomicU64>,
}

impl RacerAnnounceResolver {
    pub fn new(secret_cache: Arc<AnnounceSecretCache>, http: HttpClientPool) -> Self {
        Self {
            secret_cache,
            http,
            secrets: None,
            db: None,
            definitions: Arc::new(shared_definitions().clone()),
            allow_private_urls: false,
            btn_rpc_endpoint: "https://api.broadcasthe.net/".to_string(),
            btn_rpc_slot: None,
            btn_budget: None,
            next_rpc_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn with_vault(mut self, db: Arc<Database>, vault: Arc<SecretVault>) -> Self {
        self.secrets = Some(Arc::new(VaultSecretProvider::new(Arc::clone(&db), vault)));
        self.db = Some(db);
        self
    }

    pub fn with_secret_provider(mut self, provider: Arc<dyn TrackerSecretProvider>) -> Self {
        self.secrets = Some(provider);
        self
    }

    pub fn with_db(mut self, db: Arc<Database>) -> Self {
        self.db = Some(db);
        self
    }

    pub fn with_definitions(mut self, defs: Arc<DefinitionRegistry>) -> Self {
        self.definitions = defs;
        self
    }

    pub fn with_allow_private_urls(mut self, allow: bool) -> Self {
        self.allow_private_urls = allow;
        self
    }

    pub fn with_btn_rpc_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.btn_rpc_endpoint = endpoint.into();
        self
    }

    pub fn with_btn_rpc_slot(mut self, slot: BtnTorrentIdResolverSlot) -> Self {
        self.btn_rpc_slot = Some(slot);
        self
    }

    pub fn with_btn_budget(mut self, budget: Arc<PersistentHourlyQuotaBudget>) -> Self {
        self.btn_budget = Some(budget);
        self
    }

    pub fn secret_cache(&self) -> &Arc<AnnounceSecretCache> {
        &self.secret_cache
    }

    fn ip_scope_policy(&self) -> IpScopePolicy {
        if self.allow_private_urls {
            IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            IpScopePolicy::PublicOnly
        }
    }

    async fn read_secret(&self, key: &str) -> Result<Option<SecretString>> {
        let Some(ref prov) = self.secrets else {
            return Ok(None);
        };
        prov.get_secret(key).await
    }

    async fn require_secret(&self, keys: &[&str], label: &str) -> Result<SecretString> {
        for k in keys {
            if let Some(val) = self.read_secret(k).await? {
                if !val.expose_secret().trim().is_empty() {
                    return Ok(val);
                }
            }
        }
        Err(MonarrError::Config(format!(
            "missing encrypted vault credential ({label}; tried keys: {})",
            keys.join(", ")
        )))
    }

    async fn check_btn_not_already_snatched(&self, torrent_id: &str) -> Result<()> {
        if let Some(ref db) = self.db {
            if db
                .has_been_snatched("broadcasthe.net", None, Some(torrent_id))
                .await?
            {
                return Err(MonarrError::Policy(format!(
                    "BTN rules.php 1.11: torrent {torrent_id} already snatched; refusing duplicate download"
                )));
            }
        }
        Ok(())
    }

    async fn resolve_btn_via_json_rpc(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let torrent_id = validate_irc_torrent_id(torrent_id)?;
        let api_key = self
            .require_secret(&["btn.api_key"], "BTN JSON-RPC API key")
            .await?;
        let url = validate_http_url_with_policy(&self.btn_rpc_endpoint, self.ip_scope_policy())?;
        let budget = if let Some(ref b) = self.btn_budget {
            Arc::clone(b)
        } else if let Some(ref db) = self.db {
            Arc::new(
                PersistentHourlyQuotaBudget::load_from_db((**db).clone(), "btn", 150, 30).await?,
            )
        } else {
            return Err(MonarrError::Policy(
                "BTN JSON-RPC standalone fallback requires a configured Database or PersistentHourlyQuotaBudget (fail-closed quota guard)".into(),
            ));
        };
        budget
            .try_acquire(IndexerSearchIntent::RacerAnnounce)
            .await
            .map_err(|msg| MonarrError::Indexer {
                indexer: "btn".to_string(),
                message: msg,
            })?;

        let req_id = format!(
            "monarr-racer-btn-{}",
            self.next_rpc_id.fetch_add(1, Ordering::Relaxed)
        );
        // BTN API strictly uses JSON-RPC 1.0 (`method`, `params` array, string `id`, NO `"jsonrpc"` key).
        let payload = serde_json::json!({
            "method": "getTorrents",
            "params": [api_key.expose_secret().trim(), { "id": torrent_id }, 1],
            "id": req_id
        });
        let client = if self.allow_private_urls {
            self.http.no_redirect_lan_safe()
        } else {
            self.http.no_redirect_ssrf()
        };
        let resp = client
            .post(url)
            .timeout(Duration::from_secs(15))
            .json(&payload)
            .send()
            .await
            .map_err(|e| MonarrError::Network(redact_embedded_urls(&e.to_string())))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "BTN JSON-RPC returned HTTP {}",
                resp.status()
            )));
        }
        let body: serde_json::Value = read_bounded_json(resp, 2 * 1024 * 1024).await?;
        if let Some(err) = body.get("error").filter(|v| !v.is_null()) {
            return Err(MonarrError::Indexer {
                indexer: "btn".to_string(),
                message: redact_embedded_urls(&err.to_string()),
            });
        }
        let dl_url = body
            .pointer(&format!("/result/torrents/{torrent_id}/DownloadURL"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                body.get("result")
                    .and_then(|r| r.get("torrents"))
                    .and_then(|t| t.as_object())
                    .and_then(|m| m.values().next())
                    .and_then(|entry| entry.get("DownloadURL"))
                    .and_then(|v| v.as_str())
            })
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "BTN JSON-RPC getTorrents returned no DownloadURL for torrent {torrent_id}"
                ))
            })?;
        // Strict anti-scraping check: BTN DownloadURL must be a download link, never a browse/details page.
        assert_safe_btn_download_url(dl_url)?;
        Ok(ResolvedDownloadSpec {
            indexer_id: Some("btn".to_string()),
            tracker_key: "btn".to_string(),
            download_url: SecretString::new(dl_url.to_string()),
            extra_headers: Vec::new(),
            no_proxy: true,
        })
    }

    async fn resolve_torrent_id_spec(
        &self,
        tracker: &str,
        torrent_id: &str,
        slug: Option<&str>,
    ) -> Result<ResolvedDownloadSpec> {
        let norm = normalize_tracker_key(tracker);
        let torrent_id = validate_irc_torrent_id(torrent_id)?;
        let validated_slug = match slug.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => Some(validate_irc_slug(s)?),
            None => None,
        };
        match norm.as_str() {
            "btn" => {
                // (a) Check repeat-snatch ledger first.
                self.check_btn_not_already_snatched(torrent_id).await?;
                // (b) Direct authkey+passkey download URL without spending JSON-RPC quota.
                if let (Some(ak), Some(pk)) = (
                    self.read_secret("btn.authkey").await?,
                    self.read_secret("btn.passkey").await?,
                ) {
                    if !ak.expose_secret().trim().is_empty()
                        && !pk.expose_secret().trim().is_empty()
                    {
                        let url = format!(
                            "https://broadcasthe.net/torrents.php?action=download&id={torrent_id}&authkey={}&torrent_pass={}",
                            ak.expose_secret().trim(),
                            pk.expose_secret().trim()
                        );
                        assert_safe_btn_download_url(&url)?;
                        return Ok(ResolvedDownloadSpec {
                            indexer_id: Some("btn".to_string()),
                            tracker_key: "btn".to_string(),
                            download_url: SecretString::new(url),
                            extra_headers: Vec::new(),
                            no_proxy: true,
                        });
                    }
                }
                // (c) Injected shared BtnTorrentIdResolver (BtnJsonRpcClient).
                let injected = if let Some(ref slot) = self.btn_rpc_slot {
                    slot.read().await.clone()
                } else {
                    None
                };
                if let Some(resolver) = injected {
                    let mut spec = resolver.resolve_btn_torrent_id(torrent_id).await?;
                    assert_safe_btn_download_url(spec.download_url.expose_secret())?;
                    spec.tracker_key = "btn".to_string();
                    spec.no_proxy = true;
                    return Ok(spec);
                }
                // (d) Standalone JSON-RPC 1.0 fallback (ONLY when no BtnTorrentIdResolver is wired).
                self.resolve_btn_via_json_rpc(torrent_id).await
            }
            "ptp" => {
                let authkey = self.require_secret(&["ptp.authkey"], "PTP AuthKey").await?;
                let passkey = self.require_secret(&["ptp.passkey"], "PTP PassKey").await?;
                let url = format!(
                    "https://passthepopcorn.me/torrents.php?action=download&id={torrent_id}&authkey={}&torrent_pass={}",
                    authkey.expose_secret().trim(),
                    passkey.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("ptp".to_string()),
                    tracker_key: "ptp".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "hdbits" => {
                let passkey = self
                    .require_secret(&["hdbits.passkey"], "HDBits Passkey")
                    .await?;
                let url = format!(
                    "https://hdbits.org/download.php?id={torrent_id}&passkey={}",
                    passkey.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("hdbits".to_string()),
                    tracker_key: "hdbits".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "bhd" => {
                let rss_key = self
                    .require_secret(&["bhd.rss_key", "bhd.rsskey"], "BeyondHD RSS Key")
                    .await?;
                let release_slug = validated_slug.unwrap_or("release");
                let url = format!(
                    "https://beyond-hd.me/torrent/download/{release_slug}.{torrent_id}.{}",
                    rss_key.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("bhd".to_string()),
                    tracker_key: "bhd".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "filelist" => {
                let passkey = self
                    .require_secret(&["filelist.passkey"], "FileList Passkey")
                    .await?;
                let url = format!(
                    "https://filelist.io/download.php?id={torrent_id}&passkey={}",
                    passkey.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("filelist".to_string()),
                    tracker_key: "filelist".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "torrentleech" => {
                let rss_key = self
                    .require_secret(
                        &["torrentleech.rss_key", "torrentleech.rsskey", "tl.rss_key"],
                        "TorrentLeech RSS Key",
                    )
                    .await?;
                let release_slug = validated_slug.unwrap_or("release");
                let url = format!(
                    "https://www.torrentleech.org/rss/download/{torrent_id}/{}/{release_slug}.torrent",
                    rss_key.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("torrentleech".to_string()),
                    tracker_key: "torrentleech".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "ipt" => {
                let passkey = self
                    .require_secret(&["ipt.passkey", "iptorrents.passkey"], "IPTorrents Passkey")
                    .await?;
                let release_slug = validated_slug.unwrap_or("release");
                let url = format!(
                    "https://iptorrents.com/download.php/{torrent_id}/{release_slug}.torrent?torrent_pass={}",
                    passkey.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("ipt".to_string()),
                    tracker_key: "ipt".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "hdt" => {
                let passkey = self
                    .require_secret(
                        &["hdt.passkey", "hd-torrents.passkey"],
                        "HD-Torrents Passkey",
                    )
                    .await?;
                let url = format!(
                    "https://hd-torrents.org/download.php?id={torrent_id}&passkey={}",
                    passkey.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("hdt".to_string()),
                    tracker_key: "hdt".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "red" | "ops" => {
                let base = if norm == "red" {
                    "https://redacted.sh"
                } else {
                    "https://orpheus.network"
                };
                if let Some(api_key) = self.read_secret(&format!("{norm}.api_key")).await? {
                    if !api_key.expose_secret().trim().is_empty() {
                        return Ok(ResolvedDownloadSpec {
                            indexer_id: Some(norm.clone()),
                            tracker_key: norm,
                            download_url: SecretString::new(format!(
                                "{base}/ajax.php?action=download&id={torrent_id}"
                            )),
                            extra_headers: vec![("Authorization".to_string(), api_key)],
                            no_proxy: true,
                        });
                    }
                }
                let authkey = self
                    .require_secret(&[&format!("{norm}.authkey")], "Gazelle AuthKey")
                    .await?;
                let passkey = self
                    .require_secret(&[&format!("{norm}.passkey")], "Gazelle PassKey")
                    .await?;
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some(norm.clone()),
                    tracker_key: norm,
                    download_url: SecretString::new(format!(
                        "{base}/torrents.php?action=download&id={torrent_id}&authkey={}&torrent_pass={}",
                        authkey.expose_secret().trim(),
                        passkey.expose_secret().trim()
                    )),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            "animebytes" => {
                let passkey = self
                    .require_secret(&["animebytes.passkey", "ab.passkey"], "AnimeBytes Passkey")
                    .await?;
                let url = format!(
                    "https://animebytes.tv/torrent/{torrent_id}/download/{}",
                    passkey.expose_secret().trim()
                );
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some("animebytes".to_string()),
                    tracker_key: "animebytes".to_string(),
                    download_url: SecretString::new(url),
                    extra_headers: Vec::new(),
                    no_proxy: true,
                })
            }
            other => {
                if let Some(def) = self.definitions.get(other) {
                    if let Some(ref tmpl) = def.def.download_url_template {
                        let rendered = self
                            .render_download_template(
                                other,
                                tmpl,
                                Some(torrent_id),
                                validated_slug,
                                None,
                            )
                            .await?;
                        assert_safe_btn_download_url(&rendered)?;
                        return Ok(ResolvedDownloadSpec {
                            indexer_id: Some(other.to_string()),
                            tracker_key: other.to_string(),
                            download_url: SecretString::new(rendered),
                            extra_headers: Vec::new(),
                            no_proxy: true,
                        });
                    }
                }
                Err(MonarrError::Config(format!(
                    "no download resolver configured for tracker '{other}'"
                )))
            }
        }
    }

    async fn resolve_info_hash_spec(
        &self,
        tracker: &str,
        info_hash: &str,
    ) -> Result<ResolvedDownloadSpec> {
        let norm = normalize_tracker_key(tracker);
        if norm == "btn" {
            return Err(MonarrError::Policy(
                "BTN requires direct torrent_id or JSON-RPC lookup; raw info_hash download is unsupported without HTML scraping".into(),
            ));
        }
        let valid_hash = validate_irc_info_hash(info_hash)?;
        if let Some(tmpl_secret) = self
            .read_secret(&format!("{norm}.hash_download_url_template"))
            .await?
        {
            let rendered = self
                .render_download_template(
                    &norm,
                    tmpl_secret.expose_secret(),
                    None,
                    None,
                    Some(&valid_hash),
                )
                .await?;
            assert_safe_btn_download_url(&rendered)?;
            return Ok(ResolvedDownloadSpec {
                indexer_id: Some(norm.clone()),
                tracker_key: norm,
                download_url: SecretString::new(rendered),
                extra_headers: Vec::new(),
                no_proxy: true,
            });
        }
        if let Some(def) = self.definitions.get(&norm) {
            if let Some(ref tmpl) = def.def.download_url_template {
                if tmpl.contains("{hash}") {
                    let rendered = self
                        .render_download_template(&norm, tmpl, None, None, Some(&valid_hash))
                        .await?;
                    assert_safe_btn_download_url(&rendered)?;
                    return Ok(ResolvedDownloadSpec {
                        indexer_id: Some(norm.clone()),
                        tracker_key: norm,
                        download_url: SecretString::new(rendered),
                        extra_headers: Vec::new(),
                        no_proxy: true,
                    });
                }
            }
        }
        Err(MonarrError::NotFound(format!(
            "tracker '{norm}' has no hash download template for info_hash '{valid_hash}'"
        )))
    }

    async fn render_download_template(
        &self,
        tracker: &str,
        template: &str,
        torrent_id: Option<&str>,
        slug: Option<&str>,
        info_hash: Option<&str>,
    ) -> Result<String> {
        let mut out = template.to_string();
        if out.contains("{id}") {
            let tid =
                torrent_id.ok_or_else(|| MonarrError::Parse("template requires {id}".into()))?;
            let tid = validate_irc_torrent_id(tid)?;
            out = out.replace("{id}", tid);
        }
        if out.contains("{slug}") {
            let safe_slug = match slug.map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) => validate_irc_slug(s)?,
                None => "release",
            };
            out = out.replace("{slug}", safe_slug);
        }
        if out.contains("{hash}") {
            let ih =
                info_hash.ok_or_else(|| MonarrError::Parse("template requires {hash}".into()))?;
            let valid_ih = validate_irc_info_hash(ih)?;
            out = out.replace("{hash}", &valid_ih);
        }
        for (placeholder, suffix) in [
            ("{passkey}", "passkey"),
            ("{authkey}", "authkey"),
            ("{rsskey}", "rss_key"),
            ("{api_key}", "api_key"),
        ] {
            if out.contains(placeholder) {
                let sec = self
                    .require_secret(
                        &[
                            &format!("{tracker}.{suffix}"),
                            &format!("{tracker}.{}", suffix.replace('_', "")),
                        ],
                        &format!("{tracker} {suffix}"),
                    )
                    .await?;
                out = out.replace(placeholder, sec.expose_secret().trim());
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl AnnounceDownloadResolver for RacerAnnounceResolver {
    async fn resolve_announced_download_url(
        &self,
        announce_url: &str,
    ) -> Result<ResolvedDownloadSpec> {
        let trimmed = announce_url.trim();
        if let Some(locator) = IrcAnnounceLocator::parse(trimmed) {
            return match locator {
                IrcAnnounceLocator::Staged { announce_id } => {
                    let staged = self.secret_cache.resolve(&announce_id).ok_or_else(|| {
                        MonarrError::NotFound(format!(
                            "staged announce '{announce_id}' missing or expired from cache"
                        ))
                    })?;
                    Ok(ResolvedDownloadSpec {
                        indexer_id: staged.indexer_id,
                        tracker_key: staged.tracker_key,
                        download_url: staged.download_url,
                        extra_headers: staged.extra_headers,
                        no_proxy: staged.no_proxy,
                    })
                }
                IrcAnnounceLocator::TorrentId {
                    tracker,
                    torrent_id,
                    slug,
                } => {
                    self.resolve_torrent_id_spec(&tracker, &torrent_id, slug.as_deref())
                        .await
                }
                IrcAnnounceLocator::InfoHash { tracker, info_hash } => {
                    self.resolve_info_hash_spec(&tracker, &info_hash).await
                }
            };
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let parsed = validate_http_url_with_policy(trimmed, self.ip_scope_policy())?;
            assert_safe_btn_download_url(trimmed)?;
            return Ok(ResolvedDownloadSpec {
                indexer_id: None,
                tracker_key: parsed.host_str().unwrap_or("generic").to_ascii_lowercase(),
                download_url: SecretString::new(trimmed.to_string()),
                extra_headers: Vec::new(),
                no_proxy: true,
            });
        }
        if trimmed.to_ascii_lowercase().starts_with("irc://") {
            return Err(MonarrError::Policy(format!(
                "unsupported announce locator '{}'",
                redact_url_secrets(trimmed)
            )));
        }
        Err(MonarrError::Parse(format!(
            "unsupported announce locator '{}'",
            redact_url_secrets(trimmed)
        )))
    }

    async fn fetch_announced_torrent_bytes(
        &self,
        announce_url: &str,
        max_bytes: usize,
    ) -> Result<ResolvedTorrentBytes> {
        const MAX_REDIRECT_HOPS: usize = 3;
        let spec = self.resolve_announced_download_url(announce_url).await?;
        let policy = self.ip_scope_policy();
        let initial_url = validate_http_url_with_policy(spec.download_url.expose_secret(), policy)?;
        assert_safe_btn_download_url(initial_url.as_str())?;
        let cap = max_bytes.clamp(1, DEFAULT_MAX_TORRENT_BYTES);
        let client = if self.allow_private_urls {
            self.http.no_redirect_lan_safe()
        } else {
            self.http.no_redirect_ssrf()
        };
        let initial_origin = (
            initial_url.scheme().to_ascii_lowercase(),
            initial_url
                .host_str()
                .unwrap_or_default()
                .to_ascii_lowercase(),
            initial_url.port_or_known_default().unwrap_or(0),
        );
        let mut current_url = initial_url;
        let mut resp_opt = None;
        for hop in 0..=MAX_REDIRECT_HOPS {
            let same_origin = (
                current_url.scheme().to_ascii_lowercase(),
                current_url
                    .host_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                current_url.port_or_known_default().unwrap_or(0),
            ) == initial_origin;
            let mut req = client
                .get(current_url.clone())
                .timeout(Duration::from_secs(15));
            if same_origin {
                for (k, v) in &spec.extra_headers {
                    req = req.header(k.as_str(), v.expose_secret());
                }
            }
            let r = req
                .send()
                .await
                .map_err(|e| MonarrError::Network(redact_embedded_urls(&e.to_string())))?;
            if r.status().is_redirection() {
                if hop >= MAX_REDIRECT_HOPS {
                    return Err(MonarrError::Network(format!(
                        "tracker '{}' download exceeded {MAX_REDIRECT_HOPS} redirect hops",
                        spec.tracker_key
                    )));
                }
                let loc = r
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        MonarrError::Network(format!(
                            "tracker '{}' redirect HTTP {} missing Location header",
                            spec.tracker_key,
                            r.status()
                        ))
                    })?;
                let joined = current_url.join(loc.trim()).map_err(|e| {
                    MonarrError::Policy(format!("invalid tracker redirect location: {e}"))
                })?;
                let validated_next = validate_http_url_with_policy(joined.as_str(), policy)?;
                assert_safe_btn_download_url(validated_next.as_str())?;
                current_url = validated_next;
                continue;
            }
            resp_opt = Some(r);
            break;
        }
        let mut resp = resp_opt.ok_or_else(|| {
            MonarrError::Network(format!(
                "tracker '{}' download failed after redirects",
                spec.tracker_key
            ))
        })?;

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "tracker '{}' download returned HTTP {}",
                spec.tracker_key,
                resp.status()
            )));
        }

        if let Some(ct) = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            let lower = ct.to_ascii_lowercase();
            if lower.contains("text/html") || lower.contains("application/xhtml") {
                return Err(MonarrError::Parse(format!(
                    "tracker '{}' returned HTML page instead of .torrent payload",
                    spec.tracker_key
                )));
            }
        }

        let filename = resp
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition_filename);

        let mut buf = Vec::with_capacity(64 * 1024);
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| MonarrError::Network(redact_embedded_urls(&e.to_string())))?
        {
            if buf.len().saturating_add(chunk.len()) > cap {
                return Err(MonarrError::Policy(format!(
                    ".torrent payload exceeded max_bytes cap ({cap} bytes)"
                )));
            }
            buf.extend_from_slice(&chunk);
        }

        validate_torrent_payload(&spec.tracker_key, &buf)?;

        Ok(ResolvedTorrentBytes {
            bytes: buf,
            indexer_id: spec.indexer_id,
            tracker_key: spec.tracker_key,
            filename,
        })
    }
}

fn validate_irc_torrent_id(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 20 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MonarrError::Policy(
            "invalid IRC torrent_id: expected 1-20 ASCII digits".into(),
        ));
    }
    Ok(trimmed)
}

fn validate_irc_slug(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(MonarrError::Policy(
            "invalid IRC slug: expected 1-128 [A-Za-z0-9._-] without path traversal".into(),
        ));
    }
    Ok(trimmed)
}

fn validate_irc_info_hash(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonarrError::Policy(
            "invalid IRC info_hash: expected 40 ASCII hex characters".into(),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

pub fn normalize_tracker_key(raw: &str) -> String {
    let lower = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if is_immutable_btn_tracker_domain(&lower) {
        return "btn".to_string();
    }
    if is_immutable_ptp_tracker_domain(&lower) {
        return "ptp".to_string();
    }
    if host_matches_domain(&lower, "hdbits.org") {
        return "hdbits".to_string();
    }
    if host_matches_domain(&lower, "beyond-hd.me") {
        return "bhd".to_string();
    }
    if host_matches_domain(&lower, "filelist.io") {
        return "filelist".to_string();
    }
    if host_matches_domain(&lower, "torrentleech.org") {
        return "torrentleech".to_string();
    }
    if host_matches_domain(&lower, "iptorrents.com") {
        return "ipt".to_string();
    }
    if host_matches_domain(&lower, "hd-torrents.org") {
        return "hdt".to_string();
    }
    if host_matches_domain(&lower, "redacted.sh") {
        return "red".to_string();
    }
    if host_matches_domain(&lower, "orpheus.network") {
        return "ops".to_string();
    }
    if host_matches_domain(&lower, "animebytes.tv") {
        return "animebytes".to_string();
    }
    match lower.as_str() {
        "broadcasthenet" => "btn".to_string(),
        "passthepopcorn" => "ptp".to_string(),
        "hdb" => "hdbits".to_string(),
        "beyondhd" => "bhd".to_string(),
        "tl" => "torrentleech".to_string(),
        "iptorrents" => "ipt".to_string(),
        "hd-torrents" => "hdt".to_string(),
        "redacted" => "red".to_string(),
        "orpheus" => "ops".to_string(),
        "ab" => "animebytes".to_string(),
        other => other.to_string(),
    }
}

/// Map a tracker key or alias (e.g. `"btn"`, `"ptp"`, `"landof.tv"`) to its canonical tracker
/// domain suitable for `AddTransferRequest.tracker_hint`.
pub fn canonical_tracker_domain(tracker_key: &str) -> Option<&'static str> {
    match normalize_tracker_key(tracker_key).as_str() {
        "btn" => Some("broadcasthe.net"),
        "ptp" => Some("passthepopcorn.me"),
        "hdbits" => Some("hdbits.org"),
        "bhd" => Some("beyond-hd.me"),
        "filelist" => Some("filelist.io"),
        "torrentleech" => Some("torrentleech.org"),
        "ipt" => Some("iptorrents.com"),
        "hdt" => Some("hd-torrents.org"),
        "red" => Some("redacted.sh"),
        "ops" => Some("orpheus.network"),
        "animebytes" => Some("animebytes.tv"),
        _ => None,
    }
}

fn validate_torrent_payload(tracker_key: &str, bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Err(MonarrError::Parse(format!(
            "tracker '{tracker_key}' returned empty .torrent payload"
        )));
    }
    let prefix_len = bytes.len().min(64);
    let prefix = String::from_utf8_lossy(&bytes[..prefix_len]).to_ascii_lowercase();
    let trimmed = prefix.trim_start();
    if trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html")
        || trimmed.starts_with("<head")
    {
        return Err(MonarrError::Parse(format!(
            "tracker '{tracker_key}' returned HTML login/error page instead of bencoded .torrent"
        )));
    }
    if bytes[0] != b'd' {
        return Err(MonarrError::Parse(format!(
            "tracker '{tracker_key}' payload is not a valid bencoded .torrent dictionary"
        )));
    }
    Ok(())
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(val) = trimmed
            .strip_prefix("filename=")
            .or_else(|| trimmed.strip_prefix("filename*="))
        {
            let clean = val
                .trim()
                .trim_start_matches("UTF-8''")
                .trim_matches('"')
                .trim_matches('\'')
                .trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct MockBtnResolver {
        calls: Arc<AtomicUsize>,
        budget: Arc<PersistentHourlyQuotaBudget>,
    }

    #[async_trait]
    impl BtnTorrentIdResolver for MockBtnResolver {
        async fn resolve_btn_torrent_id(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.budget
                .try_acquire(IndexerSearchIntent::RacerAnnounce)
                .await
                .map_err(|msg| MonarrError::Indexer {
                    indexer: "btn-mock".into(),
                    message: msg,
                })?;
            Ok(ResolvedDownloadSpec {
                indexer_id: Some("btn-mock".into()),
                tracker_key: "btn".into(),
                download_url: SecretString::new(format!(
                    "https://broadcasthe.net/torrents.php?action=download&id={torrent_id}"
                )),
                extra_headers: Vec::new(),
                no_proxy: true,
            })
        }
    }

    #[tokio::test]
    async fn racer_btn_resolver_uses_jsonrpc10_shared_resolver_and_fails_closed_without_quota() {
        let http_calls = Arc::new(AtomicUsize::new(0));
        let http_calls_c = Arc::clone(&http_calls);
        let seen_bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_bodies_c = Arc::clone(&seen_bodies);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let calls = Arc::clone(&http_calls_c);
                let bodies = Arc::clone(&seen_bodies_c);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]);
                    if let Some((_, body_str)) = raw.split_once("\r\n\r\n") {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(body_str) {
                            bodies.lock().unwrap().push(val);
                        }
                    }
                    calls.fetch_add(1, Ordering::SeqCst);
                    let resp_body = serde_json::json!({
                        "id": "r1",
                        "result": {
                            "torrents": {
                                "4242": {
                                    "DownloadURL": "https://broadcasthe.net/torrents.php?action=download&id=4242"
                                }
                            }
                        },
                        "error": null
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let secrets = Arc::new(InMemorySecretProvider::new());
        secrets.set("btn.api_key", "btn_api_key_test");

        // 1. Standalone fallback MUST fail closed when neither db nor btn_budget is configured.
        let unbudgeted = RacerAnnounceResolver::new(
            Arc::new(AnnounceSecretCache::new()),
            HttpClientPool::new().unwrap(),
        )
        .with_secret_provider(secrets.clone())
        .with_allow_private_urls(true)
        .with_btn_rpc_endpoint(format!("http://127.0.0.1:{}/", addr.port()));
        let fail_closed_err = unbudgeted
            .resolve_announced_download_url("irc://btn/torrent/4242")
            .await
            .unwrap_err();
        assert!(matches!(fail_closed_err, MonarrError::Policy(_)));
        assert_eq!(http_calls.load(Ordering::SeqCst), 0);

        // 2. Standalone fallback with budget sends JSON-RPC 1.0 (no "jsonrpc" field, string id) and stops at cap.
        let standalone_budget = Arc::new(PersistentHourlyQuotaBudget::in_memory("btn", 1, 0));
        let budgeted = RacerAnnounceResolver::new(
            Arc::new(AnnounceSecretCache::new()),
            HttpClientPool::new().unwrap(),
        )
        .with_secret_provider(secrets.clone())
        .with_btn_budget(Arc::clone(&standalone_budget))
        .with_allow_private_urls(true)
        .with_btn_rpc_endpoint(format!("http://127.0.0.1:{}/", addr.port()));
        let spec = budgeted
            .resolve_announced_download_url("irc://btn/torrent/4242")
            .await
            .unwrap();
        assert_eq!(
            spec.download_url.expose_secret(),
            "https://broadcasthe.net/torrents.php?action=download&id=4242"
        );
        assert_eq!(http_calls.load(Ordering::SeqCst), 1);
        assert_eq!(standalone_budget.remaining(), 0);
        {
            let recorded = seen_bodies.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert!(recorded[0].get("jsonrpc").is_none());
            assert!(recorded[0]
                .get("id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()));
            assert_eq!(
                recorded[0].get("method").and_then(|v| v.as_str()),
                Some("getTorrents")
            );
        }

        // Second call fails closed on exhausted quota with 0 extra HTTP requests.
        let exhausted_err = budgeted
            .resolve_announced_download_url("irc://btn/torrent/4242")
            .await
            .unwrap_err();
        assert!(exhausted_err.to_string().contains("exhausted"));
        assert_eq!(http_calls.load(Ordering::SeqCst), 1);

        // 3. Injected BtnTorrentIdResolver takes precedence over standalone fallback and NEVER falls back on error.
        let shared_budget = Arc::new(PersistentHourlyQuotaBudget::in_memory("btn", 1, 0));
        let mock_calls = Arc::new(AtomicUsize::new(0));
        let mock_resolver: Arc<dyn BtnTorrentIdResolver> = Arc::new(MockBtnResolver {
            calls: Arc::clone(&mock_calls),
            budget: Arc::clone(&shared_budget),
        });
        let slot: BtnTorrentIdResolverSlot =
            Arc::new(tokio::sync::RwLock::new(Some(mock_resolver)));
        let wired = RacerAnnounceResolver::new(
            Arc::new(AnnounceSecretCache::new()),
            HttpClientPool::new().unwrap(),
        )
        .with_secret_provider(secrets.clone())
        .with_btn_rpc_slot(slot)
        .with_btn_budget(Arc::new(PersistentHourlyQuotaBudget::in_memory(
            "btn", 10, 0,
        )))
        .with_allow_private_urls(true)
        .with_btn_rpc_endpoint(format!("http://127.0.0.1:{}/", addr.port()));

        let s1 = wired
            .resolve_announced_download_url("irc://btn/torrent/5001")
            .await
            .unwrap();
        assert_eq!(
            s1.download_url.expose_secret(),
            "https://broadcasthe.net/torrents.php?action=download&id=5001"
        );
        assert_eq!(mock_calls.load(Ordering::SeqCst), 1);
        assert_eq!(http_calls.load(Ordering::SeqCst), 1);

        // When injected resolver fails due to quota exhaustion, standalone fallback must NOT fire.
        let wired_err = wired
            .resolve_announced_download_url("irc://btn/torrent/5002")
            .await
            .unwrap_err();
        assert!(wired_err.to_string().contains("exhausted"));
        assert_eq!(mock_calls.load(Ordering::SeqCst), 2);
        assert_eq!(http_calls.load(Ordering::SeqCst), 1);

        // 4. authkey + passkey direct URL succeeds without calling BtnTorrentIdResolver or spending quota.
        secrets.set("btn.authkey", "ak_direct");
        secrets.set("btn.passkey", "pk_direct");
        let direct = wired
            .resolve_announced_download_url("irc://btn/torrent/5003")
            .await
            .unwrap();
        assert_eq!(
            direct.download_url.expose_secret(),
            "https://broadcasthe.net/torrents.php?action=download&id=5003&authkey=ak_direct&torrent_pass=pk_direct"
        );
        assert_eq!(mock_calls.load(Ordering::SeqCst), 2);
        assert_eq!(http_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resolver_uses_canonical_btn_download_url_guard_against_html_and_hpp() {
        let resolver = RacerAnnounceResolver::new(
            Arc::new(AnnounceSecretCache::new()),
            HttpClientPool::new().unwrap(),
        );

        assert!(resolver
            .resolve_announced_download_url(
                "https://broadcasthe.net/torrents.php?action=download&id=12345&authkey=ak&torrent_pass=tp"
            )
            .await
            .is_ok());

        for unsafe_btn in [
            "https://broadcasthe.net/series.php?id=1&action=download",
            "https://broadcasthe.net/torrents.php?id=12345#action=download",
            "https://broadcasthe.net/torrents.php?action=download&action=browse&id=12345",
            "https://landof.tv/torrents.php?id=99",
            "https://broadcasthe.net/index.php",
        ] {
            let Err(err) = resolver.resolve_announced_download_url(unsafe_btn).await else {
                panic!("expected BTN guard to reject '{unsafe_btn}'");
            };
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for '{unsafe_btn}', got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn auto006_locator_validation_and_tracker_alias_normalization() {
        assert_eq!(normalize_tracker_key("broadcasthe.net"), "btn");
        assert_eq!(normalize_tracker_key("IRC.BROADCASthe.NET."), "btn");
        assert_eq!(normalize_tracker_key("landof.tv"), "btn");
        assert_eq!(normalize_tracker_key("tracker.landof.tv:443"), "btn");
        assert_eq!(normalize_tracker_key("passthepopcorn.me"), "ptp");
        assert_eq!(normalize_tracker_key("please.passthepopcorn.me"), "ptp");
        assert_eq!(normalize_tracker_key("hdbits.org"), "hdbits");
        assert_ne!(normalize_tracker_key("evil-broadcasthe.net"), "btn");
        assert_eq!(canonical_tracker_domain("btn"), Some("broadcasthe.net"));
        assert_eq!(
            canonical_tracker_domain("landof.tv"),
            Some("broadcasthe.net")
        );
        assert_eq!(canonical_tracker_domain("ptp"), Some("passthepopcorn.me"));
        assert_eq!(canonical_tracker_domain("hdbits"), Some("hdbits.org"));

        let secrets = Arc::new(InMemorySecretProvider::new());
        secrets.set("btn.authkey", "SECRET_AK");
        secrets.set("btn.passkey", "SECRET_PK");
        secrets.set("bhd.rss_key", "SECRET_RSS");
        let resolver = RacerAnnounceResolver::new(
            Arc::new(AnnounceSecretCache::new()),
            HttpClientPool::new().unwrap(),
        )
        .with_secret_provider(secrets);

        for bad in [
            "irc://btn/torrent/123&action=details",
            "irc://bhd/torrent/123?slug=../../admin",
            "irc://bhd/torrent/123?slug=.hidden",
            "irc://hdbits.org/torrent/notdigits",
            "irc://broadcasthe.net/hash/0123456789abcdef0123456789abcdef01234567",
            "irc://landof.tv/hash/0123456789abcdef0123456789abcdef01234567",
            "irc://ptp/hash/not-a-40-hex-hash",
        ] {
            let err = resolver
                .resolve_announced_download_url(bad)
                .await
                .expect_err(&format!("expected rejection for '{bad}'"));
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for '{bad}', got {err:?}"
            );
            assert!(!err.to_string().contains("SECRET_"));
        }

        let valid_btn = resolver
            .resolve_announced_download_url("irc://landof.tv/torrent/987654")
            .await
            .unwrap();
        assert_eq!(valid_btn.tracker_key, "btn");
        assert!(assert_safe_btn_download_url(valid_btn.download_url.expose_secret()).is_ok());
    }
}
