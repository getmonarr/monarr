use crate::sonarr_radarr::InteractiveSearchRequest;
use crate::{build_safety_verdict, MediaManager};
use chrono::{DateTime, Utc};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{SeriesStatus, SonarrDomain, SonarrSeriesMeta};
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef, ExternalIdScheme, MediaKind,
    MonarrError, NodeStatus, ReleaseCandidate, Result, SearchQuery, TransferBackend,
    TransferBinding, TransferBindingState,
};
use monarr_db::{ImportExclusionRow, MediaFileDetailsRow, MediaFileEntry};
use monarr_scoring::{
    canonical_title_matches, normalize_search_title, parse_episode_title, ArrQuality, CustomFormat,
    DelayProfile, QualityModel, ReleaseProfile,
};
use monarr_storage::StorageEngine;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TvRssSyncReport {
    pub dry_run: bool,
    pub canary_only: bool,
    pub rss_candidates: usize,
    pub searched_canary_items: usize,
    pub monitored_series: usize,
    pub evaluated_matches: usize,
    pub would_grab: Vec<Value>,
    pub grabbed: Vec<Value>,
    pub skipped: usize,
    pub errors: BTreeMap<String, String>,
    pub duration_ms: u64,
}

pub(crate) fn deterministic_compat_id(raw: &str, offset: u64) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in raw.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash % 1_000_000_000).saturating_add(offset).max(1)
}

