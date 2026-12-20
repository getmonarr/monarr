//! Prowlarr v1 REST compatibility DTOs, service handlers, and zero-hop internal app sync.
//!
//! Covers `/api/v1/indexer*`, `/api/v1/indexerstats`, `/api/v1/search`, `/api/v1/tag*`,
//! `/api/v1/applications*`, `/api/v1/indexerproxy*`, `/api/v1/notification`,
//! `/api/v1/health`, and `/api/v1/system/status`, plus internal Monarr sync descriptors
//! for Sonarr, Radarr, and CrossSeed without duplicate HTTP hops.

use crate::categories::standard_newznab_categories;
use crate::flaresolverr::IndexerProxyRule;
use crate::IndexerHub;
use chrono::{DateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::{
    prowlarr_stable_id, redact_url_secrets, IndexerSearchIntent, MediaKind, MonarrError,
    ReleaseCandidate, Result, SearchQuery,
};
use monarr_core::{IndexerResource as Kind, IndexerResourceAction as Action, SecretVault};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub monarr_id: String,
    pub indexer_name: String,
    pub average_response_time: u32,
    #[serde(default)]
    pub average_grab_response_time: u32,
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
    AddRemove,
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

fn default_true() -> bool {
    true
}
fn default_sync_level() -> ProwlarrSyncLevel {
    ProwlarrSyncLevel::FullSync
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
    vault: Option<SecretVault>,
    started_at: DateTime<Utc>,
}

impl ProwlarrCompatService {
    pub fn new(hub: IndexerHub) -> Self {
        Self {
            hub,
            vault: None,
            started_at: Utc::now(),
        }
    }

    /// Configure the SDK with the daemon's persistent vault for configuration
    /// access. Clients without a vault may still inspect status and search.
    pub fn with_vault(hub: IndexerHub, vault: SecretVault) -> Self {
        Self {
            vault: Some(vault),
            ..Self::new(hub)
        }
    }

    pub async fn load_from_db(&self) -> Result<()> {
        self.resource(Kind::Tag, Action::List).await.map(|_| ())
    }

    async fn resource(&self, kind: Kind, action: Action) -> Result<Value> {
        let vault = self
            .vault
            .as_ref()
            .ok_or_else(|| policy_error("a persistent indexer vault is required"))?;
        self.hub.indexer_resource(vault, kind, action).await
    }

    async fn list<T: serde::de::DeserializeOwned>(&self, kind: Kind) -> Vec<T> {
        self.resource(kind, Action::List)
            .await
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    async fn upsert<T: serde::de::DeserializeOwned>(
        &self,
        kind: Kind,
        value: impl Serialize,
    ) -> Result<T> {
        let mut body = serde_json::to_value(value).map_err(|_| policy_error("invalid resource"))?;
        let action = if let Some(id) = body["id"].as_i64().filter(|id| *id > 0) {
            let current = self.resource(kind, Action::Read(id)).await?;
            body["revision"] = current["revision"].clone();
            Action::Replace(id, body)
        } else {
            Action::Create(body)
        };
        serde_json::from_value(self.resource(kind, action).await?)
            .map_err(|_| policy_error("invalid saved resource"))
    }

    async fn delete(&self, kind: Kind, id: i64) -> Result<bool> {
        let current = match self.resource(kind, Action::Read(id)).await {
            Err(MonarrError::NotFound(_)) => return Ok(false),
            result => result?,
        };
        self.resource(
            kind,
            Action::Delete(id, current["revision"].as_u64().unwrap_or(0)),
        )
        .await?;
        Ok(true)
    }

    // ---- `/api/v1/indexer*` ----

    pub async fn list_indexers(&self) -> Vec<ProwlarrIndexerResource> {
        let guard = self.hub.indexers.read().await;
        guard
            .iter()
            .map(|m| {
                let tags = self.hub.status_tags(&m.cfg);
                let impl_name = m
                    .implementation
                    .clone()
                    .unwrap_or_else(|| m.client.kind_label().to_string());
                ProwlarrIndexerResource {
                    id: prowlarr_stable_id(&m.cfg.id),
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
                    supports_rss: m.cfg.enabled && m.capabilities.rss_enabled,
                    supports_search: m.cfg.enabled && m.searchable,
                    supports_redirect: false,
                    app_profile_id: 1,
                    priority: m.cfg.priority,
                    added: Utc::now(),
                    tags,
                    fields: {
                        let mut fields = vec![
                            ProwlarrFieldResource {
                                name: "baseUrl".to_string(),
                                label: Some("Base URL".to_string()),
                                value: Some(Value::String(redact_url_secrets(&m.cfg.url))),
                                field_type: Some("textbox".to_string()),
                            },
                            ProwlarrFieldResource {
                                name: "requestsPerMinute".to_string(),
                                label: Some("Requests Per Minute".to_string()),
                                value: Some(Value::from(m.cfg.requests_per_minute)),
                                field_type: Some("number".to_string()),
                            },
                            ProwlarrFieldResource {
                                name: "burst".to_string(),
                                label: Some("Burst Limit".to_string()),
                                value: Some(Value::from(m.cfg.burst)),
                                field_type: Some("number".to_string()),
                            },
                            ProwlarrFieldResource {
                                name: "maxQueriesPerHour".to_string(),
                                label: Some("Max Queries Per Hour".to_string()),
                                value: Some(Value::from(m.capabilities.max_queries_per_hour)),
                                field_type: Some("number".to_string()),
                            },
                            ProwlarrFieldResource {
                                name: "interactiveReserve".to_string(),
                                label: Some("Interactive Reserve".to_string()),
                                value: Some(Value::from(m.capabilities.interactive_reserve)),
                                field_type: Some("number".to_string()),
                            },
                            ProwlarrFieldResource {
                                name: "huntEnabled".to_string(),
                                label: Some("Backlog Hunt Enabled".to_string()),
                                value: Some(Value::Bool(m.capabilities.hunt_enabled)),
                                field_type: Some("checkbox".to_string()),
                            },
                            ProwlarrFieldResource {
                                name: "flaresolverrEnabled".to_string(),
                                label: Some("FlareSolverr Enabled".to_string()),
                                value: Some(Value::Bool(m.cfg.flaresolverr_enabled)),
                                field_type: Some("checkbox".to_string()),
                            },
                        ];
                        for (ek, ev) in &m.cfg.extra_params {
                            if !crate::is_sensitive_extra_param_key(ek)
                                && ek != "cardigann_yaml"
                                && ek != "cardigann_def_id"
                            {
                                fields.push(ProwlarrFieldResource {
                                    name: ek.clone(),
                                    label: Some(ek.clone()),
                                    value: Some(Value::String(monarr_core::redact_embedded_urls(
                                        ev,
                                    ))),
                                    field_type: Some("textbox".to_string()),
                                });
                            }
                        }
                        fields
                    },
                    capabilities: {
                        let kinds = if !m.capabilities.supported_kinds.is_empty() {
                            m.capabilities.supported_kinds.clone()
                        } else {
                            crate::infer_supported_kinds(&m.cfg.categories)
                        };
                        let schemes = &m.capabilities.supported_id_schemes;
                        let fallback_ids = schemes.is_empty();
                        let supports_kind = |k: MediaKind| kinds.is_empty() || kinds.contains(&k);
                        let tv_search_params = if supports_kind(MediaKind::Tv) {
                            let mut p = vec!["q".into(), "season".into(), "ep".into()];
                            if schemes.contains(&monarr_core::ExternalIdScheme::Tvdb)
                                || fallback_ids
                            {
                                p.push("tvdbId".into());
                            }
                            if schemes.contains(&monarr_core::ExternalIdScheme::Imdb)
                                || fallback_ids
                            {
                                p.push("imdbId".into());
                            }
                            if schemes.contains(&monarr_core::ExternalIdScheme::Tmdb)
                                || fallback_ids
                            {
                                p.push("tmdbId".into());
                            }
                            if schemes.contains(&monarr_core::ExternalIdScheme::TvMaze) {
                                p.push("rid".into());
                            }
                            p
                        } else {
                            Vec::new()
                        };
                        let movie_search_params = if supports_kind(MediaKind::Movie) {
                            let mut p = vec!["q".into()];
                            if schemes.contains(&monarr_core::ExternalIdScheme::Imdb)
                                || fallback_ids
                            {
                                p.push("imdbId".into());
                            }
                            if schemes.contains(&monarr_core::ExternalIdScheme::Tmdb)
                                || fallback_ids
                            {
                                p.push("tmdbId".into());
                            }
                            p
                        } else {
                            Vec::new()
                        };
                        ProwlarrIndexerCapabilities {
                            limits_max: 250,
                            limits_default: 100,
                            categories: build_prowlarr_categories(&m.cfg.categories),
                            supports_raw_search: true,
                            search_params: vec!["q".into()],
                            tv_search_params,
                            movie_search_params,
                            music_search_params: if supports_kind(MediaKind::Music) {
                                vec!["q".into()]
                            } else {
                                Vec::new()
                            },
                            book_search_params: if supports_kind(MediaKind::Book) {
                                vec!["q".into()]
                            } else {
                                Vec::new()
                            },
                        }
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
            id: prowlarr_stable_id(&id),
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
                indexer_id: prowlarr_stable_id(&s.id),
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
        self.hub.provider_stats(Default::default(), true).await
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
        let offset = q.offset.unwrap_or(0);
        let limit = q.limit.unwrap_or(100).min(250);
        let fetch_limit = q
            .limit
            .map(|l| l.saturating_add(offset).min(250 + offset).min(1000));
        let query = SearchQuery {
            text: q.query.clone(),
            kind,
            categories: q.categories.clone(),
            indexer_ids: q.indexer_ids.clone(),
            limit: fetch_limit,
            ..Default::default()
        };
        let report = self
            .hub
            .search_with_intent(&query, IndexerSearchIntent::Interactive)
            .await;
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
        self.list(Kind::Tag).await
    }

    pub async fn create_tag(&self, label: &str) -> Result<ProwlarrTagResource> {
        self.upsert(Kind::Tag, serde_json::json!({"label":label}))
            .await
    }

    pub async fn delete_tag(&self, id: i64) -> Result<bool> {
        self.delete(Kind::Tag, id).await
    }

    pub async fn list_applications(&self) -> Vec<ProwlarrApplicationResource> {
        self.list(Kind::Application).await
    }

    pub async fn upsert_application(
        &self,
        app: ProwlarrApplicationResource,
    ) -> Result<ProwlarrApplicationResource> {
        self.upsert(Kind::Application, app).await
    }

    pub async fn delete_application(&self, id: i64) -> Result<bool> {
        self.delete(Kind::Application, id).await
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
        self.list(Kind::Proxy).await
    }

    pub async fn upsert_proxy(
        &self,
        proxy: ProwlarrIndexerProxyResource,
    ) -> Result<ProwlarrIndexerProxyResource> {
        self.upsert(Kind::Proxy, proxy).await
    }

    pub async fn delete_proxy(&self, id: i64) -> Result<bool> {
        self.delete(Kind::Proxy, id).await
    }

    pub async fn list_notifications(&self) -> Vec<ProwlarrNotificationResource> {
        self.list(Kind::Notification).await
    }

    pub async fn upsert_notification(
        &self,
        notif: ProwlarrNotificationResource,
    ) -> Result<ProwlarrNotificationResource> {
        self.upsert(Kind::Notification, notif).await
    }

    pub async fn delete_notification(&self, id: i64) -> Result<bool> {
        self.delete(Kind::Notification, id).await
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
        indexer_id: prowlarr_stable_id(&c.indexer_id),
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

// Runtime projections are compiled from the encrypted database snapshot. They
// contain credentials, so deliberately implement neither Debug nor Serialize.
#[derive(Default)]
pub(super) struct ResourceProjection {
    pub(super) revision: u64,
    tags: BTreeMap<i64, String>,
    assignments: BTreeMap<String, Vec<i64>>,
    applications: BTreeMap<i64, Value>,
    proxies: crate::flaresolverr::IndexerProxyRouter,
}

fn resource_field<'a>(row: &'a Value, key: &str) -> Option<&'a Value> {
    row["fields"]
        .as_array()?
        .iter()
        .find(|f| {
            f["name"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(key))
        })?
        .get("value")
}

fn policy_error(message: &str) -> MonarrError {
    MonarrError::Policy(message.into())
}

fn resource_tags(row: &Value) -> Result<Vec<i64>> {
    row.get("tags")
        .map(|tags| serde_json::from_value(tags.clone()))
        .transpose()
        .map_err(|_| policy_error("invalid resource tags"))
        .map(Option::unwrap_or_default)
}

fn application_categories(row: &Value) -> Result<Vec<u32>> {
    let fallback = match row["implementation"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "sonarr" => vec![5000],
        "radarr" => vec![2000],
        "lidarr" => vec![3000],
        "readarr" => vec![7000, 3030],
        _ => vec![],
    };
    let Some(raw) = resource_field(row, "syncCategories") else {
        return Ok(fallback);
    };
    let categories: Vec<u32> = serde_json::from_value(raw.clone())
        .map_err(|_| policy_error("invalid application categories"))?;
    if categories.is_empty()
        || categories
            .iter()
            .any(|&id| id == 0 || (6000..7000).contains(&id))
    {
        return Err(policy_error("empty or restricted application categories"));
    }
    Ok(categories)
}

fn application_mode(row: &Value) -> Result<&'static str> {
    if row["enable"] == false {
        return Ok("disabled");
    }
    match row["syncLevel"]
        .as_str()
        .unwrap_or("disabled")
        .to_ascii_lowercase()
        .as_str()
    {
        "disabled" => Ok("disabled"),
        "addonly" => Ok("addOnly"),
        "addremove" => Ok("addRemove"),
        "fullsync" => Ok("fullSync"),
        _ => Err(policy_error("unsupported application sync level")),
    }
}

fn resource_proxy(row: &Value) -> Result<String> {
    let scheme = match row["implementation"]
        .as_str()
        .unwrap_or("http")
        .to_ascii_lowercase()
        .as_str()
    {
        "http" | "httpproxy" => "http",
        "https" => "https",
        "socks5" | "socks5h" | "socks5proxy" => "socks5h",
        "socks4" | "socks4a" | "socks4proxy" => "socks4a",
        _ => return Err(policy_error("unsupported indexer proxy")),
    };
    let invalid = || policy_error("invalid indexer proxy");
    let host = resource_field(row, "host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|host| !host.is_empty() && !host.contains(['@', '/', '?', '#', '\\']))
        .ok_or_else(invalid)?;
    // The resource stores the host separately from its port. Brackets
    // belong to the URI authority, so accept either spelling of an IPv6 IP.
    let literal = host
        .parse::<std::net::Ipv6Addr>()
        .ok()
        .map(|ip| format!("[{ip}]"));
    let host = literal.as_deref().unwrap_or(host);
    let port = resource_field(row, "port")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .filter(|n| (1..=65535).contains(n))
        .ok_or_else(invalid)?;
    let mut endpoint =
        crate::validate_proxy_url(&format!("{scheme}://{host}:{port}")).map_err(|_| invalid())?;
    // The resource fields are raw credentials. URL setters preserve percent
    // escapes, which the proxy transport decodes before constructing Basic auth.
    for key in ["username", "password"] {
        if resource_field(row, key).is_some_and(|v| !v.is_null() && !v.is_string()) {
            return Err(invalid());
        }
    }
    if let Some(user) = resource_field(row, "username").and_then(Value::as_str) {
        if matches!(scheme, "http" | "https") && user.contains(':') {
            return Err(invalid());
        }
        endpoint
            .set_username(&user.replace('%', "%25"))
            .map_err(|_| invalid())?;
    }
    if let Some(password) = resource_field(row, "password").and_then(Value::as_str) {
        endpoint
            .set_password(Some(&password.replace('%', "%25")))
            .map_err(|_| invalid())?;
    }
    crate::validate_proxy_url(endpoint.as_str()).map_err(|_| invalid())?;
    reqwest::Proxy::all(endpoint.as_str()).map_err(|_| invalid())?;
    Ok(endpoint.into())
}

impl ResourceProjection {
    fn compile(snapshot: &Value) -> Result<Self> {
        let mut out = Self {
            revision: snapshot["revision"].as_u64().unwrap_or_default(),
            ..Self::default()
        };
        for tag in snapshot["tags"].as_array().into_iter().flatten() {
            let id = tag["id"]
                .as_i64()
                .ok_or_else(|| policy_error("invalid indexer tag"))?;
            out.tags
                .insert(id, tag["label"].as_str().unwrap_or_default().to_owned());
            for provider in tag["indexerIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                out.assignments
                    .entry(provider.to_string())
                    .or_default()
                    .push(id);
            }
        }
        for row in snapshot["applications"].as_array().into_iter().flatten() {
            let id = row["id"]
                .as_i64()
                .ok_or_else(|| policy_error("invalid application"))?;
            if application_mode(row)? != "disabled" {
                application_categories(row)?;
            }
            out.applications.insert(id, row.clone());
        }
        for row in snapshot["proxies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["enable"] != false)
        {
            let tags = resource_tags(row)?
                .into_iter()
                .map(|id| {
                    out.tags
                        .get(&id)
                        .cloned()
                        .ok_or_else(|| policy_error("unknown proxy tag"))
                })
                .collect::<Result<Vec<_>>>()?;
            out.proxies.upsert_rule(IndexerProxyRule {
                id: row["id"].to_string(),
                name: row["name"].as_str().unwrap_or_default().to_owned(),
                tags,
                proxy_url: resource_proxy(row)?,
                enabled: true,
            });
        }
        Ok(out)
    }

    pub(super) fn tag_by_label(&self, label: &str) -> Option<i64> {
        self.tags
            .iter()
            .find_map(|(id, name)| name.eq_ignore_ascii_case(label).then_some(*id))
    }

    pub(super) fn tag_ids(&self, cfg: &IndexerConfig) -> Vec<i64> {
        let mut ids = self.assignments.get(&cfg.id).cloned().unwrap_or_default();
        if let Some(group) = &cfg.egress_group {
            ids.extend(
                self.tags.iter().filter_map(|(&id, name)| {
                    name.eq_ignore_ascii_case(group.trim()).then_some(id)
                }),
            );
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn select(
        &self,
        id: i64,
        indexers: &[crate::ManagedIndexer],
        query: &mut SearchQuery,
    ) -> Result<()> {
        let app = self
            .applications
            .get(&id)
            .ok_or_else(|| MonarrError::NotFound("application not found".into()))?;
        if application_mode(app)? == "disabled" {
            return Err(policy_error("application is disabled"));
        }
        let tags = resource_tags(app)?;
        let categories = application_categories(app)?;
        if query.categories.is_empty() {
            query.categories = categories;
        } else if !categories.is_empty() {
            query.categories = category_intersection(&query.categories, &categories);
            if query.categories.is_empty() {
                return Err(policy_error("categories outside application scope"));
            }
        }
        query.indexer_ids = indexers
            .iter()
            .filter(|m| {
                m.cfg.enabled
                    && m.searchable
                    && m.capabilities.interactive_enabled
                    && (query.indexer_ids.is_empty() || query.indexer_ids.contains(&m.cfg.id))
                    && (tags.is_empty()
                        || self.tag_ids(&m.cfg).iter().any(|tag| tags.contains(tag)))
                    && (query.categories.is_empty()
                        || m.capabilities.categories.is_empty()
                        || !category_intersection(&query.categories, &m.capabilities.categories)
                            .is_empty())
            })
            .map(|m| m.cfg.id.clone())
            .collect();
        Ok(())
    }
}

pub(super) fn category_intersection(asked: &[u32], offered: &[u32]) -> Vec<u32> {
    let mut categories = asked
        .iter()
        .flat_map(|&requested| {
            offered.iter().filter_map(move |&item| {
                crate::category_matches(requested, item).then_some(if requested % 1000 == 0 {
                    item
                } else {
                    requested
                })
            })
        })
        .collect::<Vec<_>>();
    categories.sort_unstable();
    categories.dedup();
    categories
}

#[derive(Clone)]
struct IssuedRelease {
    release: ReleaseCandidate,
    principal: String,
    revision: u64,
    client: std::sync::Weak<dyn monarr_core::IndexerClient>,
    expires_at: DateTime<Utc>,
    grab_claimed: std::sync::Arc<tokio::sync::Mutex<bool>>,
}

#[derive(Clone)]
pub(super) struct ReleaseReferences(
    std::sync::Arc<std::sync::Mutex<monarr_kernel::LruCache<String, IssuedRelease>>>,
);
impl Default for ReleaseReferences {
    fn default() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(
            monarr_kernel::LruCache::new(crate::torznab::MAX_TORZNAB_TOKENS),
        )))
    }
}

impl IndexerHub {
    pub async fn indexer_resource(
        &self,
        vault: &monarr_core::SecretVault,
        kind: monarr_core::IndexerResource,
        action: monarr_core::IndexerResourceAction,
    ) -> Result<Value> {
        let _writer = self.resource_writer.lock().await;
        let mut live = self.indexers.write().await;
        let (public, projection) = self
            .db
            .indexer_resource_checked(vault, kind, action, ResourceProjection::compile)
            .await?;
        let mut current = self.resources.write().unwrap_or_else(|e| e.into_inner());
        for m in live.iter_mut() {
            self.apply_effective_proxy(m, &projection);
        }
        *current = projection;
        Ok(public)
    }

    pub(super) fn apply_effective_proxy(
        &self,
        m: &mut crate::ManagedIndexer,
        routes: &ResourceProjection,
    ) {
        let mut cfg = m.cfg.clone();
        cfg.proxy_url = m.direct_proxy.clone();
        let tags = routes
            .tag_ids(&cfg)
            .iter()
            .filter_map(|id| routes.tags.get(id).cloned())
            .collect::<Vec<_>>();
        if !crate::private_transport(&cfg, m.privacy.as_deref(), m.implementation.as_deref())
            && matches!(
                cfg.kind,
                monarr_core::config::IndexerKind::Newznab
                    | monarr_core::config::IndexerKind::Torznab
                    | monarr_core::config::IndexerKind::Unit3d
                    | monarr_core::config::IndexerKind::Nyaa
                    | monarr_core::config::IndexerKind::TorrentRss
            )
        {
            cfg.proxy_url = routes
                .proxies
                .resolve_proxy_for_indexer(&cfg, &tags)
                .map(str::to_owned);
        }
        if cfg.proxy_url == m.cfg.proxy_url {
            return;
        }
        let next = Self::build_managed_indexer(
            &self.http,
            &self.http_no_proxy,
            cfg,
            crate::IndexerMeta {
                source_app: m.source_app.clone(),
                protocol: m.protocol.clone(),
                privacy: m.privacy.clone(),
                implementation: m.implementation.clone(),
                preset_id: m.preset_id.clone(),
                categories_count: m.categories_count,
                stats: m.stats.clone(),
                searchable: m.searchable,
                supported_id_schemes: m.capabilities.supported_id_schemes.clone(),
            },
            Some(m.quota.clone()),
            &self.clock,
        );
        m.client = next.client;
        m.probe_generation = next.probe_generation;
        m.filter_language = next.filter_language;
        m.filter_observations = next.filter_observations;
        m.proxy_http = next.proxy_http;
        m.btn_rpc = next.btn_rpc;
        m.client_enforces_quota = next.client_enforces_quota;
        m.cfg = next.cfg;
        Self::rebind_btn_client_gate(m, &self.clock);
    }

    pub(super) fn status_tags(&self, cfg: &IndexerConfig) -> Vec<i64> {
        self.resources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .tag_ids(cfg)
    }

    pub async fn prowlarr_search(
        &self,
        query: SearchQuery,
        principal: &str,
        application: Option<i64>,
    ) -> Result<Value> {
        self.prowlarr_search_page(query, principal, application, 0..usize::MAX)
            .await
    }

    pub async fn prowlarr_search_page(
        &self,
        query: SearchQuery,
        principal: &str,
        application: Option<i64>,
        page: std::ops::Range<usize>,
    ) -> Result<Value> {
        self.prowlarr_search_page_with_walk(query, principal, application, page, None)
            .await
    }

    pub async fn prowlarr_search_page_with_walk(
        &self,
        mut query: SearchQuery,
        principal: &str,
        application: Option<i64>,
        page: std::ops::Range<usize>,
        walk_id: Option<&str>,
    ) -> Result<Value> {
        self.hydrate_provider_quotas_if_needed().await;
        let (revision, clients) = {
            let guard = self.indexers.read().await;
            let resources = self.resources.read().unwrap_or_else(|e| e.into_inner());
            if let Some(id) = application {
                resources.select(id, &guard, &mut query)?;
            }
            (
                resources.revision,
                guard
                    .iter()
                    .filter(|m| m.cfg.enabled && m.searchable)
                    .map(|m| (m.cfg.id.clone(), std::sync::Arc::downgrade(&m.client)))
                    .collect::<HashMap<_, _>>(),
            )
        };
        self.db.ensure_indexer_revision(revision).await?;
        let scope = ("prowlarr", principal, application, revision, &query);
        let mut report = self
            .pages
            .report(scope, walk_id, &page, &clients, async {
                // An application with no eligible providers must never search all providers.
                if application.is_some() && query.indexer_ids.is_empty() {
                    return crate::FanoutSearchReport {
                        results: vec![],
                        queried_indexers: vec![],
                        errors: Default::default(),
                    };
                }
                let mut report = self
                    .search_in_scope(
                        &query,
                        IndexerSearchIntent::Interactive,
                        Some((revision, &clients)),
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await;
                // Group first, then sort by immutable provider identity. Random
                // download references are issued only for the selected rows.
                report.results.sort_by_cached_key(|r| {
                    (
                        monarr_core::prowlarr_release_group(
                            &r.title,
                            &r.protocol,
                            r.size_bytes,
                            r.info_hash.as_deref(),
                        )
                        .0,
                        r.indexer_id.clone(),
                        r.id.clone(),
                        r.title.clone(),
                        r.info_hash.clone(),
                    )
                });
                report
            })
            .await?;
        self.db.ensure_indexer_revision(revision).await?;
        if !self.page_clients_current(&clients, revision, &query).await {
            return Err(policy_error("provider changed during search"));
        }
        let total = report.results.len();
        report.results = report
            .results
            .into_iter()
            .skip(page.start)
            .take(page.len())
            .collect();
        let mut issued = self.releases.0.lock().unwrap_or_else(|e| e.into_inner());
        for candidate in &mut report.results {
            let reference = if principal.is_empty() || candidate.download_url.is_empty() {
                String::new()
            } else {
                let client = clients
                    .get(&candidate.indexer_id)
                    .ok_or_else(|| policy_error("unknown search provider"))?;
                let token = uuid::Uuid::new_v4().simple().to_string();
                issued.insert(
                    token.clone(),
                    IssuedRelease {
                        principal: principal.into(),
                        release: candidate.clone(),
                        revision,
                        client: client.clone(),
                        expires_at: Utc::now()
                            + chrono::Duration::minutes(crate::torznab::TORZNAB_TOKEN_TTL_MINS),
                        grab_claimed: std::sync::Arc::new(tokio::sync::Mutex::new(false)),
                    },
                );
                token
            };
            candidate.id = reference;
            candidate.extra.clear();
            candidate.download_url.clear();
        }
        for error in report.errors.values_mut() {
            *error = "provider unavailable".into();
        }
        let mut value =
            serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))?;
        value["total"] = Value::from(total);
        Ok(value)
    }

    /// Web clients see providers with matching events. The SDK inventory
    /// includes idle providers but uses exactly the same totals.
    pub async fn prowlarr_stats(
        &self,
        query: monarr_core::IndexerStatsQuery,
    ) -> Result<ProwlarrIndexerStatsResponse> {
        let mut stats = self.provider_stats(query, false).await?;
        for row in &mut stats.indexers {
            // Only the numeric provider ID is part of the v1 contract.
            row.monarr_id.clear();
            row.indexer_name = monarr_core::redact_audit_detail(&row.indexer_name);
        }
        Ok(stats)
    }

    async fn provider_stats(
        &self,
        query: monarr_core::IndexerStatsQuery,
        include_idle: bool,
    ) -> Result<ProwlarrIndexerStatsResponse> {
        let selected = {
            let live = self.indexers.read().await;
            let resources = self.resources.read().unwrap_or_else(|e| e.into_inner());
            let mut seen = std::collections::HashSet::new();
            let mut selected = Vec::new();
            for m in live.iter() {
                let key = prowlarr_stable_id(&m.cfg.id);
                if !seen.insert(key) {
                    return Err(MonarrError::Policy(
                        "ambiguous statistics indexer ID".into(),
                    ));
                }
                if !query.indexers.is_empty() && !query.indexers.contains(&key) {
                    continue;
                }
                if !query.protocols.is_empty()
                    && !query
                        .protocols
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(&m.protocol))
                {
                    continue;
                }
                if !query.tags.is_empty()
                    && !resources.tag_ids(&m.cfg).iter().any(|id| {
                        query.tags.iter().any(|t| match t.parse::<i64>() {
                            Ok(n) => n == *id,
                            Err(_) => resources
                                .tags
                                .get(id)
                                .is_some_and(|label| label.eq_ignore_ascii_case(t)),
                        })
                    })
                {
                    continue;
                }
                selected.push((key, m.cfg.id.clone(), m.cfg.name.clone()));
            }
            selected
        };
        let mut totals = self
            .db
            .indexer_event_totals(
                selected.iter().map(|(_, id, _)| id.clone()).collect(),
                query.start,
                query.end.unwrap_or_else(Utc::now),
            )
            .await?;
        let mut queries = 0;
        let mut grabs = 0;
        let mut anonymous = false;
        let mut indexers = Vec::new();
        for (indexer_id, monarr_id, indexer_name) in selected {
            let row = match totals.remove(&monarr_id) {
                Some(row) => row,
                None if include_idle => Default::default(),
                None => continue,
            };
            queries += row.queries + row.rss;
            grabs += row.grabs;
            anonymous |= row.has_non_auth;
            indexers.push(ProwlarrIndexerStatRow {
                indexer_id,
                monarr_id,
                indexer_name,
                average_response_time: row.response_ms,
                average_grab_response_time: row.grab_ms,
                number_of_queries: row.queries,
                number_of_grabs: row.grabs,
                number_of_rss_queries: row.rss,
                number_of_auth_queries: row.auth,
                number_of_failed_queries: row.failed_queries,
                number_of_failed_grabs: row.failed_grabs,
                number_of_failed_rss_queries: row.failed_rss,
                number_of_failed_auth_queries: row.failed_auth,
            });
        }
        // Originating host and user agent are deliberately not retained.
        // The upstream grouping key for missing values is the empty string.
        let group = |field: &str| {
            if anonymous {
                vec![
                    serde_json::json!({(field):"", "numberOfQueries":queries,"numberOfGrabs":grabs}),
                ]
            } else {
                Vec::new()
            }
        };
        Ok(ProwlarrIndexerStatsResponse {
            indexers,
            user_agents: group("userAgent"),
            hosts: group("host"),
        })
    }

    /// Resolve historical IDs as well as active providers, without exposing
    /// the internal name or combining receipts across a numeric ID collision.
    pub async fn prowlarr_history(
        &self,
        mut query: monarr_core::IndexerHistoryQuery,
        providers: Vec<i64>,
    ) -> Result<(usize, Vec<monarr_core::IndexerHistoryRow>)> {
        let mut ids = self.db.indexer_history_providers().await?;
        ids.extend(self.indexers.read().await.iter().map(|m| m.cfg.id.clone()));
        let mut names = HashMap::new();
        for id in ids {
            let key = prowlarr_stable_id(&id);
            if names.get(&key).is_some_and(|prev| prev != &id) {
                return Err(MonarrError::Policy("ambiguous history indexer ID".into()));
            }
            names.insert(key, id);
        }
        if !providers.is_empty() {
            query.indexer_ids = providers
                .iter()
                .filter_map(|key| names.get(key).cloned())
                .collect();
            // The storage convention for an empty list is all providers.
            if query.indexer_ids.is_empty() {
                return Ok((0, vec![]));
            }
        }
        self.db.indexer_history(query).await
    }

    pub async fn resolve_prowlarr_release(
        &self,
        principal: &str,
        indexer_id: &str,
        guid: &str,
    ) -> Result<ReleaseCandidate> {
        self.prowlarr_reference(principal, indexer_id, guid)
            .await
            .map(|entry| entry.release)
    }

    async fn prowlarr_reference(
        &self,
        principal: &str,
        indexer_id: &str,
        guid: &str,
    ) -> Result<IssuedRelease> {
        let unknown = || MonarrError::NotFound("unknown or expired release reference".into());
        if principal.is_empty() {
            return Err(unknown());
        }
        let live = self.indexers.read().await;
        let provider = live
            .iter()
            .find(|m| m.cfg.id == indexer_id && m.cfg.enabled && m.searchable)
            .ok_or_else(unknown)?;
        let revision = self
            .resources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision;
        self.db.ensure_indexer_revision(revision).await?;
        let mut issued = self.releases.0.lock().unwrap_or_else(|e| e.into_inner());
        let key = guid.to_string();
        let reference = issued.peek(&key).ok_or_else(unknown)?.clone();
        if reference.principal != principal || reference.release.indexer_id != indexer_id {
            return Err(unknown());
        }
        let stale = revision != reference.revision
            || reference.expires_at <= Utc::now()
            || !reference
                .client
                .ptr_eq(&std::sync::Arc::downgrade(&provider.client));
        if stale {
            issued.remove(&key);
            return Err(unknown());
        }
        let _ = issued.get(&key);
        Ok(reference)
    }

    /// Claim an opaque release reference for exclusive grab execution.
    ///
    /// Returns an owned mutex guard over a consumed flag (`false` = unconsumed,
    /// `true` = already catalog-bound). Dropping the guard without setting it
    /// to `true` releases the claim for retry.
    pub async fn claim_prowlarr_grab(
        &self,
        principal: &str,
        indexer: &str,
        reference: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<bool>> {
        let entry = self
            .prowlarr_reference(principal, indexer, reference)
            .await?;
        let guard = entry
            .grab_claimed
            .try_lock_owned()
            .map_err(|_| policy_error("release grab already in progress"))?;
        if *guard {
            return Err(policy_error("release reference already grabbed"));
        }
        Ok(guard)
    }

    /// Protected providers require a catalog submission with snatch accounting.
    pub async fn check_standalone_provider(&self, indexer: &str) -> Result<()> {
        let live = self.indexers.read().await;
        let provider = live
            .iter()
            .find(|m| m.cfg.id == indexer && m.cfg.enabled && m.searchable)
            .ok_or_else(|| MonarrError::NotFound("unknown search provider".into()))?;
        if crate::is_btn_indexer_config(&provider.cfg, provider.implementation.as_deref())
            || provider.cfg.id.to_ascii_lowercase().contains("btn")
        {
            return Err(policy_error("protected provider requires catalog review"));
        }
        Ok(())
    }

    pub async fn prowlarr_download_token(
        &self,
        principal: &str,
        indexer_id: &str,
        guid: &str,
    ) -> Result<String> {
        let reference = self.prowlarr_reference(principal, indexer_id, guid).await?;
        let candidate = reference.release;
        Ok(self.torznab_tokens.issue_scoped(
            indexer_id,
            &candidate.download_url,
            &candidate.title,
            &candidate.protocol,
            Some(crate::torznab::DownloadScope {
                revision: reference.revision,
                client: reference.client,
            }),
        ))
    }
}

impl IndexerHub {
    /// External catalog application sync has been retired in favor of zero-hop
    /// internal sync. Unknown and disabled applications preserve their prior
    /// responses; enabled applications are rejected with a policy error before
    /// any network requests or credential resolution.
    pub async fn reconcile_application(
        &self,
        _vault: &monarr_core::SecretVault,
        id: i64,
        request: &Value,
        _callback_key: Option<&monarr_core::SecretString>,
    ) -> Result<Value> {
        let _writer = self.resource_writer.lock().await;
        let routes = self.resources.read().unwrap_or_else(|e| e.into_inner());
        let app = routes
            .applications
            .get(&id)
            .ok_or_else(|| MonarrError::NotFound("application not found".into()))?;
        let app_rev = app["revision"].as_u64().unwrap_or(routes.revision);
        if let Some(expected) = request.get("revision").filter(|v| !v.is_null()) {
            let expected_rev = expected.as_u64();
            if expected_rev != Some(app_rev) && expected_rev != Some(routes.revision) {
                return Err(policy_error("indexer resource revision conflict"));
            }
        }
        if application_mode(app)? == "disabled" {
            return Ok(serde_json::json!({
                "revision": app_rev,
                "disabled": true,
                "changes": [],
                "writes": 0
            }));
        }
        let message = if matches!(
            app["implementation"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "sonarr" | "radarr"
        ) {
            "external application sync is retired; use zero-hop internal sync"
        } else {
            "unsupported external application"
        };
        Err(policy_error(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::IndexerKind;
    use monarr_core::{EventBus, SecretString};
    use monarr_db::Database;

    fn application_url(row: &Value, key: &str) -> Result<String> {
        let invalid = || policy_error("invalid application endpoint");
        let raw = resource_field(row, key)
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let parsed = crate::validate_indexer_url(raw, "application").map_err(|_| invalid())?;
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(invalid());
        }
        Ok(parsed.as_str().trim_end_matches('/').to_owned())
    }

    fn managed_fields(row: &Value) -> Value {
        // Explicit ownership boundary. Never copy remote credentials into the ledger.
        serde_json::json!({
            "implementation":row["implementation"],"name":row["name"],
            "baseUrl":resource_field(row,"baseUrl"),"apiPath":resource_field(row,"apiPath"),
            "categories":resource_field(row,"categories"),"enableRss":row["enableRss"],
            "enableAutomaticSearch":row["enableAutomaticSearch"],"enableInteractiveSearch":row["enableInteractiveSearch"]
        })
    }

    fn desired_body(managed: &Value, observed: Option<&Value>, callback_key: &str) -> Value {
        let mut body = observed.cloned().unwrap_or_else(|| {
            serde_json::json!({
                "configContract": format!("{}Settings",managed["implementation"].as_str().unwrap_or_default()),
                "fields":[], "tags":[], "priority":25
            })
        });
        for key in [
            "name",
            "implementation",
            "enableRss",
            "enableAutomaticSearch",
            "enableInteractiveSearch",
        ] {
            body[key] = managed[key].clone();
        }
        let mut fields = body["fields"].as_array().cloned().unwrap_or_default();
        for key in ["baseUrl", "apiPath", "categories", "apiKey"] {
            let value = if key == "apiKey" {
                Value::String(callback_key.to_owned())
            } else {
                managed[key].clone()
            };
            if let Some(field) = fields.iter_mut().find(|f| {
                f["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(key))
            }) {
                field["value"] = value;
            } else {
                fields.push(serde_json::json!({"name":key,"value":value}));
            }
        }
        body["fields"] = Value::Array(fields);
        body
    }

    fn find_owned<'a>(inventory: &'a [Value], binding: &Value) -> Result<Option<&'a Value>> {
        let name = &binding["managed"]["name"];
        let mut matches = inventory.iter().filter(|item| {
            item["name"] == *name
                || binding["remoteId"]
                    .as_i64()
                    .is_some_and(|id| item["id"] == id)
        });
        let Some(item) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some()
            || item["name"] != *name
            || item["id"].as_i64().is_none_or(|id| id <= 0)
            || binding["remoteId"]
                .as_i64()
                .is_some_and(|id| item["id"] != id)
        {
            return Err(policy_error("ambiguous application ownership"));
        }
        Ok(Some(item))
    }

    impl IndexerHub {
        async fn application_inventory(&self, url: &str, key: &str) -> Result<Vec<Value>> {
            let failure = || MonarrError::Network("application readback unavailable".into());
            let response = self
                .http_no_proxy
                .get(url)
                .header("X-Api-Key", key)
                .send()
                .await
                .map_err(|_| failure())?;
            if !response.status().is_success() {
                return Err(failure());
            }
            let inventory: Vec<Value> =
                monarr_kernel::http::read_bounded_json(response, crate::MAX_INDEXER_RESPONSE_BYTES)
                    .await
                    .map_err(|_| failure())?;
            if inventory
                .iter()
                .any(|item| item["id"].as_i64().is_none_or(|i| i <= 0) || !item["name"].is_string())
            {
                return Err(failure());
            }
            Ok(inventory)
        }

        /// Isolated loopback simulation of the retired outbound application sync.
        async fn reconcile_application_loopback_sim(
            &self,
            vault: &monarr_core::SecretVault,
            id: i64,
            request: &Value,
            callback_key: Option<&monarr_core::SecretString>,
        ) -> Result<Value> {
            use serde_json::json;
            let _writer = self.resource_writer.lock().await;
            let apply = request["dryRun"] == false && request["confirm"] == true;
            let (revision, app, mut desired, expected_clients) = {
                let live = self.indexers.read().await;
                let routes = self.resources.read().unwrap_or_else(|e| e.into_inner());
                let app = routes
                    .applications
                    .get(&id)
                    .ok_or_else(|| MonarrError::NotFound("application not found".into()))?;
                if application_mode(app)? == "disabled" {
                    return Ok(
                        json!({"revision":routes.revision,"disabled":true,"changes":[],"writes":0}),
                    );
                }
                if !matches!(
                    app["implementation"]
                        .as_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "sonarr" | "radarr"
                ) {
                    return Err(policy_error("unsupported external application"));
                }
                if apply
                    && (request["revision"] != routes.revision
                        || resource_field(app, "allowWrites") != Some(&Value::Bool(true)))
                {
                    return Err(policy_error(
                        "application writes require approval at current revision",
                    ));
                }
                let callback = application_url(app, "prowlarrUrl")?;
                let mut query = SearchQuery::default();
                routes.select(id, &live, &mut query)?;
                let mut desired = BTreeMap::new();
                for m in live
                    .iter()
                    .filter(|m| query.indexer_ids.contains(&m.cfg.id))
                {
                    if m.cfg.id.is_empty()
                        || m.cfg.id.eq_ignore_ascii_case("all")
                        || m.cfg.id.contains(['/', '\\', '?', '#', '%'])
                        || matches!(m.cfg.id.as_str(), "." | "..")
                    {
                        return Err(policy_error("provider ID cannot be routed"));
                    }
                    let categories = if m.cfg.categories.is_empty() {
                        query.categories.clone()
                    } else {
                        category_intersection(&query.categories, &m.cfg.categories)
                    };
                    let implementation = if m.protocol == "usenet" {
                        "Newznab"
                    } else {
                        "Torznab"
                    };
                    let managed = json!({"baseUrl":format!("{callback}/torznab/{}",m.cfg.id),"apiPath":"/api",
                        "categories":categories,"implementation":implementation,"enableAutomaticSearch":m.capabilities.hunt_enabled,
                        "enableInteractiveSearch":m.capabilities.interactive_enabled,"enableRss":m.capabilities.rss_enabled});
                    if desired.insert(m.cfg.id.clone(), managed).is_some() {
                        return Err(policy_error("duplicate provider identity"));
                    }
                }
                let clients = live
                    .iter()
                    .map(|m| (m.cfg.id.clone(), std::sync::Arc::downgrade(&m.client)))
                    .collect::<Vec<_>>();
                (routes.revision, app.clone(), desired, clients)
            };
            if !self
                .enable_torznab_proxy
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Err(policy_error("Torznab callback is disabled"));
            }
            let callback_key = callback_key
                .map(|key| key.expose_secret())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| policy_error("a dedicated Torznab key is required"))?;
            let url = format!("{}/api/v3/indexer", application_url(&app, "baseUrl")?);
            let key = resource_field(&app, "apiKey")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| policy_error("application key is required"))?;
            let mut ledger = self.db.indexer_delivery(vault, id, revision, None).await?;
            if ledger.get("endpoint").is_some_and(|v| v != &url) {
                return Err(policy_error("application destination changed"));
            }
            if let Some(owned) = ledger["owned"].as_object() {
                for provider in owned.keys() {
                    desired.entry(provider.clone()).or_insert(Value::Null);
                }
            }
            let callback_version = json!(*vault.derive_subkey(
                &[
                    b"monarr.indexer.callback.v1\0".as_slice(),
                    callback_key.as_bytes()
                ]
                .concat(),
            ));
            let input = serde_json::to_vec(&(id, revision, &desired, &ledger, &callback_version))
                .map_err(|_| policy_error("invalid application plan"))?;
            let digest = crate::rss::sha256_bytes(&input);
            let plan_id = uuid::Uuid::from_bytes(digest[..16].try_into().unwrap())
                .simple()
                .to_string();
            if apply
                && request.get("planId").is_some()
                && request["planId"].as_str() != Some(plan_id.as_str())
            {
                return Err(policy_error(
                    "preview this application plan before applying",
                ));
            }
            let mut inventory = self.application_inventory(&url, key).await?;
            let mode = application_mode(&app)?;
            let mut changes = Vec::new();
            let mut effects = Vec::new();
            for (provider, mut goal) in desired {
                let mut binding = ledger["owned"][&provider].clone();
                let old = binding.clone();
                let observed = if binding.is_null() {
                    None
                } else {
                    find_owned(&inventory, &binding)?
                };
                if let Some(pending) = binding["pending"].as_str() {
                    if pending == "remove" && observed.is_none() {
                        binding = Value::Null;
                    } else if let Some(item) = observed.filter(|item| {
                        pending != "remove" && managed_fields(item) == binding["managed"]
                    }) {
                        binding["remoteId"] = item["id"].clone();
                        binding["pending"] = Value::Null;
                    } else {
                        return Err(policy_error(
                            "unconfirmed application effect requires readback",
                        ));
                    }
                }
                if let Some(item) = observed {
                    if managed_fields(item) != binding["managed"] {
                        return Err(policy_error("remote managed fields changed"));
                    }
                } else if !binding.is_null() {
                    return Err(policy_error("owned application indexer is missing"));
                }
                if !goal.is_null() {
                    let rotate =
                        !binding.is_null() && binding["callbackVersion"] != callback_version;
                    if rotate && mode != "fullSync" {
                        return Err(policy_error(
                            "callback credential requires full sync review",
                        ));
                    }
                    goal["name"] = binding["managed"]
                        .get("name")
                        .filter(|_| !rotate)
                        .cloned()
                        .unwrap_or_else(|| {
                            json!(format!(
                                "Monarr {provider} [{}]",
                                uuid::Uuid::new_v4().simple()
                            ))
                        });
                }
                let action = if goal.is_null() && !binding.is_null() && mode != "addOnly" {
                    "remove"
                } else if !goal.is_null() && binding.is_null() {
                    "create"
                } else if !goal.is_null() && binding["managed"] != goal && mode == "fullSync" {
                    "update"
                } else {
                    ""
                };
                if !action.is_empty() {
                    changes.push(json!({"provider":provider,"action":action}));
                    if apply && action == "remove" && request["approveRemoval"] != true {
                        return Err(policy_error("managed removal requires approval"));
                    }
                    if action != "remove" {
                        binding["managed"] = goal.clone();
                        binding["callbackVersion"] = callback_version.clone();
                    }
                    binding["pending"] = json!(action);
                }
                if old != binding {
                    effects.push((
                        provider,
                        action,
                        goal,
                        binding,
                        observed.map(managed_fields),
                    ));
                }
            }
            let response = |writes: usize| {
                json!({"revision":revision,"planId":plan_id,
                "dryRun":!apply,"changes":changes,"writes":writes})
            };
            let unchanged = |live: &[crate::ManagedIndexer]| {
                live.len() == expected_clients.len()
                    && live
                        .iter()
                        .zip(&expected_clients)
                        .all(|(indexer, (id, client))| {
                            indexer.cfg.id == *id
                                && client.ptr_eq(&std::sync::Arc::downgrade(&indexer.client))
                        })
            };
            if !unchanged(&self.indexers.read().await) {
                return Err(policy_error(
                    "provider inventory changed during reconciliation",
                ));
            }
            if !apply {
                self.db.ensure_indexer_revision(revision).await?;
                return Ok(response(0));
            }
            if !changes.is_empty() && request["planId"].as_str() != Some(&plan_id) {
                return Err(policy_error(
                    "preview this application plan before applying",
                ));
            }
            let mut writes = 0;
            for (provider, action, goal, mut binding, expected) in effects {
                let observed = if action.is_empty() || action == "create" {
                    None
                } else {
                    let observed = find_owned(&inventory, &ledger["owned"][&provider])?;
                    if observed.map(managed_fields) != expected {
                        return Err(policy_error(
                            "managed indexer changed during reconciliation",
                        ));
                    }
                    observed
                };
                let live = self.indexers.read().await;
                if !unchanged(&live) {
                    return Err(policy_error(
                        "provider inventory changed during reconciliation",
                    ));
                }
                let mut next = ledger.clone();
                next["endpoint"] = json!(url);
                next["owned"][&provider] = binding.clone();
                ledger = self
                    .db
                    .indexer_delivery(vault, id, revision, Some((ledger, next)))
                    .await?;
                drop(live);
                if action.is_empty() {
                    continue;
                }
                let remote = format!("{url}/{}", binding["remoteId"]);
                let send = match action {
                    "create" => {
                        self.http_no_proxy
                            .post(&url)
                            .json(&desired_body(&goal, None, callback_key))
                    }
                    "update" => self.http_no_proxy.put(&remote).json(&desired_body(
                        &goal,
                        observed,
                        callback_key,
                    )),
                    _ => self.http_no_proxy.delete(&remote),
                };
                let _ = send.header("X-Api-Key", key).send().await;
                writes += 1;
                inventory = self.application_inventory(&url, key).await?;
                match find_owned(&inventory, &binding)? {
                    None if action == "remove" => binding = Value::Null,
                    Some(item) if action != "remove" && managed_fields(item) == goal => {
                        binding["remoteId"] = item["id"].clone();
                        binding["pending"] = Value::Null;
                    }
                    _ => return Err(policy_error("application mutation awaiting readback")),
                }
                let mut next = ledger.clone();
                next["owned"][&provider] = binding;
                ledger = self
                    .db
                    .indexer_delivery(vault, id, revision, Some((ledger, next)))
                    .await?;
            }
            self.db.ensure_indexer_revision(revision).await?;
            Ok(response(writes))
        }
    }

    #[tokio::test]
    async fn prowlarr_encrypted_routing_restart_and_ambiguous_create() -> Result<()> {
        use axum::{http::StatusCode, routing::get, Json, Router};
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        let remote = Arc::new(Mutex::new((
            vec![json!({"id":4,"name":"unrelated"})],
            false,
            Vec::<String>::new(),
        )));
        let read = remote.clone();
        let write = remote.clone();
        let update = remote.clone();
        let remove = remote.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let feed = format!(
            r#"<rss><channel><item><title>Example Release</title><guid>secret-guid</guid><enclosure url="{base}/download?apikey=upstream-secret" length="70"/></item></channel></rss>"#
        );
        let app = Router::new()
            .route("/api", get(move || async move { feed }))
            .route("/download", get(|| async { "<nzb><file/></nzb>" }))
            .route(
                "/api/v3/indexer",
                get(move || {
                    let shared = read.clone();
                    async move {
                        let mut guard = shared.lock().unwrap();
                        if std::mem::take(&mut guard.1) {
                            return Err(StatusCode::SERVICE_UNAVAILABLE);
                        }
                        let mut rows = guard.0.clone();
                        for row in &mut rows {
                            if let Some(fields) = row["fields"].as_array_mut() {
                                for field in fields.iter_mut().filter(|f| f["name"] == "apiKey") {
                                    field["value"] = json!("********");
                                }
                            }
                        }
                        Ok(Json(rows))
                    }
                })
                .post(move |Json(mut body): Json<Value>| {
                    let shared = write.clone();
                    async move {
                        assert_eq!(
                            resource_field(&body, "apiKey"),
                            Some(&json!("callback-key"))
                        );
                        let mut guard = shared.lock().unwrap();
                        body["id"] = json!(guard.0.len() + 10);
                        guard.0.push(body);
                        guard.2.push("POST".into());
                        guard.1 = true;
                        StatusCode::BAD_GATEWAY
                    }
                }),
            )
            .route(
                "/api/v3/indexer/11",
                axum::routing::put(move |Json(body): Json<Value>| {
                    let shared = update.clone();
                    async move {
                        assert_eq!(body["id"], 11);
                        assert_eq!(body["priority"], 7);
                        assert_eq!(
                            resource_field(&body, "apiKey"),
                            Some(&json!("rotated-callback"))
                        );
                        let mut remote = shared.lock().unwrap();
                        remote.0[1] = body;
                        remote.2.push("PUT".into());
                        remote.1 = true;
                        StatusCode::BAD_GATEWAY
                    }
                })
                .delete(move || {
                    let shared = remove.clone();
                    async move {
                        let mut remote = shared.lock().unwrap();
                        let item = remote.0.remove(1);
                        assert_eq!(item["id"], 11);
                        remote.2.push("DELETE".into());
                        remote.1 = true;
                        StatusCode::BAD_GATEWAY
                    }
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Database::open_in_memory()?;
        let vault = SecretVault::from_raw_key([11; 32]);
        let configs = ["tv", "movies", "other"].map(|id| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: if id == "movies" {
                vec![2040]
            } else {
                vec![5000]
            },
            max_queries_per_hour: Some(4),
            interactive_reserve: Some(2),
            burst: 10,
            ..Default::default()
        });
        let start = || IndexerHub::from_configs(&configs, db.clone(), EventBus::default());
        let hub = start()?;
        hub.set_torznab_proxy_enabled(true);
        hub.hydrate_from_db().await?;
        for (label, ids) in [
            ("series", vec!["tv", "movies"]),
            ("films", vec!["movies"]),
            ("unused", vec!["other"]),
        ] {
            hub.indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label":label,"indexerIds":ids})),
            )
            .await?;
        }
        let proxy = |host: &str| {
            Action::Create(
                json!({"name":"fixture","implementation":"Http","tags":[3],"fields":[{"name":"host","value":host},{"name":"port","value":1}]}),
            )
        };
        assert!(hub
            .indexer_resource(&vault, Kind::Proxy, proxy("169.254.169.254"))
            .await
            .is_err());
        hub.indexer_resource(&vault, Kind::Proxy, proxy("127.0.0.1"))
            .await?;
        for (implementation, tag) in [("Sonarr", 1), ("Radarr", 2)] {
            let public=hub.indexer_resource(&vault,Kind::Application,Action::Create(json!({
                "implementation":implementation,"name":implementation,"tags":[tag],"syncLevel":"fullSync","fields":[
                    {"name":"baseUrl","value":base},{"name":"apiKey","value":"write-key"},
                    {"name":"prowlarrUrl","value":base},{"name":"allowWrites","value":true}
                ]
            }))).await?;
            assert!(!public.to_string().contains("write-key"));
        }
        assert_eq!(remote.lock().unwrap().0.len(), 1);
        let tv = hub
            .prowlarr_search(SearchQuery::default(), "alice", Some(5))
            .await?;
        let movies = hub
            .prowlarr_search(SearchQuery::default(), "alice", Some(6))
            .await?;
        assert_eq!(tv["queried_indexers"], json!(["tv"]));
        assert_eq!(movies["queried_indexers"], json!(["movies"]));
        assert!(!tv.to_string().contains("upstream-secret"));
        assert!(!tv.to_string().contains("secret-guid"));
        let guid = tv["results"][0]["id"].as_str().unwrap();
        assert!(hub
            .resolve_prowlarr_release("bob", "tv", guid)
            .await
            .is_err());
        assert!(hub
            .resolve_prowlarr_release("alice", "movies", guid)
            .await
            .is_err());
        let token = hub.prowlarr_download_token("alice", "tv", guid).await?;
        let payload = hub
            .torznab_service()
            .handle_download_request("tv", &token)
            .await?;
        assert_eq!(payload.content_type.as_deref(), Some("application/x-nzb"));
        {
            let mut refs = hub.releases.0.lock().unwrap();
            let mut expired = refs.remove(&guid.to_owned()).unwrap();
            expired.expires_at = Utc::now();
            refs.insert(guid.to_owned(), expired);
        }
        assert!(hub
            .resolve_prowlarr_release("alice", "tv", guid)
            .await
            .is_err());
        let key = SecretString::new("callback-key");
        let preview = hub
            .reconcile_application_loopback_sim(&vault, 5, &json!({}), Some(&key))
            .await?;
        assert_eq!(
            preview["changes"],
            json!([{"provider":"tv","action":"create"}])
        );
        assert_eq!(preview["writes"], 0);
        let mut apply = json!({"dryRun":false,"confirm":true,"revision":5});
        assert!(hub
            .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
            .await
            .is_err());
        assert_eq!(remote.lock().unwrap().0.len(), 1);
        apply["revision"] = preview["revision"].clone();
        apply["planId"] = json!("stale");
        assert!(hub
            .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
            .await
            .is_err());
        assert!(remote.lock().unwrap().2.is_empty());
        apply["planId"] = preview["planId"].clone();
        assert!(hub
            .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
            .await
            .is_err());
        assert_eq!(remote.lock().unwrap().0.len(), 2);
        drop(hub);
        let recovered = start()?;
        recovered.set_torznab_proxy_enabled(true);
        recovered.hydrate_from_db().await?;
        recovered
            .indexer_resource(&vault, Kind::Tag, Action::List)
            .await?;
        assert_eq!(recovered.remaining_hourly_quota("tv").await, Some(2));
        let denied = recovered
            .search_with_intent(
                &SearchQuery {
                    indexer_ids: vec!["tv".into()],
                    ..Default::default()
                },
                IndexerSearchIntent::BacklogHunt,
            )
            .await;
        assert!(denied.errors.contains_key("tv"));
        let proxy_only = recovered
            .search(&SearchQuery {
                indexer_ids: vec!["other".into()],
                ..Default::default()
            })
            .await;
        assert!(proxy_only.errors.contains_key("other"));
        for _ in 0..2 {
            let current = recovered
                .reconcile_application_loopback_sim(&vault, 5, &json!({}), Some(&key))
                .await?;
            apply["revision"] = current["revision"].clone();
            apply["planId"] = current["planId"].clone();
            let result = recovered
                .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
                .await?;
            assert_eq!(result["writes"], 0);
            assert_eq!(result["changes"], json!([]));
        }
        assert_eq!(remote.lock().unwrap().0.len(), 2);
        // A masked value cannot prove a key-only update. Rotate the visible
        // marker and recover that single PUT despite a failed first readback.
        let before_rotation = remote.lock().unwrap().0[1].clone();
        let key = SecretString::new("rotated-callback");
        let rotation = recovered
            .reconcile_application_loopback_sim(&vault, 5, &json!({}), Some(&key))
            .await?;
        assert_eq!(
            rotation["changes"],
            json!([{"provider":"tv","action":"update"}])
        );
        assert!(!rotation.to_string().contains("rotated-callback"));
        assert!(recovered
            .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
            .await
            .is_err());
        assert_eq!(remote.lock().unwrap().2, ["POST"]);
        let rotate = json!({"dryRun":false,"confirm":true,"revision":rotation["revision"],"planId":rotation["planId"]});
        remote.lock().unwrap().0[1]["priority"] = json!(7);
        assert!(recovered
            .reconcile_application_loopback_sim(&vault, 5, &rotate, Some(&key))
            .await
            .is_err());
        let changed = remote.lock().unwrap().0[1].clone();
        assert_eq!(changed["id"], before_rotation["id"]);
        assert_ne!(changed["name"], before_rotation["name"]);
        remote.lock().unwrap().0[1] = before_rotation;
        assert!(recovered
            .reconcile_application_loopback_sim(&vault, 5, &rotate, Some(&key))
            .await
            .is_err());
        remote.lock().unwrap().0[1] = changed;
        let confirm_preview = recovered
            .reconcile_application_loopback_sim(&vault, 5, &json!({}), Some(&key))
            .await?;
        let confirm_rotate = json!({
            "dryRun": false,
            "confirm": true,
            "revision": confirm_preview["revision"],
            "planId": confirm_preview["planId"]
        });
        let confirmed = recovered
            .reconcile_application_loopback_sim(&vault, 5, &confirm_rotate, Some(&key))
            .await?;
        assert_eq!(confirmed["writes"], 0);
        assert_eq!(remote.lock().unwrap().2, ["POST", "PUT"]);
        // An independent writer invalidates an active projection, including
        // still-live release references and application previews.
        let writer = start()?;
        let movie_ref = recovered
            .prowlarr_search(SearchQuery::default(), "alice", Some(6))
            .await?;
        let movie_guid = movie_ref["results"][0]["id"].as_str().unwrap();
        let mut edited = writer
            .indexer_resource(&vault, Kind::Application, Action::Read(5))
            .await?;
        assert!(writer
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Delete(5, edited["revision"].as_u64().unwrap())
            )
            .await
            .is_err());
        edited["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"syncCategories","value":[5040]}));
        let mut app = writer
            .indexer_resource(&vault, Kind::Application, Action::Replace(5, edited))
            .await?;
        assert!(recovered
            .prowlarr_search(SearchQuery::default(), "alice", Some(5))
            .await
            .is_err());
        assert!(recovered
            .resolve_prowlarr_release("alice", "movies", movie_guid)
            .await
            .is_err());
        assert!(recovered
            .reconcile_application_loopback_sim(&vault, 5, &json!({}), Some(&key))
            .await
            .is_err());

        for operation in ["update", "remove"] {
            if operation == "remove" {
                app["tags"] = json!([2]);
                app = writer
                    .indexer_resource(&vault, Kind::Application, Action::Replace(5, app))
                    .await?;
            }
            recovered
                .indexer_resource(&vault, Kind::Tag, Action::List)
                .await?;
            remote.lock().unwrap().0[1]["priority"] = json!(7);
            let preview = recovered
                .reconcile_application_loopback_sim(&vault, 5, &json!({}), Some(&key))
                .await?;
            assert_eq!(
                preview["changes"],
                json!([{"provider":"tv","action":operation}])
            );
            let mut apply = json!({"dryRun":false,"confirm":true,"revision":preview["revision"],"planId":preview["planId"]});
            let before = remote.lock().unwrap().2.clone();
            if operation == "remove" {
                assert!(recovered
                    .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
                    .await
                    .is_err());
                apply["approveRemoval"] = json!(true);
            }
            let original = remote.lock().unwrap().0[1].clone();
            remote.lock().unwrap().0[1]["enableRss"] =
                json!(!original["enableRss"].as_bool().unwrap());
            assert!(recovered
                .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
                .await
                .is_err());
            remote.lock().unwrap().0[1] = original;
            assert_eq!(remote.lock().unwrap().2, before);
            assert!(recovered
                .reconcile_application_loopback_sim(&vault, 5, &apply, Some(&key))
                .await
                .is_err());
            let restarted = start()?;
            restarted.set_torznab_proxy_enabled(true);
            restarted
                .indexer_resource(&vault, Kind::Tag, Action::List)
                .await?;
            let replay_preview = restarted
                .reconcile_application_loopback_sim(&vault, 5, &json!({}), Some(&key))
                .await?;
            let mut replay_apply = apply.clone();
            replay_apply["revision"] = replay_preview["revision"].clone();
            replay_apply["planId"] = replay_preview["planId"].clone();
            let replay = restarted
                .reconcile_application_loopback_sim(&vault, 5, &replay_apply, Some(&key))
                .await?;
            assert_eq!(replay["writes"], 0);
            assert_eq!(replay["changes"], json!([]));
            assert_eq!(remote.lock().unwrap().2.len(), before.len() + 1);
            if operation == "update" {
                assert_eq!(
                    resource_field(&remote.lock().unwrap().0[1], "categories"),
                    Some(&json!([5040]))
                );
            }
        }
        writer
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Delete(5, app["revision"].as_u64().unwrap()),
            )
            .await?;
        assert_eq!(remote.lock().unwrap().2, ["POST", "PUT", "PUT", "DELETE"]);
        assert_eq!(
            remote.lock().unwrap().0,
            vec![json!({"id":4,"name":"unrelated"})]
        );
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_application_reconciliation_sonarr_radarr_lost_effects_and_holds() -> Result<()>
    {
        use axum::{http::StatusCode, routing::get, Json, Router};
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        type RemoteState = Arc<Mutex<(Vec<Value>, bool, Vec<String>)>>;

        async fn set_allow_writes(
            hub: &IndexerHub,
            vault: &SecretVault,
            app_id: i64,
            allowed: bool,
        ) -> Result<Value> {
            let mut row = hub
                .indexer_resource(vault, Kind::Application, Action::Read(app_id))
                .await?;
            for field in row["fields"].as_array_mut().unwrap() {
                if field["name"] == "allowWrites" {
                    field["value"] = json!(allowed);
                }
            }
            hub.indexer_resource(vault, Kind::Application, Action::Replace(app_id, row))
                .await
        }

        let mount_app = |router: Router, prefix: &str, state: RemoteState| -> Router {
            let read = state.clone();
            let write = state.clone();
            let update = state.clone();
            let remove = state;
            router
                .route(
                    &format!("{prefix}/api/v3/indexer"),
                    get(move || {
                        let shared = read.clone();
                        async move {
                            let mut guard = shared.lock().unwrap();
                            if std::mem::take(&mut guard.1) {
                                return Err(StatusCode::SERVICE_UNAVAILABLE);
                            }
                            let mut rows = guard.0.clone();
                            for row in &mut rows {
                                if let Some(fields) = row["fields"].as_array_mut() {
                                    for field in fields.iter_mut().filter(|f| f["name"] == "apiKey")
                                    {
                                        field["value"] = json!("********");
                                    }
                                }
                            }
                            Ok(Json(rows))
                        }
                    })
                    .post(move |Json(mut body): Json<Value>| {
                        let shared = write.clone();
                        async move {
                            let mut guard = shared.lock().unwrap();
                            body["id"] = json!(guard.0.len() + 10);
                            guard.0.push(body);
                            guard.2.push("POST".into());
                            guard.1 = true;
                            StatusCode::BAD_GATEWAY
                        }
                    }),
                )
                .route(
                    &format!("{prefix}/api/v3/indexer/11"),
                    axum::routing::put(move |Json(body): Json<Value>| {
                        let shared = update.clone();
                        async move {
                            let mut guard = shared.lock().unwrap();
                            guard.0[1] = body;
                            guard.2.push("PUT".into());
                            guard.1 = true;
                            StatusCode::BAD_GATEWAY
                        }
                    })
                    .delete(move || {
                        let shared = remove.clone();
                        async move {
                            let mut guard = shared.lock().unwrap();
                            let item = guard.0.remove(1);
                            assert_eq!(item["id"], 11);
                            guard.2.push("DELETE".into());
                            guard.1 = true;
                            StatusCode::BAD_GATEWAY
                        }
                    }),
                )
        };

        let sonarr_remote: RemoteState = Arc::new(Mutex::new((
            vec![json!({"id": 4, "name": "sonarr-unrelated"})],
            false,
            Vec::new(),
        )));
        let radarr_remote: RemoteState = Arc::new(Mutex::new((
            vec![json!({"id": 9, "name": "radarr-unrelated"})],
            false,
            Vec::new(),
        )));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let router = mount_app(Router::new(), "/sonarr", sonarr_remote.clone());
        let router = mount_app(router, "/radarr", radarr_remote.clone());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let dir = std::env::temp_dir().join(format!("monarr-app-sync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let db = || Database::open(&dir.join("trial.db"));
        let vault = SecretVault::from_raw_key([17; 32]);
        let configs = ["tv", "movies", "other"].map(|id| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: match id {
                "tv" => vec![5000],
                "movies" => vec![2000],
                _ => vec![3000],
            },
            ..Default::default()
        });
        let start = || IndexerHub::from_configs(&configs, db()?, EventBus::default());
        let hub = start()?;
        hub.set_torznab_proxy_enabled(true);
        hub.hydrate_from_db().await?;

        for (label, ids) in [
            ("series", vec!["tv", "movies"]),
            ("films", vec!["movies"]),
            ("unused", vec!["other"]),
        ] {
            hub.indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label": label, "indexerIds": ids})),
            )
            .await?;
        }

        let sonarr_app = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Sonarr",
                    "name": "Sonarr",
                    "tags": [1],
                    "syncLevel": "fullSync",
                    "fields": [
                        {"name": "baseUrl", "value": format!("{base}/sonarr")},
                        {"name": "apiKey", "value": "sonarr-key"},
                        {"name": "prowlarrUrl", "value": base},
                        {"name": "allowWrites", "value": true}
                    ]
                })),
            )
            .await?;
        let radarr_app = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Radarr",
                    "name": "Radarr",
                    "tags": [2],
                    "syncLevel": "fullSync",
                    "fields": [
                        {"name": "baseUrl", "value": format!("{base}/radarr")},
                        {"name": "apiKey", "value": "radarr-key"},
                        {"name": "prowlarrUrl", "value": base},
                        {"name": "allowWrites", "value": true}
                    ]
                })),
            )
            .await?;
        let sonarr_id = sonarr_app["id"].as_i64().unwrap();
        let radarr_id = radarr_app["id"].as_i64().unwrap();
        let key = SecretString::new("callback-key");

        let mut hub = hub;
        for (app_id, provider, category, remote, other) in [
            (sonarr_id, "tv", 5040, &sonarr_remote, &radarr_remote),
            (radarr_id, "movies", 2050, &radarr_remote, &sonarr_remote),
        ] {
            let untouched = other.lock().unwrap().clone();
            let unrelated = remote.lock().unwrap().0[0].clone();
            for (action, method) in [("create", "POST"), ("update", "PUT"), ("remove", "DELETE")] {
                if action != "create" {
                    let mut app = hub
                        .indexer_resource(&vault, Kind::Application, Action::Read(app_id))
                        .await?;
                    if action == "update" {
                        app["fields"]
                            .as_array_mut()
                            .unwrap()
                            .push(json!({"name": "syncCategories","value":[category]}));
                    } else {
                        app["tags"] = json!([3]);
                    }
                    hub.indexer_resource(&vault, Kind::Application, Action::Replace(app_id, app))
                        .await?;
                }

                let preview = hub
                    .reconcile_application_loopback_sim(&vault, app_id, &json!({}), Some(&key))
                    .await?;
                assert_eq!(
                    preview["changes"],
                    json!([{"provider": provider, "action": action}])
                );
                let apply = json!({"dryRun":false, "confirm":true, "approveRemoval":action=="remove",
                    "revision":preview["revision"], "planId":preview["planId"]});
                let before = remote.lock().unwrap().0.get(1).cloned();
                // Every operation changes the remote, loses its response, then
                // fails the immediate inventory read. Reopen SQLite, not just the hub.
                assert!(matches!(
                    hub.reconcile_application_loopback_sim(&vault, app_id, &apply, Some(&key)).await,
                    Err(MonarrError::Network(message)) if message == "application readback unavailable"
                ));
                assert_eq!(remote.lock().unwrap().2.last().unwrap(), method);
                drop(hub);
                hub = start()?;
                hub.set_torznab_proxy_enabled(true);
                hub.hydrate_from_db().await?;
                hub.indexer_resource(&vault, Kind::Tag, Action::List)
                    .await?;

                let ledger = hub
                    .db
                    .indexer_delivery(&vault, app_id, preview["revision"].as_u64().unwrap(), None)
                    .await?;
                assert_eq!(ledger["owned"][provider]["pending"], action);
                let unconfirmed = |result: Result<Value>| {
                    assert!(
                        matches!(result, Err(MonarrError::Policy(ref reason)) if reason == "unconfirmed application effect requires readback"),
                        "{result:?}"
                    );
                };
                if action == "create" {
                    let item = remote.lock().unwrap().0.pop().unwrap();
                    unconfirmed(
                        hub.reconcile_application_loopback_sim(
                            &vault,
                            app_id,
                            &json!({}),
                            Some(&key),
                        )
                        .await,
                    );
                    let mut duplicate = item.clone();
                    duplicate["id"] = json!(101);
                    remote.lock().unwrap().0.extend([item, duplicate]);
                    assert!(matches!(
                        hub.reconcile_application_loopback_sim(&vault, app_id, &json!({}), Some(&key)).await,
                        Err(MonarrError::Policy(message)) if message == "ambiguous application ownership"
                    ));
                    remote.lock().unwrap().0.pop();
                }
                if action == "remove" {
                    // A reappearing resource must hold the unconfirmed removal.
                    remote.lock().unwrap().0.push(before.unwrap());
                    unconfirmed(
                        hub.reconcile_application_loopback_sim(
                            &vault,
                            app_id,
                            &json!({}),
                            Some(&key),
                        )
                        .await,
                    );
                    remote.lock().unwrap().0.pop();
                } else {
                    let rss = {
                        let mut guard = remote.lock().unwrap();
                        let row = &mut guard.0[1];
                        if action == "update" {
                            assert_eq!(row["priority"], 7, "operator field lost during update");
                        }
                        row["priority"] = json!(if action == "create" { 7 } else { 9 });
                        let rss = row["enableRss"].as_bool().unwrap();
                        row["enableRss"] = json!(!rss);
                        rss
                    };
                    // Managed drift holds both preview and apply. Operator edits survive.
                    let apply_no_plan = json!({
                        "dryRun": false,
                        "confirm": true,
                        "approveRemoval": action == "remove",
                        "revision": preview["revision"]
                    });
                    for req in [&apply_no_plan, &json!({})] {
                        unconfirmed(
                            hub.reconcile_application_loopback_sim(&vault, app_id, req, Some(&key))
                                .await,
                        );
                    }
                    remote.lock().unwrap().0[1]["enableRss"] = json!(rss);
                }

                // The exact approved plan must recover from readback alone.
                let recover_preview = hub
                    .reconcile_application_loopback_sim(&vault, app_id, &json!({}), Some(&key))
                    .await?;
                let recover_apply = json!({
                    "dryRun": false,
                    "confirm": true,
                    "approveRemoval": action == "remove",
                    "revision": recover_preview["revision"],
                    "planId": recover_preview["planId"]
                });
                let recovered = hub
                    .reconcile_application_loopback_sim(&vault, app_id, &recover_apply, Some(&key))
                    .await?;
                assert_eq!(recovered["writes"], 0);
                assert_eq!(recovered["changes"], json!([]));
                // For updates and removals, also exercise a local policy change.
                let replay = if action == "create" {
                    let settled = hub
                        .reconcile_application_loopback_sim(&vault, app_id, &json!({}), Some(&key))
                        .await?;
                    json!({"dryRun":false, "confirm":true,
                        "revision":settled["revision"], "planId":settled["planId"]})
                } else {
                    set_allow_writes(&hub, &vault, app_id, false).await?;
                    assert!(matches!(
                        hub.reconcile_application_loopback_sim(&vault, app_id, &apply, Some(&key)).await,
                        Err(MonarrError::Policy(message)) if message == "application writes require approval at current revision"
                    ));
                    set_allow_writes(&hub, &vault, app_id, true).await?;
                    let restored = hub
                        .reconcile_application_loopback_sim(&vault, app_id, &json!({}), Some(&key))
                        .await?;
                    assert_eq!(restored["changes"], json!([]));
                    json!({"dryRun":false, "confirm":true,
                        "revision":restored["revision"], "planId":restored["planId"]})
                };
                for _ in 0..2 {
                    let result = hub
                        .reconcile_application_loopback_sim(&vault, app_id, &replay, Some(&key))
                        .await?;
                    assert_eq!(result["writes"], 0);
                    assert_eq!(result["changes"], json!([]));
                }
                let guard = remote.lock().unwrap();
                assert_eq!(guard.0[0], unrelated);
                if action == "remove" {
                    assert_eq!(guard.0.len(), 1);
                } else {
                    assert_eq!(guard.0.len(), 2);
                    assert_eq!(
                        guard.0[1]["priority"],
                        if action == "create" { 7 } else { 9 }
                    );
                }
            }
            assert_eq!(remote.lock().unwrap().2, ["POST", "PUT", "DELETE"]);
            assert_eq!(*other.lock().unwrap(), untouched);
        }
        task.abort();
        drop(hub);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_stats_intersect_tags_protocol_and_receipts() -> Result<()> {
        use monarr_core::IndexerStatsQuery;
        let db = Database::open_in_memory()?;
        let configs = ["news", "torrent", "idle"].map(|id| IndexerConfig {
            id: id.into(),
            name: if id == "news" {
                "news https://private-user:private-password@example.invalid/?apikey=private-key"
                    .into()
            } else {
                id.into()
            },
            kind: if id == "torrent" {
                IndexerKind::Torznab
            } else {
                IndexerKind::Newznab
            },
            url: "https://example.invalid/".into(),
            egress_group: Some("TV".into()),
            ..Default::default()
        });
        let hub = IndexerHub::from_configs(&configs, db.clone(), EventBus::default())?;
        hub.resources.write().unwrap().tags.insert(7, "tv".into());
        db.with_conn(|conn| {
            for (id, ty, ok, ms) in [
                ("news", 2, true, 10),
                ("news", 2, false, 0),
                ("news", 3, false, 15),
                ("news", 4, false, 99),
                ("retired", 2, false, 4),
                ("torrent", 2, true, 8),
            ] {
                Database::record_indexer_event(conn, id, ty, ok, Some(ms), None)?;
            }
            Ok(())
        })
        .await?;
        let mut query = IndexerStatsQuery {
            protocols: vec!["UseNet".into()],
            tags: vec!["other".into(), "Tv".into()],
            ..Default::default()
        };
        let stats = hub.prowlarr_stats(query.clone()).await?;
        assert_eq!(stats.indexers.len(), 1);
        let row = &stats.indexers[0];
        assert_eq!(row.indexer_id, prowlarr_stable_id("news"));
        let public = serde_json::to_value(row).unwrap();
        assert!(public.get("monarrId").is_none());
        assert!(!public.to_string().contains("private-"));
        assert_eq!(
            (row.number_of_queries, row.number_of_failed_queries),
            (2, 1)
        );
        assert_eq!(
            (row.number_of_rss_queries, row.number_of_failed_rss_queries),
            (1, 1)
        );
        assert_eq!(
            (
                row.number_of_auth_queries,
                row.number_of_failed_auth_queries
            ),
            (1, 1)
        );
        assert_eq!(
            (row.average_response_time, row.average_grab_response_time),
            (12, 0)
        );
        assert_eq!(stats.user_agents[0]["numberOfQueries"], 3);
        assert_eq!(stats.hosts[0]["host"], "");
        query.tags = vec!["7".into()];
        query.indexers = vec![prowlarr_stable_id("torrent")];
        assert!(hub.prowlarr_stats(query.clone()).await?.indexers.is_empty());
        query.protocols.clear();
        assert_eq!(
            hub.prowlarr_stats(query.clone()).await?.indexers[0].indexer_name,
            "torrent"
        );
        query.tags = vec!["no-match".into()];
        assert!(hub.prowlarr_stats(query).await?.hosts.is_empty());
        assert_eq!(
            hub.prowlarr_stats(Default::default()).await?.indexers.len(),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_history_retains_removed_provider_and_distinguishes_observations() -> Result<()>
    {
        use crate::telemetry::{record_activity, Activity};
        use monarr_core::IndexerHistoryQuery;
        let db = Database::open_in_memory()?;
        let hub = IndexerHub::from_configs(&[], db.clone(), EventBus::default())?;
        record_activity(&db, "retired", true, Some(4), None, None, Activity::Probe).await?;
        record_activity(
            &db,
            "retired",
            true,
            Some(10),
            None,
            None,
            Activity::Search {
                intent: IndexerSearchIntent::RssSync,
                results: Some(2),
            },
        )
        .await?;
        record_activity(
            &db,
            "retired",
            false,
            Some(12),
            Some("HTTP 401".into()),
            None,
            Activity::Probe,
        )
        .await?;
        record_activity(&db, "different", true, None, None, None, Activity::Probe).await?;
        let (total, rows) = hub
            .prowlarr_history(
                IndexerHistoryQuery::default(),
                vec![prowlarr_stable_id("retired")],
            )
            .await?;
        assert_eq!(total, 3);
        assert_eq!(
            rows.iter()
                .map(|r| (r.event_type, r.successful, r.result_count))
                .collect::<Vec<_>>(),
            [(4, false, None), (3, true, Some(2)), (5, true, None)]
        );
        assert_eq!(
            hub.prowlarr_history(
                IndexerHistoryQuery::default(),
                vec![prowlarr_stable_id("missing")]
            )
            .await?
            .0,
            0
        );
        Ok(())
    }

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

        let vault = SecretVault::from_raw_key([13; 32]);
        assert!(ProwlarrCompatService::new(hub.clone())
            .create_tag("unkeyed")
            .await
            .is_err());
        let svc = ProwlarrCompatService::with_vault(hub.clone(), vault.clone());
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
        assert!(hub
            .db
            .get_kv("prowlarr_v1_compat_store")
            .await
            .unwrap()
            .is_none());
        assert_eq!(proxy.fields[0].value, Some(serde_json::json!("********")));
        let svc2 = ProwlarrCompatService::with_vault(hub, vault);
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

    #[tokio::test]
    async fn prowlarr_stale_plans_callback_rotation_and_proxy_route_refused_before_io() -> Result<()>
    {
        use axum::{http::StatusCode, routing::get, Json, Router};
        use serde_json::json;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };

        let rows = Arc::new(Mutex::new(vec![json!({"id": 4, "name": "unrelated"})]));
        let inventory_gets = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(Mutex::new(Vec::<String>::new()));
        let feed_hits = Arc::new(AtomicUsize::new(0));
        let download_hits = Arc::new(AtomicUsize::new(0));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let feed = format!(
            r#"<rss><channel><item><title>Example Release</title><guid>secret-guid</guid><enclosure url="{base}/download?apikey=upstream-secret" length="70"/></item></channel></rss>"#
        );

        let rows_get = Arc::clone(&rows);
        let gets_cnt = Arc::clone(&inventory_gets);
        let rows_post = Arc::clone(&rows);
        let writes_post = Arc::clone(&writes);
        let feed_cnt = Arc::clone(&feed_hits);
        let dl_cnt = Arc::clone(&download_hits);

        let app = Router::new()
            .route(
                "/api",
                get(move || {
                    feed_cnt.fetch_add(1, Ordering::SeqCst);
                    let body = feed.clone();
                    async move { body }
                }),
            )
            .route(
                "/download",
                get(move || {
                    dl_cnt.fetch_add(1, Ordering::SeqCst);
                    async { "<nzb><file/></nzb>" }
                }),
            )
            .route(
                "/api/v3/indexer",
                get(move || {
                    gets_cnt.fetch_add(1, Ordering::SeqCst);
                    let shared = Arc::clone(&rows_get);
                    async move {
                        let mut out = shared.lock().unwrap().clone();
                        for row in &mut out {
                            if let Some(fields) = row["fields"].as_array_mut() {
                                for field in fields.iter_mut().filter(|f| f["name"] == "apiKey") {
                                    field["value"] = json!("********");
                                }
                            }
                        }
                        Json(out)
                    }
                })
                .post(move |Json(mut body): Json<Value>| {
                    let shared = Arc::clone(&rows_post);
                    let w = Arc::clone(&writes_post);
                    async move {
                        let mut guard = shared.lock().unwrap();
                        body["id"] = json!(guard.len() + 10);
                        guard.push(body);
                        w.lock().unwrap().push("POST".into());
                        StatusCode::CREATED
                    }
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = std::env::temp_dir().join(format!("monarr-p03a-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let db = || Database::open(&dir.join("trial.db"));
        let vault = SecretVault::from_raw_key([19; 32]);
        let configs = ["tv", "other"].map(|id| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: if id == "tv" { vec![5000] } else { vec![2000] },
            burst: 20,
            requests_per_minute: 120,
            ..Default::default()
        });
        let start = || IndexerHub::from_configs(&configs, db()?, EventBus::default());
        let hub = start()?;
        hub.set_torznab_proxy_enabled(true);
        hub.hydrate_from_db().await?;

        let series_tag = hub
            .indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label": "series", "indexerIds": ["tv"]})),
            )
            .await?;
        let proxied_tag = hub
            .indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label": "proxied", "indexerIds": ["other"]})),
            )
            .await?;
        let series_id = series_tag["id"].as_i64().unwrap();
        let proxied_id = proxied_tag["id"].as_i64().unwrap();

        hub.indexer_resource(
            &vault,
            Kind::Proxy,
            Action::Create(json!({
                "name": "dead-proxy",
                "implementation": "Http",
                "tags": [proxied_id],
                "fields": [
                    {"name": "host", "value": "127.0.0.1"},
                    {"name": "port", "value": 1}
                ]
            })),
        )
        .await?;

        // Unavailable required proxy must never fall back to direct I/O.
        let proxy_only = hub
            .search(&SearchQuery {
                indexer_ids: vec!["other".into()],
                ..Default::default()
            })
            .await;
        assert!(proxy_only.errors.contains_key("other"));
        assert_eq!(feed_hits.load(Ordering::SeqCst), 0);

        let app_row = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Sonarr",
                    "name": "Sonarr",
                    "tags": [series_id],
                    "syncLevel": "fullSync",
                    "fields": [
                        {"name": "baseUrl", "value": base},
                        {"name": "apiKey", "value": "write-key"},
                        {"name": "prowlarrUrl", "value": base},
                        {"name": "allowWrites", "value": true}
                    ]
                })),
            )
            .await?;
        let app_id = app_row["id"].as_i64().unwrap();
        assert!(!app_row.to_string().contains("write-key"));

        let key1 = SecretString::new("callback-key-1");
        let preview1 = hub
            .reconcile_application_loopback_sim(&vault, app_id, &json!({}), Some(&key1))
            .await?;
        assert!(!preview1.to_string().contains("callback-key-1"));
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 1);
        assert!(writes.lock().unwrap().is_empty());

        // Stale planId is refused before any HTTP I/O (including GET inventory).
        let stale_apply = json!({
            "dryRun": false,
            "confirm": true,
            "revision": preview1["revision"],
            "planId": "stale"
        });
        assert!(hub
            .reconcile_application_loopback_sim(&vault, app_id, &stale_apply, Some(&key1))
            .await
            .is_err());
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 1);
        assert!(writes.lock().unwrap().is_empty());

        let apply1 = json!({
            "dryRun": false,
            "confirm": true,
            "revision": preview1["revision"],
            "planId": preview1["planId"]
        });
        let applied1 = hub
            .reconcile_application_loopback_sim(&vault, app_id, &apply1, Some(&key1))
            .await?;
        assert_eq!(applied1["writes"], 1);
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 3);
        assert_eq!(*writes.lock().unwrap(), ["POST"]);

        // An idempotent no-change apply without planId is still accepted.
        let no_plan_id = json!({
            "dryRun": false,
            "confirm": true,
            "revision": preview1["revision"]
        });
        let idempotent = hub
            .reconcile_application_loopback_sim(&vault, app_id, &no_plan_id, Some(&key1))
            .await?;
        assert_eq!(idempotent["writes"], 0);
        assert_eq!(idempotent["changes"], json!([]));
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 4);

        // Callback key rotation invalidates the old plan before any HTTP I/O.
        let key2 = SecretString::new("callback-key-2");
        assert!(hub
            .reconcile_application_loopback_sim(&vault, app_id, &apply1, Some(&key2))
            .await
            .is_err());
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 4);
        assert_eq!(*writes.lock().unwrap(), ["POST"]);

        let preview2 = hub
            .reconcile_application_loopback_sim(&vault, app_id, &json!({}), Some(&key2))
            .await?;
        assert!(!preview2.to_string().contains("callback-key-2"));
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 5);
        let apply2 = json!({
            "dryRun": false,
            "confirm": true,
            "revision": preview2["revision"],
            "planId": preview2["planId"]
        });

        // Application scope revision invalidates preview2 before HTTP I/O.
        let mut edited_app = hub
            .indexer_resource(&vault, Kind::Application, Action::Read(app_id))
            .await?;
        edited_app["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "syncCategories", "value": [5040]}));
        hub.indexer_resource(
            &vault,
            Kind::Application,
            Action::Replace(app_id, edited_app),
        )
        .await?;
        assert!(hub
            .reconcile_application_loopback_sim(&vault, app_id, &apply2, Some(&key2))
            .await
            .is_err());
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 5);

        // Issue a scoped Prowlarr release reference, then add and remove a proxy tag live.
        let search1 = hub
            .prowlarr_search(SearchQuery::default(), "alice", Some(app_id))
            .await?;
        assert!(!search1.to_string().contains("upstream-secret"));
        assert_eq!(feed_hits.load(Ordering::SeqCst), 1);
        let guid1 = search1["results"][0]["id"].as_str().unwrap().to_owned();

        let mut tag_row = hub
            .indexer_resource(&vault, Kind::Tag, Action::Read(proxied_id))
            .await?;
        tag_row["indexerIds"] = json!(["tv", "other"]);
        tag_row = hub
            .indexer_resource(&vault, Kind::Tag, Action::Replace(proxied_id, tag_row))
            .await?;

        assert!(hub
            .resolve_prowlarr_release("alice", "tv", &guid1)
            .await
            .is_err());
        assert!(hub
            .prowlarr_download_token("alice", "tv", &guid1)
            .await
            .is_err());
        assert_eq!(download_hits.load(Ordering::SeqCst), 0);

        let tv_proxied = hub
            .search(&SearchQuery {
                indexer_ids: vec!["tv".into()],
                ..Default::default()
            })
            .await;
        assert!(tv_proxied.errors.contains_key("tv"));
        assert_eq!(feed_hits.load(Ordering::SeqCst), 1);

        // Live proxy tag removal restores routing for "tv".
        tag_row["indexerIds"] = json!(["other"]);
        hub.indexer_resource(&vault, Kind::Tag, Action::Replace(proxied_id, tag_row))
            .await?;
        let search2 = hub
            .prowlarr_search(SearchQuery::default(), "alice", Some(app_id))
            .await?;
        assert_eq!(feed_hits.load(Ordering::SeqCst), 2);
        let guid2 = search2["results"][0]["id"].as_str().unwrap().to_owned();
        let token2 = hub.prowlarr_download_token("alice", "tv", &guid2).await?;
        hub.torznab_service()
            .handle_download_request("tv", &token2)
            .await?;
        assert_eq!(download_hits.load(Ordering::SeqCst), 1);

        // Restart retires in-memory scoped references and keeps old plans refused before I/O.
        drop(hub);
        let restarted = start()?;
        restarted.set_torznab_proxy_enabled(true);
        restarted.hydrate_from_db().await?;
        restarted
            .indexer_resource(&vault, Kind::Tag, Action::List)
            .await?;
        assert!(restarted
            .resolve_prowlarr_release("alice", "tv", &guid2)
            .await
            .is_err());
        assert!(restarted
            .prowlarr_download_token("alice", "tv", &guid2)
            .await
            .is_err());
        assert!(restarted
            .torznab_service()
            .handle_download_request("tv", &token2)
            .await
            .is_err());
        assert_eq!(download_hits.load(Ordering::SeqCst), 1);
        assert!(restarted
            .reconcile_application_loopback_sim(&vault, app_id, &apply2, Some(&key2))
            .await
            .is_err());
        assert_eq!(inventory_gets.load(Ordering::SeqCst), 5);
        assert_eq!(*writes.lock().unwrap(), ["POST"]);

        task.abort();
        drop(restarted);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_grab_claim_serializes_reuses_on_drop_and_refuses_replay() -> Result<()> {
        use axum::{routing::get, Router};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let feed = format!(
            r#"<rss><channel>
                <item><title>Release One</title><guid>secret-guid-1</guid><enclosure url="{base}/download?apikey=upstream-secret&amp;id=1" length="70"/></item>
                <item><title>Release Two</title><guid>secret-guid-2</guid><enclosure url="{base}/download?apikey=upstream-secret&amp;id=2" length="70"/></item>
            </channel></rss>"#
        );
        let app = Router::new().route("/api", get(move || async move { feed }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = Database::open_in_memory()?;
        let configs = ["tv", "other"].map(|id| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: if id == "tv" { vec![5000] } else { vec![2000] },
            burst: 10,
            requests_per_minute: 60,
            ..Default::default()
        });
        let hub = IndexerHub::from_configs(&configs, db, EventBus::default())?;
        hub.hydrate_from_db().await?;

        let search = hub
            .prowlarr_search(
                SearchQuery {
                    indexer_ids: vec!["tv".into()],
                    ..Default::default()
                },
                "alice",
                None,
            )
            .await?;
        let guid1 = search["results"][0]["id"].as_str().unwrap().to_owned();
        let guid2 = search["results"][1]["id"].as_str().unwrap().to_owned();
        assert_ne!(guid1, guid2);

        // Wrong principal or wrong indexer is rejected.
        assert!(matches!(
            hub.claim_prowlarr_grab("bob", "tv", &guid1).await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            hub.claim_prowlarr_grab("alice", "other", &guid1).await,
            Err(MonarrError::NotFound(_))
        ));

        // Concurrent claim on the same guid is refused while held, without
        // blocking legitimate reads or unrelated guids.
        let claim1 = hub.claim_prowlarr_grab("alice", "tv", &guid1).await?;
        assert!(!*claim1);
        let concurrent = hub.claim_prowlarr_grab("alice", "tv", &guid1).await;
        assert!(matches!(concurrent, Err(MonarrError::Policy(_))));
        let concurrent_msg = concurrent.unwrap_err().to_string();
        assert!(!concurrent_msg.contains("upstream-secret"));
        assert!(!concurrent_msg.contains(&guid1));
        assert!(!concurrent_msg.contains("alice"));

        assert!(hub
            .resolve_prowlarr_release("alice", "tv", &guid1)
            .await
            .is_ok());
        assert!(hub
            .prowlarr_download_token("alice", "tv", &guid1)
            .await
            .is_ok());

        let claim2 = hub.claim_prowlarr_grab("alice", "tv", &guid2).await?;
        assert!(!*claim2);
        drop(claim2);

        // Dropping an unconsumed claim allows re-use.
        drop(claim1);
        let mut reclaimed = hub.claim_prowlarr_grab("alice", "tv", &guid1).await?;
        assert!(!*reclaimed);
        *reclaimed = true;
        drop(reclaimed);

        // Consumed reference refuses replay with secret-free policy while
        // legitimate reads and unrelated guids remain unaffected.
        let replay = hub.claim_prowlarr_grab("alice", "tv", &guid1).await;
        assert!(matches!(replay, Err(MonarrError::Policy(_))));
        let replay_msg = replay.unwrap_err().to_string();
        assert!(!replay_msg.contains("upstream-secret"));
        assert!(!replay_msg.contains(&guid1));
        assert!(!replay_msg.contains("alice"));

        assert!(hub
            .resolve_prowlarr_release("alice", "tv", &guid1)
            .await
            .is_ok());
        assert!(hub
            .prowlarr_download_token("alice", "tv", &guid1)
            .await
            .is_ok());
        assert!(hub.claim_prowlarr_grab("alice", "tv", &guid2).await.is_ok());

        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_wrong_scope_probe_preserves_owner_reference_and_expiry() -> Result<()> {
        use axum::{routing::get, Router};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let feed = format!(
            r#"<rss><channel>
                <item><title>Scoped Release</title><guid>secret-guid-scoped</guid><enclosure url="{base}/download?apikey=upstream-secret&amp;id=1" length="70"/></item>
            </channel></rss>"#
        );
        let app = Router::new().route("/api", get(move || async move { feed }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = Database::open_in_memory()?;
        let configs = ["tv", "other"].map(|id| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: if id == "tv" { vec![5000] } else { vec![2000] },
            burst: 10,
            requests_per_minute: 60,
            ..Default::default()
        });
        let hub = IndexerHub::from_configs(&configs, db, EventBus::default())?;
        hub.hydrate_from_db().await?;

        let search = hub
            .prowlarr_search(
                SearchQuery {
                    indexer_ids: vec!["tv".into()],
                    ..Default::default()
                },
                "alice",
                None,
            )
            .await?;
        let guid = search["results"][0]["id"].as_str().unwrap().to_owned();

        // Denied probes (empty principal, wrong principal, wrong valid indexer) must not evict.
        for (principal, indexer) in [("", "tv"), ("bob", "tv"), ("alice", "other")] {
            assert!(matches!(
                hub.resolve_prowlarr_release(principal, indexer, &guid)
                    .await,
                Err(MonarrError::NotFound(_))
            ));
            assert!(matches!(
                hub.prowlarr_download_token(principal, indexer, &guid).await,
                Err(MonarrError::NotFound(_))
            ));
            assert!(matches!(
                hub.claim_prowlarr_grab(principal, indexer, &guid).await,
                Err(MonarrError::NotFound(_))
            ));
        }

        // Rightful owner can still use the same token.
        assert!(hub
            .resolve_prowlarr_release("alice", "tv", &guid)
            .await
            .is_ok());
        assert!(hub
            .prowlarr_download_token("alice", "tv", &guid)
            .await
            .is_ok());
        let claim = hub.claim_prowlarr_grab("alice", "tv", &guid).await?;
        drop(claim);

        // Expiry check still evicts when probed by the rightful owner.
        {
            let mut refs = hub.releases.0.lock().unwrap();
            let mut expired = refs.remove(&guid).unwrap();
            expired.expires_at = Utc::now();
            refs.insert(guid.clone(), expired);
        }
        assert!(matches!(
            hub.resolve_prowlarr_release("alice", "tv", &guid).await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(hub.releases.0.lock().unwrap().peek(&guid).is_none());

        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn prowlarr_reconcile_application_retires_sonarr_and_radarr_before_io_or_mutation(
    ) -> Result<()> {
        use axum::{http::StatusCode, Router};
        use serde_json::json;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_fallback = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().fallback(move || {
            let cnt = Arc::clone(&hits_fallback);
            async move {
                cnt.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = Database::open_in_memory()?;
        let vault = SecretVault::from_raw_key([23; 32]);
        let configs = ["tv", "movies"].map(|id| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: if id == "tv" { vec![5000] } else { vec![2000] },
            ..Default::default()
        });
        let hub = IndexerHub::from_configs(&configs, db, EventBus::default())?;
        hub.set_torznab_proxy_enabled(true);
        hub.hydrate_from_db().await?;

        let series_tag = hub
            .indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label": "series", "indexerIds": ["tv"]})),
            )
            .await?;
        let films_tag = hub
            .indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label": "films", "indexerIds": ["movies"]})),
            )
            .await?;
        let series_id = series_tag["id"].as_i64().unwrap();
        let films_id = films_tag["id"].as_i64().unwrap();

        let sonarr = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Sonarr",
                    "name": "Sonarr",
                    "tags": [series_id],
                    "syncLevel": "fullSync",
                    "fields": [
                        {"name": "baseUrl", "value": base},
                        {"name": "apiKey", "value": "sonarr-secret"},
                        {"name": "prowlarrUrl", "value": base},
                        {"name": "allowWrites", "value": true}
                    ]
                })),
            )
            .await?;
        let radarr = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Radarr",
                    "name": "Radarr",
                    "tags": [films_id],
                    "syncLevel": "fullSync",
                    "fields": [
                        {"name": "baseUrl", "value": base},
                        {"name": "apiKey", "value": "radarr-secret"},
                        {"name": "prowlarrUrl", "value": base},
                        {"name": "allowWrites", "value": true}
                    ]
                })),
            )
            .await?;
        let disabled = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Sonarr",
                    "name": "DisabledSonarr",
                    "enable": false,
                    "tags": [series_id],
                    "syncLevel": "disabled",
                    "fields": [
                        {"name": "baseUrl", "value": base},
                        {"name": "apiKey", "value": "disabled-secret"},
                        {"name": "prowlarrUrl", "value": base}
                    ]
                })),
            )
            .await?;

        let key = SecretString::new("callback-key");
        assert!(matches!(
            hub.reconcile_application(&vault, 9999, &json!({}), Some(&key))
                .await,
            Err(MonarrError::NotFound(_))
        ));

        let disabled_res = hub
            .reconcile_application(
                &vault,
                disabled["id"].as_i64().unwrap(),
                &json!({}),
                Some(&key),
            )
            .await?;
        assert_eq!(disabled_res["disabled"], json!(true));
        assert_eq!(disabled_res["writes"], json!(0));
        assert_eq!(disabled_res["changes"], json!([]));

        let final_rev = disabled["revision"].as_u64().unwrap();
        assert_eq!(disabled_res["revision"], json!(final_rev));

        for app_row in [&sonarr, &radarr] {
            let app_id = app_row["id"].as_i64().unwrap();
            let ledger_before = hub
                .db
                .indexer_delivery(&vault, app_id, final_rev, None)
                .await?;
            assert!(ledger_before.get("owned").is_none_or(Value::is_null));
            assert!(ledger_before.get("endpoint").is_none());

            let apply_req = json!({"dryRun": false, "confirm": true, "revision": final_rev});
            for req in [json!({}), apply_req] {
                for cb in [Some(&key), None] {
                    let err = hub
                        .reconcile_application(&vault, app_id, &req, cb)
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(err, MonarrError::Policy(ref msg) if msg == "external application sync is retired; use zero-hop internal sync"),
                        "unexpected error: {err:?}"
                    );
                }
            }
            let ledger_after = hub
                .db
                .indexer_delivery(&vault, app_id, final_rev, None)
                .await?;
            assert_eq!(ledger_after, ledger_before);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Zero-hop internal sync descriptors continue functioning.
        let svc = ProwlarrCompatService::with_vault(hub, vault);
        let sync = svc.build_internal_sync_descriptors().await?;
        let sonarr_sync = sync.iter().find(|s| s.app == "sonarr").unwrap();
        let radarr_sync = sync.iter().find(|s| s.app == "radarr").unwrap();
        let cross_seed_sync = sync.iter().find(|s| s.app == "cross_seed").unwrap();
        assert_eq!(
            sonarr_sync
                .synced_indexers
                .iter()
                .map(|i| i.indexer_id.as_str())
                .collect::<Vec<_>>(),
            vec!["tv"]
        );
        assert_eq!(sonarr_sync.synced_indexers[0].categories, vec![5000]);
        assert_eq!(
            radarr_sync
                .synced_indexers
                .iter()
                .map(|i| i.indexer_id.as_str())
                .collect::<Vec<_>>(),
            vec!["movies"]
        );
        assert_eq!(radarr_sync.synced_indexers[0].categories, vec![2000]);
        let mut cross_seed_ids: Vec<&str> = cross_seed_sync
            .synced_indexers
            .iter()
            .map(|i| i.indexer_id.as_str())
            .collect();
        cross_seed_ids.sort_unstable();
        assert_eq!(cross_seed_ids, vec!["movies", "tv"]);

        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn local_application_profile_reconciliation_rejects_stale_revisions_preserves_edits_and_keeps_retired_targets_silent(
    ) -> Result<()> {
        use axum::{http::StatusCode, Router};
        use serde_json::json;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_fallback = Arc::clone(&hits);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().fallback(move || {
            let cnt = Arc::clone(&hits_fallback);
            async move {
                cnt.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = Database::open_in_memory()?;
        let vault = SecretVault::from_raw_key([31; 32]);
        let configs = ["tv", "movies"].map(|id| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: if id == "tv" { vec![5000] } else { vec![2000] },
            ..Default::default()
        });
        let hub = IndexerHub::from_configs(&configs, db, EventBus::default())?;
        hub.set_torznab_proxy_enabled(true);
        hub.hydrate_from_db().await?;

        let series_tag = hub
            .indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label": "series", "indexerIds": ["tv"]})),
            )
            .await?;
        let films_tag = hub
            .indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(json!({"label": "films", "indexerIds": ["movies"]})),
            )
            .await?;
        let series_id = series_tag["id"].as_i64().unwrap();
        let films_id = films_tag["id"].as_i64().unwrap();

        let sonarr = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Sonarr",
                    "name": "Sonarr",
                    "tags": [series_id],
                    "syncLevel": "fullSync",
                    "fields": [
                        {"name": "baseUrl", "value": format!("{base}/sonarr")},
                        {"name": "apiKey", "value": "sonarr-secret"},
                        {"name": "prowlarrUrl", "value": base},
                        {"name": "allowWrites", "value": true}
                    ]
                })),
            )
            .await?;
        let radarr = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Radarr",
                    "name": "Radarr",
                    "tags": [films_id],
                    "syncLevel": "fullSync",
                    "fields": [
                        {"name": "baseUrl", "value": format!("{base}/radarr")},
                        {"name": "apiKey", "value": "radarr-secret"},
                        {"name": "prowlarrUrl", "value": base},
                        {"name": "allowWrites", "value": true}
                    ]
                })),
            )
            .await?;
        let mut disabled = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(json!({
                    "implementation": "Sonarr",
                    "name": "DisabledSonarr",
                    "enable": false,
                    "tags": [series_id],
                    "syncLevel": "disabled",
                    "fields": [
                        {"name": "baseUrl", "value": format!("{base}/disabled")},
                        {"name": "apiKey", "value": "disabled-secret"},
                        {"name": "prowlarrUrl", "value": base}
                    ]
                })),
            )
            .await?;
        let disabled_id = disabled["id"].as_i64().unwrap();
        let stale_rev = disabled["revision"].as_u64().unwrap();

        // Local operator edit at current revision succeeds and preserves unrelated resources.
        disabled["name"] = json!("DisabledSonarrEdited");
        let updated = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Replace(disabled_id, disabled.clone()),
            )
            .await?;
        let current_rev = updated["revision"].as_u64().unwrap();
        assert!(current_rev > stale_rev);
        assert_eq!(updated["name"], json!("DisabledSonarrEdited"));
        assert_eq!(updated["tags"], json!([series_id]));

        // Stale revision edit is rejected without mutating state.
        let stale_err = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Replace(disabled_id, disabled),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(stale_err, MonarrError::Policy(ref msg) if msg == "indexer resource revision conflict"),
            "unexpected stale replace error: {stale_err:?}"
        );
        assert_eq!(
            hub.indexer_resource(
                &vault,
                Kind::Application,
                Action::Read(sonarr["id"].as_i64().unwrap()),
            )
            .await?["name"],
            json!("Sonarr")
        );

        // Stale revision sync request is rejected before mutation or I/O.
        let key = SecretString::new("callback-key");
        for target_id in [
            disabled_id,
            sonarr["id"].as_i64().unwrap(),
            radarr["id"].as_i64().unwrap(),
        ] {
            let err = hub
                .reconcile_application(
                    &vault,
                    target_id,
                    &json!({"dryRun": false, "confirm": true, "revision": stale_rev}),
                    Some(&key),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(ref msg) if msg == "indexer resource revision conflict"),
                "unexpected stale sync error: {err:?}"
            );
        }

        // Replaying disabled reconciliation at current revision is idempotent with zero writes.
        for _ in 0..2 {
            let res = hub
                .reconcile_application(
                    &vault,
                    disabled_id,
                    &json!({"dryRun": false, "confirm": true, "revision": current_rev}),
                    Some(&key),
                )
                .await?;
            assert_eq!(res["revision"], json!(current_rev));
            assert_eq!(res["disabled"], json!(true));
            assert_eq!(res["writes"], json!(0));
            assert_eq!(res["changes"], json!([]));
        }

        // Enabled retired Sonarr/Radarr targets are refused with zero network requests.
        for target in [&sonarr, &radarr] {
            let target_id = target["id"].as_i64().unwrap();
            let target_rev = target["revision"].as_u64().unwrap();
            let err = hub
                .reconcile_application(
                    &vault,
                    target_id,
                    &json!({"dryRun": false, "confirm": true, "revision": target_rev}),
                    Some(&key),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(ref msg) if msg == "external application sync is retired; use zero-hop internal sync"),
                "unexpected retired target error: {err:?}"
            );
        }

        // Zero-hop local sync descriptors still work with zero outbound traffic.
        let svc = ProwlarrCompatService::with_vault(hub, vault);
        let sync = svc.build_internal_sync_descriptors().await?;
        assert_eq!(sync.len(), 3);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn disabled_application_reconcile_returns_app_revision_not_global_revision() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        let vault = SecretVault::from_raw_key([41; 32]);
        let configs = [IndexerConfig {
            id: "tv".into(),
            name: "tv".into(),
            url: "https://indexer.example/api".into(),
            kind: IndexerKind::Newznab,
            categories: vec![5000],
            ..Default::default()
        }];
        let hub = IndexerHub::from_configs(&configs, db, EventBus::default())?;
        hub.set_torznab_proxy_enabled(true);
        hub.hydrate_from_db().await?;

        let disabled = hub
            .indexer_resource(
                &vault,
                Kind::Application,
                Action::Create(serde_json::json!({
                    "implementation": "Sonarr",
                    "name": "DisabledSonarr",
                    "enable": false,
                    "syncLevel": "disabled",
                    "fields": [
                        {"name": "baseUrl", "value": "https://sonarr.example"},
                        {"name": "apiKey", "value": "disabled-secret"},
                        {"name": "prowlarrUrl", "value": "https://prowlarr.example"}
                    ]
                })),
            )
            .await?;
        let app_rev = disabled["revision"].as_u64().unwrap();

        // Advance the global indexer-resource revision after creating the disabled app.
        let newer = hub
            .indexer_resource(
                &vault,
                Kind::Tag,
                Action::Create(serde_json::json!({"label": "bump", "indexerIds": ["tv"]})),
            )
            .await?;
        let global_rev = newer["revision"].as_u64().unwrap();
        assert!(global_rev > app_rev);

        let res = hub
            .reconcile_application(
                &vault,
                disabled["id"].as_i64().unwrap(),
                &serde_json::json!({}),
                None,
            )
            .await?;
        assert_eq!(res["disabled"], serde_json::json!(true));
        assert_eq!(res["changes"], serde_json::json!([]));
        assert_eq!(res["writes"], serde_json::json!(0));
        assert_eq!(res["revision"], serde_json::json!(app_rev));
        assert_ne!(res["revision"], serde_json::json!(global_rev));
        Ok(())
    }

    #[tokio::test]
    async fn idx09_idx10_idx14_proxy_public_pagination_and_redaction() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = axum::Router::new().route(
            "/api",
            axum::routing::get(|| async {
                let mut items = String::new();
                for i in 0..25 {
                    items.push_str(&format!(
                        "<item><title>Rel.{i:02}.1080p</title><link>https://tz.test/dl/{i}</link><enclosure url=\"https://tz.test/dl/{i}\" length=\"1000\" type=\"application/x-bittorrent\"/></item>"
                    ));
                }
                format!(r#"<?xml version="1.0"?><rss version="2.0"><channel>{items}</channel></rss>"#)
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = monarr_db::Database::open_in_memory()?;
        let mut tz_cfg = IndexerConfig {
            id: "tz-page".into(),
            name: "TZ Page".into(),
            kind: monarr_core::config::IndexerKind::Torznab,
            url: format!("{base}/api"),
            enabled: true,
            requests_per_minute: 60,
            burst: 5,
            ..Default::default()
        };
        tz_cfg.extra_params.insert(
            "notes".into(),
            "see https://tracker.test/dl?torrent_pass=TOPSECRET123".into(),
        );
        let hub = IndexerHub::from_configs(&[tz_cfg], db, monarr_core::EventBus::default())?;
        let svc = hub.prowlarr_compat_service();

        // IDX-10: offset=10, limit=10 returns page 2 (10 items, not 0).
        let page2 = svc
            .search(&ProwlarrSearchQuery {
                query: Some("Rel".into()),
                limit: Some(10),
                offset: Some(10),
                ..Default::default()
            })
            .await;
        assert_eq!(page2.len(), 10, "page 2 must have 10 items");

        // IDX-14: extra_params URL secret redacted in list_indexers.
        let list = svc.list_indexers().await;
        let dumped = serde_json::to_string(&list).unwrap();
        assert!(!dumped.contains("TOPSECRET123"), "secret leaked: {dumped}");

        // IDX-09: tag-based proxy applies to public Nyaa and TorrentRss.
        let mut routes = ResourceProjection::default();
        routes.tags.insert(1, "public-proxy".into());
        routes
            .proxies
            .upsert_rule(crate::flaresolverr::IndexerProxyRule {
                id: "1".into(),
                name: "PubProxy".into(),
                proxy_url: "http://127.0.0.1:3128".into(),
                tags: vec!["public-proxy".into()],
                enabled: true,
            });
        for kind in [
            monarr_core::config::IndexerKind::Nyaa,
            monarr_core::config::IndexerKind::TorrentRss,
        ] {
            let mut m = IndexerHub::build_managed_indexer(
                &hub.http,
                &hub.http_no_proxy,
                IndexerConfig {
                    id: format!("pub-{kind:?}"),
                    name: format!("Pub {kind:?}"),
                    kind,
                    url: "https://public.example/rss".into(),
                    enabled: true,
                    ..Default::default()
                },
                crate::IndexerMeta {
                    source_app: "config".into(),
                    protocol: "torrent".into(),
                    privacy: Some("public".into()),
                    implementation: None,
                    preset_id: None,
                    categories_count: 0,
                    stats: None,
                    searchable: true,
                    supported_id_schemes: Vec::new(),
                },
                None,
                &hub.clock,
            );
            routes.assignments.insert(m.cfg.id.clone(), vec![1]);
            hub.apply_effective_proxy(&mut m, &routes);
            assert_eq!(m.cfg.proxy_url.as_deref(), Some("http://127.0.0.1:3128"));
        }

        srv.abort();
        Ok(())
    }
}
