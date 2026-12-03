use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use monarr_core::config::CollectionsModuleConfig;
use monarr_core::{
    redact_url_secrets, ArrModuleMeta, CatalogItem, CollectionRule, MediaKind, Module, ModuleId,
    MonarrError, PostImportProcessor, Result, SafetyVerdict,
};
use monarr_db::Database;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionSyncEntry {
    pub collection_id: String,
    pub collection_name: String,
    pub matched_titles: Vec<String>,
    pub matched_rating_keys: Vec<String>,
    pub overlay_label: Option<String>,
    pub synced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionSyncReport {
    pub plex_url: String,
    pub section_id: u32,
    pub dry_run: bool,
    pub collections_evaluated: usize,
    pub collections_synced: usize,
    pub items_tagged: usize,
    pub entries: Vec<CollectionSyncEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterializedCollection {
    pub id: String,
    pub name: String,
    pub media_kind: MediaKind,
    pub overlay_label: Option<String>,
    pub matched_item_ids: Vec<String>,
    pub matched_titles: Vec<String>,
}

/// Smart collections & metadata overlay coordinator (Kometa / PMM).
#[derive(Clone)]
pub struct CollectionsEngine {
    cfg: CollectionsModuleConfig,
    db: Database,
    http: reqwest::Client,
}

impl CollectionsEngine {
    pub fn new(cfg: CollectionsModuleConfig, db: Database) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(15))
            .user_agent("monarr-kometa/1.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { cfg, db, http }
    }

    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http = client;
        self
    }

    pub fn default_rules() -> Vec<CollectionRule> {
        vec![
            CollectionRule {
                id: "col-4k-movies".into(),
                name: "4K / UHD Movies".into(),
                media_kind: MediaKind::Movie,
                query_filter: "quality:uhd".into(),
                overlay_label: Some("4K".into()),
            },
            CollectionRule {
                id: "col-recent-tv".into(),
                name: "Recent Series (2022+)".into(),
                media_kind: MediaKind::Tv,
                query_filter: "year>=2022".into(),
                overlay_label: Some("NEW".into()),
            },
            CollectionRule {
                id: "col-wanted".into(),
                name: "Missing / Wanted Movies".into(),
                media_kind: MediaKind::Movie,
                query_filter: "status:wanted".into(),
                overlay_label: None,
            },
        ]
    }

    pub async fn evaluate_collections(
        &self,
        custom_rules: Option<Vec<CollectionRule>>,
    ) -> Result<Vec<MaterializedCollection>> {
        let rules = custom_rules.unwrap_or_else(Self::default_rules);
        let items = self.db.list_catalog_items(None).await?;
        let files = self.db.list_media_files(None).await?;

        let mut out = Vec::with_capacity(rules.len());
        for rule in rules {
            let mut matched_ids = Vec::new();
            let mut matched_titles = Vec::new();
            for item in items.iter().filter(|i| i.kind == rule.media_kind) {
                let matches = if let Some(yr_s) = rule.query_filter.strip_prefix("year>=") {
                    yr_s.parse::<u16>()
                        .is_ok_and(|min_y| item.year.is_some_and(|y| y >= min_y))
                } else if let Some(st) = rule.query_filter.strip_prefix("status:") {
                    item.status.eq_ignore_ascii_case(st)
                } else if let Some(q) = rule.query_filter.strip_prefix("quality:") {
                    let ql = q.to_ascii_lowercase();
                    item.quality_profile.to_ascii_lowercase().contains(&ql)
                        || files.iter().any(|f| {
                            f.catalog_item_id == item.id
                                && (f.quality_label.to_ascii_lowercase().contains(&ql)
                                    || (ql == "uhd" && f.quality_label.contains("2160")))
                        })
                } else {
                    item.title
                        .to_ascii_lowercase()
                        .contains(&rule.query_filter.to_ascii_lowercase())
                };
                if matches {
                    matched_ids.push(item.id.clone());
                    matched_titles.push(item.title.clone());
                }
            }
            out.push(MaterializedCollection {
                id: rule.id,
                name: rule.name,
                media_kind: rule.media_kind,
                overlay_label: rule.overlay_label,
                matched_item_ids: matched_ids,
                matched_titles,
            });
        }

        if !self.cfg.dry_run {
            if let Ok(val) = serde_json::to_value(&out) {
                let _ = self.db.set_kv("kometa_collections", &val).await;
            }
        }
        Ok(out)
    }

    /// Push evaluated smart collections as Plex collection tags for matching items in `section_id`.
    /// Honors `dry_run` (falling back to `self.cfg.dry_run` when `None`), never mutating Plex
    /// during dry-run and never logging or exposing `plex_token`.
    pub async fn sync_collections_to_plex(
        &self,
        plex_url: &str,
        plex_token: &str,
        section_id: u32,
        dry_run: Option<bool>,
    ) -> Result<CollectionSyncReport> {
        let effective_dry_run = dry_run.unwrap_or(self.cfg.dry_run);
        let parsed = reqwest::Url::parse(plex_url.trim()).map_err(|e| {
            MonarrError::Config(format!(
                "invalid plex_url '{}': {e}",
                redact_url_secrets(plex_url.trim())
            ))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(MonarrError::Config(
                "plex_url must use http:// or https:// with a valid host".into(),
            ));
        }
        let base_url = plex_url.trim().trim_end_matches('/').to_string();
        let safe_plex_url = redact_url_secrets(&base_url);

        let collections = self.evaluate_collections(None).await?;
        let collections_evaluated = collections.len();

        if effective_dry_run {
            let entries = collections
                .into_iter()
                .map(|col| CollectionSyncEntry {
                    collection_id: col.id,
                    collection_name: col.name,
                    matched_titles: col.matched_titles,
                    matched_rating_keys: Vec::new(),
                    overlay_label: col.overlay_label,
                    synced: false,
                })
                .collect();
            return Ok(CollectionSyncReport {
                plex_url: safe_plex_url,
                section_id,
                dry_run: true,
                collections_evaluated,
                collections_synced: 0,
                items_tagged: 0,
                entries,
            });
        }

        if plex_token.trim().is_empty() {
            return Err(MonarrError::Config(
                "Plex X-Plex-Token must not be empty when syncing live".into(),
            ));
        }

        if let Ok(val) = serde_json::to_value(&collections) {
            let _ = self.db.set_kv("kometa_collections", &val).await;
        }

        let section_url = format!("{base_url}/library/sections/{section_id}/all");
        let resp = self
            .http
            .get(&section_url)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Token", plex_token)
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "plex section fetch '{}' failed: {e}",
                    redact_url_secrets(&section_url)
                ))
            })?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(MonarrError::Policy(format!(
                "plex authentication rejected (HTTP {})",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(MonarrError::Network(format!(
                "plex section fetch '{}' returned HTTP {}",
                redact_url_secrets(&section_url),
                status.as_u16()
            )));
        }

        let payload: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid plex section JSON: {e}")))?;

        let mut title_to_keys: HashMap<String, Vec<String>> = HashMap::new();
        if let Some(items) = payload
            .pointer("/MediaContainer/Metadata")
            .and_then(|v| v.as_array())
        {
            for item in items {
                let rating_key = item.get("ratingKey").and_then(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                });
                let title = item.get("title").and_then(|v| v.as_str());
                if let (Some(rk), Some(t)) = (rating_key, title) {
                    title_to_keys
                        .entry(t.trim().to_ascii_lowercase())
                        .or_default()
                        .push(rk);
                }
            }
        }

        let mut entries = Vec::with_capacity(collections.len());
        let mut collections_synced = 0usize;
        let mut items_tagged = 0usize;

        for col in collections {
            let plex_type = match col.media_kind {
                MediaKind::Tv => "2",
                _ => "1",
            };
            let mut matched_rating_keys = Vec::new();
            for title in &col.matched_titles {
                if let Some(keys) = title_to_keys.get(&title.trim().to_ascii_lowercase()) {
                    for rk in keys {
                        if !matched_rating_keys.contains(rk) {
                            matched_rating_keys.push(rk.clone());
                        }
                    }
                }
            }

            let mut col_synced = false;
            for rk in &matched_rating_keys {
                let put_resp = self
                    .http
                    .put(&section_url)
                    .header("Accept", "application/json")
                    .header("X-Plex-Product", "Monarr")
                    .header("X-Plex-Token", plex_token)
                    .query(&[
                        ("type", plex_type),
                        ("id", rk.as_str()),
                        ("collection[0].tag.tag", col.name.as_str()),
                        ("collection.locked", "1"),
                    ])
                    .send()
                    .await
                    .map_err(|e| {
                        MonarrError::Network(format!(
                            "plex collection update '{}' failed: {e}",
                            redact_url_secrets(&section_url)
                        ))
                    })?;

                let put_status = put_resp.status();
                if put_status == StatusCode::UNAUTHORIZED || put_status == StatusCode::FORBIDDEN {
                    return Err(MonarrError::Policy(format!(
                        "plex authentication rejected during collection sync (HTTP {})",
                        put_status.as_u16()
                    )));
                }
                if !put_status.is_success() {
                    return Err(MonarrError::Network(format!(
                        "plex collection update returned HTTP {}",
                        put_status.as_u16()
                    )));
                }
                items_tagged += 1;
                col_synced = true;
            }
            if col_synced {
                collections_synced += 1;
            }
            entries.push(CollectionSyncEntry {
                collection_id: col.id,
                collection_name: col.name,
                matched_titles: col.matched_titles,
                matched_rating_keys,
                overlay_label: col.overlay_label,
                synced: col_synced,
            });
        }

        debug!(
            plex_url = %safe_plex_url,
            section_id,
            collections_synced,
            items_tagged,
            "kometa plex collection sync completed"
        );

        Ok(CollectionSyncReport {
            plex_url: safe_plex_url,
            section_id,
            dry_run: false,
            collections_evaluated,
            collections_synced,
            items_tagged,
            entries,
        })
    }
}