pub fn sonarr_compat_series_id(item: &CatalogItem) -> u64 {
    if let Some(id) = item
        .metadata_json
        .get("sonarr_id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
    {
        return id;
    }
    if let Some(rest) = item.id.strip_prefix("sonarr:") {
        if let Ok(parsed) = rest.parse::<u64>() {
            if parsed > 0 && parsed <= 1_000_000_000 {
                return parsed;
            }
        }
    }
    deterministic_compat_id(&item.id, 100_000_000)
}

pub fn sonarr_compat_episode_id(node: &CatalogNode) -> u64 {
    if let Some(id) = node
        .domain_meta
        .get("sonarr_episode_id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
    {
        return id;
    }
    deterministic_compat_id(&node.id, 100_000_000)
}

pub fn sonarr_compat_episode_file_id(file: &MediaFileEntry) -> u64 {
    if let Some(rest) = file.id.strip_prefix("sonarr:ef:") {
        if let Ok(parsed) = rest.parse::<u64>() {
            if parsed > 0 {
                return parsed;
            }
        }
    }
    deterministic_compat_id(&file.id, 100_000_000)
}

pub fn sonarr_compat_quality_profile_id(row_id: &str, fallback_idx: usize) -> u64 {
    if let Some(rest) = row_id.strip_prefix("sonarr:") {
        if let Ok(parsed) = rest.parse::<u64>() {
            if parsed > 0 {
                return parsed;
            }
        }
    }
    100 + fallback_idx as u64
}

pub(crate) fn title_slug(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

pub(crate) fn tv_series_matches_title(
    cand_clean: &str,
    item: &CatalogItem,
    alt_cleans: &[String],
) -> bool {
    canonical_title_matches(cand_clean, &item.title, alt_cleans)
}

#[cfg(feature = "tv")]
fn parse_tvmaze_show_to_compat(
    show: &Value,
    existing: Option<(&CatalogItem, Vec<CatalogNode>, Vec<MediaFileEntry>)>,
    qp_id: u64,
    default_root: &Path,
) -> Value {
    let title = show
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Unknown")
        .to_string();
    let tvdb_id = show
        .pointer("/externals/thetvdb")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let imdb_id = show
        .pointer("/externals/imdb")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let tvmaze_id = show.get("id").and_then(Value::as_u64).unwrap_or(0);
    let premiered = show.get("premiered").and_then(Value::as_str);
    let year = premiered
        .and_then(|s| s.get(..4))
        .and_then(|y| y.parse::<u16>().ok())
        .unwrap_or(0);
    let status_raw = show
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("continuing")
        .to_ascii_lowercase();
    let status = if status_raw.contains("end") || status_raw.contains("cancel") {
        "ended"
    } else if status_raw.contains("development") || status_raw.contains("upcoming") {
        "upcoming"
    } else {
        "continuing"
    };
    let overview = show
        .get("summary")
        .and_then(Value::as_str)
        .map(strip_basic_html);
    let network = show
        .pointer("/network/name")
        .or_else(|| show.pointer("/webChannel/name"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let runtime = show
        .get("averageRuntime")
        .or_else(|| show.get("runtime"))
        .and_then(Value::as_u64)
        .unwrap_or(30);
    let genres = show
        .get("genres")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut images = Vec::new();
    if let Some(orig) = show.pointer("/image/original").and_then(Value::as_str) {
        images.push(json!({ "coverType": "poster", "remoteUrl": orig, "url": orig }));
    }
    let air_time = show
        .pointer("/schedule/time")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rating_val = show
        .pointer("/rating/average")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let (id, monitored, path, root_folder_path, seasons_json, stats_json, added_str) =
        if let Some((item, nodes, files)) = existing {
            let stats = SonarrDomain::compute_series_stats(&nodes, &files);
            let root = item
                .metadata_json
                .get("root_folder_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    item.root_path
                        .parent()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|| default_root.to_string_lossy().to_string())
                });
            let seasons: Vec<Value> = stats
                .seasons
                .iter()
                .map(|s| {
                    let s_mon = nodes
                        .iter()
                        .find(|n| {
                            matches!(
                                n.node_kind,
                                CatalogNodeKind::Season | CatalogNodeKind::Special
                            ) && n.index_number == Some(s.season_number)
                        })
                        .map(|n| n.monitored)
                        .unwrap_or(true);
                    json!({
                        "seasonNumber": s.season_number,
                        "monitored": s_mon,
                        "statistics": {
                            "episodeFileCount": s.available_count,
                            "episodeCount": s.episode_count,
                            "totalEpisodeCount": s.episode_count,
                            "sizeOnDisk": s.total_size_bytes,
                            "percentOfEpisodes": s.percent_complete,
                        }
                    })
                })
                .collect();
            (
                sonarr_compat_series_id(item),
                item.monitored,
                item.root_path.to_string_lossy().to_string(),
                root,
                seasons,
                json!({
                    "seasonCount": stats.season_count,
                    "episodeFileCount": stats.episode_file_count,
                    "episodeCount": stats.episode_count,
                    "totalEpisodeCount": stats.episode_count,
                    "sizeOnDisk": stats.total_size_bytes,
                    "percentOfEpisodes": stats.percent_of_episodes,
                }),
                item.created_at.to_rfc3339(),
            )
        } else {
            (
                0,
                false,
                String::new(),
                default_root.to_string_lossy().to_string(),
                vec![json!({ "seasonNumber": 1, "monitored": true })],
                json!({
                    "seasonCount": 1,
                    "episodeFileCount": 0,
                    "episodeCount": 0,
                    "totalEpisodeCount": 0,
                    "sizeOnDisk": 0,
                    "percentOfEpisodes": 0.0,
                }),
                Utc::now().to_rfc3339(),
            )
        };

    let clean = normalize_search_title(&title);
    let slug = title_slug(&title);

    let mut out = json!({
        "title": title,
        "sortTitle": clean,
        "status": status,
        "ended": status == "ended",
        "overview": overview,
        "network": network,
        "airTime": air_time,
        "images": images,
        "seasons": seasons_json,
        "year": year,
        "path": path,
        "rootFolderPath": root_folder_path,
        "qualityProfileId": qp_id,
        "languageProfileId": 1,
        "seasonFolder": true,
        "monitored": monitored,
        "monitorNewItems": "all",
        "useSceneNumbering": false,
        "runtime": runtime,
        "tvdbId": tvdb_id,
        "tvRageId": 0,
        "tvMazeId": tvmaze_id,
        "imdbId": imdb_id,
        "firstAired": premiered,
        "seriesType": "standard",
        "cleanTitle": clean,
        "titleSlug": slug,
        "genres": genres,
        "tags": [],
        "ratings": { "votes": 1, "value": rating_val },
        "statistics": stats_json,
        "added": added_str,
    });
    if id > 0 {
        out["id"] = json!(id);
    }
    out
}

fn strip_basic_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

fn clean_url_for_log(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut u) => {
            u.set_query(None);
            u.to_string()
        }
        Err(_) => url.split('?').next().unwrap_or(url).to_string(),
    }
}

impl MediaManager {
    /// Notify Plex Media Server (best-effort) to refresh TV or Movie library section(s) after import.
    pub async fn notify_plex_refresh(&self, kind: MediaKind, _dest_path: Option<&Path>) {
        let cfg = self.media_cfg();
        let Some(ref raw_url) = cfg.plex_refresh_url else {
            return;
        };
        let Some(ref token) = cfg.plex_token else {
            return;
        };
        let section_ids = cfg.resolved_plex_section_ids(kind);
        if section_ids.is_empty() || token.is_empty() {
            return;
        }

        let base = raw_url.trim_end_matches('/');
        for sid in section_ids {
            let endpoint = format!("{base}/library/sections/{sid}/refresh");
            let safe_url = clean_url_for_log(&endpoint);
            match self
                .http
                .get(&endpoint)
                .header("X-Plex-Token", token.expose_secret())
                .timeout(std::time::Duration::from_secs(8))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    info!(kind = ?kind, section_id = sid, url = %safe_url, "triggered Plex library refresh");
                }
                Ok(resp) => {
                    warn!(kind = ?kind, section_id = sid, status = %resp.status(), url = %safe_url, "Plex library refresh returned non-success");
                }
                Err(err) => {
                    warn!(kind = ?kind, section_id = sid, url = %safe_url, error = %err, "Plex library refresh request failed (isolated)");
                }
            }
        }
    }

    /// Notify Plex Media Server (best-effort) to refresh TV library section(s) after a TV import.
    pub async fn notify_plex_tv_refresh(&self, dest_path: Option<&Path>) {
        self.notify_plex_refresh(MediaKind::Tv, dest_path).await;
    }

    /// Fallback matching when a torrent completes in qBittorrent under `tv_download_category`
    /// without an existing `TransferBinding` (e.g., pushed externally by Autobrr or manually added).
    #[cfg(feature = "tv")]
    pub(crate) async fn try_bind_unbound_tv_completion(
        &self,
        info_hash: &str,
    ) -> Result<Option<TransferBinding>> {
        let cfg = self.media_cfg();
        if cfg.tv_download_category.trim().is_empty() {
            return Ok(None);
        }
        let Some(transfer) = self.transfers.get_transfer(info_hash).await? else {
            return Ok(None);
        };
        let cat_matches = transfer
            .category
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(&cfg.tv_download_category));
        if !cat_matches {
            return Ok(None);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "try_bind_unbound_tv_completion")?;

        let parsed = parse_episode_title(&transfer.name);
        if parsed.clean_series_title.is_empty() {
            return Ok(None);
        }

        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let canary_active = !cfg.tv_canary_item_ids.is_empty();
        let all_scene_mappings = self.db.list_scene_mappings(None).await.unwrap_or_default();

        let matched_item = items.into_iter().find(|item| {
            if !item.monitored {
                return false;
            }
            if canary_active && !cfg.tv_canary_item_ids.contains(&item.id) {
                return false;
            }
            let meta = SonarrSeriesMeta::from_catalog_item(item);
            let alt_cleans: Vec<String> = meta
                .tvdb_id
                .map(|tid| {
                    all_scene_mappings
                        .iter()
                        .filter(|sm| sm.tvdb_id == tid)
                        .map(|sm| normalize_search_title(&sm.parse_term))
                        .collect()
                })
                .unwrap_or_default();
            tv_series_matches_title(&parsed.clean_series_title, item, &alt_cleans)
        });

        let Some(item) = matched_item else {
            return Ok(None);
        };

        let meta = SonarrSeriesMeta::from_catalog_item(&item);
        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let scene_mappings: Vec<_> = meta
            .tvdb_id
            .map(|tid| {
                all_scene_mappings
                    .into_iter()
                    .filter(|sm| sm.tvdb_id == tid)
                    .collect()
            })
            .unwrap_or_default();
        let node_ids = SonarrDomain::resolve_file_to_episodes(
            &parsed,
            &nodes,
            &scene_mappings,
            meta.use_scene_numbering,
        );

        let now = Utc::now();
        let binding = TransferBinding {
            id: Uuid::new_v4().to_string(),
            info_hash: transfer.info_hash.to_ascii_lowercase(),
            catalog_item_id: item.id.clone(),
            node_ids,
            indexer_id: transfer.tracker_domain.clone(),
            release_title: transfer.name.clone(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({
                "source": "external_category_match",
                "category": cfg.tv_download_category,
            }),
            state: TransferBindingState::Snatched,
            hnr_protected: transfer.is_private,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_transfer_binding(&binding).await?;
        info!(
            info_hash = %binding.info_hash,
            series = %item.title,
            category = %cfg.tv_download_category,
            "bound unbound completed TV transfer for auto-import"
        );
        Ok(Some(binding))
    }

    #[cfg(not(feature = "tv"))]
    pub(crate) async fn try_bind_unbound_tv_completion(
        &self,
        _info_hash: &str,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    /// Automated TV RSS sync + canary missing-episode search cycle scored against the full
    /// Sonarr Decision Engine (quality profile + 77 custom formats + delay profiles + blocklist).
    #[cfg(feature = "tv")]
    pub async fn run_tv_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<TvRssSyncReport> {
        let started = Instant::now();
        let cfg = self.media_cfg();
        let dry_run = dry_run_override.unwrap_or(cfg.tv_automation_dry_run);
        if !dry_run {
            self.ensure_domain_mutation_allowed(MediaKind::Tv, "run_tv_rss_sync_cycle")?;
        }
        let canary_only = !cfg.tv_canary_item_ids.is_empty();

        let all_tv = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let monitored_items: Vec<CatalogItem> = all_tv
            .into_iter()
            .filter(|i| i.monitored && (!canary_only || cfg.tv_canary_item_ids.contains(&i.id)))
            .collect();

        let rss_report = self
            .indexers
            .search(&SearchQuery {
                text: None,
                kind: Some(MediaKind::Tv),
                categories: vec![5000, 5030, 5040, 5045, 5070],
                limit: Some(100),
                ..Default::default()
            })
            .await;

        let mut errors = rss_report.errors;
        let rss_candidates = rss_report.results.len();
        let mut all_candidates = rss_report.results;
        let mut seen_cand_keys: HashSet<String> = all_candidates
            .iter()
            .map(|c| {
                c.info_hash
                    .as_ref()
                    .filter(|h| !h.is_empty())
                    .map(|h| h.to_ascii_lowercase())
                    .unwrap_or_else(|| format!("{}|{}", c.indexer_id, c.title))
            })
            .collect();

        let mut searched_canary_items = 0usize;
        if canary_only {
            let now = Utc::now();
            for item in &monitored_items {
                searched_canary_items += 1;
                let ids = self
                    .db
                    .list_external_ids(&item.id)
                    .await
                    .unwrap_or_default();
                let nodes = self
                    .db
                    .list_catalog_nodes(&item.id)
                    .await
                    .unwrap_or_default();
                let tvdb_opt = ids
                    .iter()
                    .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                    .and_then(|e| e.value.parse::<u64>().ok());
                let scene_mappings = self
                    .db
                    .list_scene_mappings(tvdb_opt)
                    .await
                    .unwrap_or_default();
                let missing_eps: Vec<&CatalogNode> = nodes
                    .iter()
                    .filter(|n| {
                        n.node_kind == CatalogNodeKind::Episode
                            && n.monitored
                            && n.status != NodeStatus::Available
                            && n.air_or_release_at.is_some_and(|a| a <= now)
                    })
                    .take(5)
                    .collect();

                let queries = if missing_eps.is_empty() {
                    SonarrDomain::build_sonarr_search_queries(item, None, &ids, &scene_mappings)
                } else {
                    let mut qs = Vec::new();
                    for ep in missing_eps {
                        qs.extend(SonarrDomain::build_sonarr_search_queries(
                            item,
                            Some(ep),
                            &ids,
                            &scene_mappings,
                        ));
                    }
                    qs
                };

                for q in queries {
                    if !all_candidates.is_empty() && q.tvdb_id.is_none() && q.text.is_some() {
                        continue;
                    }
                    let rep = self.indexers.search(&q).await;
                    errors.extend(rep.errors);
                    for c in rep.results {
                        let key = c
                            .info_hash
                            .as_ref()
                            .filter(|h| !h.is_empty())
                            .map(|h| h.to_ascii_lowercase())
                            .unwrap_or_else(|| format!("{}|{}", c.indexer_id, c.title));
                        if seen_cand_keys.insert(key) {
                            all_candidates.push(c);
                        }
                    }
                }
            }
        }

        let custom_formats: Vec<CustomFormat> = self.load_custom_formats_for(MediaKind::Tv).await;
        let delay_profiles: Vec<DelayProfile> = self.load_delay_profiles_for(MediaKind::Tv).await;
        let release_profiles: Vec<ReleaseProfile> =
            self.load_release_profiles_for(MediaKind::Tv).await;
        let all_scene_mappings = self.db.list_scene_mappings(None).await.unwrap_or_default();

        let blocklist_rows = self
            .db
            .list_blocklist_entries(None)
            .await
            .unwrap_or_default();
        let all_bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();

        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                bl_hashes.insert(ih.to_ascii_lowercase());
            }
            bl_titles.insert(b.source_title.clone());
        }
        for tb in &all_bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.clone());
            }
        }

        // Partition candidates against monitored series before hitting DB per series.
        let mut cands_by_item: HashMap<String, Vec<ReleaseCandidate>> = HashMap::new();
        for cand in all_candidates {
            let parsed = parse_episode_title(&cand.title);
            for item in &monitored_items {
                let meta = SonarrSeriesMeta::from_catalog_item(item);
                let tvdb_match = cand.tvdb_id.is_some() && cand.tvdb_id == meta.tvdb_id;
                let alt_cleans: Vec<String> = meta
                    .tvdb_id
                    .map(|tid| {
                        all_scene_mappings
                            .iter()
                            .filter(|sm| sm.tvdb_id == tid)
                            .map(|sm| normalize_search_title(&sm.parse_term))
                            .collect()
                    })
                    .unwrap_or_default();
                if tv_series_matches_title(&parsed.clean_series_title, item, &alt_cleans)
                    || tvdb_match
                {
                    cands_by_item
                        .entry(item.id.clone())
                        .or_default()
                        .push(cand.clone());
                }
            }
        }

        let mut evaluated_matches = 0usize;
        let mut skipped = 0usize;
        let mut would_grab = Vec::new();
        let mut grabbed = Vec::new();
        let mut cycle_grabbed_nodes: HashSet<String> = HashSet::new();

        let (
            mut nodes_by_item,
            mut files_by_item,
            mut details_by_item,
            mut tags_by_item,
            tv_profiles,
            tv_qdefs,
        ) = if cands_by_item.is_empty() {
            (
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                Vec::new(),
                Vec::new(),
            )
        } else {
            let mut n_map: HashMap<String, Vec<CatalogNode>> = HashMap::new();
            for n in self
                .db
                .list_catalog_nodes_for_kind(MediaKind::Tv)
                .await
                .unwrap_or_default()
            {
                n_map.entry(n.catalog_item_id.clone()).or_default().push(n);
            }
            let mut f_map: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
            for f in self.db.list_media_files(None).await.unwrap_or_default() {
                f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
            }
            let d_map = self
                .db
                .list_all_media_file_details()
                .await
                .unwrap_or_default();
            let t_map = self.db.list_all_item_tags().await.unwrap_or_default();
            let profs = self
                .db
                .list_quality_profiles(Some(MediaKind::Tv))
                .await
                .unwrap_or_default();
            let qdefs = self
                .db
                .list_quality_definitions(MediaKind::Tv)
                .await
                .unwrap_or_default();
            (n_map, f_map, d_map, t_map, profs, qdefs)
        };

        for item in &monitored_items {
            let Some(item_cands) = cands_by_item.get(&item.id) else {
                continue;
            };
            let nodes = nodes_by_item.remove(&item.id).unwrap_or_default();
            let files = files_by_item.remove(&item.id).unwrap_or_default();
            let file_details = details_by_item.remove(&item.id).unwrap_or_default();
            let item_tags = tags_by_item.remove(&item.id).unwrap_or_default();
            let profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Tv,
                &item.quality_profile,
                &tv_profiles,
                &tv_qdefs,
            );
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
            let meta = SonarrSeriesMeta::from_catalog_item(item);
            let scene_mappings: Vec<_> = meta
                .tvdb_id
                .map(|tid| {
                    all_scene_mappings
                        .iter()
                        .filter(|sm| sm.tvdb_id == tid)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            let (existing_by_node, queue_by_node) =
                Self::build_tv_item_snapshots(&item.id, &files, &file_details, &all_bindings);

            let decisions = SonarrDomain::evaluate_sonarr_candidates(
                item,
                &nodes,
                None,
                item_cands,
                &profile,
                &custom_formats,
                &delay_profile,
                &release_profiles,
                &scene_mappings,
                &item_tags,
                &bl_hashes,
                &bl_titles,
                &existing_by_node,
                &queue_by_node,
                false,
            );
            evaluated_matches += decisions.len();

            let observed_at = chrono::Utc::now();
            for dec in &decisions {
                for nid in &dec.target_node_ids {
                    if let Some(ep_node) = nodes.iter().find(|n| &n.id == nid) {
                        let _ = crate::release_metrics::record_tv_release_observation(
                            &self.db,
                            item,
                            ep_node,
                            "rss",
                            &dec.candidate.indexer_id,
                            &dec.candidate.title,
                            observed_at,
                        )
                        .await;
                    }
                }
            }

            for dec in decisions {
                if !dec.decision.approved || dec.target_node_ids.is_empty() {
                    skipped += 1;
                    continue;
                }
                let has_wanted_monitored = dec.target_node_ids.iter().any(|nid| {
                    !cycle_grabbed_nodes.contains(nid)
                        && nodes.iter().find(|n| &n.id == nid).is_some_and(|n| {
                            n.monitored && (n.status != NodeStatus::Available || !n.cutoff_met)
                        })
                });
                if !has_wanted_monitored {
                    skipped += 1;
                    continue;
                }

                let mut eval = monarr_scoring::evaluate_release(
                    &dec.candidate.title,
                    &self.resolve_profile(&item.quality_profile).await,
                );
                eval.custom_format_score = dec.decision.custom_format_score;

                let entry = json!({
                    "catalog_item_id": item.id,
                    "series_title": item.title,
                    "release_title": dec.candidate.title,
                    "indexer": dec.candidate.indexer_name,
                    "quality": dec.decision.quality.quality.title(),
                    "custom_format_score": dec.decision.custom_format_score,
                    "total_score": eval.total_score + dec.decision.custom_format_score,
                    "target_node_ids": dec.target_node_ids,
                    "category": cfg.tv_download_category,
                });

                if dry_run {
                    for nid in &dec.target_node_ids {
                        cycle_grabbed_nodes.insert(nid.clone());
                    }
                    would_grab.push(entry);
                } else {
                    match self
                        .grab_candidate_for_item(
                            &item.id,
                            dec.target_node_ids.clone(),
                            &dec.candidate,
                            &eval,
                            Some(cfg.tv_download_category.clone()),
                        )
                        .await
                    {
                        Ok(binding) => {
                            for nid in &dec.target_node_ids {
                                cycle_grabbed_nodes.insert(nid.clone());
                            }
                            let mut g = entry;
                            g["info_hash"] = json!(binding.info_hash);
                            grabbed.push(g);
                        }
                        Err(err) => {
                            warn!(
                                series = %item.title,
                                release = %dec.candidate.title,
                                error = %err,
                                "TV RSS sync grab failed (isolated)"
                            );
                            errors.insert(
                                format!("{}:{}", item.id, dec.candidate.title),
                                err.to_string(),
                            );
                        }
                    }
                }
            }
        }

        Ok(TvRssSyncReport {
            dry_run,
            canary_only,
            rss_candidates,
            searched_canary_items,
            monitored_series: monitored_items.len(),
            evaluated_matches,
            would_grab,
            grabbed,
            skipped,
            errors,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    #[cfg(not(feature = "tv"))]
    pub async fn run_tv_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<TvRssSyncReport> {
        let cfg = self.media_cfg();
        Ok(TvRssSyncReport {
            dry_run: dry_run_override.unwrap_or(cfg.tv_automation_dry_run),
            canary_only: !cfg.tv_canary_item_ids.is_empty(),
            rss_candidates: 0,
            searched_canary_items: 0,
            monitored_series: 0,
            evaluated_matches: 0,
            would_grab: Vec::new(),
            grabbed: Vec::new(),
            skipped: 0,
            errors: BTreeMap::new(),
            duration_ms: 0,
        })
    }

    #[cfg(feature = "tv")]
    fn irc_candidate_matches(
        cand: &ReleaseCandidate,
        announced_title: &str,
        torrent_id: Option<&str>,
    ) -> bool {
        if let Some(tid) = torrent_id {
            if cand.id == tid {
                return true;
            }
            let needles = [
                format!("id={tid}"),
                format!("torrentid={tid}"),
                format!("/{tid}"),
            ];
            let dl = cand.download_url.as_str();
            if needles.iter().any(|n| dl.contains(n.as_str()))
                || cand
                    .extra
                    .values()
                    .any(|v| v == tid || needles.iter().any(|n| v.contains(n.as_str())))
            {
                return true;
            }
        }
        let clean_a: String = announced_title
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let clean_b: String = cand
            .title
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        !clean_a.is_empty() && clean_a == clean_b
    }

    #[cfg(feature = "tv")]
    fn build_tv_item_snapshots(
        item_id: &str,
        files: &[MediaFileEntry],
        file_details: &[MediaFileDetailsRow],
        all_bindings: &[TransferBinding],
    ) -> (
        HashMap<String, monarr_scoring::ExistingMediaSnapshot>,
        HashMap<String, monarr_scoring::ExistingMediaSnapshot>,
    ) {
        let mut existing_by_node = HashMap::new();
        for f in files {
            let det = file_details.iter().find(|d| d.media_file_id == f.id);
            let parsed = parse_episode_title(&f.path.to_string_lossy());
            let qm = det
                .and_then(|d| serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok())
                .unwrap_or(parsed.quality);
            let snap = monarr_scoring::ExistingMediaSnapshot {
                quality: qm,
                custom_format_score: f.score,
                release_group: det
                    .and_then(|d| d.release_group.clone())
                    .or(parsed.release_group),
            };
            if let Some(d) = det {
                for nid in &d.node_ids {
                    existing_by_node.insert(nid.clone(), snap.clone());
                }
            }
        }

        let mut queue_by_node = HashMap::new();
        for tb in all_bindings.iter().filter(|b| b.catalog_item_id == item_id) {
            if matches!(
                tb.state,
                TransferBindingState::Snatched
                    | TransferBindingState::Downloading
                    | TransferBindingState::PendingUnpack
                    | TransferBindingState::ReadyToImport
            ) && !tb.blocklisted
            {
                let p = parse_episode_title(&tb.release_title);
                let snap = monarr_scoring::ExistingMediaSnapshot {
                    quality: p.quality,
                    custom_format_score: tb.grab_score.unwrap_or(0),
                    release_group: p.release_group,
                };
                for nid in &tb.node_ids {
                    queue_by_node.insert(nid.clone(), snap.clone());
                }
            }
        }
        (existing_by_node, queue_by_node)
    }

    /// Evaluate and optionally grab a real-time IRC announce for monitored TV shows so Monarr enters
    /// the swarm immediately instead of waiting for periodic RSS syncs.
    #[cfg(feature = "tv")]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_tv(
        &self,
        source: &str,
        tracker: &str,
        title: &str,
        download_url: &str,
        size_bytes: u64,
        is_freeleech: bool,
        at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        const RETRY_DELAYS: [Duration; 3] = [
            Duration::from_millis(250),
            Duration::from_secs(3),
            Duration::from_secs(10),
        ];
        self.handle_irc_announce_tv_with_delays(
            source,
            tracker,
            title,
            download_url,
            size_bytes,
            is_freeleech,
            at,
            &RETRY_DELAYS,
        )
        .await
    }

    #[cfg(not(feature = "tv"))]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_tv(
        &self,
        _source: &str,
        _tracker: &str,
        _title: &str,
        _download_url: &str,
        _size_bytes: u64,
        _is_freeleech: bool,
        _at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    #[cfg(feature = "tv")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_irc_announce_tv_with_delays(
        &self,
        source: &str,
        tracker: &str,
        title: &str,
        download_url: &str,
        size_bytes: u64,
        is_freeleech: bool,
        at: DateTime<Utc>,
        retry_delays: &[Duration],
    ) -> Result<Option<TransferBinding>> {
        let parsed = parse_episode_title(title);
        if parsed.clean_series_title.is_empty() {
            return Ok(None);
        }

        let tv_items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let monitored_items: Vec<&CatalogItem> = tv_items.iter().filter(|i| i.monitored).collect();
        if monitored_items.is_empty() {
            return Ok(None);
        }

        let all_scene_mappings = self.db.list_scene_mappings(None).await.unwrap_or_default();
        let matched_item = monitored_items.into_iter().find(|it| {
            let meta = SonarrSeriesMeta::from_catalog_item(it);
            let alt_cleans: Vec<String> = meta
                .tvdb_id
                .map(|tid| {
                    all_scene_mappings
                        .iter()
                        .filter(|sm| sm.tvdb_id == tid)
                        .map(|sm| normalize_search_title(&sm.parse_term))
                        .collect()
                })
                .unwrap_or_default();
            tv_series_matches_title(&parsed.clean_series_title, it, &alt_cleans)
        });
        let Some(item) = matched_item else {
            return Ok(None);
        };

        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let scene_mappings: Vec<_> = meta
            .tvdb_id
            .map(|tid| {
                all_scene_mappings
                    .iter()
                    .filter(|sm| sm.tvdb_id == tid)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let resolved_node_ids = SonarrDomain::resolve_file_to_episodes(
            &parsed,
            &nodes,
            &scene_mappings,
            meta.use_scene_numbering,
        );
        for nid in &resolved_node_ids {
            if let Some(ep) = nodes.iter().find(|n| &n.id == nid) {
                let _ = crate::release_metrics::record_tv_release_observation(
                    &self.db,
                    item,
                    ep,
                    "irc",
                    tracker,
                    title,
                    at,
                )
                .await;
            }
        }

        if source == "racer:listen_only" {
            if !resolved_node_ids.is_empty() {
                info!(
                    tracker = %tracker,
                    series = %item.title,
                    release = %title,
                    "IRC announce matched TV catalog (listen_only observation)"
                );
            }
            return Ok(None);
        }
        let cfg = self.media_cfg();
        if !cfg.tv_automation_enabled || cfg.tv_automation_dry_run {
            debug!(
                series = %item.title,
                release = %title,
                "skipping live IRC announce grab (TV automation disabled or dry-run)"
            );
            return Ok(None);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "handle_irc_announce_tv")?;
        if !cfg.tv_canary_item_ids.is_empty() && !cfg.tv_canary_item_ids.contains(&item.id) {
            return Ok(None);
        }

        let has_wanted = resolved_node_ids.iter().any(|nid| {
            nodes
                .iter()
                .find(|n| &n.id == nid)
                .is_some_and(|n| n.monitored && (n.status != NodeStatus::Available || !n.cutoff_met))
        });
        if !has_wanted {
            return Ok(None);
        }

        // Deduplicate rapid repeat announces (15-minute sliding window).
        {
            let dedup_key = format!(
                "{}|{}",
                download_url.trim().to_ascii_lowercase(),
                title.trim().to_ascii_lowercase()
            );
            let now = Utc::now();
            let cutoff = now - chrono::Duration::minutes(15);
            let mut guard = self
                .irc_announce_seen
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|_, seen_at| *seen_at >= cutoff);
            if guard.contains_key(&dedup_key) {
                return Ok(None);
            }
            guard.insert(dedup_key, now);
        }

        let custom_formats: Vec<CustomFormat> = self.load_custom_formats_for(MediaKind::Tv).await;
        let delay_profiles: Vec<DelayProfile> = self.load_delay_profiles_for(MediaKind::Tv).await;
        let release_profiles: Vec<ReleaseProfile> =
            self.load_release_profiles_for(MediaKind::Tv).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Tv, &item.quality_profile)
            .await;
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();

        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let file_details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        let blocklist_rows = self
            .db
            .list_blocklist_entries(None)
            .await
            .unwrap_or_default();
        let all_bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();

        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                bl_hashes.insert(ih.to_ascii_lowercase());
            }
            bl_titles.insert(b.source_title.clone());
        }
        for tb in &all_bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.clone());
            }
        }

        let (existing_by_node, queue_by_node) =
            Self::build_tv_item_snapshots(&item.id, &files, &file_details, &all_bindings);

        let mut extra = BTreeMap::new();
        extra.insert("origin".to_string(), "irc_announce".to_string());
        let indexer_name = if tracker.eq_ignore_ascii_case("btn") {
            "BroadcasTheNet".to_string()
        } else {
            tracker.to_string()
        };
        let synthetic = ReleaseCandidate {
            id: Uuid::new_v4().to_string(),
            indexer_id: format!("irc:{}", tracker.to_ascii_lowercase()),
            indexer_name,
            title: title.to_string(),
            download_url: download_url.to_string(),
            info_hash: None,
            size_bytes,
            seeders: Some(1),
            leechers: Some(0),
            is_freeleech,
            download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
            upload_volume_factor: 1.0,
            published_at: Some(at),
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: meta.tvdb_id,
            protocol: "torrent".to_string(),
            extra,
        };

        let pre_decisions = SonarrDomain::evaluate_sonarr_candidates(
            item,
            &nodes,
            None,
            &[synthetic.clone()],
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &scene_mappings,
            &item_tags,
            &bl_hashes,
            &bl_titles,
            &existing_by_node,
            &queue_by_node,
            false,
        );
        let Some(pre_dec) = pre_decisions.first() else {
            return Ok(None);
        };
        if !pre_dec.decision.approved || pre_dec.target_node_ids.is_empty() {
            debug!(
                series = %item.title,
                release = %title,
                rejections = ?pre_dec.decision.rejections,
                "IRC announce skipped by Sonarr Decision Engine"
            );
            return Ok(None);
        }

        // Resolve synthetic `irc://` references to authenticated Torznab / BTN indexer candidates.
        let mut resolved_cand = if download_url.starts_with("http://")
            || download_url.starts_with("https://")
            || download_url.starts_with("magnet:")
        {
            synthetic
        } else {
            let torrent_id = download_url
                .strip_prefix("irc://")
                .and_then(|rest| rest.rsplit('/').next())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let ids = self
                .db
                .list_external_ids(&item.id)
                .await
                .unwrap_or_default();
            let target_node = pre_dec
                .target_node_ids
                .first()
                .and_then(|nid| nodes.iter().find(|n| &n.id == nid));
            let queries =
                SonarrDomain::build_sonarr_search_queries(item, target_node, &ids, &scene_mappings);

            let mut found: Option<ReleaseCandidate> = None;
            let delays: Vec<Duration> = if retry_delays.is_empty() {
                vec![Duration::from_millis(0)]
            } else {
                retry_delays.to_vec()
            };
            'retry: for delay in delays {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                for q in &queries {
                    let rep = self.indexers.search(q).await;
                    if let Some(c) = rep
                        .results
                        .into_iter()
                        .find(|c| Self::irc_candidate_matches(c, title, torrent_id))
                    {
                        found = Some(c);
                        break 'retry;
                    }
                    if q.tvdb_id.is_some() {
                        // Prefer TVDB+episode lookup if available; only fall back to text query next if needed.
                        continue;
                    }
                }
            }

            let Some(cand) = found else {
                warn!(
                    tracker = %tracker,
                    series = %item.title,
                    release = %title,
                    "IRC announce approved but not yet indexed by Prowlarr/BTN after retries; periodic RSS sync will catch it"
                );
                return Ok(None);
            };
            cand
        };

        resolved_cand
            .extra
            .insert("origin".to_string(), "irc_announce".to_string());

        // Re-check queue bindings right before grabbing in case periodic RSS sync grabbed concurrently.
        let latest_bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();
        let (latest_existing, latest_queue) =
            Self::build_tv_item_snapshots(&item.id, &files, &file_details, &latest_bindings);
        let final_decisions = SonarrDomain::evaluate_sonarr_candidates(
            item,
            &nodes,
            None,
            &[resolved_cand],
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &scene_mappings,
            &item_tags,
            &bl_hashes,
            &bl_titles,
            &latest_existing,
            &latest_queue,
            false,
        );
        let Some(dec) = final_decisions.into_iter().next() else {
            return Ok(None);
        };
        if !dec.decision.approved || dec.target_node_ids.is_empty() {
            debug!(
                series = %item.title,
                release = %title,
                "IRC announce no longer needed after indexer resolution"
            );
            return Ok(None);
        }

        let mut eval = monarr_scoring::evaluate_release(
            &dec.candidate.title,
            &self.resolve_profile(&item.quality_profile).await,
        );
        eval.custom_format_score = dec.decision.custom_format_score;

        let binding = self
            .grab_candidate_for_item(
                &item.id,
                dec.target_node_ids.clone(),
                &dec.candidate,
                &eval,
                Some(cfg.tv_download_category),
            )
            .await?;

        info!(
            tracker = %tracker,
            series = %item.title,
            release = %dec.candidate.title,
            info_hash = %binding.info_hash,
            "grabbed TV release directly from IRC announce (early swarm)"
        );
        Ok(Some(binding))
    }

    /// Fetch TV series metadata from TVMaze (preserving TVDB/IMDb IDs) and upsert missing/updated
    /// Season & Episode `CatalogNode`s, preserving existing file mappings and monitoring flags.
    #[cfg(feature = "tv")]
    pub async fn refresh_tv_series_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        let targets: Vec<CatalogItem> = if let Some(id) = item_id {
            let item = self
                .db
                .get_catalog_item(id)
                .await?
                .ok_or_else(|| MonarrError::NotFound(format!("series '{id}' not found")))?;
            vec![item]
        } else {
            let mut list: Vec<CatalogItem> = self
                .db
                .list_catalog_items(Some(MediaKind::Tv))
                .await?
                .into_iter()
                .filter(|i| i.monitored)
                .collect();
            list.sort_by_key(|i| {
                let st = i
                    .metadata_json
                    .get("series_status")
                    .and_then(Value::as_str)
                    .unwrap_or("continuing");
                if st == "continuing" {
                    0u8
                } else {
                    1u8
                }
            });
            list.truncate(25);
            list
        };

        let started = Instant::now();
        let mut refreshed = 0usize;
        let mut episodes_upserted = 0usize;
        let mut errors = BTreeMap::new();
        let mut iter = targets.into_iter();
        let mut background_remaining = 0usize;

        while let Some(item) = iter.next() {
            if item_id.is_none() && refreshed > 0 && started.elapsed() >= Duration::from_secs(4) {
                let remaining: Vec<CatalogItem> = std::iter::once(item).chain(iter).collect();
                background_remaining = remaining.len();
                let mgr = self.clone();
                tokio::spawn(async move {
                    for rem in remaining {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            mgr.refresh_single_tv_show_tvmaze(&rem),
                        )
                        .await;
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                });
                break;
            }
            let res = match tokio::time::timeout(
                Duration::from_secs(4),
                self.refresh_single_tv_show_tvmaze(&item),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err(MonarrError::Network(format!(
                    "TVMaze refresh timed out for '{}'",
                    item.title
                ))),
            };
            match res {
                Ok(n) => {
                    refreshed += 1;
                    episodes_upserted += n;
                }
                Err(e) => {
                    errors.insert(item.id.clone(), e.to_string());
                }
            }
            if item_id.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            }
        }

        Ok(json!({
            "refreshed": refreshed,
            "episodes_upserted": episodes_upserted,
            "errors": errors,
            "background_remaining": background_remaining,
            "status": if background_remaining > 0 { "in_progress" } else { "completed" },
        }))
    }

    #[cfg(feature = "tv")]
    pub(crate) async fn refresh_single_tv_show_tvmaze(&self, item: &CatalogItem) -> Result<usize> {
        let ext_ids = self
            .db
            .list_external_ids(&item.id)
            .await
            .unwrap_or_default();
        let tvdb = ext_ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::Tvdb)
            .map(|e| e.value.clone())
            .or_else(|| {
                item.metadata_json
                    .get("tvdb_id")
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
            });
        let imdb = ext_ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::Imdb)
            .map(|e| e.value.clone())
            .or_else(|| {
                item.metadata_json
                    .get("imdb_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            });
        let mut tvmaze_id = ext_ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::TvMaze)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or_else(|| item.metadata_json.get("tvmaze_id").and_then(Value::as_u64));

        let mut resolved_poster_url: Option<String> = None;
        if tvmaze_id.is_none() {
            let show_val = if let Some(ref tid) = tvdb {
                self.tvmaze_get_json(&format!(
                    "https://api.tvmaze.com/lookup/shows?thetvdb={tid}"
                ))
                .await
                .ok()
            } else {
                None
            };
            let show_val = match show_val {
                Some(v) => Some(v),
                None => {
                    if let Some(ref iid) = imdb {
                        self.tvmaze_get_json(&format!(
                            "https://api.tvmaze.com/lookup/shows?imdb={iid}"
                        ))
                        .await
                        .ok()
                    } else {
                        None
                    }
                }
            };
            let show_val = match show_val {
                Some(v) => v,
                None => {
                    self.tvmaze_get_json(&format!(
                        "https://api.tvmaze.com/singlesearch/shows?q={}",
                        crate::urlencoding_simple(&item.title)
                    ))
                    .await?
                }
            };
            tvmaze_id = show_val.get("id").and_then(Value::as_u64);
            resolved_poster_url = show_val
                .pointer("/image/original")
                .or_else(|| show_val.pointer("/image/medium"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.starts_with("https://"))
                .map(ToOwned::to_owned);
            if let Some(tid) = show_val
                .pointer("/externals/thetvdb")
                .and_then(Value::as_u64)
            {
                let _ = self
                    .db
                    .upsert_external_id(&ExternalIdRef {
                        catalog_item_id: item.id.clone(),
                        scheme: ExternalIdScheme::Tvdb,
                        value: tid.to_string(),
                    })
                    .await;
            }
            if let Some(iid) = show_val.pointer("/externals/imdb").and_then(Value::as_str) {
                let _ = self
                    .db
                    .upsert_external_id(&ExternalIdRef {
                        catalog_item_id: item.id.clone(),
                        scheme: ExternalIdScheme::Imdb,
                        value: iid.to_string(),
                    })
                    .await;
            }
        }

        let Some(maze_id) = tvmaze_id else {
            return Err(MonarrError::NotFound(format!(
                "unable to resolve TVMaze ID for '{}'",
                item.title
            )));
        };
        let mut resolved_overview: Option<String> = None;
        let mut resolved_network: Option<String> = None;
        if let Some(ref poster_url) = resolved_poster_url {
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &monarr_db::CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "poster".to_string(),
                        season_number: -1,
                        source: "tvmaze".to_string(),
                        source_ref: poster_url.clone(),
                        cache_key: Some(format!("{}:poster:-1:tvmaze", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: Utc::now(),
                    },
                    true,
                )
                .await;
        }
        if resolved_poster_url.is_none()
            || item
                .metadata_json
                .get("overview")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            || item
                .metadata_json
                .get("network")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
        {
            if let Ok(show_val) = self
                .tvmaze_get_json(&format!("https://api.tvmaze.com/shows/{maze_id}"))
                .await
            {
                if resolved_poster_url.is_none() {
                    resolved_poster_url = show_val
                        .pointer("/image/original")
                        .or_else(|| show_val.pointer("/image/medium"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
                        .map(ToOwned::to_owned);
                }
                resolved_overview = show_val
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(crate::metadata::strip_html_tags)
                    .filter(|s| !s.is_empty());
                resolved_network = show_val
                    .pointer("/network/name")
                    .or_else(|| show_val.pointer("/webChannel/name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
            }
        }
        if let Some(ref poster_url) = resolved_poster_url {
            let _ = self
                .db
                .upsert_catalog_artwork(
                    &monarr_db::CatalogArtworkRow {
                        catalog_item_id: item.id.clone(),
                        kind: "poster".to_string(),
                        season_number: -1,
                        source: "tvmaze".to_string(),
                        source_ref: poster_url.clone(),
                        cache_key: Some(format!("{}:poster:-1:tvmaze", item.id)),
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: Utc::now(),
                    },
                    true,
                )
                .await;
        }
        {
            let mut updated = self
                .db
                .get_catalog_item(&item.id)
                .await?
                .unwrap_or_else(|| item.clone());
            let mut changed = false;
            if let Some(obj) = updated.metadata_json.as_object_mut() {
                if !obj.contains_key("tvmaze_id") {
                    obj.insert("tvmaze_id".to_string(), json!(maze_id));
                    changed = true;
                }
                if let Some(ref poster_url) = resolved_poster_url {
                    if obj
                        .get("poster_url")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty())
                    {
                        obj.insert("poster_url".to_string(), json!(poster_url));
                        changed = true;
                    }
                }
                if let Some(ref ov) = resolved_overview {
                    if obj
                        .get("overview")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty())
                    {
                        obj.insert("overview".to_string(), json!(ov));
                        changed = true;
                    }
                }
                if let Some(ref net) = resolved_network {
                    if obj
                        .get("network")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty())
                    {
                        obj.insert("network".to_string(), json!(net));
                        changed = true;
                    }
                }
            }
            if changed {
                updated.updated_at = Utc::now();
                let _ = self.db.upsert_catalog_item(&updated).await;
            }
        }
        let _ = self
            .db
            .upsert_external_id(&ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::TvMaze,
                value: maze_id.to_string(),
            })
            .await;

        let eps_val = self
            .tvmaze_get_json(&format!("https://api.tvmaze.com/shows/{maze_id}/episodes"))
            .await?;
        let eps_arr = eps_val.as_array().ok_or_else(|| {
            MonarrError::Parse("TVMaze episodes response was not an array".into())
        })?;

        let existing_nodes = self.db.list_catalog_nodes(&item.id).await?;
        let mut by_key: HashMap<(CatalogNodeKind, i32, Option<i32>), CatalogNode> = HashMap::new();
        for n in existing_nodes {
            by_key.insert(
                (n.node_kind, n.index_number.unwrap_or(0), n.secondary_index),
                n,
            );
        }

        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let default_monitored = item.monitored
            && !matches!(
                meta.monitor_new_items,
                monarr_arr::domains::sonarr::NewItemMonitorType::None
            );
        let now = Utc::now();
        let mut batch: Vec<CatalogNode> = Vec::new();
        let mut seen_seasons: HashSet<i32> = HashSet::new();

        for ep in eps_arr {
            let s_num = ep.get("season").and_then(Value::as_i64).unwrap_or(0) as i32;
            let e_num = ep.get("number").and_then(Value::as_i64).unwrap_or(0) as i32;
            if s_num <= 0 || e_num <= 0 {
                continue;
            }
            if seen_seasons.insert(s_num)
                && !by_key.contains_key(&(CatalogNodeKind::Season, s_num, None))
                && !by_key.contains_key(&(CatalogNodeKind::Special, s_num, None))
            {
                batch.push(CatalogNode {
                    id: format!("{}:s{s_num:02}", item.id),
                    catalog_item_id: item.id.clone(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Season,
                    index_number: Some(s_num),
                    secondary_index: None,
                    title: format!("Season {s_num:02}"),
                    monitored: default_monitored,
                    air_or_release_at: None,
                    status: if default_monitored {
                        NodeStatus::Wanted
                    } else {
                        NodeStatus::Unmonitored
                    },
                    cutoff_met: false,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                });
            }

            let title = ep
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Episode")
                .to_string();
            let air_dt = ep
                .get("airstamp")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
                .or_else(|| {
                    ep.get("airdate")
                        .and_then(Value::as_str)
                        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                        .and_then(|d| d.and_hms_opt(0, 0, 0))
                        .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc))
                });
            let runtime = ep.get("runtime").and_then(Value::as_u64).unwrap_or(0);
            let overview = ep
                .get("summary")
                .and_then(Value::as_str)
                .map(strip_basic_html);

            if let Some(mut existing) = by_key
                .get(&(CatalogNodeKind::Episode, s_num, Some(e_num)))
                .cloned()
            {
                let mut changed = false;
                if existing.title != title && title != "Episode" {
                    existing.title = title;
                    changed = true;
                }
                if existing.air_or_release_at != air_dt && air_dt.is_some() {
                    existing.air_or_release_at = air_dt;
                    changed = true;
                }
                if let Some(ov) = overview {
                    if existing
                        .domain_meta
                        .get("overview")
                        .and_then(Value::as_str)
                        .is_none()
                    {
                        existing.domain_meta["overview"] = json!(ov);
                        changed = true;
                    }
                }
                if changed {
                    existing.updated_at = now;
                    batch.push(existing);
                }
            } else {
                let season_monitored = by_key
                    .get(&(CatalogNodeKind::Season, s_num, None))
                    .map(|s| s.monitored)
                    .unwrap_or(default_monitored);
                batch.push(CatalogNode {
                    id: format!("{}:s{s_num:02}e{e_num:02}", item.id),
                    catalog_item_id: item.id.clone(),
                    parent_node_id: Some(format!("{}:s{s_num:02}", item.id)),
                    node_kind: CatalogNodeKind::Episode,
                    index_number: Some(s_num),
                    secondary_index: Some(e_num),
                    title,
                    monitored: season_monitored,
                    air_or_release_at: air_dt,
                    status: if season_monitored {
                        NodeStatus::Wanted
                    } else {
                        NodeStatus::Unmonitored
                    },
                    cutoff_met: false,
                    domain_meta: json!({
                        "overview": overview,
                        "runtime": runtime,
                    }),
                    created_at: now,
                    updated_at: now,
                });
            }
        }

        let upserted = batch.len();
        if !batch.is_empty() {
            self.db.upsert_catalog_nodes_batch(&batch).await?;
        }
        Ok(upserted)
    }

    #[cfg(not(feature = "tv"))]
    pub async fn refresh_tv_series_metadata(&self, _item_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("media-tv".into()))
    }

    async fn tvmaze_get_json(&self, url: &str) -> Result<Value> {
        let resp = self
            .http
            .get(url)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("TVMaze request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TVMaze GET HTTP {}",
                resp.status()
            )));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid TVMaze JSON: {e}")))
    }

    // -------------------------------------------------------------------------
    // Temporary Sonarr v3 Compatibility Backend Helpers
    // -------------------------------------------------------------------------

    #[cfg(feature = "tv")]
    pub async fn tv_release_metrics(&self) -> Result<Value> {
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        crate::release_metrics::summarize_release_metrics(&self.db, &items).await
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_lookup(&self, term: &str) -> Result<Value> {
        let trimmed = term.trim();
        let existing_items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;
        let default_qp_id = profiles
            .first()
            .map(|p| sonarr_compat_quality_profile_id(&p.id, 0))
            .unwrap_or(1);

        let shows: Vec<Value> = if let Some(tvdb_str) = trimmed.strip_prefix("tvdb:") {
            match self
                .tvmaze_get_json(&format!(
                    "https://api.tvmaze.com/lookup/shows?thetvdb={}",
                    tvdb_str.trim()
                ))
                .await
            {
                Ok(v) => vec![v],
                Err(_) => Vec::new(),
            }
        } else if let Some(imdb_str) = trimmed.strip_prefix("imdb:") {
            match self
                .tvmaze_get_json(&format!(
                    "https://api.tvmaze.com/lookup/shows?imdb={}",
                    imdb_str.trim()
                ))
                .await
            {
                Ok(v) => vec![v],
                Err(_) => Vec::new(),
            }
        } else {
            let arr = self
                .lookup_tvmaze(trimmed)
                .await
                .unwrap_or_else(|_| json!([]));
            arr.as_array()
                .map(|rows| rows.iter().filter_map(|r| r.get("show").cloned()).collect())
                .unwrap_or_default()
        };

        let mut results = Vec::new();
        for show in shows {
            let tvdb = show.pointer("/externals/thetvdb").and_then(Value::as_u64);
            let name = show.get("name").and_then(Value::as_str).unwrap_or("");
            let matched = existing_items.iter().find(|i| {
                (tvdb.is_some() && i.metadata_json.get("tvdb_id").and_then(Value::as_u64) == tvdb)
                    || (!name.is_empty() && i.title.eq_ignore_ascii_case(name))
            });
            let existing_ctx = if let Some(it) = matched {
                let nodes = self.db.list_catalog_nodes(&it.id).await.unwrap_or_default();
                let files = self
                    .db
                    .list_media_files(Some(it.id.clone()))
                    .await
                    .unwrap_or_default();
                Some((it, nodes, files))
            } else {
                None
            };
            results.push(parse_tvmaze_show_to_compat(
                &show,
                existing_ctx
                    .as_ref()
                    .map(|(i, n, f)| (*i, n.clone(), f.clone())),
                default_qp_id,
                &self.media_cfg().tv_root,
            ));
        }

        // Fallback match against local library when TVMaze is unreachable or has no hit.
        if results.is_empty() {
            let q_norm = normalize_search_title(trimmed);
            for it in &existing_items {
                let tvdb_match = trimmed
                    .strip_prefix("tvdb:")
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .is_some_and(|tid| {
                        it.metadata_json.get("tvdb_id").and_then(Value::as_u64) == Some(tid)
                    });
                if tvdb_match
                    || (!q_norm.is_empty() && normalize_search_title(&it.title).contains(&q_norm))
                {
                    results.push(self.catalog_item_to_sonarr_json(it, &profiles).await);
                }
            }
        }

        Ok(Value::Array(results))
    }

    #[cfg(feature = "tv")]
    async fn catalog_item_to_sonarr_json(
        &self,
        item: &CatalogItem,
        profiles: &[monarr_db::QualityProfileRow],
    ) -> Value {
        let nodes = self
            .db
            .list_catalog_nodes(&item.id)
            .await
            .unwrap_or_default();
        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let tags_rows = self.db.list_tags().await.unwrap_or_default();
        let item_tag_labels = if tags_rows.is_empty() {
            Vec::new()
        } else {
            self.db.list_item_tags(&item.id).await.unwrap_or_default()
        };
        self.catalog_item_to_sonarr_json_with_data(
            item,
            profiles,
            &nodes,
            &files,
            &tags_rows,
            &item_tag_labels,
        )
    }

    #[cfg(feature = "tv")]
    fn catalog_item_to_sonarr_json_with_data(
        &self,
        item: &CatalogItem,
        profiles: &[monarr_db::QualityProfileRow],
        nodes: &[CatalogNode],
        files: &[MediaFileEntry],
        tags_rows: &[monarr_db::TagRow],
        item_tag_labels: &[String],
    ) -> Value {
        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let stats = SonarrDomain::compute_series_stats(nodes, files);
        let tag_ids: Vec<u64> = item_tag_labels
            .iter()
            .filter_map(|lbl| {
                tags_rows.iter().find(|t| t.label == *lbl).and_then(|t| {
                    t.id.strip_prefix("sonarr:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .or_else(|| Some(deterministic_compat_id(&t.id, 100)))
                })
            })
            .collect();

        let qp_id = profiles
            .iter()
            .enumerate()
            .find(|(_, p)| p.name.eq_ignore_ascii_case(&item.quality_profile))
            .map(|(idx, p)| sonarr_compat_quality_profile_id(&p.id, idx))
            .unwrap_or_else(|| {
                profiles
                    .first()
                    .map(|p| sonarr_compat_quality_profile_id(&p.id, 0))
                    .unwrap_or(1)
            });

        let root_folder_path = item
            .metadata_json
            .get("root_folder_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                item.root_path
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| self.media_cfg().tv_root.to_string_lossy().to_string())
            });

        let seasons: Vec<Value> = if stats.seasons.is_empty() {
            nodes
                .iter()
                .filter(|n| {
                    matches!(
                        n.node_kind,
                        CatalogNodeKind::Season | CatalogNodeKind::Special
                    )
                })
                .map(|n| {
                    json!({
                        "seasonNumber": n.index_number.unwrap_or(1),
                        "monitored": n.monitored,
                        "statistics": {
                            "episodeFileCount": 0,
                            "episodeCount": 0,
                            "totalEpisodeCount": 0,
                            "sizeOnDisk": 0,
                            "percentOfEpisodes": 0.0,
                        }
                    })
                })
                .collect()
        } else {
            stats
                .seasons
                .iter()
                .map(|s| {
                    let s_mon = nodes
                        .iter()
                        .find(|n| {
                            matches!(
                                n.node_kind,
                                CatalogNodeKind::Season | CatalogNodeKind::Special
                            ) && n.index_number == Some(s.season_number)
                        })
                        .map(|n| n.monitored)
                        .unwrap_or(true);
                    let next_air = nodes
                        .iter()
                        .filter(|n| {
                            n.node_kind == CatalogNodeKind::Episode
                                && n.index_number == Some(s.season_number)
                                && n.air_or_release_at.is_some_and(|dt| dt > Utc::now())
                        })
                        .filter_map(|n| n.air_or_release_at)
                        .min()
                        .map(|dt| dt.to_rfc3339());
                    json!({
                        "seasonNumber": s.season_number,
                        "monitored": s_mon,
                        "statistics": {
                            "nextAiring": next_air,
                            "episodeFileCount": s.available_count,
                            "episodeCount": s.episode_count,
                            "totalEpisodeCount": s.episode_count,
                            "sizeOnDisk": s.total_size_bytes,
                            "percentOfEpisodes": s.percent_complete,
                        }
                    })
                })
                .collect()
        };

        let status_str = match meta.series_status {
            SeriesStatus::Ended => "ended",
            SeriesStatus::Upcoming => "upcoming",
            SeriesStatus::Deleted => "deleted",
            SeriesStatus::Continuing => "continuing",
        };
        let series_type_str = match meta.series_type {
            monarr_arr::domains::sonarr::SeriesType::Daily => "daily",
            monarr_arr::domains::sonarr::SeriesType::Anime => "anime",
            monarr_arr::domains::sonarr::SeriesType::Standard => "standard",
        };
        let clean = normalize_search_title(&item.title);
        let slug = title_slug(&item.title);
        let sid = sonarr_compat_series_id(item);

        json!({
            "id": sid,
            "title": item.title,
            "sortTitle": clean,
            "status": status_str,
            "ended": meta.series_status == SeriesStatus::Ended,
            "overview": meta.overview,
            "network": meta.network,
            "images": [],
            "seasons": seasons,
            "year": item.year.unwrap_or(0),
            "path": item.root_path.to_string_lossy().to_string(),
            "rootFolderPath": root_folder_path,
            "qualityProfileId": qp_id,
            "languageProfileId": 1,
            "seasonFolder": meta.season_folder,
            "monitored": item.monitored,
            "monitorNewItems": match meta.monitor_new_items {
                monarr_arr::domains::sonarr::NewItemMonitorType::All => "all",
                monarr_arr::domains::sonarr::NewItemMonitorType::None => "none",
            },
            "useSceneNumbering": meta.use_scene_numbering,
            "runtime": meta.runtime,
            "tvdbId": meta.tvdb_id.unwrap_or(0),
            "tvRageId": 0,
            "tvMazeId": meta.tvmaze_id.unwrap_or(0),
            "tmdbId": meta.tmdb_id.unwrap_or(0),
            "seriesType": series_type_str,
            "cleanTitle": clean,
            "imdbId": meta.imdb_id,
            "titleSlug": slug,
            "certification": meta.certification,
            "genres": [],
            "tags": tag_ids,
            "added": item.created_at.to_rfc3339(),
            "statistics": {
                "seasonCount": stats.season_count,
                "episodeFileCount": stats.episode_file_count,
                "episodeCount": stats.episode_count,
                "totalEpisodeCount": stats.episode_count,
                "sizeOnDisk": stats.total_size_bytes,
                "percentOfEpisodes": stats.percent_of_episodes,
            }
        })
    }

    #[cfg(feature = "tv")]
    async fn sonarr_series_id_for(&self, item: &CatalogItem) -> u64 {
        let pref = sonarr_compat_series_id(item);
        self.db
            .get_or_assign_compat_id("sonarr", "item", &item.id, Some(pref))
            .await
            .unwrap_or(pref)
    }

    #[cfg(feature = "tv")]
    async fn resolve_sonarr_series_item(&self, sid: u64) -> Result<CatalogItem> {
        if let Some(iid) = self.db.resolve_compat_id("sonarr", "item", sid).await? {
            if let Some(item) = self.db.get_catalog_item(&iid).await? {
                return Ok(item);
            }
        }
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        for it in items {
            if sonarr_compat_series_id(&it) == sid {
                let _ = self
                    .db
                    .get_or_assign_compat_id("sonarr", "item", &it.id, Some(sid))
                    .await;
                return Ok(it);
            }
        }
        Err(MonarrError::NotFound(format!(
            "sonarr compat series {sid} not found"
        )))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_series_list(&self, tvdb_id: Option<u64>) -> Result<Value> {
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;
        let all_nodes = self
            .db
            .list_catalog_nodes_for_kind(MediaKind::Tv)
            .await
            .unwrap_or_default();
        let all_files = self.db.list_media_files(None).await.unwrap_or_default();
        let tags_rows = self.db.list_tags().await.unwrap_or_default();

        let mut nodes_by_item: HashMap<String, Vec<CatalogNode>> = HashMap::new();
        for n in all_nodes {
            nodes_by_item
                .entry(n.catalog_item_id.clone())
                .or_default()
                .push(n);
        }
        let mut files_by_item: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
        for f in all_files {
            files_by_item
                .entry(f.catalog_item_id.clone())
                .or_default()
                .push(f);
        }

        let mut filtered_items: Vec<&CatalogItem> = Vec::with_capacity(items.len());
        for it in &items {
            let is_raw_fs =
                it.metadata_json.get("source_app").and_then(Value::as_str) == Some("filesystem");
            let it_tvdb = it.metadata_json.get("tvdb_id").and_then(Value::as_u64);
            let it_sid = it.metadata_json.get("sonarr_id").and_then(Value::as_u64);
            if is_raw_fs && it_tvdb.unwrap_or(0) == 0 && it_sid.unwrap_or(0) == 0 {
                continue;
            }
            if let Some(tid) = tvdb_id {
                if it_tvdb != Some(tid) {
                    continue;
                }
            }
            filtered_items.push(it);
        }

        let item_tags_map = if tags_rows.is_empty() || filtered_items.is_empty() {
            HashMap::new()
        } else {
            self.db.list_all_item_tags().await.unwrap_or_default()
        };
        let compat_entries: Vec<(String, Option<u64>)> = filtered_items
            .iter()
            .map(|it| (it.id.clone(), Some(sonarr_compat_series_id(it))))
            .collect();
        let compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("sonarr", "item", &compat_entries)
            .await
            .unwrap_or_default();

        let mut out = Vec::with_capacity(filtered_items.len());
        for it in filtered_items {
            let item_nodes = nodes_by_item.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let item_files = files_by_item.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let item_tags = item_tags_map.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let mut dto = self.catalog_item_to_sonarr_json_with_data(
                it, &profiles, item_nodes, item_files, &tags_rows, item_tags,
            );
            let cid = compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| sonarr_compat_series_id(it));
            dto["id"] = json!(cid);
            out.push(dto);
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_series_get(&self, id: u64) -> Result<Value> {
        let item = self.resolve_sonarr_series_item(id).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;
        let mut dto = self.catalog_item_to_sonarr_json(&item, &profiles).await;
        dto["id"] = json!(self.sonarr_series_id_for(&item).await);
        Ok(dto)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_series_add(&self, body: Value) -> Result<Value> {
        let title = body
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing series 'title'".into()))?
            .to_string();
        let tvdb_id = body
            .get("tvdbId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0);
        let tvmaze_id = body
            .get("tvMazeId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0);
        let tmdb_id = body
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0);
        let imdb_id = body
            .get("imdbId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;
        let req_qp_id = body.get("qualityProfileId").and_then(Value::as_u64);
        let quality_profile = req_qp_id
            .and_then(|pid| {
                profiles
                    .iter()
                    .enumerate()
                    .find(|(idx, p)| sonarr_compat_quality_profile_id(&p.id, *idx) == pid)
                    .map(|(_, p)| p.name.clone())
            })
            .unwrap_or_else(|| {
                profiles
                    .first()
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "default".into())
            });

        let root_folder_path = body
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.media_cfg().tv_root);
        let year = body
            .get("year")
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok());
        let folder_name = match year {
            Some(y) if y > 0 => format!("{title} ({y})"),
            _ => title.clone(),
        };
        let series_path = body
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root_folder_path.join(&folder_name));
        self.validate_compat_media_paths(MediaKind::Tv, &root_folder_path, &series_path)
            .await?;

        let existing = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        if let Some(tid) = tvdb_id {
            if let Some(found) = existing
                .iter()
                .find(|i| i.metadata_json.get("tvdb_id").and_then(Value::as_u64) == Some(tid))
            {
                return Ok(self.catalog_item_to_sonarr_json(found, &profiles).await);
            }
        }

        let max_sonarr_id = existing
            .iter()
            .filter_map(|i| i.metadata_json.get("sonarr_id").and_then(Value::as_u64))
            .max()
            .unwrap_or(1000);
        let assigned_sonarr_id = max_sonarr_id + 1;
        let item_id = match tvdb_id {
            Some(tid) => format!("sonarr:{tid}"),
            None => format!("monarr:tv:{}", Uuid::new_v4()),
        };

        let monitored = body
            .get("monitored")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let season_folder = body
            .get("seasonFolder")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let series_type = body
            .get("seriesType")
            .and_then(Value::as_str)
            .unwrap_or("standard");
        let now = Utc::now();
        let (poster_url, fanart_url) = crate::extract_arr_artwork_urls(&body);
        let item = CatalogItem {
            id: item_id.clone(),
            kind: MediaKind::Tv,
            title: title.clone(),
            year,
            external_id: imdb_id
                .clone()
                .or_else(|| tvdb_id.map(|tid| format!("tvdb:{tid}"))),
            monitored,
            quality_profile,
            root_path: series_path,
            status: "wanted".to_string(),
            metadata_json: json!({
                "source_app": "sonarr-compat",
                "sonarr_id": assigned_sonarr_id,
                "tvdb_id": tvdb_id,
                "imdb_id": imdb_id,
                "tmdb_id": tmdb_id,
                "tvmaze_id": tvmaze_id,
                "series_type": series_type,
                "series_status": "continuing",
                "season_folder": season_folder,
                "runtime": body.get("runtime").and_then(Value::as_u64).unwrap_or(30),
                "network": body.get("network").and_then(Value::as_str),
                "overview": body.get("overview").and_then(Value::as_str),
                "poster_url": poster_url,
                "fanart_url": fanart_url,
                "root_folder_path": root_folder_path.to_string_lossy().to_string(),
            }),
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_catalog_item(&item).await?;
        if let Some(tid) = tvdb_id {
            let _ = self
                .db
                .upsert_external_id(&ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Tvdb,
                    value: tid.to_string(),
                })
                .await;
        }
        if let Some(ref iid) = imdb_id {
            let _ = self
                .db
                .upsert_external_id(&ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::Imdb,
                    value: iid.clone(),
                })
                .await;
        }
        if let Some(mid) = tvmaze_id {
            let _ = self
                .db
                .upsert_external_id(&ExternalIdRef {
                    catalog_item_id: item.id.clone(),
                    scheme: ExternalIdScheme::TvMaze,
                    value: mid.to_string(),
                })
                .await;
        }

        // Populate episodes from TVMaze best-effort so Sonarr compat consumers see full season/episode structure.
        let _ = self.refresh_single_tv_show_tvmaze(&item).await;

        if let Some(monitor_opt) = body
            .pointer("/addOptions/monitor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let _ = self.apply_series_monitoring(&item.id, monitor_opt).await;
        }

        if body
            .pointer("/addOptions/searchForMissingEpisodes")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !self.media_cfg().tv_automation_dry_run
        {
            let mgr = self.clone();
            let id_clone = item.id.clone();
            tokio::spawn(async move {
                let _ = mgr.sonarr_compat_search_item(&id_clone, None).await;
            });
        }

        let mut dto = self.catalog_item_to_sonarr_json(&item, &profiles).await;
        dto["id"] = json!(self.sonarr_series_id_for(&item).await);
        Ok(dto)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
        let mut item = self.resolve_sonarr_series_item(id).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;

        if let Some(mon) = body.get("monitored").and_then(Value::as_bool) {
            item.monitored = mon;
        }
        if let Some(pid) = body.get("qualityProfileId").and_then(Value::as_u64) {
            if let Some((_, row)) = profiles
                .iter()
                .enumerate()
                .find(|(idx, p)| sonarr_compat_quality_profile_id(&p.id, *idx) == pid)
            {
                item.quality_profile = row.name.clone();
            }
        }
        if let Some(p) = body
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            item.root_path = PathBuf::from(p);
        }
        item.updated_at = Utc::now();
        self.db.upsert_catalog_item(&item).await?;

        if let Some(seasons) = body.get("seasons").and_then(Value::as_array) {
            let mut nodes = self.db.list_catalog_nodes(&item.id).await?;
            let mut season_mon_map = HashMap::new();
            for s in seasons {
                if let (Some(sn), Some(mon)) = (
                    s.get("seasonNumber").and_then(Value::as_i64),
                    s.get("monitored").and_then(Value::as_bool),
                ) {
                    season_mon_map.insert(sn as i32, mon);
                }
            }
            for n in &mut nodes {
                if let Some(&mon) = n.index_number.and_then(|sn| season_mon_map.get(&sn)) {
                    n.monitored = mon;
                    if !mon && n.status == NodeStatus::Wanted {
                        n.status = NodeStatus::Unmonitored;
                    } else if mon && n.status == NodeStatus::Unmonitored {
                        n.status = NodeStatus::Wanted;
                    }
                    n.updated_at = Utc::now();
                }
            }
            if !nodes.is_empty() {
                self.db.upsert_catalog_nodes_batch(&nodes).await?;
            }
        }

        Ok(self.catalog_item_to_sonarr_json(&item, &profiles).await)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_series_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "sonarr_compat_series_delete")?;
        let item = self.resolve_sonarr_series_item(id).await?;
        let meta = SonarrSeriesMeta::from_catalog_item(&item);

        let mut exclusion_added = false;
        if add_import_exclusion {
            if let Some(tid) = meta.tvdb_id.filter(|&v| v > 0) {
                let row = ImportExclusionRow {
                    id: format!("monarr:ex:tv:{tid}"),
                    kind: MediaKind::Tv,
                    external_id: tid.to_string(),
                    title: item.title.trim().to_string(),
                    year: item.year,
                    created_at: Utc::now(),
                };
                if self.db.upsert_import_exclusion(&row).await.is_ok() {
                    exclusion_added = true;
                }
            }
        }

        let mut files_deleted = 0usize;
        let mut files_preserved = 0usize;
        if delete_files {
            let files = self
                .db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap_or_default();
            let bindings = self
                .db
                .list_transfer_bindings_for_item(&item.id)
                .await
                .unwrap_or_default();
            let file_paths: Vec<PathBuf> = files.iter().map(|mf| mf.path.clone()).collect();
            let nlinks: Vec<u64> = tokio::task::spawn_blocking(move || {
                file_paths
                    .into_iter()
                    .map(|p| StorageEngine::inspect_file(&p).map(|i| i.nlink).unwrap_or(1))
                    .collect()
            })
            .await
            .unwrap_or_else(|_| vec![1; files.len()]);
            for (mf, nlink) in files.into_iter().zip(nlinks.into_iter()) {
                let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
                    bindings
                        .iter()
                        .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
                });
                let verdict = build_safety_verdict(nlink, hnr_locked);
                if verdict.safe_to_delete_file {
                    if tokio::fs::try_exists(&mf.path).await.unwrap_or(false) {
                        let _ = tokio::fs::remove_file(&mf.path).await;
                    }
                    let _ = self.db.delete_media_file(&mf.id).await;
                    files_deleted += 1;
                } else {
                    files_preserved += 1;
                }
            }
        }

        self.db.delete_catalog_item(&item.id).await?;
        Ok(json!({
            "deleted": true,
            "id": id,
            "catalog_item_id": item.id,
            "files_deleted": files_deleted,
            "files_preserved_for_safety": files_preserved,
            "exclusion_added": exclusion_added,
        }))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episodes(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<Vec<Value>> {
        let target_items: Vec<CatalogItem> = if let Some(sid) = series_id {
            vec![self.resolve_sonarr_series_item(sid).await?]
        } else {
            self.db.list_catalog_items(Some(MediaKind::Tv)).await?
        };
        if target_items.is_empty() {
            return Ok(Vec::new());
        }

        let all_files = self.db.list_media_files(None).await.unwrap_or_default();
        let files_by_id: HashMap<String, MediaFileEntry> =
            all_files.into_iter().map(|f| (f.id.clone(), f)).collect();
        let compat_entries: Vec<(String, Option<u64>)> = target_items
            .iter()
            .map(|it| (it.id.clone(), Some(sonarr_compat_series_id(it))))
            .collect();
        let compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("sonarr", "item", &compat_entries)
            .await
            .unwrap_or_default();

        let (mut nodes_by_item, mut details_by_item) = if series_id.is_some() {
            (HashMap::new(), HashMap::new())
        } else {
            let mut n_map: HashMap<String, Vec<CatalogNode>> = HashMap::new();
            for n in self
                .db
                .list_catalog_nodes_for_kind(MediaKind::Tv)
                .await
                .unwrap_or_default()
            {
                n_map.entry(n.catalog_item_id.clone()).or_default().push(n);
            }
            let d_map = self
                .db
                .list_all_media_file_details()
                .await
                .unwrap_or_default();
            (n_map, d_map)
        };

        let mut out = Vec::new();
        for it in target_items {
            let sid = compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| sonarr_compat_series_id(&it));
            let (nodes, details) = if series_id.is_some() {
                (
                    self.db.list_catalog_nodes(&it.id).await.unwrap_or_default(),
                    self.db
                        .list_media_file_details_for_item(&it.id)
                        .await
                        .unwrap_or_default(),
                )
            } else {
                (
                    nodes_by_item.remove(&it.id).unwrap_or_default(),
                    details_by_item.remove(&it.id).unwrap_or_default(),
                )
            };

            for n in nodes {
                if n.node_kind != CatalogNodeKind::Episode {
                    continue;
                }
                let eid = sonarr_compat_episode_id(&n);
                if let Some(ref wanted_ids) = episode_ids {
                    if !wanted_ids.contains(&eid) {
                        continue;
                    }
                }
                let mf_id_str = n
                    .domain_meta
                    .get("episode_file_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        details
                            .iter()
                            .find(|d| d.node_ids.contains(&n.id))
                            .map(|d| d.media_file_id.clone())
                    });
                let mf_row = mf_id_str.as_ref().and_then(|id| files_by_id.get(id));
                let ef_compat_id = mf_row.map(sonarr_compat_episode_file_id).unwrap_or(0);
                if let Some(wanted_ef) = episode_file_id {
                    if ef_compat_id != wanted_ef {
                        continue;
                    }
                }
                let mut ep_json = json!({
                    "id": eid,
                    "seriesId": sid,
                    "tvdbId": n.domain_meta.get("tvdb_id").and_then(Value::as_u64).unwrap_or(0),
                    "episodeFileId": ef_compat_id,
                    "seasonNumber": n.index_number.unwrap_or(0),
                    "episodeNumber": n.secondary_index.unwrap_or(0),
                    "title": n.title,
                    "airDate": n.air_or_release_at.map(|d| d.format("%Y-%m-%d").to_string()),
                    "airDateUtc": n.air_or_release_at.map(|d| d.to_rfc3339()),
                    "overview": n.domain_meta.get("overview").and_then(Value::as_str),
                    "hasFile": n.status == NodeStatus::Available || mf_row.is_some(),
                    "monitored": n.monitored,
                    "absoluteEpisodeNumber": n.domain_meta.get("absolute_episode_number").and_then(Value::as_i64),
                    "sceneSeasonNumber": n.domain_meta.get("scene_season_number").and_then(Value::as_i64),
                    "sceneEpisodeNumber": n.domain_meta.get("scene_episode_number").and_then(Value::as_i64),
                    "sceneAbsoluteEpisodeNumber": n.domain_meta.get("scene_absolute_episode_number").and_then(Value::as_i64),
                    "unverifiedSceneNumbering": false,
                });
                if include_episode_file {
                    if let Some(mf) = mf_row {
                        let det = details.iter().find(|d| d.media_file_id == mf.id);
                        ep_json["episodeFile"] = episode_file_to_sonarr_json(
                            &it,
                            sid,
                            mf,
                            det,
                            n.index_number,
                            n.cutoff_met,
                        );
                    }
                }
                out.push(ep_json);
            }
        }
        Ok(out)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episode_update(&self, eid: u64, body: Value) -> Result<Value> {
        let monitored = body.get("monitored").and_then(Value::as_bool);
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        for it in items {
            let nodes = self.db.list_catalog_nodes(&it.id).await.unwrap_or_default();
            if let Some(mut node) = nodes.into_iter().find(|n| {
                n.node_kind == CatalogNodeKind::Episode && sonarr_compat_episode_id(n) == eid
            }) {
                if let Some(mon) = monitored {
                    node.monitored = mon;
                    if !mon && node.status == NodeStatus::Wanted {
                        node.status = NodeStatus::Unmonitored;
                    } else if mon && node.status == NodeStatus::Unmonitored {
                        node.status = NodeStatus::Wanted;
                    }
                    node.updated_at = Utc::now();
                    self.db.upsert_catalog_node(&node).await?;
                }
                let sid = sonarr_compat_series_id(&it);
                let eps = self
                    .sonarr_compat_episodes(Some(sid), Some(vec![eid]), None, false)
                    .await?;
                return eps.into_iter().next().ok_or_else(|| {
                    MonarrError::NotFound(format!("sonarr compat episode {eid} not found"))
                });
            }
        }
        Err(MonarrError::NotFound(format!(
            "sonarr compat episode {eid} not found"
        )))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episode_files(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Vec<Value>> {
        let target_items: Vec<CatalogItem> = if let Some(sid) = series_id {
            vec![self.resolve_sonarr_series_item(sid).await?]
        } else {
            self.db.list_catalog_items(Some(MediaKind::Tv)).await?
        };
        if target_items.is_empty() {
            return Ok(Vec::new());
        }

        let compat_entries: Vec<(String, Option<u64>)> = target_items
            .iter()
            .map(|it| (it.id.clone(), Some(sonarr_compat_series_id(it))))
            .collect();
        let compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("sonarr", "item", &compat_entries)
            .await
            .unwrap_or_default();

        let (mut files_by_item, mut details_by_item, mut nodes_by_item) = if series_id.is_some() {
            (HashMap::new(), HashMap::new(), HashMap::new())
        } else {
            let mut f_map: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
            for f in self.db.list_media_files(None).await.unwrap_or_default() {
                f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
            }
            let d_map = self
                .db
                .list_all_media_file_details()
                .await
                .unwrap_or_default();
            let mut n_map: HashMap<String, Vec<CatalogNode>> = HashMap::new();
            for n in self
                .db
                .list_catalog_nodes_for_kind(MediaKind::Tv)
                .await
                .unwrap_or_default()
            {
                n_map.entry(n.catalog_item_id.clone()).or_default().push(n);
            }
            (f_map, d_map, n_map)
        };

        let mut out = Vec::new();
        for it in target_items {
            let sid = compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| sonarr_compat_series_id(&it));
            let files = if series_id.is_some() {
                self.db
                    .list_media_files(Some(it.id.clone()))
                    .await
                    .unwrap_or_default()
            } else {
                files_by_item.remove(&it.id).unwrap_or_default()
            };
            if files.is_empty() {
                continue;
            }
            let (details, nodes) = if series_id.is_some() {
                (
                    self.db
                        .list_media_file_details_for_item(&it.id)
                        .await
                        .unwrap_or_default(),
                    self.db.list_catalog_nodes(&it.id).await.unwrap_or_default(),
                )
            } else {
                (
                    details_by_item.remove(&it.id).unwrap_or_default(),
                    nodes_by_item.remove(&it.id).unwrap_or_default(),
                )
            };

            for mf in files {
                let fid = sonarr_compat_episode_file_id(&mf);
                if let Some(ref wanted) = file_ids {
                    if !wanted.contains(&fid) {
                        continue;
                    }
                }
                let det = details.iter().find(|d| d.media_file_id == mf.id);
                let matched_node = det
                    .and_then(|d| d.node_ids.first())
                    .and_then(|nid| nodes.iter().find(|n| &n.id == nid))
                    .or_else(|| {
                        nodes.iter().find(|n| {
                            n.domain_meta.get("episode_file_id").and_then(Value::as_str)
                                == Some(mf.id.as_str())
                        })
                    });
                let season_num = matched_node.and_then(|n| n.index_number);
                let cutoff_met = matched_node.map(|n| n.cutoff_met).unwrap_or(true);
                out.push(episode_file_to_sonarr_json(
                    &it, sid, &mf, det, season_num, cutoff_met,
                ));
            }
        }
        Ok(out)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "sonarr_compat_episode_file_delete")?;
        let resolved_id = self
            .db
            .resolve_compat_id("sonarr", "file", file_id)
            .await?;
        let tv_items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let tv_ids: HashSet<String> = tv_items.into_iter().map(|i| i.id).collect();
        let all_files = self.db.list_media_files(None).await?;
        let mf = all_files
            .into_iter()
            .find(|f| {
                tv_ids.contains(&f.catalog_item_id)
                    && (resolved_id.as_deref() == Some(f.id.as_str())
                        || sonarr_compat_episode_file_id(f) == file_id)
            })
            .ok_or_else(|| {
                MonarrError::NotFound(format!("sonarr episodefile {file_id} not found"))
            })?;

        let bindings = self
            .db
            .list_transfer_bindings_for_item(&mf.catalog_item_id)
            .await
            .unwrap_or_default();
        let mf_path = mf.path.clone();
        let nlink = tokio::task::spawn_blocking(move || {
            StorageEngine::inspect_file(&mf_path)
                .map(|i| i.nlink)
                .unwrap_or(1)
        })
        .await
        .unwrap_or(1);
        let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
            bindings
                .iter()
                .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
        });
        let verdict = build_safety_verdict(nlink, hnr_locked);
        if verdict.safe_to_delete_file {
            if tokio::fs::try_exists(&mf.path).await.unwrap_or(false) {
                let _ = tokio::fs::remove_file(&mf.path).await;
            }
            self.db.delete_media_file(&mf.id).await?;
            let mut nodes = self
                .db
                .list_catalog_nodes(&mf.catalog_item_id)
                .await
                .unwrap_or_default();
            let now = Utc::now();
            let mut dirty_nodes = Vec::new();
            for mut n in nodes.drain(..) {
                if n.node_kind == CatalogNodeKind::Episode
                    && n.domain_meta.get("episode_file_id").and_then(Value::as_str)
                        == Some(mf.id.as_str())
                {
                    if let Some(obj) = n.domain_meta.as_object_mut() {
                        obj.remove("episode_file_id");
                    }
                    n.status = if n.monitored {
                        NodeStatus::Wanted
                    } else {
                        NodeStatus::Unmonitored
                    };
                    n.updated_at = now;
                    dirty_nodes.push(n);
                }
            }
            if !dirty_nodes.is_empty() {
                let _ = self.db.upsert_catalog_nodes_batch(&dirty_nodes).await;
            }
        } else {
            self.db.mark_media_file_superseded(&mf.id).await?;
        }
        Ok(json!({
            "deleted": verdict.safe_to_delete_file,
            "superseded": !verdict.safe_to_delete_file,
            "id": file_id,
        }))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_root_folders(&self) -> Result<Value> {
        self.arr_compat_root_folders(MediaKind::Tv).await
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        self.arr_compat_quality_profiles(MediaKind::Tv).await
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_tags(&self) -> Result<Value> {
        let tags = self.db.list_tags().await?;
        let arr: Vec<Value> = tags
            .into_iter()
            .filter(|t| t.id.starts_with("sonarr:") || !t.id.starts_with("radarr:"))
            .map(|t| {
                let tid =
                    t.id.strip_prefix("sonarr:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or_else(|| deterministic_compat_id(&t.id, 100));
                json!({ "id": tid, "label": t.label })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_tag_create(&self, label: &str) -> Result<Value> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("empty tag label".into()));
        }
        let existing = self.db.list_tags().await?;
        if let Some(found) = existing
            .iter()
            .find(|t| t.label.eq_ignore_ascii_case(trimmed))
        {
            let tid = found
                .id
                .strip_prefix("sonarr:")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or_else(|| deterministic_compat_id(&found.id, 100));
            return Ok(json!({ "id": tid, "label": found.label }));
        }
        let next_num = existing
            .iter()
            .filter_map(|t| t.id.strip_prefix("sonarr:")?.parse::<u64>().ok())
            .max()
            .unwrap_or(10)
            + 1;
        let id = format!("sonarr:{next_num}");
        self.db.upsert_tag(&id, trimmed).await?;
        Ok(json!({ "id": next_num, "label": trimmed }))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_search_item(
        &self,
        item_id: &str,
        target_node_id: Option<String>,
    ) -> Result<Value> {
        let rep = self
            .interactive_search(
                item_id,
                InteractiveSearchRequest {
                    node_id: target_node_id,
                    season: None,
                    profile: None,
                    user_invoked: Some(true),
                },
            )
            .await?;
        if let Some(best) = rep.results.into_iter().find(|r| r.approved) {
            let profile = self.resolve_profile(&rep.item.quality_profile).await;
            let mut eval = monarr_scoring::evaluate_release(&best.candidate.title, &profile);
            eval.custom_format_score = best.custom_format_score;
            let binding = self
                .grab_candidate_for_item(
                    &rep.item.id,
                    best.target_node_ids,
                    &best.candidate,
                    &eval,
                    Some(self.media_cfg().tv_download_category),
                )
                .await?;
            return Ok(json!({
                "grabbed": true,
                "info_hash": binding.info_hash,
                "release_title": binding.release_title,
            }));
        }
        Ok(json!({ "grabbed": false }))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_execute_command(&self, body: &Value) -> Result<Value> {
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing command 'name'".into()))?;

        let cmd_norm = name.trim().to_ascii_lowercase();
        match cmd_norm.as_str() {
            "rsssync" => {
                let rep = self.run_tv_rss_sync_cycle(None).await?;
                Ok(json!({ "rss_sync": rep }))
            }
            "refreshseries" | "rescanseries" => {
                if let Some(sid) = body.get("seriesId").and_then(Value::as_u64) {
                    if let Ok(it) = self.resolve_sonarr_series_item(sid).await {
                        return self.refresh_tv_series_metadata(Some(&it.id)).await;
                    }
                }
                self.refresh_tv_series_metadata(None).await
            }
            "seriessearch" => {
                let sid = body
                    .get("seriesId")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| MonarrError::Parse("SeriesSearch missing seriesId".into()))?;
                let it = self.resolve_sonarr_series_item(sid).await?;
                self.sonarr_compat_search_item(&it.id, None).await
            }
            "seasonsearch" => {
                let sid = body
                    .get("seriesId")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| MonarrError::Parse("SeasonSearch missing seriesId".into()))?;
                let snum = body
                    .get("seasonNumber")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        MonarrError::Parse("SeasonSearch missing seasonNumber".into())
                    })?;
                let it = self.resolve_sonarr_series_item(sid).await?;
                let nodes = self.db.list_catalog_nodes(&it.id).await?;
                let s_node_id = nodes
                    .iter()
                    .find(|n| {
                        matches!(
                            n.node_kind,
                            CatalogNodeKind::Season | CatalogNodeKind::Special
                        ) && n.index_number == Some(snum as i32)
                    })
                    .map(|n| n.id.clone());
                self.sonarr_compat_search_item(&it.id, s_node_id).await
            }
            "episodesearch" => {
                let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
                let ep_ids: Vec<u64> = body
                    .get("episodeIds")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_default();
                let mut grabbed = Vec::new();
                for it in items {
                    let nodes = self.db.list_catalog_nodes(&it.id).await.unwrap_or_default();
                    for n in nodes {
                        if n.node_kind == CatalogNodeKind::Episode
                            && ep_ids.contains(&sonarr_compat_episode_id(&n))
                        {
                            let res = self.sonarr_compat_search_item(&it.id, Some(n.id)).await?;
                            grabbed.push(res);
                        }
                    }
                }
                Ok(json!({ "results": grabbed }))
            }
            "downloadedepisodesscan" => {
                let path = body
                    .get("path")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        MonarrError::Parse("DownloadedEpisodesScan missing 'path'".into())
                    })?;
                let preview = self
                    .manual_import_preview(&path, Some(MediaKind::Tv))
                    .await?;
                Ok(json!({ "scan": preview }))
            }
            "renameseries" | "renamefiles" => {
                if let Some(sid) = body.get("seriesId").and_then(Value::as_u64) {
                    if let Ok(it) = self.resolve_sonarr_series_item(sid).await {
                        let preview = self.preview_rename(&it.id).await?;
                        return Ok(json!({
                            "status": "completed",
                            "command": name,
                            "preview": preview,
                        }));
                    }
                }
                Ok(json!({
                    "status": "completed",
                    "command": name,
                    "renamed": [],
                }))
            }
            _ => {
                if let Some(res) = self.execute_shared_arr_periodic_command(name).await {
                    return res;
                }
                warn!(command = %name, "unsupported *arr compat command");
                Err(MonarrError::Parse(format!(
                    "unsupported sonarr command '{name}'"
                )))
            }
        }
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_release_push(&self, body: Value) -> Result<Value> {
        let title = body
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("release/push missing 'title'".into()))?
            .to_string();
        let download_url = body
            .get("downloadUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("release/push missing 'downloadUrl'".into()))?
            .to_string();
        let parsed = parse_episode_title(&title);
        let all_scene = self.db.list_scene_mappings(None).await.unwrap_or_default();
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let canary_ids = self.media_cfg().tv_canary_item_ids;
        let canary_only = !canary_ids.is_empty();
        let matched = items.into_iter().find(|it| {
            if !it.monitored || (canary_only && !canary_ids.contains(&it.id)) {
                return false;
            }
            let meta = SonarrSeriesMeta::from_catalog_item(it);
            let alt: Vec<String> = meta
                .tvdb_id
                .map(|tid| {
                    all_scene
                        .iter()
                        .filter(|sm| sm.tvdb_id == tid)
                        .map(|sm| normalize_search_title(&sm.parse_term))
                        .collect()
                })
                .unwrap_or_default();
            tv_series_matches_title(&parsed.clean_series_title, it, &alt)
        });
        let Some(item) = matched else {
            return Ok(json!([{
                "approved": false,
                "rejections": ["Unknown Series"]
            }]));
        };

        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Tv, &item.quality_profile)
            .await;
        let custom_formats = self.load_custom_formats_for(MediaKind::Tv).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Tv).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
        let release_profiles = self.load_release_profiles_for(MediaKind::Tv).await;

        let cand = ReleaseCandidate {
            id: Uuid::new_v4().to_string(),
            indexer_id: body
                .get("indexer")
                .and_then(Value::as_str)
                .unwrap_or("autobrr")
                .to_string(),
            indexer_name: body
                .get("indexer")
                .and_then(Value::as_str)
                .unwrap_or("Autobrr Push")
                .to_string(),
            title: title.clone(),
            download_url,
            info_hash: body
                .get("infoHash")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            size_bytes: body.get("size").and_then(Value::as_u64).unwrap_or(0),
            seeders: body
                .get("seeders")
                .and_then(Value::as_u64)
                .map(|n| n as u32),
            leechers: None,
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: body
                .get("publishDate")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc)),
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: body
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("torrent")
                .to_ascii_lowercase(),
            extra: BTreeMap::new(),
        };

        let decisions = SonarrDomain::evaluate_sonarr_candidates(
            &item,
            &nodes,
            None,
            &[cand.clone()],
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &all_scene,
            &item_tags,
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            false,
        );
        let Some(dec) = decisions.into_iter().next() else {
            return Ok(json!([{ "approved": false, "rejections": ["Evaluation failed"] }]));
        };
        if !dec.decision.approved {
            let rejs: Vec<String> = dec
                .decision
                .rejections
                .into_iter()
                .map(|r| r.message)
                .collect();
            return Ok(json!([{ "approved": false, "rejections": rejs }]));
        }
        let mut eval = monarr_scoring::evaluate_release(
            &cand.title,
            &self.resolve_profile(&item.quality_profile).await,
        );
        eval.custom_format_score = dec.decision.custom_format_score;
        let binding = self
            .grab_candidate_for_item(
                &item.id,
                dec.target_node_ids,
                &cand,
                &eval,
                Some(self.media_cfg().tv_download_category),
            )
            .await?;
        Ok(json!([{
            "approved": true,
            "rejections": [],
            "infoHash": binding.info_hash,
        }]))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_queue(&self) -> Result<Value> {
        let transfers = self.transfers.list_transfers().await.unwrap_or_default();
        let bindings = self
            .db
            .list_all_transfer_bindings()
            .await
            .unwrap_or_default();
        let mut binding_map: HashMap<String, Vec<&TransferBinding>> =
            HashMap::with_capacity(bindings.len());
        for b in &bindings {
            binding_map
                .entry(b.info_hash.to_ascii_lowercase())
                .or_default()
                .push(b);
        }
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();
        let compat_map = self
            .db
            .list_compat_id_map("sonarr", "item")
            .await
            .unwrap_or_default();

        let tv_cat = self.media_cfg().tv_download_category;
        let mut records = Vec::new();
        for t in transfers {
            let is_tv_cat = t
                .category
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&tv_cat));
            let hash_key = t.info_hash.to_ascii_lowercase();
            let binding = binding_map.get(&hash_key).and_then(|list| {
                list.iter()
                    .copied()
                    .find(|b| item_map.contains_key(&b.catalog_item_id))
                    .or_else(|| list.first().copied())
            });
            let matched_item = binding.and_then(|b| item_map.get(&b.catalog_item_id));
            if matched_item.is_none() && (!is_tv_cat || t.progress >= 1.0) {
                continue;
            }
            if t.progress >= 1.0
                && binding.is_some_and(|b| b.state == TransferBindingState::Seeding)
            {
                continue;
            }
            let series_id = matched_item.map(|it| {
                compat_map
                    .get(&it.id)
                    .copied()
                    .unwrap_or_else(|| sonarr_compat_series_id(it))
            });
            let size_left = ((t.total_bytes as f64) * (1.0_f64 - t.progress).max(0.0)) as u64;
            let parsed = parse_episode_title(&t.name);
            records.push(json!({
                "id": deterministic_compat_id(&t.info_hash, 1),
                "seriesId": series_id,
                "episodeId": binding.and_then(|b| b.node_ids.first()).map(|n| deterministic_compat_id(n, 100_000_000)),
                "title": t.name,
                "size": t.total_bytes,
                "sizeleft": size_left,
                "status": if t.progress >= 1.0 { "completed" } else { "downloading" },
                "trackedDownloadStatus": "ok",
                "trackedDownloadState": if t.progress >= 1.0 { "importPending" } else { "downloading" },
                "protocol": "torrent",
                "downloadClient": "qBittorrent",
                "indexer": t.tracker_domain,
                "downloadId": t.info_hash.to_ascii_uppercase(),
                "quality": {
                    "quality": { "id": parsed.quality.quality.sonarr_id(), "name": parsed.quality.quality.title() },
                    "revision": parsed.quality.revision,
                },
            }));
        }
        let total = records.len();
        Ok(json!({
            "page": 1,
            "pageSize": total.max(20),
            "sortKey": "timeleft",
            "sortDirection": "ascending",
            "totalRecords": total,
            "records": records,
        }))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_history(&self, page_size: usize) -> Result<Value> {
        self.sonarr_compat_history_paged(1, page_size).await
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_history_paged(&self, page: usize, page_size: usize) -> Result<Value> {
        self.arr_compat_history_paged(MediaKind::Tv, page, page_size)
            .await
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.sonarr_compat_wanted_paged(cutoff, 1, page_size).await
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_wanted_paged(
        &self,
        cutoff: bool,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
        let now = Utc::now();
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();
        let nodes = self.db.list_catalog_nodes_for_kind(MediaKind::Tv).await?;
        let cutoff_quality_by_node: HashMap<String, String> = if cutoff {
            self.db
                .list_wanted_cutoff_tv_nodes()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| r.current_quality.map(|q| (r.node_id, q)))
                .collect()
        } else {
            HashMap::new()
        };
        let compat_map = self
            .db
            .list_compat_id_map("sonarr", "item")
            .await
            .unwrap_or_default();
        let mut records = Vec::new();
        for n in nodes {
            if n.node_kind != CatalogNodeKind::Episode || !n.monitored {
                continue;
            }
            if cutoff {
                if n.status != NodeStatus::Available || n.cutoff_met {
                    continue;
                }
            } else {
                if n.status == NodeStatus::Available {
                    continue;
                }
                if n.air_or_release_at.is_none_or(|dt| dt > now) {
                    continue;
                }
            }
            let Some(it) = item_map.get(&n.catalog_item_id) else {
                continue;
            };
            if !it.monitored {
                continue;
            }
            let series_cid = compat_map
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| sonarr_compat_series_id(it));
            let mut rec = json!({
                "id": sonarr_compat_episode_id(&n),
                "seriesId": series_cid,
                "seasonNumber": n.index_number.unwrap_or(0),
                "episodeNumber": n.secondary_index.unwrap_or(0),
                "title": n.title,
                "airDate": n.air_or_release_at.map(|d| d.format("%Y-%m-%d").to_string()),
                "airDateUtc": n.air_or_release_at.map(|d| d.to_rfc3339()),
                "hasFile": n.status == NodeStatus::Available,
                "monitored": n.monitored,
            });
            if let Some(q_label) = cutoff_quality_by_node.get(&n.id) {
                let aq = ArrQuality::from_name(q_label);
                let qm = QualityModel {
                    quality: aq,
                    ..Default::default()
                };
                rec["quality"] = json!({
                    "quality": {
                        "id": qm.quality.sonarr_id(),
                        "name": qm.quality.title(),
                        "source": qm.quality.source(),
                        "resolution": qm.quality.resolution_px(),
                    },
                    "revision": qm.revision,
                });
            }
            records.push(rec);
        }
        let eff_page = page.max(1);
        let eff_size = page_size.max(1);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let total = records.len();
        let paged: Vec<Value> = records.into_iter().skip(offset).take(eff_size).collect();
        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "sortKey": "airDateUtc",
            "sortDirection": "descending",
            "totalRecords": total,
            "records": paged,
        }))
    }
}

