//! Prowlarr v1 REST compatibility DTOs, service handlers, and zero-hop internal app sync.
//!
//! Covers `/api/v1/indexer*`, `/api/v1/indexerstats`, `/api/v1/search`, `/api/v1/tag*`,
//! `/api/v1/applications*`, `/api/v1/indexerproxy*`, `/api/v1/notification`,
//! `/api/v1/health`, and `/api/v1/system/status`, plus internal Monarr sync descriptors
//! for Sonarr, Radarr, and CrossSeed without duplicate HTTP hops.

use crate::categories::standard_newznab_categories;
use crate::flaresolverr::IndexerProxyRule;
use crate::telemetry::list_indexer_health_telemetry;
use crate::IndexerHub;
use chrono::{DateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::{
    redact_url_secrets, IndexerSearchIntent, MediaKind, MonarrError, ReleaseCandidate, Result,
    SearchQuery,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use tokio::sync::RwLock;

// ---- Prowlarr v1 Resource DTOs ----

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrFieldResource {
    pub name: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(rename = "type", default)]
    pub field_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrIndexerCategory {
    pub id: u32,
    pub name: String,
    #[serde(default)]
    pub sub_categories: Vec<ProwlarrIndexerCategory>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrIndexerCapabilities {
    pub limits_max: u32,
    pub limits_default: u32,
    pub categories: Vec<ProwlarrIndexerCategory>,
    pub supports_raw_search: bool,
    pub search_params: Vec<String>,
    pub tv_search_params: Vec<String>,
    pub movie_search_params: Vec<String>,
    pub music_search_params: Vec<String>,
    pub book_search_params: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrIndexerResource {
    pub id: i64,
    #[serde(default)]
    pub monarr_id: String,
    pub name: String,
    pub definition_name: String,
    pub implementation: String,
    pub implementation_name: String,
    pub config_contract: String,
    pub protocol: String,
    pub privacy: String,
    pub enable: bool,
    pub redirect: bool,
    pub supports_rss: bool,
    pub supports_search: bool,
    pub supports_redirect: bool,
    pub app_profile_id: i64,
    pub priority: i32,
    pub added: DateTime<Utc>,
    #[serde(default)]
    pub tags: Vec<i64>,
    #[serde(default)]
    pub fields: Vec<ProwlarrFieldResource>,
    pub capabilities: ProwlarrIndexerCapabilities,
    #[serde(default)]
    pub sort_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrIndexerStatusResource {
    pub indexer_id: i64,
    pub monarr_id: String,
    pub initial_failure: Option<DateTime<Utc>>,
    pub most_recent_failure: Option<DateTime<Utc>>,
    pub escalation_level: u32,
    pub disabled_till: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrIndexerStatRow {
    pub indexer_id: i64,
    pub monarr_id: String,
    pub indexer_name: String,
    pub average_response_time: u32,
    pub number_of_queries: u64,
    pub number_of_grabs: u64,
    pub number_of_rss_queries: u64,
    pub number_of_auth_queries: u64,
    pub number_of_failed_queries: u64,
    pub number_of_failed_grabs: u64,
    pub number_of_failed_rss_queries: u64,
    pub number_of_failed_auth_queries: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrIndexerStatsResponse {
    pub indexers: Vec<ProwlarrIndexerStatRow>,
    pub user_agents: Vec<Value>,
    pub hosts: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrSearchQuery {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(rename = "type", default)]
    pub search_type: Option<String>,
    #[serde(default)]
    pub indexer_ids: Vec<String>,
    #[serde(default)]
    pub categories: Vec<u32>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrReleaseResource {
    pub guid: String,
    pub indexer_id: i64,
    pub monarr_indexer_id: String,
    pub indexer: String,
    pub title: String,
    pub sort_title: String,
    pub size: u64,
    pub download_url: String,
    #[serde(default)]
    pub info_hash: Option<String>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub protocol: String,
    pub publish_date: Option<DateTime<Utc>>,
    pub categories: Vec<ProwlarrIndexerCategory>,
    pub indexer_flags: Vec<String>,
    pub imdb_id: Option<u64>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrTagResource {
    #[serde(default)]
    pub id: i64,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProwlarrSyncLevel {
    Disabled,
    AddOnly,
    FullSync,
}

impl Default for ProwlarrSyncLevel {
    fn default() -> Self {
        Self::FullSync
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrApplicationResource {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    #[serde(default = "default_sync_level")]
    pub sync_level: ProwlarrSyncLevel,
    #[serde(default = "default_true")]
    pub enable: bool,
    pub implementation: String,
    #[serde(default)]
    pub implementation_name: String,
    #[serde(default)]
    pub config_contract: String,
    #[serde(default)]
    pub tags: Vec<i64>,
    #[serde(default)]
    pub fields: Vec<ProwlarrFieldResource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrIndexerProxyResource {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    pub implementation: String,
    #[serde(default)]
    pub config_contract: String,
    #[serde(default = "default_true")]
    pub enable: bool,
    #[serde(default)]
    pub tags: Vec<i64>,
    #[serde(default)]
    pub fields: Vec<ProwlarrFieldResource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrNotificationResource {
    #[serde(default)]
    pub id: i64,
    pub name: String,
    pub implementation: String,
    #[serde(default)]
    pub config_contract: String,
    #[serde(default = "default_true")]
    pub enable: bool,
    #[serde(default)]
    pub on_grab: bool,
    #[serde(default)]
    pub on_health_issue: bool,
    #[serde(default)]
    pub tags: Vec<i64>,
    #[serde(default)]
    pub fields: Vec<ProwlarrFieldResource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrHealthResource {
    pub source: String,
    #[serde(rename = "type")]
    pub level: String,
    pub message: String,
    pub wiki_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProwlarrSystemStatusResource {
    pub app_name: String,
    pub version: String,
    pub startup_path: String,
    pub app_data: String,
    pub os_name: String,
    pub branch: String,
    pub authentication: String,
    pub sqlite_version: String,
    pub url_base: String,
    pub start_time: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalConsumerSyncDescriptor {
    pub app: String,
    pub synced_indexers: Vec<InternalSyncedIndexer>,
    pub synced_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalSyncedIndexer {
    pub indexer_id: String,
    pub name: String,
    pub kind: String,
    pub protocol: String,
    pub priority: i32,
    pub enabled: bool,
    pub hunt_enabled: bool,
    pub categories: Vec<u32>,
    pub seed_ratio: Option<f64>,
    pub seed_time_mins: Option<u64>,
    pub internal_torznab_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProwlarrCompatStore {
    #[serde(default = "default_next_id")]
    next_id: i64,
    #[serde(default)]
    tags: Vec<ProwlarrTagResource>,
    #[serde(default)]
    applications: Vec<ProwlarrApplicationResource>,
    #[serde(default)]
    proxies: Vec<ProwlarrIndexerProxyResource>,
    #[serde(default)]
    notifications: Vec<ProwlarrNotificationResource>,
    #[serde(default)]
    indexer_tags: BTreeMap<String, Vec<i64>>,
}

impl Default for ProwlarrCompatStore {
    fn default() -> Self {
        Self {
            next_id: default_next_id(),
            tags: Vec::new(),
            applications: Vec::new(),
            proxies: Vec::new(),
            notifications: Vec::new(),
            indexer_tags: BTreeMap::new(),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_sync_level() -> ProwlarrSyncLevel {
    ProwlarrSyncLevel::FullSync
}
fn default_next_id() -> i64 {
    1
}

const PROWLARR_COMPAT_KV_KEY: &str = "prowlarr_v1_compat_store";

fn stable_numeric_id(raw: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    ((hash & 0x7fff_ffff) as i64).max(1)
}

fn build_prowlarr_categories(cats: &[u32]) -> Vec<ProwlarrIndexerCategory> {
    let all = standard_newznab_categories();
    let mut out = Vec::new();
    for &(pid, pname) in all.iter().filter(|(id, _)| id % 1000 == 0) {
        if !cats.is_empty() && !cats.iter().any(|&c| c / 1000 == pid / 1000) {
            continue;
        }
        let subs = all
            .iter()
            .filter(|(id, _)| *id != pid && id / 1000 == pid / 1000)
            .filter(|(id, _)| cats.is_empty() || cats.contains(id) || cats.contains(&pid))
            .map(|&(sid, sname)| ProwlarrIndexerCategory {
                id: sid,
                name: sname.to_string(),
                sub_categories: Vec::new(),
            })
            .collect();
        out.push(ProwlarrIndexerCategory {
            id: pid,
            name: pname.to_string(),
            sub_categories: subs,
        });
    }
    out
}

/// Prowlarr v1 REST compatibility service + zero-hop internal app sync engine.
#[derive(Clone)]
pub struct ProwlarrCompatService {
    hub: IndexerHub,
    store: std::sync::Arc<RwLock<ProwlarrCompatStore>>,
    started_at: DateTime<Utc>,
}

impl ProwlarrCompatService {
    pub fn new(hub: IndexerHub) -> Self {
        Self {
            hub,
            store: std::sync::Arc::new(RwLock::new(ProwlarrCompatStore::default())),
            started_at: Utc::now(),
        }
    }

    pub async fn load_from_db(&self) -> Result<()> {
        if let Some(raw) = self.hub.db.get_kv(PROWLARR_COMPAT_KV_KEY).await? {
            let loaded: ProwlarrCompatStore = serde_json::from_value(raw)
                .map_err(|e| MonarrError::Database(format!("decode prowlarr store: {e}")))?;
            *self.store.write().await = loaded;
            self.sync_proxies_to_hub().await;
        }
        Ok(())
    }

    async fn persist_store(&self) -> Result<()> {
        let snap = self.store.read().await.clone();
        let val = serde_json::to_value(&snap)
            .map_err(|e| MonarrError::Database(format!("encode prowlarr store: {e}")))?;
        self.hub.db.set_kv(PROWLARR_COMPAT_KV_KEY, &val).await
    }

    async fn sync_proxies_to_hub(&self) {
        let store = self.store.read().await;
        let tag_labels: HashMap<i64, String> =
            store.tags.iter().map(|t| (t.id, t.label.clone())).collect();
        let mut rules = Vec::new();
        for p in &store.proxies {
            let host = p
                .fields
                .iter()
                .find(|f| f.name.eq_ignore_ascii_case("host"))
                .and_then(|f| f.value.as_ref()?.as_str())
                .unwrap_or_default()
                .trim();
            let port = p
                .fields
                .iter()
                .find(|f| f.name.eq_ignore_ascii_case("port"))
                .and_then(|f| f.value.as_ref()?.as_u64())
                .unwrap_or(1080);
            if host.is_empty() {
                continue;
            }
            let scheme = match p.implementation.to_ascii_lowercase().as_str() {
                "socks5" => "socks5h",
                "socks4" => "socks4a",
                _ => "http",
            };
            let proxy_url = if host.contains("://") {
                host.to_string()
            } else {
                format!("{scheme}://{host}:{port}")
            };
            let tags = p
                .tags
                .iter()
                .filter_map(|id| tag_labels.get(id).cloned())
                .collect();
            rules.push(IndexerProxyRule {
                id: format!("prowlarr-proxy-{}", p.id),
                name: p.name.clone(),
                proxy_url,
                tags,
                enabled: p.enable,
            });
        }
        drop(store);
        let mut router = self.hub.proxy_router.write().await;
        *router = crate::flaresolverr::IndexerProxyRouter::new(rules);
    }

    // ---- `/api/v1/indexer*` ----

    pub async fn list_indexers(&self) -> Vec<ProwlarrIndexerResource> {
        let store = self.store.read().await;
        let guard = self.hub.indexers.read().await;
        guard
            .iter()
            .map(|m| {
                let tags = store
                    .indexer_tags
                    .get(&m.cfg.id)
                    .cloned()
                    .unwrap_or_default();
                let impl_name = m
                    .implementation
                    .clone()
                    .unwrap_or_else(|| m.client.kind_label().to_string());
                ProwlarrIndexerResource {
                    id: stable_numeric_id(&m.cfg.id),
                    monarr_id: m.cfg.id.clone(),
                    name: m.cfg.name.clone(),
                    definition_name: m.client.kind_label().to_string(),
                    implementation: impl_name.clone(),
                    implementation_name: impl_name,
                    config_contract: format!("{}Settings", m.client.kind_label()),
                    protocol: m.protocol.clone(),
                    privacy: m.privacy.clone().unwrap_or_else(|| "private".to_string()),
                    enable: m.cfg.enabled,
                    redirect: false,
                    supports_rss: m.capabilities.rss_enabled,
                    supports_search: m.searchable,
                    supports_redirect: false,
                    app_profile_id: 1,
                    priority: m.cfg.priority,
                    added: Utc::now(),
                    tags,
                    fields: vec![ProwlarrFieldResource {
                        name: "baseUrl".to_string(),
                        label: Some("Base URL".to_string()),
                        value: Some(Value::String(redact_url_secrets(&m.cfg.url))),
                        field_type: Some("textbox".to_string()),
                    }],
                    capabilities: ProwlarrIndexerCapabilities {
                        limits_max: 250,
                        limits_default: 100,
                        categories: build_prowlarr_categories(&m.cfg.categories),
                        supports_raw_search: true,
                        search_params: vec!["q".into()],
                        tv_search_params: vec![
                            "q".into(),
                            "tvdbId".into(),
                            "season".into(),
                            "ep".into(),
                        ],
                        movie_search_params: vec!["q".into(), "imdbId".into(), "tmdbId".into()],
                        music_search_params: vec!["q".into()],
                        book_search_params: vec!["q".into()],
                    },
                    sort_name: m.cfg.name.to_ascii_lowercase(),
                }
            })
            .collect()
    }

    pub async fn get_indexer(&self, id_or_num: &str) -> Option<ProwlarrIndexerResource> {
        let num = id_or_num.parse::<i64>().ok();
        self.list_indexers()
            .await
            .into_iter()
            .find(|ix| ix.monarr_id == id_or_num || num == Some(ix.id))
    }

    pub async fn upsert_indexer_from_config(&self, cfg: IndexerConfig) -> ProwlarrIndexerResource {
        let fallback_cfg = cfg.clone();
        let id = self.hub.upsert_runtime_indexer(cfg).await;
        if let Some(res) = self.get_indexer(&id).await {
            return res;
        }
        // Defensive fallback if the indexer was removed concurrently between upsert and read.
        let label = format!("{:?}", fallback_cfg.kind);
        ProwlarrIndexerResource {
            id: stable_numeric_id(&id),
            monarr_id: id,
            name: fallback_cfg.name.clone(),
            definition_name: label.clone(),
            implementation: label.clone(),
            implementation_name: label.clone(),
            config_contract: format!("{label}Settings"),
            protocol: "torrent".to_string(),
            privacy: "private".to_string(),
            enable: fallback_cfg.enabled,
            redirect: false,
            supports_rss: fallback_cfg.enabled,
            supports_search: fallback_cfg.enabled,
            supports_redirect: false,
            app_profile_id: 1,
            priority: fallback_cfg.priority,
            added: Utc::now(),
            tags: Vec::new(),
            fields: vec![ProwlarrFieldResource {
                name: "baseUrl".to_string(),
                label: Some("Base URL".to_string()),
                value: Some(Value::String(redact_url_secrets(&fallback_cfg.url))),
                field_type: Some("textbox".to_string()),
            }],
            capabilities: ProwlarrIndexerCapabilities {
                limits_max: 250,
                limits_default: 100,
                categories: build_prowlarr_categories(&fallback_cfg.categories),
                supports_raw_search: true,
                search_params: vec!["q".into()],
                tv_search_params: vec!["q".into(), "tvdbId".into(), "season".into(), "ep".into()],
                movie_search_params: vec!["q".into(), "imdbId".into(), "tmdbId".into()],
                music_search_params: vec!["q".into()],
                book_search_params: vec!["q".into()],
            },
            sort_name: fallback_cfg.name.to_ascii_lowercase(),
        }
    }

    pub async fn delete_indexer(&self, id_or_num: &str) -> bool {
        if let Some(ix) = self.get_indexer(id_or_num).await {
            return self.hub.remove_runtime_indexer(&ix.monarr_id).await;
        }
        false
    }

    pub async fn test_indexer(&self, id_or_num: &str) -> Result<String> {
        let ix = self
            .get_indexer(id_or_num)
            .await
            .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id_or_num}' not found")))?;
        self.hub.test_indexer(&ix.monarr_id).await
    }

    pub async fn list_indexer_statuses(&self) -> Vec<ProwlarrIndexerStatusResource> {
        self.hub
            .list_status()
            .await
            .into_iter()
            .filter(|s| s.consecutive_failures > 0 || s.circuit_open_until.is_some())
            .map(|s| ProwlarrIndexerStatusResource {
                indexer_id: stable_numeric_id(&s.id),
                monarr_id: s.id,
                initial_failure: None,
                most_recent_failure: None,
                escalation_level: s.consecutive_failures,
                disabled_till: s.circuit_open_until,
                last_error: s.last_error,
            })
            .collect()
    }

    // ---- `/api/v1/indexerstats` ----

    pub async fn get_indexer_stats(&self) -> Result<ProwlarrIndexerStatsResponse> {
        let rows = list_indexer_health_telemetry(&self.hub.db).await?;
        let by_id: HashMap<String, _> = rows
            .into_iter()
            .map(|r| (r.indexer_id.clone(), r))
            .collect();
        let guard = self.hub.indexers.read().await;
        let indexers = guard
            .iter()
            .map(|m| {
                let r = by_id.get(&m.cfg.id);
                ProwlarrIndexerStatRow {
                    indexer_id: stable_numeric_id(&m.cfg.id),
                    monarr_id: m.cfg.id.clone(),
                    indexer_name: m.cfg.name.clone(),
                    average_response_time: m
                        .latency
                        .avg_ms()
                        .or_else(|| r.map(|h| h.avg_response_ms))
                        .unwrap_or(0),
                    number_of_queries: r.map(|h| h.total_requests).unwrap_or(0),
                    number_of_grabs: r.map(|h| h.total_grabs).unwrap_or(0),
                    number_of_rss_queries: 0,
                    number_of_auth_queries: 0,
                    number_of_failed_queries: r.map(|h| h.total_errors).unwrap_or(0),
                    number_of_failed_grabs: 0,
                    number_of_failed_rss_queries: 0,
                    number_of_failed_auth_queries: 0,
                }
            })
            .collect();
        Ok(ProwlarrIndexerStatsResponse {
            indexers,
            user_agents: Vec::new(),
            hosts: Vec::new(),
        })
    }

    // ---- `/api/v1/search` ----

    pub async fn search(&self, q: &ProwlarrSearchQuery) -> Vec<ProwlarrReleaseResource> {
        let kind = match q
            .search_type
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("tvsearch") | Some("tv") => Some(MediaKind::Tv),
            Some("movie") => Some(MediaKind::Movie),
            Some("music") => Some(MediaKind::Music),
            Some("book") => Some(MediaKind::Book),
            _ => None,
        };
        let query = SearchQuery {
            text: q.query.clone(),
            kind,
            categories: q.categories.clone(),
            indexer_ids: q.indexer_ids.clone(),
            limit: q.limit,
            ..Default::default()
        };
        let report = self
            .hub
            .search_with_intent(&query, IndexerSearchIntent::Interactive)
            .await;
        let offset = q.offset.unwrap_or(0);
        let limit = q.limit.unwrap_or(100).min(250);
        report
            .results
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(candidate_to_prowlarr_release)
            .collect()
    }

    // ---- `/api/v1/tag*` ----

    pub async fn list_tags(&self) -> Vec<ProwlarrTagResource> {
        self.store.read().await.tags.clone()
    }

    pub async fn create_tag(&self, label: &str) -> Result<ProwlarrTagResource> {
        let mut store = self.store.write().await;
        if let Some(existing) = store
            .tags
            .iter()
            .find(|t| t.label.eq_ignore_ascii_case(label.trim()))
        {
            return Ok(existing.clone());
        }
        let id = store.next_id;
        store.next_id += 1;
        let tag = ProwlarrTagResource {
            id,
            label: label.trim().to_string(),
        };
        store.tags.push(tag.clone());
        drop(store);
        self.persist_store().await?;
        Ok(tag)
    }

    pub async fn delete_tag(&self, id: i64) -> Result<bool> {
        let mut store = self.store.write().await;
        let before = store.tags.len();
        store.tags.retain(|t| t.id != id);
        let removed = store.tags.len() != before;
        if removed {
            for tags in store.indexer_tags.values_mut() {
                tags.retain(|t| *t != id);
            }
            drop(store);
            self.persist_store().await?;
        }
        Ok(removed)
    }

    // ---- `/api/v1/applications*` & Zero-Hop Internal Sync ----

    pub async fn list_applications(&self) -> Vec<ProwlarrApplicationResource> {
        self.store.read().await.applications.clone()
    }

    pub async fn upsert_application(
        &self,
        mut app: ProwlarrApplicationResource,
    ) -> Result<ProwlarrApplicationResource> {
        let mut store = self.store.write().await;
        if app.id <= 0 {
            app.id = store.next_id;
            store.next_id += 1;
        } else {
            store.applications.retain(|a| a.id != app.id);
        }
        store.applications.push(app.clone());
        drop(store);
        self.persist_store().await?;
        Ok(app)
    }

    pub async fn delete_application(&self, id: i64) -> Result<bool> {
        let mut store = self.store.write().await;
        let before = store.applications.len();
        store.applications.retain(|a| a.id != id);
        let removed = store.applications.len() != before;
        if removed {
            drop(store);
            self.persist_store().await?;
        }
        Ok(removed)
    }

    /// Build zero-network-hop internal sync snapshot for Monarr's Sonarr, Radarr, and CrossSeed modules.
    pub async fn build_internal_sync_descriptors(
        &self,
    ) -> Result<Vec<InternalConsumerSyncDescriptor>> {
        let native_meta = crate::telemetry::list_native_indexer_telemetry(&self.hub.db).await?;
        let guard = self.hub.indexers.read().await;
        let now = Utc::now();

        let make_list = |kind_filter: Option<MediaKind>| -> Vec<InternalSyncedIndexer> {
            guard
                .iter()
                .filter(|m| m.cfg.enabled && m.searchable)
                .filter(|m| {
                    kind_filter.is_none_or(|k| {
                        m.capabilities.supported_kinds.is_empty()
                            || m.capabilities.supported_kinds.contains(&k)
                    })
                })
                .map(|m| {
                    let nt = native_meta.get(&m.cfg.id);
                    InternalSyncedIndexer {
                        indexer_id: m.cfg.id.clone(),
                        name: m.cfg.name.clone(),
                        kind: m.client.kind_label().to_string(),
                        protocol: m.protocol.clone(),
                        priority: m.cfg.priority,
                        enabled: m.cfg.enabled,
                        hunt_enabled: m.capabilities.hunt_enabled,
                        categories: m.cfg.categories.clone(),
                        seed_ratio: m.cfg.seed_ratio.or_else(|| nt.and_then(|v| v.seed_ratio)),
                        seed_time_mins: m
                            .cfg
                            .seed_time_mins
                            .or_else(|| nt.and_then(|v| v.seed_time_mins)),
                        internal_torznab_path: format!("/torznab/{}/api", m.cfg.id),
                    }
                })
                .collect()
        };

        Ok(vec![
            InternalConsumerSyncDescriptor {
                app: "sonarr".to_string(),
                synced_indexers: make_list(Some(MediaKind::Tv)),
                synced_at: now,
            },
            InternalConsumerSyncDescriptor {
                app: "radarr".to_string(),
                synced_indexers: make_list(Some(MediaKind::Movie)),
                synced_at: now,
            },
            InternalConsumerSyncDescriptor {
                app: "cross_seed".to_string(),
                synced_indexers: make_list(None),
                synced_at: now,
            },
        ])
    }

    // ---- `/api/v1/indexerproxy*` ----

    pub async fn list_proxies(&self) -> Vec<ProwlarrIndexerProxyResource> {
        self.store.read().await.proxies.clone()
    }

    pub async fn upsert_proxy(
        &self,
        mut proxy: ProwlarrIndexerProxyResource,
    ) -> Result<ProwlarrIndexerProxyResource> {
        let mut store = self.store.write().await;
        if proxy.id <= 0 {
            proxy.id = store.next_id;
            store.next_id += 1;
        } else {
            store.proxies.retain(|p| p.id != proxy.id);
        }
        store.proxies.push(proxy.clone());
        drop(store);
        self.persist_store().await?;
        self.sync_proxies_to_hub().await;
        Ok(proxy)
    }

    pub async fn delete_proxy(&self, id: i64) -> Result<bool> {
        let mut store = self.store.write().await;
        let before = store.proxies.len();
        store.proxies.retain(|p| p.id != id);
        let removed = store.proxies.len() != before;
        if removed {
            drop(store);
            self.persist_store().await?;
            self.sync_proxies_to_hub().await;
        }
        Ok(removed)
    }

    // ---- `/api/v1/notification` ----

    pub async fn list_notifications(&self) -> Vec<ProwlarrNotificationResource> {
        self.store.read().await.notifications.clone()
    }

    pub async fn upsert_notification(
        &self,
        mut notif: ProwlarrNotificationResource,
    ) -> Result<ProwlarrNotificationResource> {
        let mut store = self.store.write().await;
        if notif.id <= 0 {
            notif.id = store.next_id;
            store.next_id += 1;
        } else {
            store.notifications.retain(|n| n.id != notif.id);
        }
        store.notifications.push(notif.clone());
        drop(store);
        self.persist_store().await?;
        Ok(notif)
    }

    pub async fn delete_notification(&self, id: i64) -> Result<bool> {
        let mut store = self.store.write().await;
        let before = store.notifications.len();
        store.notifications.retain(|n| n.id != id);
        let removed = store.notifications.len() != before;
        if removed {
            drop(store);
            self.persist_store().await?;
        }
        Ok(removed)
    }

    // ---- `/api/v1/health` & `/api/v1/system/status` ----

    pub async fn list_health(&self) -> Vec<ProwlarrHealthResource> {
        self.hub
            .list_status()
            .await
            .into_iter()
            .filter_map(|s| {
                if s.circuit_open_until.is_some() || s.consecutive_failures >= 2 {
                    Some(ProwlarrHealthResource {
                        source: format!("IndexerHealthCheck ({})", s.name),
                        level: if s.circuit_open_until.is_some() {
                            "error".to_string()
                        } else {
                            "warning".to_string()
                        },
                        message: s
                            .last_error
                            .unwrap_or_else(|| "Indexer experiencing repeated failures".into()),
                        wiki_url: None,
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn system_status(&self) -> ProwlarrSystemStatusResource {
        ProwlarrSystemStatusResource {
            app_name: "Monarr (Prowlarr v1 Compat)".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            startup_path: "/".to_string(),
            app_data: "/data".to_string(),
            os_name: std::env::consts::OS.to_string(),
            branch: "main".to_string(),
            authentication: "apiKey".to_string(),
            sqlite_version: "3".to_string(),
            url_base: "".to_string(),
            start_time: self.started_at,
        }
    }
}

fn candidate_to_prowlarr_release(c: ReleaseCandidate) -> ProwlarrReleaseResource {
    let mut flags = Vec::new();
    if c.is_freeleech {
        flags.push("freeleech".to_string());
    }
    if c.upload_volume_factor >= 2.0 {
        flags.push("double_upload".to_string());
    }
    if c.extra.get("internal").is_some_and(|v| v == "true") {
        flags.push("internal".to_string());
    }
    let imdb_num = c
        .imdb_id
        .as_deref()
        .and_then(|s| s.trim().trim_start_matches("tt").parse::<u64>().ok());

    ProwlarrReleaseResource {
        guid: format!("{}:{}", c.indexer_id, c.id),
        indexer_id: stable_numeric_id(&c.indexer_id),
        monarr_indexer_id: c.indexer_id,
        indexer: c.indexer_name,
        title: c.title.clone(),
        sort_title: c.title.to_ascii_lowercase(),
        size: c.size_bytes,
        download_url: redact_url_secrets(&c.download_url),
        info_hash: c.info_hash,
        seeders: c.seeders,
        leechers: c.leechers,
        protocol: c.protocol,
        publish_date: c.published_at,
        categories: c
            .categories
            .into_iter()
            .map(|id| ProwlarrIndexerCategory {
                id,
                name: format!("Cat {id}"),
                sub_categories: Vec::new(),
            })
            .collect(),
        indexer_flags: flags,
        imdb_id: imdb_num,
        tmdb_id: c.tmdb_id,
        tvdb_id: c.tvdb_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::IndexerKind;
    use monarr_core::{EventBus, SecretString};
    use monarr_db::Database;

    #[tokio::test]
    async fn prowlarr_v1_compat_crud_stats_and_zero_hop_internal_sync() {
        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(
            &[
                IndexerConfig {
                    id: "btn-native".into(),
                    name: "BTN".into(),
                    kind: IndexerKind::BtnJsonRpc,
                    url: "https://api.broadcasthe.net/".into(),
                    api_key: Some(SecretString::new("btn_secret_key")),
                    categories: vec![5000],
                    seed_ratio: Some(1.0),
                    seed_time_mins: Some(1440),
                    ..Default::default()
                },
                IndexerConfig {
                    id: "ptp-native".into(),
                    name: "PTP".into(),
                    kind: IndexerKind::Ptp,
                    url: "https://passthepopcorn.me".into(),
                    api_user: Some(SecretString::new("u1")),
                    api_key: Some(SecretString::new("k1")),
                    categories: vec![2000],
                    ..Default::default()
                },
            ],
            db,
            EventBus::default(),
        )
        .unwrap();

        let svc = ProwlarrCompatService::new(hub.clone());
        let list = svc.list_indexers().await;
        assert_eq!(list.len(), 2);

        let tag = svc.create_tag("public-proxy").await.unwrap();
        assert_eq!(tag.label, "public-proxy");

        let proxy = svc
            .upsert_proxy(ProwlarrIndexerProxyResource {
                id: 0,
                name: "LocalSocks".into(),
                implementation: "Socks5".into(),
                config_contract: "Socks5Settings".into(),
                enable: true,
                tags: vec![tag.id],
                fields: vec![
                    ProwlarrFieldResource {
                        name: "host".into(),
                        label: None,
                        value: Some(Value::String("10.0.0.5".into())),
                        field_type: None,
                    },
                    ProwlarrFieldResource {
                        name: "port".into(),
                        label: None,
                        value: Some(serde_json::json!(1080)),
                        field_type: None,
                    },
                ],
            })
            .await
            .unwrap();
        assert_eq!(proxy.id, 2);

        // Reload into fresh service instance to verify SQLite persistence.
        let svc2 = ProwlarrCompatService::new(hub);
        svc2.load_from_db().await.unwrap();
        assert_eq!(svc2.list_tags().await.len(), 1);
        assert_eq!(svc2.list_proxies().await.len(), 1);

        let stats = svc2.get_indexer_stats().await.unwrap();
        assert_eq!(stats.indexers.len(), 2);

        let sync = svc2.build_internal_sync_descriptors().await.unwrap();
        let sonarr = sync.iter().find(|s| s.app == "sonarr").unwrap();
        assert_eq!(sonarr.synced_indexers.len(), 1);
        assert_eq!(sonarr.synced_indexers[0].indexer_id, "btn-native");
        assert_eq!(sonarr.synced_indexers[0].seed_time_mins, Some(1440));
        let radarr = sync.iter().find(|s| s.app == "radarr").unwrap();
        assert_eq!(radarr.synced_indexers.len(), 1);
        assert_eq!(radarr.synced_indexers[0].indexer_id, "ptp-native");
    }
}