#[async_trait]
impl PostImportProcessor for CollectionsEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Collections)
            .expect("kometa metadata registered")
    }

    fn check_inode_safety(&self, _safety: &SafetyVerdict) -> Result<()> {
        Ok(())
    }

    async fn plan_action(
        &self,
        item: &CatalogItem,
        _file_path: &Path,
        _safety: &SafetyVerdict,
        dry_run: bool,
    ) -> Result<serde_json::Value> {
        let cols = self.evaluate_collections(None).await?;
        let matched: Vec<_> = cols
            .into_iter()
            .filter(|c| c.matched_item_ids.contains(&item.id))
            .map(|c| c.name)
            .collect();
        Ok(serde_json::json!({
            "module": "kometa",
            "catalog_item_id": item.id,
            "matched_collections": matched,
            "apply_overlays": self.cfg.apply_overlays,
            "dry_run": dry_run,
        }))
    }
}

#[async_trait]
impl Module for CollectionsEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Collections
    }

    fn display_name(&self) -> &'static str {
        "Smart Collections & Overlays (Kometa)"
    }

    fn description(&self) -> &'static str {
        "Declarative collection builder & overlay planner over shared CatalogItem and MediaFile state"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            apply_overlays = self.cfg.apply_overlays,
            "kometa collections module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