#[cfg(feature = "tv")]
fn episode_file_to_sonarr_json(
    item: &CatalogItem,
    series_id: u64,
    mf: &MediaFileEntry,
    det: Option<&MediaFileDetailsRow>,
    season_number: Option<i32>,
    cutoff_met: bool,
) -> Value {
    let fid = sonarr_compat_episode_file_id(mf);
    let path_str = mf.path.to_string_lossy().to_string();
    let rel_path = mf
        .path
        .strip_prefix(&item.root_path)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| {
            mf.path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path_str.clone())
        });
    let qm = det
        .and_then(|d| serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok())
        .unwrap_or_else(|| parse_episode_title(&path_str).quality);
    let cfs = det
        .map(|d| d.custom_formats_json.clone())
        .unwrap_or_else(|| json!([]));
    let langs = det
        .map(|d| d.languages_json.clone())
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        .unwrap_or_else(|| json!([{ "id": 1, "name": "English" }]));

    json!({
        "id": fid,
        "seriesId": series_id,
        "seasonNumber": season_number.unwrap_or(1),
        "relativePath": rel_path,
        "path": path_str,
        "size": mf.size_bytes,
        "dateAdded": mf.imported_at.to_rfc3339(),
        "sceneName": det.and_then(|d| d.scene_name.as_deref()),
        "releaseGroup": det.and_then(|d| d.release_group.as_deref()),
        "languages": langs,
        "quality": {
            "quality": { "id": qm.quality.sonarr_id(), "name": qm.quality.title() },
            "revision": qm.revision,
        },
        "customFormats": cfs,
        "customFormatScore": mf.score,
        "qualityCutoffNotMet": !cutoff_met,
    })
}

#[cfg(all(test, feature = "tv"))]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::{extract::State, http::HeaderMap, routing::get, Router};
    use chrono::Duration;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
    use monarr_core::secret::SecretString;
    use monarr_core::{
        AddTransferRequest, DeletePolicy, EventBus, ImportMode, TransferAction, TransferBackend,
        TransferBackendKind, TransferInfo, TransferState,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    struct MockTvBackend {
        transfers: Mutex<Vec<TransferInfo>>,
        save_root: PathBuf,
    }

    #[async_trait]
    impl TransferBackend for MockTvBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "mock-qbit"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().unwrap().clone())
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let info = TransferInfo {
                id: "tv-1".into(),
                info_hash: "aaaa1111bbbb2222".into(),
                name: "Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP".into(),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("broadcasthe.net".into()),
                tracker_status: Some("working".into()),
                category: req.category,
                tags: req.tags,
                save_path: self.save_root.clone(),
                total_bytes: 500_000,
                downloaded_bytes: 0,
                uploaded_bytes: 0,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 0.0,
                ratio: 0.0,
                seed_time_secs: 0,
                added_at: Utc::now(),
                completed_at: None,
                files: Vec::new(),
                last_activity_at: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
            };
            self.transfers.lock().unwrap().push(info.clone());
            Ok(info)
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn tv_rss_sync_cycle_respects_dry_run_and_canary_scope() {
        let dir = tempdir().unwrap();
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP</title>
      <guid>1</guid>
      <link>magnet:?xt=urn:btih:aaaa1111bbbb2222</link>
      <enclosure url="magnet:?xt=urn:btih:aaaa1111bbbb2222" length="500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="leechers" value="2" />
      <torznab:attr name="infohash" value="aaaa1111bbbb2222" />
    </item>
    <item>
      <title>Other.Show.S01E01.720p.WEB-DL-GRP</title>
      <guid>2</guid>
      <link>magnet:?xt=urn:btih:cccc3333dddd4444</link>
      <enclosure url="magnet:?xt=urn:btih:cccc3333dddd4444" length="400000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="20" />
      <torznab:attr name="infohash" value="cccc3333dddd4444" />
    </item>
  </channel>
</rss>"#;

        let torznab_app = Router::new().route("/api", get(move || async move { rss_xml }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, torznab_app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "btn-mock".into(),
                name: "BTN Mock".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/api"),
                api_key: None,
                cookie: None,
                enabled: true,
                requests_per_minute: 60,
                burst: 10,
                priority: 1,
                categories: vec![5000],
                rss_interval_secs: None,
                max_queries_per_hour: None,
                interactive_reserve: None,
                hunt_enabled: true,
                proxy_url: None,
                ignore_env_proxy: None,
                egress_group: None,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )
        .unwrap();

        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                tv_canary_item_ids: vec!["sonarr:371980".into()],
                tv_download_category: "tv-sonarr".into(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        for (id, sid, tvdb, title) in [
            ("sonarr:371980", 1u64, 371980u64, "Severance"),
            ("sonarr:999999", 2u64, 999999u64, "Other Show"),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Tv,
                title: title.into(),
                year: Some(2022),
                external_id: Some(format!("tvdb:{tvdb}")),
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().join("tv").join(title),
                status: "wanted".into(),
                metadata_json: json!({ "sonarr_id": sid, "tvdb_id": tvdb }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: "sonarr:371980:s02e01".into(),
                catalog_item_id: "sonarr:371980".into(),
                parent_node_id: Some("sonarr:371980:s02".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(2),
                secondary_index: Some(1),
                title: "Hello Ms Cobel".into(),
                monitored: true,
                air_or_release_at: Some(now - Duration::hours(4)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({ "sonarr_episode_id": 101 }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "sonarr:999999:s01e01".into(),
                catalog_item_id: "sonarr:999999".into(),
                parent_node_id: Some("sonarr:999999:s01".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Pilot".into(),
                monitored: true,
                air_or_release_at: Some(now - Duration::hours(4)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({ "sonarr_episode_id": 201 }),
                created_at: now,
                updated_at: now,
            },
        ])
        .await
        .unwrap();

        let dry = mgr.run_tv_rss_sync_cycle(Some(true)).await.unwrap();
        assert!(dry.dry_run);
        assert!(dry.canary_only);
        assert_eq!(dry.would_grab.len(), 1);
        assert_eq!(dry.would_grab[0]["catalog_item_id"], "sonarr:371980");
        assert!(dry.grabbed.is_empty());
        assert!(backend.list_transfers().await.unwrap().is_empty());

        let live = mgr.run_tv_rss_sync_cycle(Some(false)).await.unwrap();
        assert!(!live.dry_run);
        assert_eq!(live.grabbed.len(), 1);
        assert_eq!(live.grabbed[0]["category"], "tv-sonarr");
        let transfers = backend.list_transfers().await.unwrap();
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].category.as_deref(), Some("tv-sonarr"));
    }

    #[tokio::test]
    async fn unbound_tv_completion_imports_hardlink_and_refreshes_plex() {
        let dir = tempdir().unwrap();
        let dl_dir = dir
            .path()
            .join("Downloads/tv/Severance.S02E02.720p.WEB-DL-GRP");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let dl_file = dl_dir.join("Severance.S02E02.720p.WEB-DL-GRP.mkv");
        std::fs::write(&dl_file, b"tv-episode-payload").unwrap();

        type RefreshHits = Arc<Mutex<Vec<(String, Option<String>)>>>;
        let refreshed: RefreshHits = Arc::new(Mutex::new(Vec::new()));
        let refreshed_srv = Arc::clone(&refreshed);
        let plex_app = Router::new().route(
            "/library/sections/{id}/refresh",
            get(
                |axum::extract::Path(id): axum::extract::Path<String>,
                 headers: HeaderMap,
                 State(hits): State<RefreshHits>| async move {
                    let tok = headers
                        .get("X-Plex-Token")
                        .and_then(|v| v.to_str().ok())
                        .map(ToOwned::to_owned);
                    hits.lock().unwrap().push((id, tok));
                    "ok"
                },
            ),
        )
        .with_state(refreshed_srv);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let plex_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, plex_app).await;
        });

        let hash = "deadbeef12345678";
        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(vec![TransferInfo {
                id: hash.into(),
                info_hash: hash.into(),
                name: "Severance.S02E02.720p.WEB-DL-GRP".into(),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Seeding,
                is_private: true,
                tracker_domain: Some("broadcasthe.net".into()),
                tracker_status: Some("working".into()),
                category: Some("tv-sonarr".into()),
                tags: Vec::new(),
                save_path: dl_dir.clone(),
                total_bytes: 18,
                downloaded_bytes: 18,
                uploaded_bytes: 0,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 1.0,
                ratio: 0.0,
                seed_time_secs: 0,
                added_at: Utc::now(),
                completed_at: Some(Utc::now()),
                files: Vec::new(),
                last_activity_at: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
            }]),
            save_root: dl_dir.clone(),
        });

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend).await;

        let tv_root = dir.path().join("Library/tv");
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_download_category: "tv-sonarr".into(),
                plex_refresh_url: Some(format!("http://{plex_addr}")),
                plex_token: Some(SecretString::new("plex-secret-tok")),
                plex_tv_section_ids: vec![2, 6],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root.join("Severance"),
            status: "wanted".into(),
            metadata_json: json!({
                "sonarr_id": 15,
                "tvdb_id": 371980,
                "root_folder_path": tv_root.to_string_lossy().to_string(),
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:371980:s02e02".into(),
            catalog_item_id: "sonarr:371980".into(),
            parent_node_id: Some("sonarr:371980:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(2),
            title: "Goodbye Mrs Selvig".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::hours(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "sonarr_episode_id": 102 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let imported = mgr.process_completed_transfer(hash, &dl_dir).await.unwrap();
        assert_eq!(imported.len(), 1);
        assert!(imported[0].hardlinked);
        assert!(imported[0].dest_path.exists());
        assert!(
            StorageEngine::inspect_file(&imported[0].dest_path)
                .unwrap()
                .nlink
                >= 2
        );

        let nodes = db.list_catalog_nodes("sonarr:371980").await.unwrap();
        assert_eq!(nodes[0].status, NodeStatus::Available);

        mgr.notify_plex_tv_refresh(Some(&imported[0].dest_path))
            .await;
        let hits = refreshed.lock().unwrap().clone();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, "2");
        assert_eq!(hits[0].1.as_deref(), Some("plex-secret-tok"));
        assert_eq!(hits[1].0, "6");
        assert_eq!(hits[1].1.as_deref(), Some("plex-secret-tok"));
    }

    #[tokio::test]
    async fn irc_announce_tv_grabs_wanted_episode_via_indexer_and_deduplicates() {
        let dir = tempdir().unwrap();
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP</title>
      <guid>445566</guid>
      <link>magnet:?xt=urn:btih:aaaa1111bbbb2222</link>
      <enclosure url="magnet:?xt=urn:btih:aaaa1111bbbb2222" length="500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="1" />
      <torznab:attr name="tvdbid" value="371980" />
      <torznab:attr name="infohash" value="aaaa1111bbbb2222" />
    </item>
  </channel>
</rss>"#;

        let torznab_app = Router::new().route("/api", get(move || async move { rss_xml }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, torznab_app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "prowlarr:2".into(),
                name: "BroadcasTheNet".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/api"),
                api_key: Some(SecretString::new("testkey")),
                cookie: None,
                enabled: true,
                requests_per_minute: 60,
                burst: 10,
                priority: 1,
                categories: vec![5000],
                rss_interval_secs: None,
                max_queries_per_hour: None,
                interactive_reserve: None,
                hunt_enabled: true,
                proxy_url: None,
                ignore_env_proxy: None,
                egress_group: None,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )
        .unwrap();

        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let tv_root = dir.path().join("Library/tv");
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                tv_download_category: "tv-sonarr".into(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root.join("Severance"),
            status: "wanted".into(),
            metadata_json: json!({
                "sonarr_id": 15,
                "tvdb_id": 371980,
                "root_folder_path": tv_root.to_string_lossy().to_string(),
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:371980:s02e01".into(),
            catalog_item_id: "sonarr:371980".into(),
            parent_node_id: Some("sonarr:371980:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Hello Ms Cobel".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::minutes(10)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "sonarr_episode_id": 101 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // 1. listen_only only records observation metric without grabbing.
        let obs = mgr
            .handle_irc_announce_tv_with_delays(
                "racer:listen_only",
                "btn",
                "Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP",
                "irc://btn/torrent/445566",
                500_000_000,
                true,
                now,
                &[],
            )
            .await
            .unwrap();
        assert!(obs.is_none());
        assert_eq!(backend.transfers.lock().unwrap().len(), 0);

        // 2. Active `racer:catalog` announce resolves `irc://btn/torrent/445566` and grabs into `tv-sonarr`.
        let grabbed = mgr
            .handle_irc_announce_tv_with_delays(
                "racer:catalog",
                "btn",
                "Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP",
                "irc://btn/torrent/445566",
                500_000_000,
                true,
                now,
                &[std::time::Duration::from_millis(0)],
            )
            .await
            .unwrap()
            .expect("expected immediate IRC grab");
        assert_eq!(grabbed.info_hash, "aaaa1111bbbb2222");
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
        assert_eq!(
            backend.transfers.lock().unwrap()[0].category.as_deref(),
            Some("tv-sonarr")
        );

        // 3. Duplicate repeat announce within 15m is ignored cleanly.
        let dup = mgr
            .handle_irc_announce_tv_with_delays(
                "racer:catalog",
                "btn",
                "Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP",
                "irc://btn/torrent/445566",
                500_000_000,
                true,
                now,
                &[std::time::Duration::from_millis(0)],
            )
            .await
            .unwrap();
        assert!(dup.is_none());
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn irc_announce_tv_skips_unmonitored_or_satisfied_episode() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let tv_root = dir.path().join("Library/tv");
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root.join("Severance"),
            status: "available".into(),
            metadata_json: json!({ "sonarr_id": 15, "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:371980:s02e01".into(),
            catalog_item_id: "sonarr:371980".into(),
            parent_node_id: Some("sonarr:371980:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Hello Ms Cobel".into(),
            monitored: false,
            air_or_release_at: Some(now - Duration::hours(2)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let skipped = mgr
            .handle_irc_announce_tv_with_delays(
                "racer:catalog",
                "btn",
                "Severance.S02E01.720p.WEB-DL-GRP",
                "https://tracker.test/t.torrent",
                500_000_000,
                false,
                now,
                &[],
            )
            .await
            .unwrap();
        assert!(skipped.is_none());
        assert_eq!(backend.transfers.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn sonarr_compat_series_delete_and_episode_file_delete_respect_safety_and_exclusions() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("Library/tv");
        std::fs::create_dir_all(&tv_root).unwrap();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        let show_dir = tv_root.join("Andor");
        std::fs::create_dir_all(&show_dir).unwrap();
        let safe_ep_path = show_dir.join("Andor.S01E01.mkv");
        let hardlinked_ep_path = show_dir.join("Andor.S01E02.mkv");
        let seed_link_path = dir.path().join("seed_link.mkv");
        std::fs::write(&safe_ep_path, b"ep1").unwrap();
        std::fs::write(&hardlinked_ep_path, b"ep2").unwrap();
        std::fs::hard_link(&hardlinked_ep_path, &seed_link_path).unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:399999".into(),
            kind: MediaKind::Tv,
            title: "Andor".into(),
            year: Some(2022),
            external_id: Some("tvdb:399999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({ "sonarr_id": 42, "tvdb_id": 399999 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.insert_media_file(&MediaFileEntry {
            id: "sonarr:ef:701".into(),
            catalog_item_id: "sonarr:399999".into(),
            path: safe_ep_path.clone(),
            size_bytes: 3,
            dev: 0,
            ino: 0,
            quality_label: "WEBDL-1080p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "sonarr:ef:702".into(),
            catalog_item_id: "sonarr:399999".into(),
            path: hardlinked_ep_path.clone(),
            size_bytes: 3,
            dev: 0,
            ino: 0,
            quality_label: "WEBDL-1080p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:399999:s01e01".into(),
            catalog_item_id: "sonarr:399999".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Kassa".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(10)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": "sonarr:ef:701" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Missing episode file returns 404 NotFound
        assert!(matches!(
            mgr.sonarr_compat_episode_file_delete(99999).await,
            Err(MonarrError::NotFound(_))
        ));

        // Safe episode file delete removes file on disk and clears node link
        let del_safe = mgr.sonarr_compat_episode_file_delete(701).await.unwrap();
        assert_eq!(del_safe["deleted"], true);
        assert_eq!(del_safe["superseded"], false);
        assert!(!safe_ep_path.exists());
        let nodes = db.list_catalog_nodes("sonarr:399999").await.unwrap();
        assert_eq!(nodes[0].status, NodeStatus::Wanted);
        assert!(nodes[0].domain_meta.get("episode_file_id").is_none());

        // Hardlinked episode file delete preserves file on disk and marks superseded
        let del_hl = mgr.sonarr_compat_episode_file_delete(702).await.unwrap();
        assert_eq!(del_hl["deleted"], false);
        assert_eq!(del_hl["superseded"], true);
        assert!(hardlinked_ep_path.exists());

        // Lock policy prevents series delete
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: false,
            allow_movies_in_shadow: false,
        });
        assert!(matches!(
            mgr.sonarr_compat_series_delete(42, true, false).await,
            Err(MonarrError::Policy(_))
        ));

        // Unlock and delete series with delete_files = false & add_import_exclusion = true
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy::default());
        let del_series = mgr
            .sonarr_compat_series_delete(42, false, true)
            .await
            .unwrap();
        assert_eq!(del_series["deleted"], true);
        assert_eq!(del_series["files_deleted"], 0);
        assert_eq!(del_series["exclusion_added"], true);
        assert!(hardlinked_ep_path.exists());
        assert!(db.get_catalog_item("sonarr:399999").await.unwrap().is_none());
        assert!(db.is_excluded(MediaKind::Tv, "399999").await.unwrap());
    }

    #[tokio::test]
    async fn sonarr_compat_commands_path_containment_and_wanted_paging_work() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let scan_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&scan_dir).unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        assert!(matches!(
            mgr.sonarr_compat_series_add(json!({
                "title": "BadShow",
                "tvdbId": 9991,
                "rootFolderPath": "/tmp/evil"
            }))
            .await,
            Err(MonarrError::Policy(_))
        ));

        let added = mgr
            .sonarr_compat_series_add(json!({
                "title": "Severance",
                "tvdbId": 371980,
                "rootFolderPath": tv_root.to_string_lossy()
            }))
            .await
            .unwrap();
        assert_eq!(added["title"], "Severance");

        // DownloadedEpisodesScan works and unsupported commands return Err.
        let scan_res = mgr
            .sonarr_compat_execute_command(&json!({
                "name": "DownloadedEpisodesScan",
                "path": scan_dir.to_string_lossy()
            }))
            .await
            .unwrap();
        assert!(scan_res["scan"].is_array());
        let rmd = mgr
            .sonarr_compat_execute_command(&json!({ "name": "RefreshMonitoredDownloads" }))
            .await
            .unwrap();
        assert_eq!(rmd["status"], "completed");
        let health = mgr
            .sonarr_compat_execute_command(&json!({ "name": "CheckHealth" }))
            .await
            .unwrap();
        assert_eq!(health["health"], "ok");
        for cmd in [
            "MessagingCleanup",
            "Housekeeping",
            "Backup",
            "CleanUpRecycleBin",
            "ApplicationUpdateCheck",
            "RenameSeries",
        ] {
            let res = mgr
                .sonarr_compat_execute_command(&json!({ "name": cmd }))
                .await
                .unwrap();
            assert_eq!(res["status"], "completed");
        }
        assert!(matches!(
            mgr.sonarr_compat_execute_command(&json!({ "name": "UnknownCmd" }))
                .await,
            Err(MonarrError::Parse(_))
        ));

        // Wanted paging slices with (page - 1) * page_size and keeps real totalRecords.
        // Remove the TVMaze-populated series first so episode count is deterministic offline & online.
        let _ = db.delete_catalog_item("sonarr:371980").await;
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "monarr:tv:paging-test".into(),
            kind: MediaKind::Tv,
            title: "PagingShow".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: tv_root.join("PagingShow"),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 7777 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        for ep in 1..=3 {
            db.upsert_catalog_node(&CatalogNode {
                id: format!("monarr:tv:paging-test:s01e0{ep}"),
                catalog_item_id: "monarr:tv:paging-test".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep),
                title: format!("Ep {ep}"),
                monitored: true,
                air_or_release_at: Some(now - Duration::days(ep as i64)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        let wanted_p2 = mgr.sonarr_compat_wanted_paged(false, 2, 2).await.unwrap();
        assert_eq!(wanted_p2["page"], 2);
        assert_eq!(wanted_p2["pageSize"], 2);
        assert_eq!(wanted_p2["totalRecords"], 3);
        assert_eq!(wanted_p2["records"].as_array().unwrap().len(), 1);
    }
}
