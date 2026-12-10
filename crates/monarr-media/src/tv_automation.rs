use crate::sonarr_radarr::InteractiveSearchRequest;
use crate::{build_safety_verdict, MediaManager};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{
    SeriesStatus, SeriesType, SonarrDomain, SonarrSeriesMeta, TvHuntTarget,
};
use monarr_core::irc_locator::AnnounceDownloadResolver;
use monarr_core::{
    mediainfo_fingerprint, CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef,
    ExternalIdScheme, IndexerSearchIntent, MediaAudioTrack, MediaInfoSummary, MediaKind,
    MediaSubtitleTrack, MonarrError, MonarrEvent, NodeStatus, ReleaseCandidate, Result,
    SearchQuery, TransferBackend, TransferBinding, TransferBindingState,
};
use monarr_db::{
    rusqlite::{params, CachedStatement, OptionalExtension, Params},
    BlocklistEntryRow, Database, DelayProfileRow, ImportExclusionRow, MediaFileDetailsRow,
    MediaFileEntry, ReleaseProfileRow, TvEpisodeFileNodeMeta, TvSeasonAggregate,
};
use monarr_kernel::{AdmissionKind, SharedAdmissionController};
use monarr_scoring::{
    canonical_title_matches, evaluate_candidate_canonical, normalize_search_title,
    parse_episode_title, parse_release, ArrQuality, ArrQualityProfile, CustomFormat,
    CustomFormatHit, DelayProfile, DownloadDecision, QualityModel, ReleaseProfile,
    ScoreExplanation, UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tracing::{debug, info, warn};
use uuid::Uuid;

#[cfg(feature = "tv")]
pub fn score_explanation_from_sonarr_decision(
    release_title: &str,
    decision: &DownloadDecision,
    profile: &ArrQualityProfile,
) -> ScoreExplanation {
    let mut parsed = parse_release(release_title);
    let ep_parsed = parse_episode_title(release_title);
    parsed.quality_label = decision.quality.quality.title().to_string();
    parsed.quality = Some(decision.quality.clone());
    if parsed.release_group.is_none() {
        parsed.release_group = ep_parsed.release_group;
    }
    let q_idx = profile.get_index(decision.quality.quality, true).index;
    let base_quality_score = q_idx.saturating_mul(100);
    let meets_cutoff =
        !UpgradableSpecification::quality_cutoff_not_met(profile, &decision.quality, None);
    let hits: Vec<CustomFormatHit> = decision
        .matched_custom_formats
        .iter()
        .map(|(name, score)| CustomFormatHit {
            name: name.clone(),
            score: *score,
        })
        .collect();
    let reject_reasons: Vec<String> = decision
        .rejections
        .iter()
        .map(|r| r.message.clone())
        .collect();
    ScoreExplanation {
        parsed,
        profile: profile.name.clone(),
        accepted: decision.approved,
        meets_cutoff,
        base_quality_score,
        custom_format_score: decision.custom_format_score,
        total_score: base_quality_score.saturating_add(decision.custom_format_score),
        hits,
        reject_reasons,
    }
}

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

fn is_official_import_list_origin(url: &Url, expected_host: &str) -> bool {
    url.scheme().eq_ignore_ascii_case("https")
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(expected_host))
        && url.port_or_known_default() == Some(443)
}

/// Gate import-list authentication headers to same-origin hops targeting either the
/// built-in provider endpoint or an explicit override matching the official provider origin.
pub(crate) fn should_attach_import_list_credentials(
    provider: &str,
    initial_url: &Url,
    has_url_override: bool,
    is_same_origin: bool,
) -> bool {
    if !is_same_origin {
        return false;
    }
    if !has_url_override {
        return true;
    }
    match provider {
        "plex_watchlist" => {
            is_official_import_list_origin(initial_url, "discover.provider.plex.tv")
        }
        "trakt" => is_official_import_list_origin(initial_url, "api.trakt.tv"),
        _ => false,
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
            let validated = match monarr_kernel::validate_http_url_with_policy(
                &endpoint,
                monarr_core::IpScopePolicy::AllowPrivateButBlockMetadata,
            ) {
                Ok(u) => u,
                Err(err) => {
                    warn!(kind = ?kind, section_id = sid, url = %safe_url, error = %err, "Plex library refresh URL rejected");
                    continue;
                }
            };
            match monarr_kernel::HttpClientPool::shared()
                .no_redirect_lan_safe()
                .get(validated)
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
                let target_nodes: Vec<&CatalogNode> = dec
                    .target_node_ids
                    .iter()
                    .filter_map(|nid| nodes.iter().find(|n| &n.id == nid))
                    .collect();
                if crate::release_metrics::is_spanning_season_pack(target_nodes.iter().copied()) {
                    continue;
                }
                for ep_node in target_nodes {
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

                let eval = score_explanation_from_sonarr_decision(
                    &dec.candidate.title,
                    &dec.decision,
                    &profile,
                );

                let entry = json!({
                    "catalog_item_id": item.id,
                    "series_title": item.title,
                    "release_title": dec.candidate.title,
                    "indexer": dec.candidate.indexer_name,
                    "quality": dec.decision.quality.quality.title(),
                    "custom_format_score": dec.decision.custom_format_score,
                    "total_score": eval.total_score,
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
                    custom_format_score: tb.grab_cf_score,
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
        self.handle_irc_announce_tv_with_options(
            source,
            tracker,
            title,
            download_url,
            size_bytes,
            is_freeleech,
            None,
            at,
        )
        .await
    }

    #[cfg(feature = "tv")]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_tv_with_options(
        &self,
        source: &str,
        tracker: &str,
        title: &str,
        download_url: &str,
        size_bytes: u64,
        is_freeleech: bool,
        category_override: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        const RETRY_DELAYS: [Duration; 3] = [
            Duration::from_millis(250),
            Duration::from_secs(3),
            Duration::from_secs(10),
        ];
        self.handle_irc_announce_tv_with_delays_and_category(
            source,
            tracker,
            title,
            download_url,
            size_bytes,
            is_freeleech,
            at,
            &RETRY_DELAYS,
            category_override,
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

    #[cfg(not(feature = "tv"))]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_tv_with_options(
        &self,
        _source: &str,
        _tracker: &str,
        _title: &str,
        _download_url: &str,
        _size_bytes: u64,
        _is_freeleech: bool,
        _category_override: Option<&str>,
        _at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    #[cfg(all(feature = "tv", test))]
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
        self.handle_irc_announce_tv_with_delays_and_category(
            source,
            tracker,
            title,
            download_url,
            size_bytes,
            is_freeleech,
            at,
            retry_delays,
            None,
        )
        .await
    }

    #[cfg(feature = "tv")]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_irc_announce_tv_with_delays_and_category(
        &self,
        source: &str,
        tracker: &str,
        title: &str,
        download_url: &str,
        size_bytes: u64,
        is_freeleech: bool,
        at: DateTime<Utc>,
        retry_delays: &[Duration],
        category_override: Option<&str>,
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
        let resolved_nodes: Vec<&CatalogNode> = resolved_node_ids
            .iter()
            .filter_map(|nid| nodes.iter().find(|n| &n.id == nid))
            .collect();
        if !crate::release_metrics::is_spanning_season_pack(resolved_nodes.iter().copied()) {
            for ep in resolved_nodes {
                let _ = crate::release_metrics::record_tv_release_observation(
                    &self.db, item, ep, "irc", tracker, title, at,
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
            nodes.iter().find(|n| &n.id == nid).is_some_and(|n| {
                n.monitored && (n.status != NodeStatus::Available || !n.cutoff_met)
            })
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

        // Resolve `irc://` locators directly via AnnounceDownloadResolver (or IndexerHub's resolver)
        // instead of burning indexer search quota in [250ms, 3s, 10s] retries; only fall back to
        // indexer search if no AnnounceDownloadResolver is wired and direct irc:// resolution fails.
        let direct_irc_resolved = if download_url.starts_with("irc://") {
            let injected = self
                .announce_resolver
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(resolver) = injected {
                resolver
                    .resolve_announced_download_url(download_url)
                    .await
                    .is_ok()
            } else {
                self.indexers
                    .resolve_announced_download_url(download_url)
                    .await
                    .is_ok()
            }
        } else {
            false
        };

        let mut resolved_cand = if download_url.starts_with("http://")
            || download_url.starts_with("https://")
            || download_url.starts_with("magnet:")
            || direct_irc_resolved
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

        let eval =
            score_explanation_from_sonarr_decision(&dec.candidate.title, &dec.decision, &profile);
        let effective_category = category_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or(cfg.tv_download_category);

        let binding = self
            .grab_candidate_for_item(
                &item.id,
                dec.target_node_ids.clone(),
                &dec.candidate,
                &eval,
                Some(effective_category),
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

    /// Cursor-based incremental metadata refresh query eliminating the legacy 25-show cap.
    pub async fn list_tv_items_for_metadata_refresh(
        &self,
        staleness_cutoff: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<CatalogItem>> {
        let cutoff_iso = staleness_cutoff.to_rfc3339();
        let eff_limit = limit.clamp(1, 500) as i64;
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, kind, title, year, external_id, monitored, quality_profile,
                                root_path, status, metadata_json, created_at, updated_at
                         FROM catalog_items
                         WHERE kind = 'tv'
                           AND monitored = 1
                           AND COALESCE(json_extract(metadata_json, '$.metadata_refreshed_at'), '') < ?1
                         ORDER BY
                           CASE WHEN COALESCE(json_extract(metadata_json, '$.series_status'), 'continuing') = 'continuing' THEN 0 ELSE 1 END ASC,
                           COALESCE(json_extract(metadata_json, '$.metadata_refreshed_at'), '') ASC,
                           updated_at ASC
                         LIMIT ?2",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![cutoff_iso, eff_limit], |row| {
                        let kind_s: String = row.get(1)?;
                        let root_s: String = row.get(7)?;
                        let meta_s: String = row.get(9)?;
                        let created_s: String = row.get(10)?;
                        let updated_s: String = row.get(11)?;
                        let year_i: Option<i64> = row.get(3)?;
                        Ok((
                            row.get::<_, String>(0)?,
                            kind_s,
                            row.get::<_, String>(2)?,
                            year_i,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, String>(6)?,
                            root_s,
                            row.get::<_, String>(8)?,
                            meta_s,
                            created_s,
                            updated_s,
                        ))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for row_res in rows {
                    let (
                        id,
                        kind_s,
                        title,
                        year_i,
                        external_id,
                        monitored_i,
                        quality_profile,
                        root_s,
                        status,
                        meta_s,
                        created_s,
                        updated_s,
                    ) = row_res.map_err(|e| MonarrError::Database(e.to_string()))?;
                    let kind = MediaKind::parse(&kind_s).unwrap_or(MediaKind::Tv);
                    let metadata_json: Value =
                        serde_json::from_str(&meta_s).unwrap_or_else(|_| json!({}));
                    let created_at = DateTime::parse_from_rfc3339(&created_s)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now());
                    let updated_at = DateTime::parse_from_rfc3339(&updated_s)
                        .map(|d| d.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now());
                    out.push(CatalogItem {
                        id,
                        kind,
                        title,
                        year: year_i.and_then(|y| u16::try_from(y).ok()),
                        external_id,
                        monitored: monitored_i != 0,
                        quality_profile,
                        root_path: PathBuf::from(root_s),
                        status,
                        metadata_json,
                        created_at,
                        updated_at,
                    });
                }
                Ok(out)
            })
            .await
    }

    /// Fetch TV series metadata from TVMaze (with `?specials=1`, falling back to TMDB / TVDB v4)
    /// and upsert missing/updated Season & Episode `CatalogNode`s, preserving existing file mappings
    /// and monitoring flags without a 25-show starvation cap.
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
            let batch_size = self.media_cfg().tv_metadata_batch_size.clamp(5, 100);
            let cutoff = Utc::now() - ChronoDuration::hours(12);
            self.list_tv_items_for_metadata_refresh(cutoff, batch_size)
                .await?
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
                Some(v) => Some(v),
                None => self
                    .tvmaze_get_json(&format!(
                        "https://api.tvmaze.com/singlesearch/shows?q={}",
                        crate::urlencoding_simple(&item.title)
                    ))
                    .await
                    .ok(),
            };
            if let Some(show_val) = show_val {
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
        }

        let Some(maze_id) = tvmaze_id else {
            let fallback_count = self.refresh_tv_episodes_fallback(item, &ext_ids).await?;
            self.stamp_tv_metadata_refreshed(item).await;
            return Ok(fallback_count);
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

        let eps_val_res = self
            .tvmaze_get_json(&format!(
                "https://api.tvmaze.com/shows/{maze_id}/episodes?specials=1"
            ))
            .await;
        let eps_arr = match eps_val_res {
            Ok(v) => match v.as_array() {
                Some(arr) if !arr.is_empty() => arr.clone(),
                _ => {
                    if let Ok(fallback_count) =
                        self.refresh_tv_episodes_fallback(item, &ext_ids).await
                    {
                        self.stamp_tv_metadata_refreshed(item).await;
                        return Ok(fallback_count);
                    }
                    Vec::new()
                }
            },
            Err(e) => {
                if let Ok(fallback_count) = self.refresh_tv_episodes_fallback(item, &ext_ids).await
                {
                    self.stamp_tv_metadata_refreshed(item).await;
                    return Ok(fallback_count);
                }
                return Err(e);
            }
        };

        let upserted = self
            .sync_tv_episodes_from_tvmaze_array(item, &eps_arr)
            .await?;
        self.stamp_tv_metadata_refreshed(item).await;
        Ok(upserted)
    }

    #[cfg(feature = "tv")]
    pub(crate) async fn sync_tv_episodes_from_tvmaze_array(
        &self,
        item: &CatalogItem,
        eps_arr: &[Value],
    ) -> Result<usize> {
        let existing_nodes = self.db.list_catalog_nodes(&item.id).await?;
        let mut by_key: HashMap<(CatalogNodeKind, i32, Option<i32>), CatalogNode> = HashMap::new();
        let mut existing_special_by_maze_id: HashMap<u64, i32> = HashMap::new();
        let mut max_existing_special_ep: i32 = 0;
        for n in &existing_nodes {
            by_key.insert(
                (n.node_kind, n.index_number.unwrap_or(0), n.secondary_index),
                n.clone(),
            );
            if n.node_kind == CatalogNodeKind::Episode && n.index_number == Some(0) {
                if let Some(ep_n) = n.secondary_index {
                    max_existing_special_ep = max_existing_special_ep.max(ep_n);
                    if let Some(mid) = n
                        .domain_meta
                        .get("tvmaze_episode_id")
                        .and_then(Value::as_u64)
                    {
                        existing_special_by_maze_id.insert(mid, ep_n);
                    }
                }
            }
        }

        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let default_monitored = item.monitored
            && !matches!(
                meta.monitor_new_items,
                monarr_arr::domains::sonarr::NewItemMonitorType::None
            );
        let now = Utc::now();

        // Normalize TVMaze episodes: map regular episodes + `S00` specials deterministically.
        // Specials (`season == 0` or `type` in `significant_special` / `insignificant_special`)
        // with `number == null` are sorted deterministically by `(airstamp, id)` and assigned
        // sequential `S00E##` numbers (preserving any existing `tvmaze_episode_id` assignment).
        let mut normalized: Vec<(i32, i32, &Value, Option<&str>)> =
            Vec::with_capacity(eps_arr.len());
        let mut unnumbered_specials: Vec<(&Value, Option<&str>)> = Vec::new();
        let mut used_special_nums: HashSet<i32> =
            existing_special_by_maze_id.values().copied().collect();

        for ep in eps_arr {
            let ep_type = ep.get("type").and_then(Value::as_str);
            let raw_s = ep.get("season").and_then(Value::as_i64).unwrap_or(0) as i32;
            let raw_e = ep.get("number").and_then(Value::as_i64).unwrap_or(0) as i32;
            let is_special = raw_s == 0
                || matches!(
                    ep_type,
                    Some("significant_special" | "insignificant_special")
                );
            if is_special {
                if raw_e > 0 && raw_s == 0 {
                    used_special_nums.insert(raw_e);
                    normalized.push((0, raw_e, ep, ep_type));
                } else {
                    unnumbered_specials.push((ep, ep_type));
                }
            } else if raw_s > 0 && raw_e > 0 {
                normalized.push((raw_s, raw_e, ep, ep_type));
            }
        }

        unnumbered_specials.sort_by_key(|(ep, _)| {
            let air = ep
                .get("airstamp")
                .and_then(Value::as_str)
                .or_else(|| ep.get("airdate").and_then(Value::as_str))
                .unwrap_or("9999-12-31")
                .to_string();
            let id = ep.get("id").and_then(Value::as_u64).unwrap_or(u64::MAX);
            (air, id)
        });
        let mut next_special_ep = max_existing_special_ep + 1;
        for (ep, ep_type) in unnumbered_specials {
            let maze_ep_id = ep.get("id").and_then(Value::as_u64);
            let assigned = maze_ep_id
                .and_then(|mid| existing_special_by_maze_id.get(&mid).copied())
                .unwrap_or_else(|| {
                    while used_special_nums.contains(&next_special_ep) {
                        next_special_ep += 1;
                    }
                    let num = next_special_ep;
                    used_special_nums.insert(num);
                    next_special_ep += 1;
                    num
                });
            normalized.push((0, assigned, ep, ep_type));
        }

        let mut batch: Vec<CatalogNode> = Vec::new();
        let mut seen_seasons: HashSet<i32> = HashSet::new();

        for (s_num, e_num, ep, ep_type) in normalized {
            if seen_seasons.insert(s_num)
                && !by_key.contains_key(&(CatalogNodeKind::Season, s_num, None))
                && !by_key.contains_key(&(CatalogNodeKind::Special, s_num, None))
            {
                let season_mon = if s_num == 0 {
                    meta.monitor_specials
                } else {
                    default_monitored
                };
                batch.push(CatalogNode {
                    id: format!("{}:s{s_num:02}", item.id),
                    catalog_item_id: item.id.clone(),
                    parent_node_id: None,
                    node_kind: if s_num == 0 {
                        CatalogNodeKind::Special
                    } else {
                        CatalogNodeKind::Season
                    },
                    index_number: Some(s_num),
                    secondary_index: None,
                    title: if s_num == 0 {
                        "Specials".to_string()
                    } else {
                        format!("Season {s_num:02}")
                    },
                    monitored: season_mon,
                    air_or_release_at: None,
                    status: if season_mon {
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
            let tvmaze_ep_id = ep.get("id").and_then(Value::as_u64);
            let airs_before_season = if s_num == 0 {
                ep.get("season").and_then(Value::as_i64).filter(|&v| v > 0)
            } else {
                None
            };
            let airs_before_episode = if s_num == 0 {
                ep.get("number").and_then(Value::as_i64).filter(|&v| v > 0)
            } else {
                None
            };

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
                if let Some(mid) = tvmaze_ep_id {
                    if existing
                        .domain_meta
                        .get("tvmaze_episode_id")
                        .and_then(Value::as_u64)
                        .is_none()
                    {
                        existing.domain_meta["tvmaze_episode_id"] = json!(mid);
                        changed = true;
                    }
                }
                if let Some(st) = ep_type {
                    if existing
                        .domain_meta
                        .get("special_type")
                        .and_then(Value::as_str)
                        .is_none()
                    {
                        existing.domain_meta["special_type"] = json!(st);
                        changed = true;
                    }
                }
                if let Some(abs) = airs_before_season {
                    if existing
                        .domain_meta
                        .get("airs_before_season")
                        .and_then(Value::as_i64)
                        .is_none()
                    {
                        existing.domain_meta["airs_before_season"] = json!(abs);
                        changed = true;
                    }
                }
                if let Some(abe) = airs_before_episode {
                    if existing
                        .domain_meta
                        .get("airs_before_episode")
                        .and_then(Value::as_i64)
                        .is_none()
                    {
                        existing.domain_meta["airs_before_episode"] = json!(abe);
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
                    .or_else(|| by_key.get(&(CatalogNodeKind::Special, s_num, None)))
                    .map(|s| s.monitored)
                    .unwrap_or(if s_num == 0 {
                        meta.monitor_specials
                    } else {
                        default_monitored
                    });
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
                        "special_type": ep_type,
                        "tvmaze_episode_id": tvmaze_ep_id,
                        "airs_before_season": airs_before_season,
                        "airs_before_episode": airs_before_episode,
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

    #[cfg(feature = "tv")]
    async fn stamp_tv_metadata_refreshed(&self, item: &CatalogItem) {
        if let Ok(Some(mut current)) = self.db.get_catalog_item(&item.id).await {
            let now = Utc::now();
            if let Ok(nodes) = self.db.list_catalog_nodes(&item.id).await {
                if !nodes.is_empty() {
                    current.status =
                        SonarrDomain::compute_tv_item_status(&nodes, current.monitored, now)
                            .to_string();
                }
            }
            if !current.metadata_json.is_object() {
                current.metadata_json = json!({});
            }
            if let Some(obj) = current.metadata_json.as_object_mut() {
                obj.insert("metadata_refreshed_at".to_string(), json!(now.to_rfc3339()));
            }
            current.updated_at = now;
            let _ = self.db.upsert_catalog_item(&current).await;
        }
    }

    #[cfg(feature = "tv")]
    async fn refresh_tv_episodes_fallback(
        &self,
        item: &CatalogItem,
        ext_ids: &[ExternalIdRef],
    ) -> Result<usize> {
        // 1. Try TMDB TV Seasons API (including Season 0 Specials) if TMDB key is configured.
        if let Some(tmdb_client) = self.tmdb_client() {
            let mut tmdb_id = ext_ids
                .iter()
                .find(|e| e.scheme == ExternalIdScheme::Tmdb)
                .and_then(|e| e.value.parse::<u64>().ok())
                .or_else(|| item.metadata_json.get("tmdb_id").and_then(Value::as_u64));
            if tmdb_id.is_none() {
                if let Some(tvdb_s) = ext_ids
                    .iter()
                    .find(|e| e.scheme == ExternalIdScheme::Tvdb)
                    .map(|e| e.value.as_str())
                {
                    if let Ok(found) = tmdb_client.find_by_external_id("tvdb_id", tvdb_s).await {
                        tmdb_id = found.tv_id;
                    }
                }
            }
            if let Some(tid) = tmdb_id {
                if let Ok(count) = self.refresh_tv_episodes_from_tmdb(item, tid).await {
                    if count > 0 {
                        return Ok(count);
                    }
                }
            }
        }

        // 2. Try TVDB v4 API if `media.tvdb_api_key` is configured.
        let tvdb_id = ext_ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::Tvdb)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or_else(|| item.metadata_json.get("tvdb_id").and_then(Value::as_u64));
        if let Some(tid) = tvdb_id {
            if let Ok(count) = self.refresh_tv_episodes_from_tvdb(item, tid).await {
                if count > 0 {
                    return Ok(count);
                }
            }
        }

        Err(MonarrError::NotFound(format!(
            "unable to resolve TVMaze, TMDB, or TVDB episodes for '{}'",
            item.title
        )))
    }

    #[cfg(feature = "tv")]
    async fn refresh_tv_episodes_from_tmdb(
        &self,
        item: &CatalogItem,
        tmdb_id: u64,
    ) -> Result<usize> {
        let Some(tmdb_client) = self.tmdb_client() else {
            return Err(MonarrError::Config("TMDB API key not configured".into()));
        };
        let detail = tmdb_client.tv_detail(tmdb_id).await?;
        let base_url = self
            .media_cfg()
            .tmdb_base_url
            .unwrap_or_else(|| "https://api.themoviedb.org/3".to_string());
        let api_key = self
            .media_cfg()
            .tmdb_api_key
            .map(|s| s.expose_secret().to_string())
            .unwrap_or_default();
        if api_key.trim().is_empty() {
            return Err(MonarrError::Config("TMDB API key not configured".into()));
        }

        let mut synthetic_eps = Vec::new();
        let mut season_nums: Vec<i32> = detail.seasons.iter().map(|s| s.season_number).collect();
        if !season_nums.contains(&0) {
            season_nums.insert(0, 0);
        }
        for s_num in season_nums {
            self.tmdb_limiter.acquire().await;
            let url = format!(
                "{}/tv/{tmdb_id}/season/{s_num}?api_key={api_key}",
                base_url.trim_end_matches('/')
            );
            let tmdb_http = self.tmdb_http_client_for(Some(base_url.as_str()));
            let Ok(resp) = tmdb_http
                .get(&url)
                .timeout(Duration::from_secs(6))
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(val) = monarr_kernel::read_bounded_json::<Value>(resp, 8 * 1024 * 1024).await
            else {
                continue;
            };
            if let Some(eps) = val.get("episodes").and_then(Value::as_array) {
                for ep in eps {
                    let e_num = ep
                        .get("episode_number")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if e_num <= 0 {
                        continue;
                    }
                    synthetic_eps.push(json!({
                        "id": ep.get("id").cloned().unwrap_or(Value::Null),
                        "season": s_num,
                        "number": e_num,
                        "name": ep.get("name").and_then(Value::as_str).unwrap_or("Episode"),
                        "airdate": ep.get("air_date").cloned().unwrap_or(Value::Null),
                        "runtime": ep.get("runtime").cloned().unwrap_or(json!(0)),
                        "summary": ep.get("overview").cloned().unwrap_or(Value::Null),
                        "type": if s_num == 0 { "significant_special" } else { "regular" },
                    }));
                }
            }
        }
        self.sync_tv_episodes_from_tvmaze_array(item, &synthetic_eps)
            .await
    }

    #[cfg(feature = "tv")]
    async fn refresh_tv_episodes_from_tvdb(
        &self,
        item: &CatalogItem,
        tvdb_id: u64,
    ) -> Result<usize> {
        let Some(api_key) = self
            .media_cfg()
            .tvdb_api_key
            .map(|s| s.expose_secret().trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            return Err(MonarrError::Config("TVDB API key not configured".into()));
        };

        let token = self.tvdb_v4_token(&api_key).await?;
        let mut synthetic_eps = Vec::new();
        let mut page = 0u32;
        loop {
            let url = format!(
                "https://api4.thetvdb.com/v4/series/{tvdb_id}/episodes/default?page={page}"
            );
            let resp = self
                .http
                .get(&url)
                .bearer_auth(&token)
                .timeout(Duration::from_secs(6))
                .send()
                .await
                .map_err(|e| MonarrError::Network(format!("TVDB request failed: {e}")))?;
            if !resp.status().is_success() {
                break;
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| MonarrError::Parse(format!("TVDB JSON parse failed: {e}")))?;
            let eps = body
                .pointer("/data/episodes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if eps.is_empty() {
                break;
            }
            for ep in &eps {
                let s_num = ep.get("seasonNumber").and_then(Value::as_i64).unwrap_or(0);
                let e_num = ep.get("number").and_then(Value::as_i64).unwrap_or(0);
                if e_num <= 0 {
                    continue;
                }
                synthetic_eps.push(json!({
                    "id": ep.get("id").cloned().unwrap_or(Value::Null),
                    "season": s_num,
                    "number": e_num,
                    "name": ep.get("name").and_then(Value::as_str).unwrap_or("Episode"),
                    "airdate": ep.get("aired").cloned().unwrap_or(Value::Null),
                    "runtime": ep.get("runtime").cloned().unwrap_or(json!(0)),
                    "summary": ep.get("overview").cloned().unwrap_or(Value::Null),
                    "type": if s_num == 0 { "significant_special" } else { "regular" },
                }));
            }
            let has_next = body
                .pointer("/links/next")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if !has_next || page >= 20 {
                break;
            }
            page += 1;
        }
        self.sync_tv_episodes_from_tvmaze_array(item, &synthetic_eps)
            .await
    }

    #[cfg(feature = "tv")]
    async fn tvdb_v4_token(&self, api_key: &str) -> Result<String> {
        /// Cached `(jwt, expires_at)` for the TVDB v4 API.
        type TvdbJwtCache = Mutex<Option<(String, DateTime<Utc>)>>;
        static TVDB_JWT_CACHE: OnceLock<TvdbJwtCache> = OnceLock::new();
        let cache = TVDB_JWT_CACHE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = cache.lock() {
            if let Some((tok, exp)) = guard.as_ref() {
                if *exp > Utc::now() + ChronoDuration::minutes(5) {
                    return Ok(tok.clone());
                }
            }
        }
        let resp = self
            .http
            .post("https://api4.thetvdb.com/v4/login")
            .json(&json!({ "apikey": api_key }))
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("TVDB login failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TVDB login HTTP {}",
                resp.status()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("TVDB login JSON error: {e}")))?;
        let token = body
            .pointer("/data/token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("TVDB login missing token".into()))?
            .to_string();
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((token.clone(), Utc::now() + ChronoDuration::hours(24)));
        }
        Ok(token)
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
            .map_err(|e| {
                MonarrError::Network(format!(
                    "TVMaze request failed: {}",
                    monarr_kernel::redact_error(&e)
                ))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TVMaze GET HTTP {}",
                resp.status()
            )));
        }
        monarr_kernel::read_bounded_json(resp, 8 * 1024 * 1024).await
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
    fn compute_aggregates_from_nodes(
        nodes: &[CatalogNode],
        now: DateTime<Utc>,
    ) -> Vec<TvSeasonAggregate> {
        let mut by_season: BTreeMap<i32, TvSeasonAggregate> = BTreeMap::new();
        for n in nodes {
            match n.node_kind {
                CatalogNodeKind::Season | CatalogNodeKind::Special => {
                    let s_num = n.index_number.unwrap_or(1);
                    let agg = by_season.entry(s_num).or_insert(TvSeasonAggregate {
                        season_number: s_num,
                        has_season_node: true,
                        season_monitored: n.monitored,
                        episode_count: 0,
                        available_count: 0,
                        monitored_count: 0,
                        next_airing: None,
                    });
                    agg.has_season_node = true;
                    agg.season_monitored = n.monitored;
                }
                CatalogNodeKind::Episode => {
                    let s_num = n.index_number.unwrap_or(0);
                    let agg = by_season.entry(s_num).or_insert(TvSeasonAggregate {
                        season_number: s_num,
                        has_season_node: false,
                        season_monitored: true,
                        episode_count: 0,
                        available_count: 0,
                        monitored_count: 0,
                        next_airing: None,
                    });
                    agg.episode_count += 1;
                    if n.status == NodeStatus::Available {
                        agg.available_count += 1;
                    }
                    if n.monitored {
                        agg.monitored_count += 1;
                    }
                    if let Some(dt) = n.air_or_release_at.filter(|d| *d > now) {
                        if agg.next_airing.is_none_or(|cur| dt < cur) {
                            agg.next_airing = Some(dt);
                        }
                    }
                }
                _ => {}
            }
        }
        by_season.into_values().collect()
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
        let aggs = Self::compute_aggregates_from_nodes(nodes, Utc::now());
        let tag_id_map: HashMap<&str, u64> = tags_rows
            .iter()
            .map(|t| {
                let cid =
                    t.id.strip_prefix("sonarr:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or_else(|| deterministic_compat_id(&t.id, 100));
                (t.label.as_str(), cid)
            })
            .collect();
        self.catalog_item_to_sonarr_json_with_aggregates(
            item,
            profiles,
            &aggs,
            files,
            &tag_id_map,
            item_tag_labels,
        )
    }

    #[cfg(feature = "tv")]
    fn catalog_item_to_sonarr_json_with_aggregates(
        &self,
        item: &CatalogItem,
        profiles: &[monarr_db::QualityProfileRow],
        aggs: &[TvSeasonAggregate],
        files: &[MediaFileEntry],
        tag_id_map: &HashMap<&str, u64>,
        item_tag_labels: &[String],
    ) -> Value {
        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let total_size_bytes: u64 = files.iter().map(|f| f.size_bytes).sum();
        let episode_file_count = files.len();
        let tag_ids: Vec<u64> = item_tag_labels
            .iter()
            .filter_map(|lbl| tag_id_map.get(lbl.as_str()).copied())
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

        let ep_seasons: Vec<&TvSeasonAggregate> =
            aggs.iter().filter(|a| a.episode_count > 0).collect();
        let mut total_eps = 0usize;
        let mut total_avail = 0usize;
        let mut season_count = 0usize;
        for a in &ep_seasons {
            total_eps += a.episode_count;
            total_avail += a.available_count;
            if a.season_number > 0 {
                season_count += 1;
            }
        }
        let percent_of_episodes = if total_eps == 0 {
            0.0
        } else {
            (total_avail as f64 / total_eps as f64) * 100.0
        };

        let seasons: Vec<Value> = if ep_seasons.is_empty() {
            aggs.iter()
                .filter(|a| a.has_season_node)
                .map(|a| {
                    json!({
                        "seasonNumber": a.season_number,
                        "monitored": a.season_monitored,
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
            ep_seasons
                .iter()
                .map(|a| {
                    let pct = if a.episode_count == 0 {
                        0.0
                    } else {
                        (a.available_count as f64 / a.episode_count as f64) * 100.0
                    };
                    json!({
                        "seasonNumber": a.season_number,
                        "monitored": a.season_monitored,
                        "statistics": {
                            "nextAiring": a.next_airing.map(|dt| dt.to_rfc3339()),
                            "episodeFileCount": a.available_count,
                            "episodeCount": a.episode_count,
                            "totalEpisodeCount": a.episode_count,
                            "sizeOnDisk": 0,
                            "percentOfEpisodes": pct,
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
        let mut images = Vec::new();
        if let Some(ref poster) = meta.poster_url {
            if !poster.trim().is_empty() {
                images.push(json!({
                    "coverType": "poster",
                    "url": poster,
                    "remoteUrl": poster,
                }));
            }
        }
        if let Some(ref fanart) = meta.fanart_url {
            if !fanart.trim().is_empty() {
                images.push(json!({
                    "coverType": "fanart",
                    "url": fanart,
                    "remoteUrl": fanart,
                }));
            }
        }

        json!({
            "id": sid,
            "title": item.title,
            "sortTitle": clean,
            "status": status_str,
            "ended": meta.series_status == SeriesStatus::Ended,
            "overview": meta.overview,
            "network": meta.network,
            "images": images,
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
            "genres": meta.genres,
            "tags": tag_ids,
            "added": item.created_at.to_rfc3339(),
            "statistics": {
                "seasonCount": season_count,
                "episodeFileCount": episode_file_count,
                "episodeCount": total_eps,
                "totalEpisodeCount": total_eps,
                "sizeOnDisk": total_size_bytes,
                "percentOfEpisodes": percent_of_episodes,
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
        let season_aggs = self
            .db
            .list_tv_series_season_aggregates(Utc::now())
            .await
            .unwrap_or_default();
        let all_files = self
            .db
            .list_media_files_for_kind(MediaKind::Tv)
            .await
            .unwrap_or_default();
        let tags_rows = self.db.list_tags().await.unwrap_or_default();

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
        let tag_id_map: HashMap<&str, u64> = tags_rows
            .iter()
            .map(|t| {
                let cid =
                    t.id.strip_prefix("sonarr:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or_else(|| deterministic_compat_id(&t.id, 100));
                (t.label.as_str(), cid)
            })
            .collect();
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
            let item_aggs = season_aggs.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let item_files = files_by_item.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let item_tags = item_tags_map.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let mut dto = self.catalog_item_to_sonarr_json_with_aggregates(
                it,
                &profiles,
                item_aggs,
                item_files,
                &tag_id_map,
                item_tags,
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
        let next_root_folder = body
            .get("rootFolderPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let next_path = body
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(rf) = next_root_folder {
            let check_item_path = next_path
                .map(PathBuf::from)
                .unwrap_or_else(|| Path::new(rf).join(sanitize_folder_name(&item.title)));
            self.validate_compat_media_paths(MediaKind::Tv, Path::new(rf), &check_item_path)
                .await?;
            if !item.metadata_json.is_object() {
                item.metadata_json = json!({});
            }
            if let Some(obj) = item.metadata_json.as_object_mut() {
                obj.insert("root_folder_path".to_string(), json!(rf));
            }
            if next_path.is_none() {
                item.root_path = check_item_path;
            }
        }
        if let Some(p) = next_path {
            let root_for_check = next_root_folder
                .map(PathBuf::from)
                .or_else(|| {
                    item.metadata_json
                        .get("root_folder_path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                })
                .or_else(|| Path::new(p).parent().map(Path::to_path_buf))
                .unwrap_or_else(|| self.default_root_for(MediaKind::Tv));
            self.validate_compat_media_paths(MediaKind::Tv, &root_for_check, Path::new(p))
                .await?;
            item.root_path = PathBuf::from(p);
        }

        if !item.metadata_json.is_object() {
            item.metadata_json = json!({});
        }
        if let Some(obj) = item.metadata_json.as_object_mut() {
            if let Some(st) = body.get("seriesType").and_then(Value::as_str) {
                let parsed_st = match SeriesType::parse(st) {
                    SeriesType::Daily => "daily",
                    SeriesType::Anime => "anime",
                    SeriesType::Standard => "standard",
                };
                obj.insert("series_type".to_string(), json!(parsed_st));
            }
            if let Some(sf) = body.get("seasonFolder").and_then(Value::as_bool) {
                obj.insert("season_folder".to_string(), json!(sf));
            }
            if let Some(usn) = body.get("useSceneNumbering").and_then(Value::as_bool) {
                obj.insert("use_scene_numbering".to_string(), json!(usn));
            }
            if let Some(mni) = body.get("monitorNewItems").and_then(Value::as_str) {
                let norm = if mni.trim().eq_ignore_ascii_case("none") {
                    "none"
                } else {
                    "all"
                };
                obj.insert("monitor_new_items".to_string(), json!(norm));
            }
            if let Some(ms) = body.get("monitorSpecials").and_then(Value::as_bool) {
                obj.insert("monitor_specials".to_string(), json!(ms));
            }
        }

        item.updated_at = Utc::now();
        self.db.upsert_catalog_item(&item).await?;

        if let Some(tags_arr) = body.get("tags").and_then(Value::as_array) {
            let all_tags = self.db.list_tags().await.unwrap_or_default();
            let mut labels = Vec::new();
            for t in tags_arr {
                if let Some(tid) = t.as_u64() {
                    if let Some(row) = all_tags.iter().find(|r| {
                        r.id.strip_prefix("sonarr:")
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or_else(|| deterministic_compat_id(&r.id, 100))
                            == tid
                    }) {
                        labels.push(row.label.clone());
                    }
                } else if let Some(lbl) = t.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    labels.push(lbl.to_string());
                }
            }
            self.db.set_item_tags(&item.id, &labels).await?;
        }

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
        let item = self.resolve_sonarr_series_item(id).await?;
        let rep = self
            .delete_catalog_item_with_files(
                &item.id,
                CatalogDeleteOptions {
                    delete_files,
                    delete_empty_folder: false,
                    remove_transfers: false,
                    add_import_exclusion,
                    force_delete_protected: false,
                },
            )
            .await?;
        Ok(json!({
            "deleted": rep.deleted,
            "id": id,
            "catalog_item_id": rep.catalog_item_id,
            "files_deleted": rep.files_deleted,
            "files_preserved_for_safety": rep.files_skipped_protected,
            "exclusion_added": rep.exclusion_added,
        }))
    }

    #[cfg(feature = "tv")]
    async fn resolve_sonarr_target_series(
        &self,
        series_id: Option<u64>,
    ) -> Result<(Vec<CatalogItem>, HashMap<String, u64>)> {
        let target_items: Vec<CatalogItem> = if let Some(sid) = series_id {
            vec![self.resolve_sonarr_series_item(sid).await?]
        } else {
            self.db.list_catalog_items(Some(MediaKind::Tv)).await?
        };
        if target_items.is_empty() {
            return Ok((target_items, HashMap::new()));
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
        Ok((target_items, compat_ids))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episodes(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<Vec<Value>> {
        let (target_items, compat_ids) = self.resolve_sonarr_target_series(series_id).await?;
        if target_items.is_empty() {
            return Ok(Vec::new());
        }

        let all_files = if let Some(single) = series_id.and_then(|_| target_items.first()) {
            self.db
                .list_media_files(Some(single.id.clone()))
                .await
                .unwrap_or_default()
        } else {
            self.db
                .list_media_files_for_kind(MediaKind::Tv)
                .await
                .unwrap_or_default()
        };
        let files_by_id: HashMap<String, MediaFileEntry> =
            all_files.into_iter().map(|f| (f.id.clone(), f)).collect();

        let (mut nodes_by_item, mut details_by_item, mut links_by_item, batch_mediainfo_map) =
            if series_id.is_some() {
                (
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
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
                let (d_map, l_map, mi_map) = if include_episode_file {
                    (
                        self.db
                            .list_media_file_details_for_kind(MediaKind::Tv)
                            .await
                            .unwrap_or_default(),
                        HashMap::new(),
                        self.load_all_tv_mediainfo_map().await.unwrap_or_default(),
                    )
                } else {
                    (
                        HashMap::new(),
                        self.db
                            .list_media_file_node_links_for_kind(MediaKind::Tv)
                            .await
                            .unwrap_or_default(),
                        HashMap::new(),
                    )
                };
                (n_map, d_map, l_map, mi_map)
            };

        let mut out = Vec::new();
        for it in target_items {
            let sid = compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| sonarr_compat_series_id(&it));
            let (nodes, details, links) = if series_id.is_some() {
                (
                    self.db.list_catalog_nodes(&it.id).await.unwrap_or_default(),
                    self.db
                        .list_media_file_details_for_item(&it.id)
                        .await
                        .unwrap_or_default(),
                    Vec::new(),
                )
            } else {
                (
                    nodes_by_item.remove(&it.id).unwrap_or_default(),
                    details_by_item.remove(&it.id).unwrap_or_default(),
                    links_by_item.remove(&it.id).unwrap_or_default(),
                )
            };
            let item_mediainfo = if include_episode_file && series_id.is_some() {
                Some(
                    self.load_mediainfo_map_for_item(&it.id)
                        .await
                        .unwrap_or_default(),
                )
            } else {
                None
            };
            let mediainfo_ref = item_mediainfo.as_ref().unwrap_or(&batch_mediainfo_map);
            let details_by_file_id = index_details_by_file_id(&details);
            let mut file_id_by_node_id: HashMap<&str, &str> =
                HashMap::with_capacity(details.len() + links.len());
            for d in &details {
                for nid in &d.node_ids {
                    file_id_by_node_id
                        .entry(nid.as_str())
                        .or_insert(d.media_file_id.as_str());
                }
            }
            for (fid, node_ids) in &links {
                for nid in node_ids {
                    file_id_by_node_id
                        .entry(nid.as_str())
                        .or_insert(fid.as_str());
                }
            }

            for n in &nodes {
                let Some((eid, dto)) = resolve_matching_episode_dto(
                    &it,
                    sid,
                    n,
                    episode_ids.as_deref(),
                    episode_file_id,
                    include_episode_file,
                    &files_by_id,
                    &details_by_file_id,
                    &file_id_by_node_id,
                    mediainfo_ref,
                ) else {
                    continue;
                };
                let _ = eid;
                out.push(serde_json::to_value(dto).unwrap_or(Value::Null));
            }
        }
        Ok(out)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episodes_stream(
        &self,
        series_id: Option<u64>,
        episode_ids: Option<Vec<u64>>,
        episode_file_id: Option<u64>,
        include_episode_file: bool,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        let (target_items, compat_ids) = self.resolve_sonarr_target_series(series_id).await?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>>>(4);
        let db = self.db.clone();
        tokio::spawn(async move {
            let mut buf = Vec::with_capacity(SONARR_STREAM_CHUNK_BYTES);
            buf.push(b'[');
            let mut first = true;
            let wanted_ep_set: Option<HashSet<u64>> =
                episode_ids.map(|ids| ids.into_iter().collect());
            let mut seen_wanted_eps: HashSet<u64> = HashSet::new();

            if !target_items.is_empty() && !wanted_ep_set.as_ref().is_some_and(HashSet::is_empty) {
                for it in target_items {
                    let sid = compat_ids
                        .get(&it.id)
                        .copied()
                        .unwrap_or_else(|| sonarr_compat_series_id(&it));
                    let nodes = db.list_catalog_nodes(&it.id).await.unwrap_or_default();
                    let has_matching_node = nodes.iter().any(|n| {
                        n.node_kind == CatalogNodeKind::Episode
                            && wanted_ep_set
                                .as_ref()
                                .is_none_or(|set| set.contains(&sonarr_compat_episode_id(n)))
                    });
                    if !has_matching_node {
                        continue;
                    }
                    let files = db
                        .list_media_files(Some(it.id.clone()))
                        .await
                        .unwrap_or_default();
                    let files_by_id: HashMap<String, MediaFileEntry> =
                        files.into_iter().map(|f| (f.id.clone(), f)).collect();
                    let details = db
                        .list_media_file_details_for_item(&it.id)
                        .await
                        .unwrap_or_default();
                    let need_mediainfo = include_episode_file
                        && !files_by_id.is_empty()
                        && episode_file_id.is_none_or(|wanted_ef| {
                            wanted_ef > 0
                                && files_by_id
                                    .values()
                                    .any(|f| sonarr_compat_episode_file_id(f) == wanted_ef)
                        });
                    let mediainfo_map = if need_mediainfo {
                        load_mediainfo_map_for_item_db(&db, &it.id)
                            .await
                            .unwrap_or_default()
                    } else {
                        HashMap::new()
                    };
                    let details_by_file_id = index_details_by_file_id(&details);
                    let file_id_by_node_id = index_node_to_file_ids(&details);
                    let mut matched_ef_in_series = false;

                    for n in &nodes {
                        if let Some(ref set) = wanted_ep_set {
                            if n.node_kind != CatalogNodeKind::Episode
                                || !set.contains(&sonarr_compat_episode_id(n))
                            {
                                continue;
                            }
                        }
                        let Some((eid, dto)) = resolve_matching_episode_dto(
                            &it,
                            sid,
                            n,
                            None,
                            episode_file_id,
                            include_episode_file,
                            &files_by_id,
                            &details_by_file_id,
                            &file_id_by_node_id,
                            &mediainfo_map,
                        ) else {
                            continue;
                        };
                        if episode_file_id.is_some() {
                            matched_ef_in_series = true;
                        }
                        if push_stream_json_item(&tx, &mut buf, &mut first, &dto)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if wanted_ep_set.is_some() {
                            seen_wanted_eps.insert(eid);
                        }
                    }

                    if episode_file_id.is_some_and(|id| id > 0) && matched_ef_in_series {
                        break;
                    }
                    if wanted_ep_set
                        .as_ref()
                        .is_some_and(|set| seen_wanted_eps.len() == set.len())
                    {
                        break;
                    }
                }
            }

            buf.push(b']');
            let _ = tx.send(Ok(buf)).await;
        });
        Ok(rx)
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
        let (target_items, compat_ids) = self.resolve_sonarr_target_series(series_id).await?;
        if target_items.is_empty() {
            return Ok(Vec::new());
        }

        let (mut files_by_item, mut details_by_item, mut node_meta_by_item, batch_mediainfo_map) =
            if series_id.is_some() {
                (
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                )
            } else {
                let mut f_map: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
                for f in self
                    .db
                    .list_media_files_for_kind(MediaKind::Tv)
                    .await
                    .unwrap_or_default()
                {
                    f_map.entry(f.catalog_item_id.clone()).or_default().push(f);
                }
                let d_map = self
                    .db
                    .list_media_file_details_for_kind(MediaKind::Tv)
                    .await
                    .unwrap_or_default();
                let n_map = self
                    .db
                    .list_tv_episode_file_node_meta()
                    .await
                    .unwrap_or_default();
                let mi_map = self.load_all_tv_mediainfo_map().await.unwrap_or_default();
                (f_map, d_map, n_map, mi_map)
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
            let (details, node_metas) = if series_id.is_some() {
                let dets = self
                    .db
                    .list_media_file_details_for_item(&it.id)
                    .await
                    .unwrap_or_default();
                let metas: Vec<TvEpisodeFileNodeMeta> = self
                    .db
                    .list_catalog_nodes(&it.id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|n| TvEpisodeFileNodeMeta {
                        node_id: n.id,
                        season_number: n.index_number,
                        cutoff_met: n.cutoff_met,
                        episode_file_id: n
                            .domain_meta
                            .get("episode_file_id")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                    })
                    .collect();
                (dets, metas)
            } else {
                (
                    details_by_item.remove(&it.id).unwrap_or_default(),
                    node_meta_by_item.remove(&it.id).unwrap_or_default(),
                )
            };
            let single_mediainfo_map = if series_id.is_some() {
                self.load_mediainfo_map_for_item(&it.id)
                    .await
                    .unwrap_or_default()
            } else {
                HashMap::new()
            };
            let mediainfo_ref = if series_id.is_some() {
                &single_mediainfo_map
            } else {
                &batch_mediainfo_map
            };

            let details_by_file_id = index_details_by_file_id(&details);
            let mut node_by_id: HashMap<&str, &TvEpisodeFileNodeMeta> =
                HashMap::with_capacity(node_metas.len());
            let mut node_by_file_id: HashMap<&str, &TvEpisodeFileNodeMeta> =
                HashMap::with_capacity(node_metas.len());
            for nm in &node_metas {
                node_by_id.insert(nm.node_id.as_str(), nm);
                if let Some(ref fid) = nm.episode_file_id {
                    node_by_file_id.entry(fid.as_str()).or_insert(nm);
                }
            }

            for mf in &files {
                let fid = sonarr_compat_episode_file_id(mf);
                if let Some(ref wanted) = file_ids {
                    if !wanted.contains(&fid) {
                        continue;
                    }
                }
                let det = details_by_file_id.get(mf.id.as_str()).copied();
                let matched_node = det
                    .and_then(|d| d.node_ids.first())
                    .and_then(|nid| node_by_id.get(nid.as_str()).copied())
                    .or_else(|| node_by_file_id.get(mf.id.as_str()).copied());
                let season_num = matched_node.and_then(|n| n.season_number);
                let cutoff_met = matched_node.map(|n| n.cutoff_met).unwrap_or(true);
                let mi = mediainfo_ref.get(&mf.id);
                let dto =
                    build_sonarr_episode_file_dto(&it, sid, mf, det, season_num, cutoff_met, mi);
                out.push(serde_json::to_value(dto).unwrap_or(Value::Null));
            }
        }
        Ok(out)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episode_files_stream(
        &self,
        series_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>>>> {
        let (target_items, compat_ids) = self.resolve_sonarr_target_series(series_id).await?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>>>(4);
        let db = self.db.clone();
        tokio::spawn(async move {
            let mut buf = Vec::with_capacity(SONARR_STREAM_CHUNK_BYTES);
            buf.push(b'[');
            let mut first = true;
            let wanted_file_set: Option<HashSet<u64>> =
                file_ids.map(|ids| ids.into_iter().collect());
            let mut seen_wanted_files: HashSet<u64> = HashSet::new();

            if !target_items.is_empty() && !wanted_file_set.as_ref().is_some_and(HashSet::is_empty)
            {
                for it in target_items {
                    let sid = compat_ids
                        .get(&it.id)
                        .copied()
                        .unwrap_or_else(|| sonarr_compat_series_id(&it));
                    let files = db
                        .list_media_files(Some(it.id.clone()))
                        .await
                        .unwrap_or_default();
                    if files.is_empty() {
                        continue;
                    }
                    if let Some(ref set) = wanted_file_set {
                        if !files
                            .iter()
                            .any(|mf| set.contains(&sonarr_compat_episode_file_id(mf)))
                        {
                            continue;
                        }
                    }
                    let details = db
                        .list_media_file_details_for_item(&it.id)
                        .await
                        .unwrap_or_default();
                    let nodes = db.list_catalog_nodes(&it.id).await.unwrap_or_default();
                    let mediainfo_map = load_mediainfo_map_for_item_db(&db, &it.id)
                        .await
                        .unwrap_or_default();
                    let details_by_file_id = index_details_by_file_id(&details);
                    let (nodes_by_id, nodes_by_episode_file_id) =
                        index_nodes_for_episode_files(&nodes);

                    for mf in &files {
                        let fid = sonarr_compat_episode_file_id(mf);
                        if let Some(ref set) = wanted_file_set {
                            if !set.contains(&fid) {
                                continue;
                            }
                        }
                        let dto = build_episode_file_dto_for_entry(
                            &it,
                            sid,
                            mf,
                            &details_by_file_id,
                            &nodes_by_id,
                            &nodes_by_episode_file_id,
                            &mediainfo_map,
                        );
                        if push_stream_json_item(&tx, &mut buf, &mut first, &dto)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if wanted_file_set.is_some() {
                            seen_wanted_files.insert(fid);
                        }
                    }

                    if wanted_file_set
                        .as_ref()
                        .is_some_and(|set| seen_wanted_files.len() == set.len())
                    {
                        break;
                    }
                }
            }

            buf.push(b']');
            let _ = tx.send(Ok(buf)).await;
        });
        Ok(rx)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_episode_file_delete(&self, file_id: u64) -> Result<Value> {
        let resolved_id = self.db.resolve_compat_id("sonarr", "file", file_id).await?;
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

        let rep = self
            .delete_media_file_and_reset_status(
                &mf.catalog_item_id,
                &mf.id,
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: false,
                },
            )
            .await?;
        Ok(json!({
            "deleted": rep.deleted_from_disk,
            "superseded": rep.superseded,
            "id": file_id,
        }))
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_root_folders(&self) -> Result<Value> {
        let default_root = self.media_cfg().tv_root;
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let mut roots: BTreeMap<String, usize> = BTreeMap::new();
        roots
            .entry(default_root.to_string_lossy().to_string())
            .or_insert(0);
        for it in items {
            let r = it
                .metadata_json
                .get("root_folder_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    it.root_path
                        .parent()
                        .map(|p| p.to_string_lossy().to_string())
                });
            if let Some(root_s) = r {
                *roots.entry(root_s).or_insert(0) += 1;
            }
        }
        let root_paths: Vec<String> = roots.into_keys().collect();
        let disk_spaces = tokio::task::spawn_blocking(move || {
            root_paths
                .into_iter()
                .map(|p| {
                    let ds = StorageEngine::disk_space(Path::new(&p));
                    (p, ds)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("root_folders disk_space failed: {e}")))?;
        let arr: Vec<Value> = disk_spaces
            .into_iter()
            .enumerate()
            .map(|(idx, (p, ds))| {
                json!({
                    "id": idx + 1,
                    "path": p,
                    "label": ds.label,
                    "accessible": ds.accessible,
                    "freeSpace": ds.free_space_bytes,
                    "totalSpace": ds.total_space_bytes,
                    "unmappedFolders": [],
                })
            })
            .collect();
        Ok(Value::Array(arr))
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
                    ..Default::default()
                },
            )
            .await?;
        if let Some(best) = rep.results.into_iter().find(|r| r.approved) {
            let (_, mut eval) = evaluate_candidate_canonical(
                &self.db,
                &rep.item,
                &best.candidate.title,
                best.candidate.size_bytes,
            )
            .await?;
            eval.custom_format_score = best.custom_format_score;
            eval.total_score = eval
                .base_quality_score
                .saturating_add(best.custom_format_score);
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
        let (existing_by_node, queue_by_node) =
            Self::build_tv_item_snapshots(&item.id, &files, &file_details, &all_bindings);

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
            &bl_hashes,
            &bl_titles,
            &existing_by_node,
            &queue_by_node,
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
        let eval = score_explanation_from_sonarr_decision(&cand.title, &dec.decision, &profile);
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
        if transfers.is_empty() {
            return Ok(json!({
                "page": 1,
                "pageSize": 20,
                "sortKey": "timeleft",
                "sortDirection": "ascending",
                "totalRecords": 0,
                "records": [],
            }));
        }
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
    pub async fn sonarr_compat_history_paged(
        &self,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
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
        let eff_page = page.max(1);
        let eff_size = page_size.max(1);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let (total, rows) = self
            .db
            .list_sonarr_compat_wanted_page(cutoff, now, eff_size, offset)
            .await?;

        let missing_item_ids: Vec<String> = rows
            .iter()
            .filter(|r| r.series_compat_id.is_none())
            .map(|r| r.catalog_item_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let fallback_items: HashMap<String, CatalogItem> = if missing_item_ids.is_empty() {
            HashMap::new()
        } else {
            self.db
                .get_catalog_items_by_ids(&missing_item_ids)
                .await?
                .into_iter()
                .map(|it| (it.id.clone(), it))
                .collect()
        };

        let mut records = Vec::with_capacity(rows.len());
        for r in rows {
            let series_cid = r.series_compat_id.unwrap_or_else(|| {
                fallback_items
                    .get(&r.catalog_item_id)
                    .map(sonarr_compat_series_id)
                    .unwrap_or_else(|| deterministic_compat_id(&r.catalog_item_id, 100_000_000))
            });
            let ep_id = r
                .sonarr_episode_id
                .unwrap_or_else(|| deterministic_compat_id(&r.node_id, 100_000_000));
            let mut rec = json!({
                "id": ep_id,
                "seriesId": series_cid,
                "seasonNumber": r.season.unwrap_or(0),
                "episodeNumber": r.episode.unwrap_or(0),
                "title": r.title,
                "airDate": r.air_or_release_at.map(|d| d.format("%Y-%m-%d").to_string()),
                "airDateUtc": r.air_or_release_at.map(|d| d.to_rfc3339()),
                "hasFile": r.has_file,
                "monitored": r.monitored,
            });
            if cutoff {
                if let Some(ref q_label) = r.current_quality {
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
            }
            records.push(rec);
        }

        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "sortKey": "airDateUtc",
            "sortDirection": "descending",
            "totalRecords": total,
            "records": records,
        }))
    }
}

#[cfg(feature = "tv")]
const SONARR_STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[cfg(feature = "tv")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SonarrMediaInfoDto<'a> {
    audio_bitrate: u64,
    audio_channels: f64,
    audio_codec: Option<&'a str>,
    audio_languages: String,
    audio_stream_count: usize,
    video_bit_depth: u8,
    video_bitrate: u64,
    video_codec: Option<&'a str>,
    video_dynamic_range: Option<&'a str>,
    video_dynamic_range_type: Option<&'a str>,
    video_fps: f64,
    resolution: Option<String>,
    run_time: Option<String>,
    scan_type: &'static str,
    subtitles: String,
}

#[cfg(feature = "tv")]
#[derive(Serialize)]
struct SonarrQualityInfoDto {
    id: u32,
    name: &'static str,
}

#[cfg(feature = "tv")]
#[derive(Serialize)]
struct SonarrQualityDto {
    quality: SonarrQualityInfoDto,
    revision: monarr_scoring::Revision,
}

#[cfg(feature = "tv")]
#[derive(Serialize)]
struct SonarrDefaultLanguageDto {
    id: u32,
    name: &'static str,
}

#[cfg(feature = "tv")]
static DEFAULT_SONARR_LANGUAGES: [SonarrDefaultLanguageDto; 1] = [SonarrDefaultLanguageDto {
    id: 1,
    name: "English",
}];

#[cfg(feature = "tv")]
#[derive(Serialize)]
#[serde(untagged)]
enum BorrowedJsonArray<'a> {
    Ref(&'a Value),
    StaticSlice(&'static [SonarrDefaultLanguageDto]),
}

#[cfg(feature = "tv")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SonarrEpisodeFileDto<'a> {
    id: u64,
    series_id: u64,
    season_number: i32,
    relative_path: String,
    path: String,
    size: u64,
    date_added: String,
    scene_name: Option<&'a str>,
    release_group: Option<&'a str>,
    languages: BorrowedJsonArray<'a>,
    quality: SonarrQualityDto,
    custom_formats: BorrowedJsonArray<'a>,
    custom_format_score: i32,
    quality_cutoff_not_met: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_info: Option<SonarrMediaInfoDto<'a>>,
}

#[cfg(feature = "tv")]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SonarrEpisodeDto<'a> {
    id: u64,
    series_id: u64,
    tvdb_id: u64,
    episode_file_id: u64,
    season_number: i32,
    episode_number: i32,
    title: &'a str,
    air_date: Option<String>,
    air_date_utc: Option<String>,
    overview: Option<&'a str>,
    has_file: bool,
    monitored: bool,
    absolute_episode_number: Option<i64>,
    scene_season_number: Option<i64>,
    scene_episode_number: Option<i64>,
    scene_absolute_episode_number: Option<i64>,
    unverified_scene_numbering: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    episode_file: Option<SonarrEpisodeFileDto<'a>>,
}

/// Build the typed Sonarr `mediaInfo` DTO from a probed `MediaInfoSummary`.
#[cfg(feature = "tv")]
fn build_sonarr_mediainfo_dto(mi: &MediaInfoSummary) -> SonarrMediaInfoDto<'_> {
    let resolution = match (mi.video_width, mi.video_height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
        _ => None,
    };
    let run_time = mi.duration_secs.map(|secs| {
        let total = secs.round().max(0.0) as u64;
        let h = total / 3600;
        let m = (total % 3600) / 60;
        let s = total % 60;
        format!("{h}:{m:02}:{s:02}")
    });
    SonarrMediaInfoDto {
        audio_bitrate: mi.audio_bitrate_bps.unwrap_or(0),
        audio_channels: mi.audio_channels_raw.unwrap_or(0) as f64,
        audio_codec: mi.audio_codec.as_deref(),
        audio_languages: mi.audio_languages.join("/"),
        audio_stream_count: mi.audio_tracks.len(),
        video_bit_depth: mi.video_bit_depth.unwrap_or(8),
        video_bitrate: mi.video_bitrate_bps.unwrap_or(0),
        video_codec: mi.video_codec.as_deref(),
        video_dynamic_range: mi.video_dynamic_range.as_deref(),
        video_dynamic_range_type: mi.video_dynamic_range_type.as_deref(),
        video_fps: mi.video_fps.unwrap_or(0.0),
        resolution,
        run_time,
        scan_type: "Progressive",
        subtitles: mi.subtitle_languages.join("/"),
    }
}

/// Index `MediaFileDetailsRow` entries by `media_file_id`, preserving first-match order.
#[cfg(feature = "tv")]
fn index_details_by_file_id(
    details: &[MediaFileDetailsRow],
) -> HashMap<&str, &MediaFileDetailsRow> {
    let mut by_file_id = HashMap::with_capacity(details.len());
    for d in details {
        by_file_id.entry(d.media_file_id.as_str()).or_insert(d);
    }
    by_file_id
}

/// Map episode `node_id` to its first linked `media_file_id` from `MediaFileDetailsRow::node_ids`.
#[cfg(feature = "tv")]
fn index_node_to_file_ids(details: &[MediaFileDetailsRow]) -> HashMap<&str, &str> {
    let mut file_id_by_node_id = HashMap::with_capacity(details.len());
    for d in details {
        for nid in &d.node_ids {
            file_id_by_node_id
                .entry(nid.as_str())
                .or_insert(d.media_file_id.as_str());
        }
    }
    file_id_by_node_id
}

/// Index series nodes by node ID and by `domain_meta["episode_file_id"]` for episodefile mapping.
#[cfg(feature = "tv")]
fn index_nodes_for_episode_files(
    nodes: &[CatalogNode],
) -> (HashMap<&str, &CatalogNode>, HashMap<&str, &CatalogNode>) {
    let mut nodes_by_id: HashMap<&str, &CatalogNode> = HashMap::with_capacity(nodes.len());
    let mut nodes_by_episode_file_id: HashMap<&str, &CatalogNode> = HashMap::new();
    for n in nodes {
        nodes_by_id.entry(n.id.as_str()).or_insert(n);
        if let Some(ef_id) = n.domain_meta.get("episode_file_id").and_then(Value::as_str) {
            nodes_by_episode_file_id.entry(ef_id).or_insert(n);
        }
    }
    (nodes_by_id, nodes_by_episode_file_id)
}

/// Build the typed Sonarr `EpisodeFile` DTO shared by DOM and streaming endpoints.
#[cfg(feature = "tv")]
fn build_sonarr_episode_file_dto<'a>(
    item: &CatalogItem,
    series_id: u64,
    mf: &'a MediaFileEntry,
    det: Option<&'a MediaFileDetailsRow>,
    season_number: Option<i32>,
    cutoff_met: bool,
    mediainfo: Option<&'a MediaInfoSummary>,
) -> SonarrEpisodeFileDto<'a> {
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
        .and_then(|d| QualityModel::deserialize(&d.quality_json).ok())
        .unwrap_or_else(|| parse_episode_title(&path_str).quality);
    let custom_formats = det
        .map(|d| BorrowedJsonArray::Ref(&d.custom_formats_json))
        .unwrap_or(BorrowedJsonArray::StaticSlice(&[]));
    let languages = det
        .and_then(|d| {
            d.languages_json
                .as_array()
                .is_some_and(|a| !a.is_empty())
                .then_some(BorrowedJsonArray::Ref(&d.languages_json))
        })
        .unwrap_or(BorrowedJsonArray::StaticSlice(&DEFAULT_SONARR_LANGUAGES));

    SonarrEpisodeFileDto {
        id: fid,
        series_id,
        season_number: season_number.unwrap_or(1),
        relative_path: rel_path,
        path: path_str,
        size: mf.size_bytes,
        date_added: mf.imported_at.to_rfc3339(),
        scene_name: det.and_then(|d| d.scene_name.as_deref()),
        release_group: det.and_then(|d| d.release_group.as_deref()),
        languages,
        quality: SonarrQualityDto {
            quality: SonarrQualityInfoDto {
                id: qm.quality.sonarr_id(),
                name: qm.quality.title(),
            },
            revision: qm.revision,
        },
        custom_formats,
        custom_format_score: mf.score,
        quality_cutoff_not_met: !cutoff_met,
        media_info: mediainfo.map(build_sonarr_mediainfo_dto),
    }
}

#[cfg(feature = "tv")]
fn build_episode_file_dto_for_entry<'a>(
    item: &CatalogItem,
    sid: u64,
    mf: &'a MediaFileEntry,
    details_by_file_id: &HashMap<&str, &'a MediaFileDetailsRow>,
    nodes_by_id: &HashMap<&str, &'a CatalogNode>,
    nodes_by_episode_file_id: &HashMap<&str, &'a CatalogNode>,
    mediainfo_map: &'a HashMap<String, MediaInfoSummary>,
) -> SonarrEpisodeFileDto<'a> {
    let det = details_by_file_id.get(mf.id.as_str()).copied();
    let matched_node = det
        .and_then(|d| d.node_ids.first())
        .and_then(|nid| nodes_by_id.get(nid.as_str()).copied())
        .or_else(|| nodes_by_episode_file_id.get(mf.id.as_str()).copied());
    let season_num = matched_node.and_then(|n| n.index_number);
    let cutoff_met = matched_node.map(|n| n.cutoff_met).unwrap_or(true);
    let mi = mediainfo_map.get(&mf.id);
    build_sonarr_episode_file_dto(item, sid, mf, det, season_num, cutoff_met, mi)
}

#[cfg(feature = "tv")]
#[allow(clippy::too_many_arguments)]
fn resolve_matching_episode_dto<'a>(
    item: &CatalogItem,
    sid: u64,
    n: &'a CatalogNode,
    episode_ids: Option<&[u64]>,
    episode_file_id: Option<u64>,
    include_episode_file: bool,
    files_by_id: &'a HashMap<String, MediaFileEntry>,
    details_by_file_id: &HashMap<&str, &'a MediaFileDetailsRow>,
    file_id_by_node_id: &HashMap<&str, &str>,
    mediainfo_map: &'a HashMap<String, MediaInfoSummary>,
) -> Option<(u64, SonarrEpisodeDto<'a>)> {
    if n.node_kind != CatalogNodeKind::Episode {
        return None;
    }
    let eid = sonarr_compat_episode_id(n);
    if let Some(wanted_ids) = episode_ids {
        if !wanted_ids.contains(&eid) {
            return None;
        }
    }
    let mf_id_str = n
        .domain_meta
        .get("episode_file_id")
        .and_then(Value::as_str)
        .or_else(|| file_id_by_node_id.get(n.id.as_str()).copied());
    let mf_row = mf_id_str.and_then(|id| files_by_id.get(id));
    let ef_compat_id = mf_row.map(sonarr_compat_episode_file_id).unwrap_or(0);
    if let Some(wanted_ef) = episode_file_id {
        if ef_compat_id != wanted_ef {
            return None;
        }
    }
    let episode_file = if include_episode_file {
        mf_row.map(|mf| {
            let det = details_by_file_id.get(mf.id.as_str()).copied();
            build_sonarr_episode_file_dto(
                item,
                sid,
                mf,
                det,
                n.index_number,
                n.cutoff_met,
                mediainfo_map.get(&mf.id),
            )
        })
    } else {
        None
    };
    Some((
        eid,
        SonarrEpisodeDto {
            id: eid,
            series_id: sid,
            tvdb_id: n
                .domain_meta
                .get("tvdb_id")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            episode_file_id: ef_compat_id,
            season_number: n.index_number.unwrap_or(0),
            episode_number: n.secondary_index.unwrap_or(0),
            title: &n.title,
            air_date: n
                .air_or_release_at
                .map(|d| d.format("%Y-%m-%d").to_string()),
            air_date_utc: n.air_or_release_at.map(|d| d.to_rfc3339()),
            overview: n.domain_meta.get("overview").and_then(Value::as_str),
            has_file: n.status == NodeStatus::Available || mf_row.is_some(),
            monitored: n.monitored,
            absolute_episode_number: n
                .domain_meta
                .get("absolute_episode_number")
                .and_then(Value::as_i64),
            scene_season_number: n
                .domain_meta
                .get("scene_season_number")
                .and_then(Value::as_i64),
            scene_episode_number: n
                .domain_meta
                .get("scene_episode_number")
                .and_then(Value::as_i64),
            scene_absolute_episode_number: n
                .domain_meta
                .get("scene_absolute_episode_number")
                .and_then(Value::as_i64),
            unverified_scene_numbering: false,
            episode_file,
        },
    ))
}

#[cfg(feature = "tv")]
async fn push_stream_json_item<T: Serialize>(
    tx: &tokio::sync::mpsc::Sender<Result<Vec<u8>>>,
    buf: &mut Vec<u8>,
    first: &mut bool,
    item: &T,
) -> std::result::Result<(), ()> {
    if !*first {
        buf.push(b',');
    }
    *first = false;
    if let Err(e) = serde_json::to_writer(&mut *buf, item) {
        let _ = tx
            .send(Err(MonarrError::Internal(format!(
                "sonarr stream serialize failed: {e}"
            ))))
            .await;
        return Err(());
    }
    if buf.len() >= SONARR_STREAM_CHUNK_BYTES {
        let chunk = std::mem::take(buf);
        if tx.send(Ok(chunk)).await.is_err() {
            return Err(());
        }
    }
    Ok(())
}

// =============================================================================
// Migration 0020: MediaInfo Probe Cache, Import Lists Engine, Unified Delete,
// Series Edit / Mass Editor / Wall Projection / Backlog Hunt / Failed Retry
// =============================================================================

static DEFAULT_ADMISSION: OnceLock<SharedAdmissionController> = OnceLock::new();
/// Failed-retry timestamps keyed by `(catalog_item_id, node_id)`.
type FailedRetryTracker = Mutex<HashMap<(String, String), Vec<DateTime<Utc>>>>;
static TV_FAILED_RETRY_TRACKER: OnceLock<FailedRetryTracker> = OnceLock::new();

const MAX_FFPROBE_OUTPUT_BYTES: usize = 512 * 1024;
pub(crate) const MAX_IMPORT_LIST_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMPORT_LIST_ITEMS: usize = 2000;
const MAX_IMPORT_LIST_RUNS: usize = 100;
const MAX_BULK_ITEMS: usize = 200;

fn sanitize_folder_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "Media".to_string()
    } else {
        trimmed.to_string()
    }
}

fn shared_admission_or_default(
    admission: Option<&SharedAdmissionController>,
) -> &SharedAdmissionController {
    admission.unwrap_or_else(|| DEFAULT_ADMISSION.get_or_init(SharedAdmissionController::detect))
}

/// Compute `(dev, ino, size_bytes, mtime_unix)` fingerprint for MediaInfo cache invalidation.
pub fn compute_path_mediainfo_fingerprint(path: &Path) -> Result<String> {
    let id = StorageEngine::inspect_file(path)?;
    Ok(mediainfo_fingerprint(
        id.dev,
        id.ino,
        id.size_bytes,
        id.modified_at.timestamp(),
    ))
}

fn parse_ffprobe_rate(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    if s.is_empty() || s == "0/0" {
        return None;
    }
    if let Some((a, b)) = s.split_once('/') {
        let num: f64 = a.trim().parse().ok()?;
        let den: f64 = b.trim().parse().ok()?;
        if den > 0.0 {
            let fps = num / den;
            return Some((fps * 1000.0).round() / 1000.0);
        }
        return None;
    }
    s.parse::<f64>().ok().filter(|&v| v > 0.0)
}

fn normalize_ffprobe_video_codec(codec_name: &str) -> String {
    match codec_name.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" => "x265".to_string(),
        "h264" | "avc" => "x264".to_string(),
        "av1" => "AV1".to_string(),
        "vp9" => "VP9".to_string(),
        "mpeg2video" => "MPEG2".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn format_audio_channels(channels: Option<u32>, channel_layout: Option<&str>) -> Option<String> {
    if let Some(layout) = channel_layout.map(str::trim).filter(|s| !s.is_empty()) {
        if layout.contains("7.1") {
            return Some("7.1".to_string());
        }
        if layout.contains("5.1") {
            return Some("5.1".to_string());
        }
        if layout.contains("2.1") {
            return Some("2.1".to_string());
        }
        if layout.eq_ignore_ascii_case("stereo") {
            return Some("2.0".to_string());
        }
        if layout.eq_ignore_ascii_case("mono") {
            return Some("1.0".to_string());
        }
    }
    channels.map(|c| match c {
        1 => "1.0".to_string(),
        2 => "2.0".to_string(),
        3 => "2.1".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        other => format!("{other}.0"),
    })
}

fn infer_bit_depth(stream: &Value) -> Option<u8> {
    if let Some(b) = stream
        .get("bits_per_raw_sample")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .filter(|&b| b > 0 && b <= 32)
    {
        return Some(b as u8);
    }
    let pix = stream
        .get("pix_fmt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if pix.contains("12le") || pix.contains("12be") || pix.contains("p12") {
        Some(12)
    } else if pix.contains("10le") || pix.contains("10be") || pix.contains("p10") {
        Some(10)
    } else if !pix.is_empty() {
        Some(8)
    } else {
        None
    }
}

fn detect_dynamic_range(stream: &Value) -> (String, String) {
    let mut has_dv = false;
    let mut has_hdr10_plus = false;
    if let Some(side_data) = stream.get("side_data_list").and_then(Value::as_array) {
        for sd in side_data {
            let st = sd
                .get("side_data_type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if st.contains("dovi") || st.contains("dolby vision") {
                has_dv = true;
            }
            if st.contains("2094-40") || st.contains("hdr10+") || st.contains("dynamic metadata") {
                has_hdr10_plus = true;
            }
        }
    }
    let color_transfer = stream
        .get("color_transfer")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let color_primaries = stream
        .get("color_primaries")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let is_pq = color_transfer == "smpte2084";
    let is_hlg = color_transfer == "arib-std-b67";
    let is_hdr10 = is_pq && color_primaries.contains("bt2020");

    if has_dv && has_hdr10_plus {
        ("HDR".to_string(), "DV HDR10+".to_string())
    } else if has_dv && is_hdr10 {
        ("HDR".to_string(), "DV HDR10".to_string())
    } else if has_dv {
        ("HDR".to_string(), "DV".to_string())
    } else if has_hdr10_plus {
        ("HDR".to_string(), "HDR10+".to_string())
    } else if is_hdr10 {
        ("HDR".to_string(), "HDR10".to_string())
    } else if is_hlg {
        ("HDR".to_string(), "HLG".to_string())
    } else if is_pq {
        ("HDR".to_string(), "PQ".to_string())
    } else {
        ("SDR".to_string(), "SDR".to_string())
    }
}

/// Parse `ffprobe -print_format json -show_format -show_streams` output into canonical `MediaInfoSummary`.
pub fn parse_ffprobe_json(bytes: &[u8]) -> Result<MediaInfoSummary> {
    let root: Value = serde_json::from_slice(bytes)
        .map_err(|e| MonarrError::Parse(format!("invalid ffprobe json: {e}")))?;

    let mut summary = MediaInfoSummary {
        probe_source: "ffprobe".to_string(),
        ..Default::default()
    };

    if let Some(fmt) = root.get("format") {
        summary.container = fmt
            .get("format_name")
            .and_then(Value::as_str)
            .map(|s| s.split(',').next().unwrap_or(s).trim().to_string())
            .filter(|s| !s.is_empty());
        summary.duration_secs = fmt
            .get("duration")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            })
            .filter(|&d| d.is_finite() && d > 0.0);
    }

    let streams = root
        .get("streams")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut video_found = false;
    let mut primary_audio_set = false;
    let mut audio_langs = Vec::new();
    let mut sub_langs = Vec::new();

    for st in &streams {
        let codec_type = st
            .get("codec_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let stream_index = st.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let codec_raw = st
            .get("codec_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let profile = st
            .get("profile")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let tags = st.get("tags");
        let lang = tags
            .and_then(|t| t.get("language").or_else(|| t.get("LANGUAGE")))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s != "und");
        let title = tags
            .and_then(|t| t.get("title").or_else(|| t.get("TITLE")))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let disp = st.get("disposition");
        let disp_default = disp
            .and_then(|d| d.get("default"))
            .and_then(Value::as_i64)
            .is_some_and(|v| v != 0);
        let disp_forced = disp
            .and_then(|d| d.get("forced"))
            .and_then(Value::as_i64)
            .is_some_and(|v| v != 0);
        let disp_hi = disp
            .and_then(|d| d.get("hearing_impaired"))
            .and_then(Value::as_i64)
            .is_some_and(|v| v != 0);

        match codec_type {
            "video" if !video_found => {
                let disp_pic = disp
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(Value::as_i64)
                    .is_some_and(|v| v != 0);
                if disp_pic {
                    continue;
                }
                video_found = true;
                summary.video_width = st.get("width").and_then(Value::as_u64).map(|v| v as u32);
                summary.video_height = st.get("height").and_then(Value::as_u64).map(|v| v as u32);
                if !codec_raw.is_empty() {
                    summary.video_codec = Some(normalize_ffprobe_video_codec(&codec_raw));
                }
                summary.video_bit_depth = infer_bit_depth(st);
                summary.video_fps = parse_ffprobe_rate(
                    st.get("avg_frame_rate")
                        .and_then(Value::as_str)
                        .or_else(|| st.get("r_frame_rate").and_then(Value::as_str)),
                );
                summary.video_bitrate_bps = st.get("bit_rate").and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                });
                let (dr, dr_type) = detect_dynamic_range(st);
                summary.video_dynamic_range = Some(dr);
                summary.video_dynamic_range_type = Some(dr_type);
            }
            "audio" => {
                let channels_raw = st.get("channels").and_then(Value::as_u64).map(|v| v as u32);
                let channels_fmt = format_audio_channels(
                    channels_raw,
                    st.get("channel_layout").and_then(Value::as_str),
                );
                let title_lower = title.as_deref().unwrap_or_default().to_ascii_lowercase();
                let atmos = profile.contains("atmos") || title_lower.contains("atmos");
                let dts_x = profile.contains("dts:x")
                    || profile.contains("dts-x")
                    || title_lower.contains("dts:x")
                    || title_lower.contains("dts-x");

                if let Some(ref l) = lang {
                    if !audio_langs.contains(l) {
                        audio_langs.push(l.clone());
                    }
                }
                let track = MediaAudioTrack {
                    stream_index,
                    codec: codec_raw.to_ascii_uppercase(),
                    channels: channels_fmt.clone(),
                    language: lang.clone(),
                    title: title.clone(),
                    default: disp_default,
                    forced: disp_forced,
                    atmos,
                    dts_x,
                };
                if !primary_audio_set || disp_default {
                    primary_audio_set = true;
                    if !codec_raw.is_empty() {
                        summary.audio_codec = Some(codec_raw.to_ascii_uppercase());
                    }
                    summary.audio_channels = channels_fmt;
                    summary.audio_channels_raw = channels_raw;
                    summary.audio_atmos = atmos;
                    summary.audio_dts_x = dts_x;
                    summary.audio_bitrate_bps = st.get("bit_rate").and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                    });
                    summary.audio_sample_rate_hz = st
                        .get("sample_rate")
                        .and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                        })
                        .map(|v| v as u32);
                }
                summary.audio_tracks.push(track);
            }
            "subtitle" => {
                let title_lower = title.as_deref().unwrap_or_default().to_ascii_lowercase();
                let title_forced = title_lower.contains("forced");
                let title_hi = title_lower.contains("sdh")
                    || title_lower.contains("(cc)")
                    || title_lower.contains("hearing");
                if let Some(ref l) = lang {
                    if !sub_langs.contains(l) {
                        sub_langs.push(l.clone());
                    }
                }
                summary.subtitle_tracks.push(MediaSubtitleTrack {
                    stream_index,
                    codec: codec_raw.to_ascii_lowercase(),
                    language: lang,
                    title,
                    default: disp_default,
                    forced: disp_forced || title_forced,
                    hearing_impaired: disp_hi || title_hi,
                });
            }
            _ => {}
        }
    }

    summary.audio_languages = audio_langs;
    summary.subtitle_languages = sub_langs;
    Ok(summary)
}

/// Pure-Rust container header fallback probe used when `ffprobe` is absent in minimal containers.
pub fn probe_container_header(path: &Path) -> Result<MediaInfoSummary> {
    let mut f = std::fs::File::open(path).map_err(|e| {
        MonarrError::Storage(format!(
            "container header probe failed to open '{}': {e}",
            path.display()
        ))
    })?;
    let mut buf = vec![0u8; 128 * 1024];
    let n = std::io::Read::read(&mut f, &mut buf).unwrap_or(0);
    buf.truncate(n);

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let container = if buf.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        if buf.windows(4).any(|w| w == b"webm") {
            Some("webm".to_string())
        } else {
            Some("matroska".to_string())
        }
    } else if buf.len() >= 12 && &buf[4..8] == b"ftyp" {
        Some("mp4".to_string())
    } else if buf.len() >= 12 && &buf[0..4] == b"RIFF" && &buf[8..12] == b"AVI " {
        Some("avi".to_string())
    } else if buf.len() >= 189 && buf[0] == 0x47 && buf[188] == 0x47 {
        Some("mpegts".to_string())
    } else {
        ext
    };

    let hay = String::from_utf8_lossy(&buf);
    let video_codec =
        if hay.contains("V_MPEGH/ISO/HEVC") || hay.contains("hev1") || hay.contains("hvc1") {
            Some("x265".to_string())
        } else if hay.contains("V_MPEG4/ISO/AVC") || hay.contains("avc1") {
            Some("x264".to_string())
        } else if hay.contains("V_AV1") || hay.contains("av01") {
            Some("AV1".to_string())
        } else if hay.contains("V_VP9") {
            Some("VP9".to_string())
        } else {
            None
        };
    let audio_codec = if hay.contains("A_TRUEHD") {
        Some("TRUEHD".to_string())
    } else if hay.contains("A_EAC3") || hay.contains("ec-3") {
        Some("EAC3".to_string())
    } else if hay.contains("A_AC3") || hay.contains("ac-3") {
        Some("AC3".to_string())
    } else if hay.contains("A_DTS") {
        Some("DTS".to_string())
    } else if hay.contains("A_AAC") || hay.contains("mp4a") {
        Some("AAC".to_string())
    } else if hay.contains("A_OPUS") {
        Some("OPUS".to_string())
    } else {
        None
    };

    Ok(MediaInfoSummary {
        container,
        video_codec,
        audio_codec,
        probe_source: "container_header".to_string(),
        ..Default::default()
    })
}

/// Probe a media file via bounded `ffprobe` gated by `SharedAdmissionController`,
/// gracefully falling back to `probe_container_header` if `ffprobe` is absent.
pub async fn probe_mediainfo_file(
    path: &Path,
    ffprobe_bin: &str,
    admission: Option<&SharedAdmissionController>,
) -> Result<MediaInfoSummary> {
    let ctrl = shared_admission_or_default(admission);
    let _permit = ctrl.acquire(AdmissionKind::DiskProbe).await?;

    let mut cmd = tokio::process::Command::new(ffprobe_bin);
    cmd.args([
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(path)
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let p = path.to_path_buf();
            return tokio::task::spawn_blocking(move || probe_container_header(&p))
                .await
                .map_err(|je| MonarrError::Storage(format!("header probe task failed: {je}")))?;
        }
        Err(e) => {
            return Err(MonarrError::Storage(format!(
                "failed to spawn '{ffprobe_bin}': {e}"
            )));
        }
    };

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Storage("ffprobe stdout missing".into()))?;

    let read_fut = async move {
        let mut buf = Vec::with_capacity(8192);
        let mut chunk = [0u8; 8192];
        loop {
            let n = stdout
                .read(&mut chunk)
                .await
                .map_err(|e| MonarrError::Storage(format!("ffprobe stdout read failed: {e}")))?;
            if n == 0 {
                break;
            }
            if buf.len() + n > MAX_FFPROBE_OUTPUT_BYTES {
                return Err(MonarrError::Storage(format!(
                    "ffprobe output exceeded {MAX_FFPROBE_OUTPUT_BYTES} byte safety cap"
                )));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let status = child
            .wait()
            .await
            .map_err(|e| MonarrError::Storage(format!("ffprobe wait failed: {e}")))?;
        if !status.success() {
            return Err(MonarrError::Storage(format!(
                "ffprobe exited with status {status}"
            )));
        }
        parse_ffprobe_json(&buf)
    };

    match tokio::time::timeout(Duration::from_secs(10), read_fut).await {
        Ok(Ok(summary)) => Ok(summary),
        Ok(Err(_)) | Err(_) => {
            let p = path.to_path_buf();
            tokio::task::spawn_blocking(move || probe_container_header(&p))
                .await
                .map_err(|je| MonarrError::Storage(format!("header probe task failed: {je}")))?
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportListRecord {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub provider: String,
    pub enabled: bool,
    pub enable_auto_add: bool,
    pub search_on_add: bool,
    pub monitor_mode: String,
    pub quality_profile: String,
    pub root_path: String,
    pub tags: Vec<String>,
    pub config_json: Value,
    pub vault_secret_key: Option<String>,
    pub sync_interval_secs: i64,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportListUpsertRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub kind: String,
    pub provider: String,
    #[serde(default = "default_import_list_true")]
    pub enabled: bool,
    #[serde(default = "default_import_list_true")]
    pub enable_auto_add: bool,
    #[serde(default)]
    pub search_on_add: bool,
    #[serde(default = "default_import_list_monitor")]
    pub monitor_mode: String,
    #[serde(default = "default_import_list_qp")]
    pub quality_profile: String,
    #[serde(default)]
    pub root_path: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub config_json: Value,
    #[serde(default)]
    pub vault_secret_key: Option<String>,
    #[serde(default)]
    pub sync_interval_secs: Option<i64>,
}

fn default_import_list_true() -> bool {
    true
}
fn default_import_list_monitor() -> String {
    "all".to_string()
}
fn default_import_list_qp() -> String {
    "HD-1080p".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportListItemRecord {
    pub list_id: String,
    pub scheme: String,
    pub external_id: String,
    pub kind: String,
    pub title: String,
    pub year: Option<u16>,
    pub rank: Option<i32>,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportListRunRecord {
    pub id: String,
    pub list_id: String,
    pub status: String,
    pub fetched_count: usize,
    pub added_count: usize,
    pub excluded_count: usize,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportListCandidate {
    pub scheme: String,
    pub external_id: String,
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub rank: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportListSyncReport {
    pub list_id: String,
    pub list_name: String,
    pub status: String,
    pub fetched_count: usize,
    pub stored_count: usize,
    pub added_count: usize,
    pub excluded_count: usize,
    pub skipped_existing: usize,
    pub searched_count: usize,
    pub dry_run: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogDeleteOptions {
    pub delete_files: bool,
    pub delete_empty_folder: bool,
    pub remove_transfers: bool,
    pub add_import_exclusion: bool,
    pub force_delete_protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogDeletePreviewFile {
    pub media_file_id: String,
    pub path: String,
    pub size_bytes: u64,
    pub nlink: u64,
    pub hnr_locked: bool,
    pub safe_to_delete: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogDeletePreviewTransfer {
    pub info_hash: String,
    pub name: String,
    pub hnr_locked: bool,
    pub safe_to_remove: bool,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogDeletePreview {
    pub catalog_item_id: String,
    pub kind: MediaKind,
    pub title: String,
    pub mutations_locked: bool,
    pub db_only_allowed: bool,
    pub files: Vec<CatalogDeletePreviewFile>,
    pub linked_transfers: Vec<CatalogDeletePreviewTransfer>,
    pub total_bytes: u64,
    pub reclaimable_bytes: u64,
    pub folder_path: Option<String>,
    pub sidecar_count: usize,
    pub protected_file_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogDeleteReport {
    pub catalog_item_id: String,
    pub kind: MediaKind,
    pub title: String,
    pub deleted: bool,
    pub files_deleted: usize,
    pub files_skipped_protected: usize,
    pub transfers_removed: usize,
    pub transfers_skipped_protected: usize,
    pub sidecars_deleted: usize,
    pub folder_deleted: bool,
    pub exclusion_added: bool,
    pub skipped_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkDeleteItemResult {
    pub catalog_item_id: String,
    pub ok: bool,
    pub error: Option<String>,
    pub report: Option<CatalogDeleteReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkDeleteReport {
    pub requested: usize,
    pub deleted_count: usize,
    pub failed_count: usize,
    pub results: Vec<BulkDeleteItemResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FileDeleteOptions {
    pub delete_from_disk: bool,
    pub force_delete_protected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDeleteReport {
    pub catalog_item_id: String,
    pub media_file_id: String,
    pub deleted_from_disk: bool,
    pub superseded: bool,
    pub sidecars_deleted: usize,
    pub skipped_protected: bool,
    pub reasons: Vec<String>,
    pub item_status_after: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogWallItem {
    pub id: String,
    pub kind: MediaKind,
    pub title: String,
    pub sort_title: String,
    pub alpha_bucket: char,
    pub year: Option<u16>,
    pub status: String,
    pub monitored: bool,
    pub poster_url: Option<String>,
    pub quality_profile: String,
    pub tags: Vec<String>,
    pub episode_file_count: usize,
    pub total_episode_count: usize,
    pub media_info_badges: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TvSeriesEditPatch {
    pub monitored: Option<bool>,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    pub tags: Option<Vec<String>>,
    pub series_type: Option<String>,
    pub season_folder: Option<bool>,
    pub use_scene_numbering: Option<bool>,
    pub monitor_new_items: Option<String>,
    pub monitor_specials: Option<bool>,
    pub move_files: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TvBulkEditRequest {
    pub item_ids: Vec<String>,
    pub monitored: Option<bool>,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    pub series_type: Option<String>,
    pub season_folder: Option<bool>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkEditReport {
    pub requested: usize,
    pub updated_count: usize,
    pub failed_count: usize,
    pub errors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvisionTvRequest {
    pub title: String,
    pub year: Option<u16>,
    pub tvdb_id: Option<u64>,
    pub tmdb_id: Option<u64>,
    pub imdb_id: Option<String>,
    pub seasons: Vec<i32>,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    pub search_now: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionTvResult {
    pub catalog_item_id: String,
    pub created: bool,
    pub monitored_seasons: Vec<i32>,
    pub immediate_searched_seasons: Vec<i32>,
    pub queued_for_hunt_seasons: Vec<i32>,
    pub grabbed_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TvBacklogHuntReport {
    pub dry_run: bool,
    pub targets_considered: usize,
    pub searched_count: usize,
    pub grabbed_count: usize,
    pub skipped_cooldown: usize,
    pub errors: BTreeMap<String, String>,
}

/// Strip leading English articles (`The `, `A `, `An `) for Sonarr/Radarr A-Z library sorting.
pub fn strip_sort_article(title: &str) -> String {
    let trimmed = title.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["the ", "a ", "an "] {
        if lower.starts_with(prefix) && trimmed.len() > prefix.len() {
            return trimmed[prefix.len()..].trim_start().to_string();
        }
    }
    trimmed.to_string()
}

fn alpha_bucket_for_sort_title(sort_title: &str) -> char {
    match sort_title.chars().find(|c| c.is_alphanumeric()) {
        Some(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase(),
        _ => '#',
    }
}

fn is_known_sidecar_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "poster.jpg"
            | "poster.png"
            | "fanart.jpg"
            | "fanart.png"
            | "banner.jpg"
            | "banner.png"
            | "tvshow.nfo"
            | "movie.nfo"
    ) {
        return true;
    }
    if lower.starts_with("season") && (lower.ends_with(".jpg") || lower.ends_with(".png")) {
        return true;
    }
    matches!(
        Path::new(&lower).extension().and_then(|e| e.to_str()),
        Some("nfo" | "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "smi")
    )
}

fn is_subtitle_sidecar_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "smi"
    )
}

fn cleanup_matching_subtitle_sidecars_sync(video_path: &Path) -> usize {
    let Some(parent) = video_path.parent() else {
        return 0;
    };
    let Some(stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return 0;
    };
    let stem_dot = format!("{stem}.");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(ext) = p.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_subtitle_sidecar_ext(ext) {
            continue;
        }
        if fname.starts_with(&stem_dot) && std::fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn normalize_path_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_existing_or_lexical(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        let Some(parent) = cur.parent() else {
            return normalize_path_lexical(path);
        };
        cur = parent;
    }
    let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| normalize_path_lexical(cur));
    for seg in suffix.into_iter().rev() {
        base.push(seg);
    }
    normalize_path_lexical(&base)
}

pub(crate) fn is_path_strictly_inside_roots(target: &Path, roots: &[PathBuf]) -> bool {
    if target
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let norm_target = resolve_existing_or_lexical(target);
    roots.iter().any(|r| {
        let norm_root = resolve_existing_or_lexical(r);
        norm_target != norm_root && norm_target.starts_with(&norm_root)
    })
}

fn is_media_video_extension(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("mkv" | "mp4" | "m4v" | "avi" | "ts" | "m2ts" | "webm" | "mov" | "wmv" | "flv")
    )
}

fn count_folder_sidecars_sync(folder: &Path) -> usize {
    if !folder.is_dir() {
        return 0;
    }
    let mut count = 0usize;
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_known_sidecar_name)
            {
                count += 1;
            }
        }
    }
    count
}

fn delete_empty_item_folder_sync(folder: &Path, roots: &[PathBuf]) -> (bool, usize) {
    if !is_path_strictly_inside_roots(folder, roots) || !folder.is_dir() {
        return (false, 0);
    }
    let mut dirs = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    let mut non_sidecar_files = Vec::new();
    let mut sidecars = Vec::new();
    while let Some(d) = stack.pop() {
        dirs.push(d.clone());
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_known_sidecar_name)
            {
                sidecars.push(p);
            } else if is_media_video_extension(&p) || p.is_file() {
                non_sidecar_files.push(p);
            }
        }
    }
    if !non_sidecar_files.is_empty() {
        return (false, 0);
    }
    let mut sidecars_deleted = 0usize;
    for sc in sidecars {
        if std::fs::remove_file(&sc).is_ok() {
            sidecars_deleted += 1;
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = std::fs::remove_dir(&d);
    }
    (!folder.exists(), sidecars_deleted)
}

fn map_import_list_row(
    row: &monarr_db::rusqlite::Row<'_>,
) -> monarr_db::rusqlite::Result<ImportListRecord> {
    let tags_s: String = row.get(10)?;
    let cfg_s: String = row.get(11)?;
    let last_synced_s: Option<String> = row.get(14)?;
    let created_s: String = row.get(16)?;
    let updated_s: String = row.get(17)?;
    Ok(ImportListRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        provider: row.get(3)?,
        enabled: row.get::<_, i64>(4)? != 0,
        enable_auto_add: row.get::<_, i64>(5)? != 0,
        search_on_add: row.get::<_, i64>(6)? != 0,
        monitor_mode: row.get(7)?,
        quality_profile: row.get(8)?,
        root_path: row.get(9)?,
        tags: serde_json::from_str(&tags_s).unwrap_or_default(),
        config_json: serde_json::from_str(&cfg_s).unwrap_or_else(|_| json!({})),
        vault_secret_key: row.get(12)?,
        sync_interval_secs: row.get(13)?,
        last_synced_at: last_synced_s
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc)),
        last_error: row.get(15)?,
        created_at: DateTime::parse_from_rfc3339(&created_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        updated_at: DateTime::parse_from_rfc3339(&updated_s)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
    })
}

fn extract_xml_tag_text(chunk: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let start_idx = chunk.find(&open)?;
    let after_open = &chunk[start_idx + open.len()..];
    let gt = after_open.find('>')?;
    let rest = &after_open[gt + 1..];
    let close = format!("</{tag}>");
    let end_idx = rest.find(&close)?;
    let raw = rest[..end_idx]
        .trim()
        .trim_start_matches("<![CDATA[")
        .trim_end_matches("]]>")
        .trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

fn extract_imdb_tt_id(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i] == b't' && bytes[i + 1] == b't' && bytes[i + 2].is_ascii_digit() {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j - (i + 2) >= 5 {
                return Some(raw[i..j].to_string());
            }
        }
        i += 1;
    }
    None
}

fn extract_numeric_id(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        if n > 0 {
            return Some(n.to_string());
        }
    }
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "0")
        .map(ToOwned::to_owned)
}

/// Parse provider payloads (`trakt`, `tmdb`, `imdb`, `mdblist`, `plex_watchlist`, `rss`, `stevenlu`)
/// into bounded, deduplicated `ImportListCandidate` entries.
pub fn parse_import_list_payload(
    provider: &str,
    default_kind: MediaKind,
    bytes: &[u8],
) -> Result<Vec<ImportListCandidate>> {
    let prov = provider.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let push_unique = |out: &mut Vec<ImportListCandidate>,
                       seen: &mut HashSet<(String, String)>,
                       cand: ImportListCandidate| {
        if out.len() >= MAX_IMPORT_LIST_ITEMS || cand.external_id.trim().is_empty() {
            return;
        }
        let key = (cand.scheme.clone(), cand.external_id.clone());
        if seen.insert(key) {
            out.push(cand);
        }
    };

    if matches!(prov.as_str(), "rss" | "imdb") && bytes.contains(&b'<') {
        let text = String::from_utf8_lossy(bytes);
        let mut rest: &str = text.as_ref();
        let mut rank = 1i32;
        while let Some(pos) = rest.find("<item").or_else(|| rest.find("<entry")) {
            let after = &rest[pos..];
            let end_pos = after
                .find("</item>")
                .or_else(|| after.find("</entry>"))
                .unwrap_or(after.len());
            let block = &after[..end_pos];
            let title = extract_xml_tag_text(block, "title").unwrap_or_default();
            let link = extract_xml_tag_text(block, "link")
                .or_else(|| extract_xml_tag_text(block, "guid"))
                .unwrap_or_default();
            let imdb_id = extract_imdb_tt_id(&link).or_else(|| extract_imdb_tt_id(block));
            if let Some(ext) = imdb_id {
                push_unique(
                    &mut out,
                    &mut seen,
                    ImportListCandidate {
                        scheme: "imdb".to_string(),
                        external_id: ext,
                        kind: default_kind,
                        title: if title.is_empty() {
                            "Untitled".to_string()
                        } else {
                            title
                        },
                        year: None,
                        rank: Some(rank),
                    },
                );
                rank += 1;
            }
            rest = &after[end_pos.min(after.len())..];
            if rest.is_empty() || out.len() >= MAX_IMPORT_LIST_ITEMS {
                break;
            }
        }
        return Ok(out);
    }

    if prov == "imdb"
        && !bytes.trim_ascii_start().starts_with(b"{")
        && !bytes.trim_ascii_start().starts_with(b"[")
    {
        let text = String::from_utf8_lossy(bytes);
        for (idx, line) in text.lines().enumerate() {
            if idx == 0 && line.to_ascii_lowercase().contains("const") {
                continue;
            }
            if let Some(imdb) = extract_imdb_tt_id(line) {
                let cols: Vec<&str> = line.split(',').collect();
                let title = cols
                    .get(5)
                    .or_else(|| cols.get(1))
                    .map(|s| s.trim_matches('"').trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&imdb)
                    .to_string();
                let next_rank = (out.len() + 1) as i32;
                push_unique(
                    &mut out,
                    &mut seen,
                    ImportListCandidate {
                        scheme: "imdb".to_string(),
                        external_id: imdb,
                        kind: default_kind,
                        title,
                        year: None,
                        rank: Some(next_rank),
                    },
                );
            }
        }
        return Ok(out);
    }

    let val: Value = serde_json::from_slice(bytes)
        .map_err(|e| MonarrError::Parse(format!("invalid {prov} import list JSON: {e}")))?;

    let rows: Vec<&Value> = match prov.as_str() {
        "tmdb" => val
            .get("results")
            .or_else(|| val.get("items"))
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default(),
        "plex_watchlist" => val
            .pointer("/MediaContainer/Metadata")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default(),
        _ => val
            .as_array()
            .or_else(|| val.get("items").and_then(Value::as_array))
            .map(|a| a.iter().collect())
            .unwrap_or_default(),
    };

    for (idx, row) in rows.into_iter().enumerate() {
        let rank = Some((idx + 1) as i32);
        match prov.as_str() {
            "trakt" => {
                let (kind, obj) = if let Some(s) = row.get("show") {
                    (MediaKind::Tv, s)
                } else if let Some(m) = row.get("movie") {
                    (MediaKind::Movie, m)
                } else {
                    (default_kind, row)
                };
                let title = obj
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let year = obj.get("year").and_then(Value::as_u64).map(|y| y as u16);
                let ids = obj.get("ids");
                let (scheme, ext) = if kind == MediaKind::Tv {
                    extract_numeric_id(ids.and_then(|i| i.get("tvdb")))
                        .map(|id| ("tvdb".to_string(), id))
                        .or_else(|| {
                            extract_numeric_id(ids.and_then(|i| i.get("tmdb")))
                                .map(|id| ("tmdb".to_string(), id))
                        })
                        .or_else(|| {
                            ids.and_then(|i| i.get("imdb"))
                                .and_then(Value::as_str)
                                .map(|id| ("imdb".to_string(), id.to_string()))
                        })
                        .unwrap_or_default()
                } else {
                    extract_numeric_id(ids.and_then(|i| i.get("tmdb")))
                        .map(|id| ("tmdb".to_string(), id))
                        .or_else(|| {
                            ids.and_then(|i| i.get("imdb"))
                                .and_then(Value::as_str)
                                .map(|id| ("imdb".to_string(), id.to_string()))
                        })
                        .unwrap_or_default()
                };
                if !ext.is_empty() {
                    push_unique(
                        &mut out,
                        &mut seen,
                        ImportListCandidate {
                            scheme,
                            external_id: ext,
                            kind,
                            title,
                            year,
                            rank,
                        },
                    );
                }
            }
            "tmdb" => {
                let mt = row
                    .get("media_type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let kind = match mt {
                    "tv" => MediaKind::Tv,
                    "movie" => MediaKind::Movie,
                    _ => default_kind,
                };
                if let Some(ext) = extract_numeric_id(row.get("id")) {
                    let title = row
                        .get("title")
                        .or_else(|| row.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("Untitled")
                        .to_string();
                    let year = row
                        .get("release_date")
                        .or_else(|| row.get("first_air_date"))
                        .and_then(Value::as_str)
                        .and_then(|s| s.get(..4))
                        .and_then(|y| y.parse::<u16>().ok());
                    push_unique(
                        &mut out,
                        &mut seen,
                        ImportListCandidate {
                            scheme: "tmdb".to_string(),
                            external_id: ext,
                            kind,
                            title,
                            year,
                            rank,
                        },
                    );
                }
            }
            "mdblist" => {
                let mt = row
                    .get("mediatype")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let kind = match mt {
                    "show" | "tv" => MediaKind::Tv,
                    "movie" => MediaKind::Movie,
                    _ => default_kind,
                };
                let title = row
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let year = row
                    .get("release_year")
                    .or_else(|| row.get("year"))
                    .and_then(Value::as_u64)
                    .map(|y| y as u16);
                let (scheme, ext) = if kind == MediaKind::Tv {
                    extract_numeric_id(row.get("tvdbid").or_else(|| row.get("tvdb_id")))
                        .map(|id| ("tvdb".to_string(), id))
                        .or_else(|| {
                            extract_numeric_id(row.get("tmdbid").or_else(|| row.get("tmdb_id")))
                                .map(|id| ("tmdb".to_string(), id))
                        })
                        .or_else(|| {
                            row.get("imdb_id")
                                .and_then(Value::as_str)
                                .map(|id| ("imdb".to_string(), id.to_string()))
                        })
                        .unwrap_or_default()
                } else {
                    extract_numeric_id(row.get("tmdbid").or_else(|| row.get("tmdb_id")))
                        .map(|id| ("tmdb".to_string(), id))
                        .or_else(|| {
                            row.get("imdb_id")
                                .and_then(Value::as_str)
                                .map(|id| ("imdb".to_string(), id.to_string()))
                        })
                        .unwrap_or_default()
                };
                if !ext.is_empty() {
                    push_unique(
                        &mut out,
                        &mut seen,
                        ImportListCandidate {
                            scheme,
                            external_id: ext,
                            kind,
                            title,
                            year,
                            rank,
                        },
                    );
                }
            }
            "plex_watchlist" => {
                let mt = row.get("type").and_then(Value::as_str).unwrap_or_default();
                let kind = match mt {
                    "show" => MediaKind::Tv,
                    "movie" => MediaKind::Movie,
                    _ => default_kind,
                };
                let title = row
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let year = row.get("year").and_then(Value::as_u64).map(|y| y as u16);
                let guids = row.get("Guid").and_then(Value::as_array);
                let mut found = None;
                if let Some(gs) = guids {
                    for g in gs {
                        if let Some(id_s) = g.get("id").and_then(Value::as_str) {
                            if let Some(rest) = id_s.strip_prefix("tvdb://") {
                                found = Some(("tvdb".to_string(), rest.to_string()));
                                break;
                            }
                            if let Some(rest) = id_s.strip_prefix("tmdb://") {
                                found = Some(("tmdb".to_string(), rest.to_string()));
                            } else if let Some(rest) = id_s.strip_prefix("imdb://") {
                                found.get_or_insert(("imdb".to_string(), rest.to_string()));
                            }
                        }
                    }
                }
                if let Some((scheme, ext)) = found {
                    push_unique(
                        &mut out,
                        &mut seen,
                        ImportListCandidate {
                            scheme,
                            external_id: ext,
                            kind,
                            title,
                            year,
                            rank,
                        },
                    );
                }
            }
            _ => {
                // `stevenlu` / generic `imdb` JSON arrays
                let title = row
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let year = row.get("year").and_then(Value::as_u64).map(|y| y as u16);
                let (scheme, ext) = extract_numeric_id(row.get("tmdb_id"))
                    .map(|id| ("tmdb".to_string(), id))
                    .or_else(|| {
                        row.get("imdb_id")
                            .or_else(|| row.get("id"))
                            .and_then(Value::as_str)
                            .map(|id| ("imdb".to_string(), id.to_string()))
                    })
                    .unwrap_or_default();
                if !ext.is_empty() {
                    push_unique(
                        &mut out,
                        &mut seen,
                        ImportListCandidate {
                            scheme,
                            external_id: ext,
                            kind: default_kind,
                            title,
                            year,
                            rank,
                        },
                    );
                }
            }
        }
    }

    Ok(out)
}

async fn read_bounded_http_bytes(resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    let status = resp.status();
    if !status.is_success() {
        return Err(MonarrError::Network(format!("HTTP {status}")));
    }
    monarr_kernel::read_bounded_bytes(resp, max_bytes).await
}

fn collect_mediainfo_raw_rows(
    stmt: &mut CachedStatement<'_>,
    params: impl Params,
) -> Result<Vec<(String, String)>> {
    let rows = stmt
        .query_map(params, |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    let mut raw = Vec::new();
    for r in rows {
        raw.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
    }
    Ok(raw)
}

fn decode_mediainfo_rows(raw: Vec<(String, String)>) -> Vec<(String, MediaInfoSummary)> {
    let mut out = Vec::with_capacity(raw.len());
    for (fid, json_s) in raw {
        if let Ok(summary) = serde_json::from_str::<MediaInfoSummary>(&json_s) {
            out.push((fid, summary));
        }
    }
    out
}

/// Load cached `MediaInfoSummary` entries for a single catalog item, decoding JSON payloads
/// after releasing the SQLite connection mutex.
pub(crate) async fn load_mediainfo_map_for_item_db(
    db: &Database,
    item_id: &str,
) -> Result<HashMap<String, MediaInfoSummary>> {
    let iid = item_id.to_string();
    db.with_conn_map(
        move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT mfd.media_file_id, mfd.mediainfo_json
                     FROM media_file_details mfd
                     INNER JOIN media_files mf ON mf.id = mfd.media_file_id
                     WHERE mf.catalog_item_id = ?1 AND mfd.mediainfo_json IS NOT NULL",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            collect_mediainfo_raw_rows(&mut stmt, params![iid])
        },
        |raw| Ok(decode_mediainfo_rows(raw).into_iter().collect()),
    )
    .await
}

impl MediaManager {
    // -------------------------------------------------------------------------
    // MediaInfo Probe Cache (Migration 0020)
    // -------------------------------------------------------------------------

    pub async fn get_media_file_mediainfo(
        &self,
        media_file_id: &str,
    ) -> Result<Option<(MediaInfoSummary, Option<DateTime<Utc>>, Option<String>)>> {
        let fid = media_file_id.to_string();
        self.db
            .with_conn(move |conn| {
                let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint
                         FROM media_file_details WHERE media_file_id = ?1",
                        params![fid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some((json_opt, probed_opt, fp_opt)) = row else {
                    return Ok(None);
                };
                let Some(json_s) = json_opt else {
                    return Ok(None);
                };
                let summary: MediaInfoSummary = serde_json::from_str(&json_s)
                    .map_err(|e| MonarrError::Parse(format!("corrupt mediainfo_json: {e}")))?;
                let probed_at = probed_opt
                    .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                    .map(|d| d.with_timezone(&Utc));
                Ok(Some((summary, probed_at, fp_opt)))
            })
            .await
    }

    pub async fn update_media_file_mediainfo(
        &self,
        media_file_id: &str,
        info: &MediaInfoSummary,
        fingerprint: &str,
    ) -> Result<()> {
        let fid = media_file_id.to_string();
        let json_s = serde_json::to_string(info)
            .map_err(|e| MonarrError::Internal(format!("serialize mediainfo failed: {e}")))?;
        let now_s = Utc::now().to_rfc3339();
        let fp = fingerprint.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO media_file_details
                        (media_file_id, node_ids_json, quality_json, custom_formats_json,
                         languages_json, updated_at, mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint)
                     VALUES (?1, '[]', '{}', '[]', '[]', ?2, ?3, ?2, ?4)
                     ON CONFLICT(media_file_id) DO UPDATE SET
                        mediainfo_json = excluded.mediainfo_json,
                        mediainfo_probed_at = excluded.mediainfo_probed_at,
                        mediainfo_fingerprint = excluded.mediainfo_fingerprint,
                        updated_at = excluded.updated_at",
                    params![fid, now_s, json_s, fp],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn list_unprobed_media_files(&self, limit: usize) -> Result<Vec<MediaFileEntry>> {
        let eff_limit = limit.clamp(1, 500) as i64;
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino,
                                mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                         FROM media_files mf
                         LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                         WHERE COALESCE(mf.superseded, 0) = 0
                           AND (mfd.mediainfo_probed_at IS NULL OR mfd.mediainfo_json IS NULL)
                         ORDER BY mf.imported_at DESC
                         LIMIT ?1",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![eff_limit], |r| {
                        let path_s: String = r.get(2)?;
                        let imp_s: String = r.get(9)?;
                        let imp_at = DateTime::parse_from_rfc3339(&imp_s)
                            .map(|d| d.with_timezone(&Utc))
                            .unwrap_or_else(|_| Utc::now());
                        Ok(MediaFileEntry {
                            id: r.get(0)?,
                            catalog_item_id: r.get(1)?,
                            path: PathBuf::from(path_s),
                            size_bytes: r.get::<_, i64>(3)?.max(0) as u64,
                            dev: r.get::<_, i64>(4)?.max(0) as u64,
                            ino: r.get::<_, i64>(5)?.max(0) as u64,
                            quality_label: r.get(6)?,
                            score: r.get(7)?,
                            source_info_hash: r.get(8)?,
                            imported_at: imp_at,
                        })
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn load_mediainfo_map_for_item(
        &self,
        item_id: &str,
    ) -> Result<HashMap<String, MediaInfoSummary>> {
        load_mediainfo_map_for_item_db(&self.db, item_id).await
    }

    /// Load all cached `MediaInfoSummary` entries in bounded keyset chunks (`CHUNK = 500`),
    /// decoding JSON payloads after releasing the SQLite connection mutex.
    pub async fn load_all_mediainfo_map(&self) -> Result<HashMap<String, MediaInfoSummary>> {
        self.load_mediainfo_map_cursor(None).await
    }

    /// Load cached `MediaInfoSummary` entries scoped to active TV files (`MediaKind::Tv`)
    /// in bounded keyset chunks (`CHUNK = 500`), decoding JSON payloads off-lock.
    pub async fn load_all_tv_mediainfo_map(&self) -> Result<HashMap<String, MediaInfoSummary>> {
        self.load_mediainfo_map_cursor(Some(MediaKind::Tv)).await
    }

    async fn load_mediainfo_map_cursor(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<HashMap<String, MediaInfoSummary>> {
        const CHUNK: i64 = 500;
        let kind_s = kind.map(|k| k.as_str().to_string());
        let mut map = HashMap::new();
        let mut cursor: Option<String> = None;

        loop {
            let cur = cursor.clone();
            let k_opt = kind_s.clone();
            let (batch_len, last_id, decoded) = self
                .db
                .with_conn_map(
                    move |conn| {
                        let sql = match (k_opt.is_some(), cur.is_some()) {
                            (true, true) => {
                                "SELECT mfd.media_file_id, mfd.mediainfo_json
                                 FROM media_file_details mfd
                                 INNER JOIN media_files mf ON mf.id = mfd.media_file_id
                                 INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                                 WHERE c.kind = ?1 AND mf.superseded = 0
                                   AND mfd.mediainfo_json IS NOT NULL
                                   AND mfd.media_file_id > ?2
                                 ORDER BY mfd.media_file_id ASC
                                 LIMIT ?3"
                            }
                            (true, false) => {
                                "SELECT mfd.media_file_id, mfd.mediainfo_json
                                 FROM media_file_details mfd
                                 INNER JOIN media_files mf ON mf.id = mfd.media_file_id
                                 INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                                 WHERE c.kind = ?1 AND mf.superseded = 0
                                   AND mfd.mediainfo_json IS NOT NULL
                                 ORDER BY mfd.media_file_id ASC
                                 LIMIT ?2"
                            }
                            (false, true) => {
                                "SELECT mfd.media_file_id, mfd.mediainfo_json
                                 FROM media_file_details mfd
                                 WHERE mfd.media_file_id > ?1 AND mfd.mediainfo_json IS NOT NULL
                                 ORDER BY mfd.media_file_id ASC
                                 LIMIT ?2"
                            }
                            (false, false) => {
                                "SELECT mfd.media_file_id, mfd.mediainfo_json
                                 FROM media_file_details mfd
                                 WHERE mfd.mediainfo_json IS NOT NULL
                                 ORDER BY mfd.media_file_id ASC
                                 LIMIT ?1"
                            }
                        };
                        let mut stmt = conn
                            .prepare_cached(sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        match (k_opt, cur) {
                            (Some(k), Some(last_id)) => {
                                collect_mediainfo_raw_rows(&mut stmt, params![k, last_id, CHUNK])
                            }
                            (Some(k), None) => {
                                collect_mediainfo_raw_rows(&mut stmt, params![k, CHUNK])
                            }
                            (None, Some(last_id)) => {
                                collect_mediainfo_raw_rows(&mut stmt, params![last_id, CHUNK])
                            }
                            (None, None) => collect_mediainfo_raw_rows(&mut stmt, params![CHUNK]),
                        }
                    },
                    |raw| {
                        let batch_len = raw.len();
                        let last_id = raw.last().map(|(fid, _)| fid.clone());
                        let decoded = decode_mediainfo_rows(raw);
                        Ok((batch_len, last_id, decoded))
                    },
                )
                .await?;

            map.extend(decoded);
            if batch_len < CHUNK as usize {
                break;
            }
            cursor = last_id;
        }

        Ok(map)
    }

    pub async fn probe_and_cache_mediainfo(
        &self,
        media_file_id: &str,
        catalog_item_id: &str,
        kind: MediaKind,
        path: &Path,
        admission: Option<&SharedAdmissionController>,
    ) -> Result<MediaInfoSummary> {
        let path_owned = path.to_path_buf();
        let fp =
            tokio::task::spawn_blocking(move || compute_path_mediainfo_fingerprint(&path_owned))
                .await
                .map_err(|e| MonarrError::Storage(format!("fingerprint task failed: {e}")))??;

        if let Some((cached, _, Some(cached_fp))) =
            self.get_media_file_mediainfo(media_file_id).await?
        {
            if cached_fp == fp {
                return Ok(cached);
            }
        }

        let ffprobe_bin = self.media_cfg().ffprobe_bin;
        let summary = probe_mediainfo_file(path, &ffprobe_bin, admission).await?;
        self.update_media_file_mediainfo(media_file_id, &summary, &fp)
            .await?;
        self.events.publish(MonarrEvent::MediaProbed {
            catalog_item_id: catalog_item_id.to_string(),
            media_file_id: media_file_id.to_string(),
            kind,
            at: Utc::now(),
        });
        Ok(summary)
    }

    pub async fn backfill_unprobed_mediainfo(
        &self,
        batch_limit: usize,
        admission: Option<&SharedAdmissionController>,
    ) -> Result<usize> {
        self.backfill_unprobed_mediainfo_for_kinds(batch_limit, admission, None)
            .await
    }

    pub async fn backfill_unprobed_mediainfo_for_kinds(
        &self,
        batch_limit: usize,
        admission: Option<&SharedAdmissionController>,
        allowed_kinds: Option<&std::collections::HashSet<MediaKind>>,
    ) -> Result<usize> {
        if allowed_kinds.is_some_and(std::collections::HashSet::is_empty) {
            return Ok(0);
        }
        if self.is_stream_deferred() {
            return Ok(0);
        }
        let unprobed = self.list_unprobed_media_files(batch_limit.min(50)).await?;
        let mut probed = 0usize;
        for mf in unprobed {
            if self.is_stream_deferred() {
                break;
            }
            if !mf.path.exists() {
                continue;
            }
            let kind = self
                .db
                .get_catalog_item(&mf.catalog_item_id)
                .await
                .ok()
                .flatten()
                .map(|i| i.kind)
                .unwrap_or(MediaKind::Tv);
            if let Some(allowed) = allowed_kinds {
                if !allowed.contains(&kind) {
                    continue;
                }
            }
            if self
                .probe_and_cache_mediainfo(&mf.id, &mf.catalog_item_id, kind, &mf.path, admission)
                .await
                .is_ok()
            {
                probed += 1;
            }
        }
        Ok(probed)
    }

    // -------------------------------------------------------------------------
    // Generic Import Lists CRUD & Sync Engine (Migration 0020)
    // -------------------------------------------------------------------------

    pub async fn list_import_lists(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<ImportListRecord>> {
        let kind_s = kind.map(|k| k.as_str().to_string());
        self.db
            .with_conn(move |conn| {
                let sql = if kind_s.is_some() {
                    "SELECT id, name, kind, provider, enabled, enable_auto_add, search_on_add,
                            monitor_mode, quality_profile, root_path, tags_json, config_json,
                            vault_secret_key, sync_interval_secs, last_synced_at, last_error,
                            created_at, updated_at
                     FROM import_lists
                     WHERE kind = ?1 OR kind = 'any'
                     ORDER BY name ASC, created_at ASC"
                } else {
                    "SELECT id, name, kind, provider, enabled, enable_auto_add, search_on_add,
                            monitor_mode, quality_profile, root_path, tags_json, config_json,
                            vault_secret_key, sync_interval_secs, last_synced_at, last_error,
                            created_at, updated_at
                     FROM import_lists
                     ORDER BY name ASC, created_at ASC"
                };
                let mut stmt = conn
                    .prepare(sql)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                if let Some(ref k) = kind_s {
                    let rows = stmt
                        .query_map(params![k], map_import_list_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                } else {
                    let rows = stmt
                        .query_map([], map_import_list_row)
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_import_list(&self, id: &str) -> Result<Option<ImportListRecord>> {
        let lid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT id, name, kind, provider, enabled, enable_auto_add, search_on_add,
                            monitor_mode, quality_profile, root_path, tags_json, config_json,
                            vault_secret_key, sync_interval_secs, last_synced_at, last_error,
                            created_at, updated_at
                     FROM import_lists WHERE id = ?1",
                    params![lid],
                    map_import_list_row,
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn upsert_import_list(
        &self,
        req: ImportListUpsertRequest,
    ) -> Result<ImportListRecord> {
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(MonarrError::Parse(
                "import list name cannot be empty".into(),
            ));
        }
        let kind = req.kind.trim().to_ascii_lowercase();
        if !matches!(kind.as_str(), "tv" | "movie" | "any") {
            return Err(MonarrError::Parse(format!(
                "invalid import list kind '{kind}' (expected tv|movie|any)"
            )));
        }
        let provider = req.provider.trim().to_ascii_lowercase();
        if !matches!(
            provider.as_str(),
            "trakt" | "tmdb" | "imdb" | "mdblist" | "plex_watchlist" | "rss" | "stevenlu"
        ) {
            return Err(MonarrError::Parse(format!(
                "unsupported import list provider '{provider}'"
            )));
        }
        let id = req
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let existing = self.get_import_list(&id).await?;
        let now = Utc::now();
        let created_at = existing.as_ref().map(|e| e.created_at).unwrap_or(now);
        let sync_interval_secs = req.sync_interval_secs.unwrap_or(21600).max(300);
        let record = ImportListRecord {
            id: id.clone(),
            name,
            kind,
            provider,
            enabled: req.enabled,
            enable_auto_add: req.enable_auto_add,
            search_on_add: req.search_on_add,
            monitor_mode: if req.monitor_mode.trim().is_empty() {
                "all".to_string()
            } else {
                req.monitor_mode.trim().to_string()
            },
            quality_profile: if req.quality_profile.trim().is_empty() {
                "HD-1080p".to_string()
            } else {
                req.quality_profile.trim().to_string()
            },
            root_path: req.root_path.trim().to_string(),
            tags: req.tags,
            config_json: if req.config_json.is_null() {
                json!({})
            } else {
                req.config_json
            },
            vault_secret_key: req.vault_secret_key.filter(|s| !s.trim().is_empty()),
            sync_interval_secs,
            last_synced_at: existing.as_ref().and_then(|e| e.last_synced_at),
            last_error: existing.and_then(|e| e.last_error),
            created_at,
            updated_at: now,
        };
        let rec_clone = record.clone();
        self.db
            .with_conn(move |conn| {
                let tags_json = serde_json::to_string(&rec_clone.tags).unwrap_or_else(|_| "[]".into());
                let cfg_json =
                    serde_json::to_string(&rec_clone.config_json).unwrap_or_else(|_| "{}".into());
                conn.execute(
                    "INSERT INTO import_lists
                        (id, name, kind, provider, enabled, enable_auto_add, search_on_add,
                         monitor_mode, quality_profile, root_path, tags_json, config_json,
                         vault_secret_key, sync_interval_secs, last_synced_at, last_error,
                         created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        kind = excluded.kind,
                        provider = excluded.provider,
                        enabled = excluded.enabled,
                        enable_auto_add = excluded.enable_auto_add,
                        search_on_add = excluded.search_on_add,
                        monitor_mode = excluded.monitor_mode,
                        quality_profile = excluded.quality_profile,
                        root_path = excluded.root_path,
                        tags_json = excluded.tags_json,
                        config_json = excluded.config_json,
                        vault_secret_key = excluded.vault_secret_key,
                        sync_interval_secs = excluded.sync_interval_secs,
                        updated_at = excluded.updated_at",
                    params![
                        rec_clone.id,
                        rec_clone.name,
                        rec_clone.kind,
                        rec_clone.provider,
                        i64::from(rec_clone.enabled),
                        i64::from(rec_clone.enable_auto_add),
                        i64::from(rec_clone.search_on_add),
                        rec_clone.monitor_mode,
                        rec_clone.quality_profile,
                        rec_clone.root_path,
                        tags_json,
                        cfg_json,
                        rec_clone.vault_secret_key,
                        rec_clone.sync_interval_secs,
                        rec_clone.last_synced_at.map(|d| d.to_rfc3339()),
                        rec_clone.last_error,
                        rec_clone.created_at.to_rfc3339(),
                        rec_clone.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
        Ok(record)
    }

    pub async fn delete_import_list(&self, id: &str) -> Result<bool> {
        let lid = id.to_string();
        self.db
            .with_conn(move |conn| {
                let n = conn
                    .execute("DELETE FROM import_lists WHERE id = ?1", params![lid])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n > 0)
            })
            .await
    }

    pub async fn list_import_list_items(&self, list_id: &str) -> Result<Vec<ImportListItemRecord>> {
        let lid = list_id.to_string();
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT list_id, scheme, external_id, kind, title, year, rank, fetched_at
                         FROM import_list_items
                         WHERE list_id = ?1
                         ORDER BY COALESCE(rank, 999999) ASC, title ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![lid], |r| {
                        let year_i: Option<i64> = r.get(5)?;
                        let rank_i: Option<i64> = r.get(6)?;
                        let fetched_s: String = r.get(7)?;
                        Ok(ImportListItemRecord {
                            list_id: r.get(0)?,
                            scheme: r.get(1)?,
                            external_id: r.get(2)?,
                            kind: r.get(3)?,
                            title: r.get(4)?,
                            year: year_i.and_then(|y| u16::try_from(y).ok()),
                            rank: rank_i.map(|v| v as i32),
                            fetched_at: DateTime::parse_from_rfc3339(&fetched_s)
                                .map(|d| d.with_timezone(&Utc))
                                .unwrap_or_else(|_| Utc::now()),
                        })
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn replace_import_list_items(
        &self,
        list_id: &str,
        items: &[ImportListItemRecord],
    ) -> Result<usize> {
        let lid = list_id.to_string();
        let capped: Vec<ImportListItemRecord> =
            items.iter().take(MAX_IMPORT_LIST_ITEMS).cloned().collect();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "DELETE FROM import_list_items WHERE list_id = ?1",
                    params![lid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut inserted = 0usize;
                {
                    let mut stmt = tx
                        .prepare(
                            "INSERT OR REPLACE INTO import_list_items
                                (list_id, scheme, external_id, kind, title, year, rank, fetched_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for it in &capped {
                        stmt.execute(params![
                            lid,
                            it.scheme,
                            it.external_id,
                            it.kind,
                            it.title,
                            it.year.map(i64::from),
                            it.rank.map(i64::from),
                            it.fetched_at.to_rfc3339(),
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        inserted += 1;
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(inserted)
            })
            .await
    }

    pub async fn record_import_list_run(
        &self,
        run: &ImportListRunRecord,
        last_error: Option<&str>,
    ) -> Result<()> {
        let run_owned = run.clone();
        let err_owned = last_error.map(ToOwned::to_owned);
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "INSERT INTO import_list_runs
                        (id, list_id, status, fetched_count, added_count, excluded_count, error, started_at, finished_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        run_owned.id,
                        run_owned.list_id,
                        run_owned.status,
                        run_owned.fetched_count as i64,
                        run_owned.added_count as i64,
                        run_owned.excluded_count as i64,
                        run_owned.error,
                        run_owned.started_at.to_rfc3339(),
                        run_owned.finished_at.to_rfc3339(),
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "UPDATE import_lists
                     SET last_synced_at = ?2, last_error = ?3, updated_at = ?2
                     WHERE id = ?1",
                    params![
                        run_owned.list_id,
                        run_owned.finished_at.to_rfc3339(),
                        err_owned,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "DELETE FROM import_list_runs
                     WHERE id NOT IN (
                        SELECT id FROM import_list_runs
                        ORDER BY started_at DESC
                        LIMIT ?1
                     )",
                    params![MAX_IMPORT_LIST_RUNS as i64],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    pub async fn list_import_list_runs(
        &self,
        list_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ImportListRunRecord>> {
        let lid = list_id.map(ToOwned::to_owned);
        let eff_limit = limit.clamp(1, MAX_IMPORT_LIST_RUNS) as i64;
        self.db
            .with_conn(move |conn| {
                let mut out = Vec::new();
                if let Some(ref l) = lid {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, list_id, status, fetched_count, added_count, excluded_count, error, started_at, finished_at
                             FROM import_list_runs
                             WHERE list_id = ?1
                             ORDER BY started_at DESC
                             LIMIT ?2",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![l, eff_limit], |r| {
                            let s_at: String = r.get(7)?;
                            let f_at: String = r.get(8)?;
                            Ok(ImportListRunRecord {
                                id: r.get(0)?,
                                list_id: r.get(1)?,
                                status: r.get(2)?,
                                fetched_count: r.get::<_, i64>(3)?.max(0) as usize,
                                added_count: r.get::<_, i64>(4)?.max(0) as usize,
                                excluded_count: r.get::<_, i64>(5)?.max(0) as usize,
                                error: r.get(6)?,
                                started_at: DateTime::parse_from_rfc3339(&s_at)
                                    .map(|d| d.with_timezone(&Utc))
                                    .unwrap_or_else(|_| Utc::now()),
                                finished_at: DateTime::parse_from_rfc3339(&f_at)
                                    .map(|d| d.with_timezone(&Utc))
                                    .unwrap_or_else(|_| Utc::now()),
                            })
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                } else {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, list_id, status, fetched_count, added_count, excluded_count, error, started_at, finished_at
                             FROM import_list_runs
                             ORDER BY started_at DESC
                             LIMIT ?1",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map(params![eff_limit], |r| {
                            let s_at: String = r.get(7)?;
                            let f_at: String = r.get(8)?;
                            Ok(ImportListRunRecord {
                                id: r.get(0)?,
                                list_id: r.get(1)?,
                                status: r.get(2)?,
                                fetched_count: r.get::<_, i64>(3)?.max(0) as usize,
                                added_count: r.get::<_, i64>(4)?.max(0) as usize,
                                excluded_count: r.get::<_, i64>(5)?.max(0) as usize,
                                error: r.get(6)?,
                                started_at: DateTime::parse_from_rfc3339(&s_at)
                                    .map(|d| d.with_timezone(&Utc))
                                    .unwrap_or_else(|_| Utc::now()),
                                finished_at: DateTime::parse_from_rfc3339(&f_at)
                                    .map(|d| d.with_timezone(&Utc))
                                    .unwrap_or_else(|_| Utc::now()),
                            })
                        })
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    for r in rows {
                        out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                    }
                }
                Ok(out)
            })
            .await
    }

    async fn fetch_import_list_candidates(
        &self,
        list: &ImportListRecord,
    ) -> Result<Vec<ImportListCandidate>> {
        let default_kind = match list.kind.as_str() {
            "movie" => MediaKind::Movie,
            _ => MediaKind::Tv,
        };
        let cfg = &list.config_json;
        let url_override = cfg
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let url = match list.provider.as_str() {
            "rss" | "stevenlu" => {
                if let Some(u) = url_override {
                    u.to_string()
                } else if list.provider == "stevenlu" {
                    "https://s3.amazonaws.com/popular-movies/movies.json".to_string()
                } else {
                    return Err(MonarrError::Config(
                        "RSS import list missing config_json.url".into(),
                    ));
                }
            }
            "mdblist" => {
                if let Some(u) = url_override {
                    u.to_string()
                } else if let (Some(user), Some(slug)) = (
                    cfg.get("user").and_then(Value::as_str),
                    cfg.get("slug").and_then(Value::as_str),
                ) {
                    format!("https://mdblist.com/lists/{user}/{slug}/json")
                } else if let Some(list_id) = cfg.get("list_id").and_then(Value::as_str) {
                    format!("https://mdblist.com/lists/{list_id}/json")
                } else {
                    return Err(MonarrError::Config(
                        "MDBList import list missing url or user/slug".into(),
                    ));
                }
            }
            "imdb" => {
                if let Some(u) = url_override {
                    u.to_string()
                } else if let Some(lid) = cfg.get("list_id").and_then(Value::as_str) {
                    format!("https://www.imdb.com/list/{lid}/export")
                } else {
                    return Err(MonarrError::Config(
                        "IMDb import list missing url or list_id".into(),
                    ));
                }
            }
            "tmdb" => {
                if let Some(u) = url_override {
                    u.to_string()
                } else {
                    let api_key = self
                        .media_cfg()
                        .tmdb_api_key
                        .map(|s| s.expose_secret().to_string())
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| MonarrError::Config("TMDB API key not configured".into()))?;
                    let base = self
                        .media_cfg()
                        .tmdb_base_url
                        .unwrap_or_else(|| "https://api.themoviedb.org/3".to_string());
                    let endpoint = cfg.get("endpoint").and_then(Value::as_str).unwrap_or(
                        if default_kind == MediaKind::Tv {
                            "tv/popular"
                        } else {
                            "movie/popular"
                        },
                    );
                    format!(
                        "{}/{}?api_key={api_key}",
                        base.trim_end_matches('/'),
                        endpoint.trim_start_matches('/')
                    )
                }
            }
            "trakt" => {
                if let Some(u) = url_override {
                    u.to_string()
                } else {
                    let endpoint = cfg.get("endpoint").and_then(Value::as_str).unwrap_or(
                        if default_kind == MediaKind::Tv {
                            "shows/trending"
                        } else {
                            "movies/trending"
                        },
                    );
                    format!("https://api.trakt.tv/{}", endpoint.trim_start_matches('/'))
                }
            }
            "plex_watchlist" => url_override
                .unwrap_or("https://discover.provider.plex.tv/library/sections/watchlist/all")
                .to_string(),
            other => {
                return Err(MonarrError::Config(format!(
                    "unsupported import list provider '{other}'"
                )));
            }
        };

        let has_url_override = url_override.is_some();
        let initial_url = monarr_kernel::validate_http_url_with_policy(
            &url,
            monarr_core::IpScopePolicy::PublicOnly,
        )?;
        let trakt_client_id = if list.provider == "trakt" {
            cfg.get("client_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        } else {
            None
        };
        let plex_token = if list.provider == "plex_watchlist" {
            self.media_cfg()
                .plex_token
                .map(|s| s.expose_secret().to_string())
                .filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        let provider = list.provider.clone();
        let resp = monarr_kernel::send_with_ssrf_redirects_with_policy(
            monarr_kernel::HttpClientPool::shared(),
            reqwest::Method::GET,
            &url,
            monarr_core::IpScopePolicy::PublicOnly,
            false,
            monarr_kernel::MAX_SSRF_REDIRECT_HOPS,
            |mut req, is_same_origin| {
                req = req.timeout(Duration::from_secs(15));
                if provider == "plex_watchlist" {
                    req = req.header("Accept", "application/json");
                }
                if should_attach_import_list_credentials(
                    &provider,
                    &initial_url,
                    has_url_override,
                    is_same_origin,
                ) {
                    if let Some(ref cid) = trakt_client_id {
                        req = req
                            .header("trakt-api-version", "2")
                            .header("trakt-api-key", cid);
                    }
                    if let Some(ref tok) = plex_token {
                        req = req.header("X-Plex-Token", tok);
                    }
                }
                req
            },
        )
        .await?;
        let body = read_bounded_http_bytes(resp, MAX_IMPORT_LIST_BODY_BYTES).await?;
        parse_import_list_payload(&list.provider, default_kind, &body)
    }

    pub async fn sync_import_list(
        &self,
        list_id: &str,
        dry_run_override: Option<bool>,
    ) -> Result<ImportListSyncReport> {
        let list = self
            .get_import_list(list_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("import list '{list_id}' not found")))?;
        let started_at = Utc::now();
        match self.fetch_import_list_candidates(&list).await {
            Ok(candidates) => {
                self.sync_import_list_with_candidates(&list, candidates, dry_run_override)
                    .await
            }
            Err(e) => {
                let err_msg = e.to_string();
                let run = ImportListRunRecord {
                    id: Uuid::new_v4().to_string(),
                    list_id: list.id.clone(),
                    status: "error".to_string(),
                    fetched_count: 0,
                    added_count: 0,
                    excluded_count: 0,
                    error: Some(err_msg.clone()),
                    started_at,
                    finished_at: Utc::now(),
                };
                let _ = self.record_import_list_run(&run, Some(&err_msg)).await;
                Err(e)
            }
        }
    }

    pub async fn sync_import_list_with_candidates(
        &self,
        list: &ImportListRecord,
        candidates: Vec<ImportListCandidate>,
        dry_run_override: Option<bool>,
    ) -> Result<ImportListSyncReport> {
        let started_at = Utc::now();
        let fetched_count = candidates.len();
        let rows: Vec<ImportListItemRecord> = candidates
            .iter()
            .take(MAX_IMPORT_LIST_ITEMS)
            .map(|c| ImportListItemRecord {
                list_id: list.id.clone(),
                scheme: c.scheme.clone(),
                external_id: c.external_id.clone(),
                kind: c.kind.as_str().to_string(),
                title: c.title.clone(),
                year: c.year,
                rank: c.rank,
                fetched_at: started_at,
            })
            .collect();
        let stored_count = self.replace_import_list_items(&list.id, &rows).await?;

        let mut added_count = 0usize;
        let mut excluded_count = 0usize;
        let mut skipped_existing = 0usize;
        let mut searched_count = 0usize;
        let dry_run = dry_run_override.unwrap_or(false);

        if list.enable_auto_add {
            let tv_items = self
                .db
                .list_catalog_items(Some(MediaKind::Tv))
                .await
                .unwrap_or_default();
            let mv_items = self
                .db
                .list_catalog_items(Some(MediaKind::Movie))
                .await
                .unwrap_or_default();
            let mut existing_ext: HashSet<(MediaKind, String)> = HashSet::new();
            for it in tv_items.iter().chain(mv_items.iter()) {
                if let Some(ref ext) = it.external_id {
                    existing_ext.insert((it.kind, ext.to_ascii_lowercase()));
                    if let Some((_, val)) = ext.split_once(':') {
                        existing_ext.insert((it.kind, val.to_ascii_lowercase()));
                    }
                }
                for key in ["tvdb_id", "tmdb_id", "imdb_id"] {
                    if let Some(v) = it.metadata_json.get(key) {
                        if let Some(n) = v.as_u64() {
                            existing_ext.insert((it.kind, n.to_string()));
                        } else if let Some(s) = v.as_str() {
                            existing_ext.insert((it.kind, s.to_ascii_lowercase()));
                        }
                    }
                }
            }

            let policy = self.mutation_policy();
            for cand in &candidates {
                if list.kind != "any" && list.kind != cand.kind.as_str() {
                    continue;
                }
                if self
                    .db
                    .is_excluded(cand.kind, &cand.external_id)
                    .await
                    .unwrap_or(false)
                {
                    excluded_count += 1;
                    continue;
                }
                let ext_key = format!("{}:{}", cand.scheme, cand.external_id).to_ascii_lowercase();
                if existing_ext.contains(&(cand.kind, ext_key.clone()))
                    || existing_ext.contains(&(cand.kind, cand.external_id.to_ascii_lowercase()))
                {
                    skipped_existing += 1;
                    continue;
                }
                if dry_run || !policy.allows_kind(cand.kind) {
                    continue;
                }

                let base_root = if list.root_path.trim().is_empty() {
                    self.default_root_for(cand.kind)
                } else {
                    PathBuf::from(list.root_path.trim())
                };
                let item_id = Uuid::new_v4().to_string();
                let mut meta = json!({
                    "root_folder_path": base_root.to_string_lossy(),
                    "import_list_id": list.id,
                });
                if cand.scheme == "tvdb" {
                    if let Ok(n) = cand.external_id.parse::<u64>() {
                        meta["tvdb_id"] = json!(n);
                    }
                } else if cand.scheme == "tmdb" {
                    if let Ok(n) = cand.external_id.parse::<u64>() {
                        meta["tmdb_id"] = json!(n);
                    }
                } else if cand.scheme == "imdb" {
                    meta["imdb_id"] = json!(cand.external_id);
                }

                let now = Utc::now();
                let new_item = CatalogItem {
                    id: item_id.clone(),
                    kind: cand.kind,
                    title: cand.title.clone(),
                    year: cand.year,
                    external_id: Some(format!("{}:{}", cand.scheme, cand.external_id)),
                    monitored: !list.monitor_mode.eq_ignore_ascii_case("none"),
                    quality_profile: list.quality_profile.clone(),
                    root_path: base_root.join(sanitize_folder_name(&cand.title)),
                    status: if list.monitor_mode.eq_ignore_ascii_case("none") {
                        "unmonitored".to_string()
                    } else {
                        "wanted".to_string()
                    },
                    metadata_json: meta,
                    created_at: now,
                    updated_at: now,
                };
                self.db.upsert_catalog_item(&new_item).await?;
                let scheme = ExternalIdScheme::parse(&cand.scheme);
                let _ = self
                    .db
                    .upsert_external_id(&ExternalIdRef {
                        catalog_item_id: item_id.clone(),
                        scheme,
                        value: cand.external_id.clone(),
                    })
                    .await;
                if !list.tags.is_empty() {
                    let _ = self.db.set_item_tags(&item_id, &list.tags).await;
                }
                existing_ext.insert((cand.kind, cand.external_id.to_ascii_lowercase()));
                existing_ext.insert((cand.kind, ext_key));
                added_count += 1;

                self.events.publish(MonarrEvent::CatalogItemAdded {
                    catalog_item_id: item_id.clone(),
                    kind: cand.kind,
                    title: cand.title.clone(),
                    external_id: new_item.external_id.clone(),
                    at: now,
                });

                if list.search_on_add && searched_count < 5 {
                    searched_count += 1;
                    let _ = self
                        .interactive_search(
                            &item_id,
                            InteractiveSearchRequest {
                                node_id: None,
                                season: None,
                                profile: None,
                                user_invoked: Some(false),
                                ..Default::default()
                            },
                        )
                        .await;
                }
            }
        }

        let run = ImportListRunRecord {
            id: Uuid::new_v4().to_string(),
            list_id: list.id.clone(),
            status: "ok".to_string(),
            fetched_count,
            added_count,
            excluded_count,
            error: None,
            started_at,
            finished_at: Utc::now(),
        };
        self.record_import_list_run(&run, None).await?;

        Ok(ImportListSyncReport {
            list_id: list.id.clone(),
            list_name: list.name.clone(),
            status: "ok".to_string(),
            fetched_count,
            stored_count,
            added_count,
            excluded_count,
            skipped_existing,
            searched_count,
            dry_run,
            error: None,
        })
    }

    pub async fn sync_due_import_lists(&self) -> Result<Vec<ImportListSyncReport>> {
        self.sync_due_import_lists_for_kinds(None).await
    }

    pub async fn sync_due_import_lists_for_kinds(
        &self,
        allowed_kinds: Option<&std::collections::HashSet<MediaKind>>,
    ) -> Result<Vec<ImportListSyncReport>> {
        if allowed_kinds.is_some_and(std::collections::HashSet::is_empty) {
            return Ok(Vec::new());
        }
        let lists = self.list_import_lists(None).await?;
        let now = Utc::now();
        let mut reports = Vec::new();
        for list in lists {
            if !list.enabled {
                continue;
            }
            if let Some(allowed) = allowed_kinds {
                let kind_allowed = match list.kind.trim().to_ascii_lowercase().as_str() {
                    "tv" | "series" => allowed.contains(&MediaKind::Tv),
                    "movie" | "movies" => allowed.contains(&MediaKind::Movie),
                    "music" => allowed.contains(&MediaKind::Music),
                    "book" | "books" => allowed.contains(&MediaKind::Book),
                    _ => !allowed.is_empty(),
                };
                if !kind_allowed {
                    continue;
                }
            }
            let due = match list.last_synced_at {
                Some(last) => (now - last).num_seconds() >= list.sync_interval_secs.max(300),
                None => true,
            };
            if !due {
                continue;
            }
            match self.sync_import_list(&list.id, None).await {
                Ok(rep) => reports.push(rep),
                Err(e) => reports.push(ImportListSyncReport {
                    list_id: list.id,
                    list_name: list.name,
                    status: "error".to_string(),
                    fetched_count: 0,
                    stored_count: 0,
                    added_count: 0,
                    excluded_count: 0,
                    skipped_existing: 0,
                    searched_count: 0,
                    dry_run: false,
                    error: Some(e.to_string()),
                }),
            }
        }
        Ok(reports)
    }

    pub async fn list_import_exclusions(
        &self,
        kind: Option<MediaKind>,
    ) -> Result<Vec<ImportExclusionRow>> {
        self.db.list_import_exclusions(kind).await
    }

    pub async fn add_import_exclusion(
        &self,
        kind: MediaKind,
        external_id: &str,
        title: &str,
        year: Option<u16>,
    ) -> Result<ImportExclusionRow> {
        let ext = external_id.trim();
        if ext.is_empty() {
            return Err(MonarrError::Parse(
                "exclusion external_id cannot be empty".into(),
            ));
        }
        let row = ImportExclusionRow {
            id: format!("monarr:ex:{}:{ext}", kind.as_str()),
            kind,
            external_id: ext.to_string(),
            title: title.trim().to_string(),
            year,
            created_at: Utc::now(),
        };
        self.db.upsert_import_exclusion(&row).await?;
        Ok(row)
    }

    pub async fn delete_import_exclusion(&self, id: &str) -> Result<usize> {
        self.db.delete_import_exclusion(id).await
    }

    // -------------------------------------------------------------------------
    // Unified Catalog Delete, File Delete & Option B Shadow Read-Only Gating
    // -------------------------------------------------------------------------

    pub(crate) fn configured_media_roots(&self, kind: MediaKind) -> Vec<PathBuf> {
        let cfg = self.media_cfg();
        let mut roots = vec![
            self.default_root_for(kind),
            cfg.tv_root.clone(),
            cfg.movie_root.clone(),
            cfg.music_root.clone(),
            cfg.book_root.clone(),
        ];
        roots.extend(self.discovery_roots.iter().cloned());
        roots.extend(cfg.discovery_roots.iter().cloned());
        roots.extend(self.storage_media_roots());
        roots
    }

    pub async fn catalog_delete_preview(&self, item_id: &str) -> Result<CatalogDeletePreview> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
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
        let live_transfers = self.transfers.list_transfers().await.unwrap_or_default();

        let paths: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let item_folder = item.root_path.clone();
        let (nlinks, sidecar_count) = tokio::task::spawn_blocking(move || {
            let nl: Vec<u64> = paths
                .into_iter()
                .map(|p| {
                    StorageEngine::inspect_file(&p)
                        .map(|i| i.nlink)
                        .unwrap_or(1)
                })
                .collect();
            let sc = count_folder_sidecars_sync(&item_folder);
            (nl, sc)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("delete preview fs task failed: {e}")))?;

        let mut preview_files = Vec::with_capacity(files.len());
        let mut total_bytes = 0u64;
        let mut reclaimable_bytes = 0u64;
        let mut protected_file_count = 0usize;

        for (mf, nlink) in files.into_iter().zip(nlinks.into_iter()) {
            total_bytes = total_bytes.saturating_add(mf.size_bytes);
            let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
                bindings
                    .iter()
                    .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
            });
            let verdict = build_safety_verdict(nlink, hnr_locked);
            if verdict.safe_to_delete_file {
                reclaimable_bytes = reclaimable_bytes.saturating_add(mf.size_bytes);
            } else {
                protected_file_count += 1;
            }
            preview_files.push(CatalogDeletePreviewFile {
                media_file_id: mf.id,
                path: mf.path.to_string_lossy().to_string(),
                size_bytes: mf.size_bytes,
                nlink,
                hnr_locked,
                safe_to_delete: verdict.safe_to_delete_file,
                reasons: verdict.reasons,
            });
        }

        let mut linked_transfers = Vec::new();
        let mut seen_hashes = HashSet::new();
        for tb in &bindings {
            let h_low = tb.info_hash.to_ascii_lowercase();
            if !seen_hashes.insert(h_low.clone()) {
                continue;
            }
            let live = live_transfers
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&h_low));
            let hnr_locked = tb.hnr_protected || live.is_some_and(|t| t.is_private);
            let verdict = build_safety_verdict(1, hnr_locked);
            linked_transfers.push(CatalogDeletePreviewTransfer {
                info_hash: tb.info_hash.clone(),
                name: live
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| tb.release_title.clone()),
                hnr_locked,
                safe_to_remove: verdict.safe_to_delete_file,
                reasons: verdict.reasons,
            });
        }

        let policy = self.mutation_policy();
        Ok(CatalogDeletePreview {
            catalog_item_id: item.id,
            kind: item.kind,
            title: item.title,
            mutations_locked: !policy.allows_kind(item.kind),
            db_only_allowed: policy.allows_catalog_untrack_only(),
            files: preview_files,
            linked_transfers,
            total_bytes,
            reclaimable_bytes,
            folder_path: Some(item.root_path.to_string_lossy().to_string()),
            sidecar_count,
            protected_file_count,
        })
    }

    pub async fn delete_catalog_item_with_files(
        &self,
        item_id: &str,
        opts: CatalogDeleteOptions,
    ) -> Result<CatalogDeleteReport> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;

        let touches_disk_or_transfers =
            opts.delete_files || opts.delete_empty_folder || opts.remove_transfers;
        let policy = self.mutation_policy();
        if !policy.allows_destructive_delete(item.kind, touches_disk_or_transfers) {
            return Err(MonarrError::Policy(format!(
                "runtime mutations are locked in config; destructive delete for '{}' refused (DB-only untrack allowed)",
                item.title
            )));
        }

        let roots = self.configured_media_roots(item.kind);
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

        let mut transfers_removed = 0usize;
        let mut transfers_skipped_protected = 0usize;
        let mut skipped_reasons = Vec::new();

        if opts.remove_transfers {
            let mut seen = HashSet::new();
            for tb in &bindings {
                let h_low = tb.info_hash.to_ascii_lowercase();
                if !seen.insert(h_low.clone()) {
                    continue;
                }
                if tb.hnr_protected && !opts.force_delete_protected {
                    transfers_skipped_protected += 1;
                    skipped_reasons.push(format!(
                        "transfer {} skipped: private-tracker HnR protection active",
                        tb.info_hash
                    ));
                    continue;
                }
                let del_policy = if opts.force_delete_protected {
                    monarr_core::DeletePolicy::ForceDelete
                } else {
                    monarr_core::DeletePolicy::SafeHardlink
                };
                match self
                    .transfers
                    .control_transfer(
                        &tb.info_hash,
                        monarr_core::TransferAction::Remove,
                        del_policy,
                    )
                    .await
                {
                    Ok(()) => transfers_removed += 1,
                    Err(e) => {
                        transfers_skipped_protected += 1;
                        skipped_reasons
                            .push(format!("transfer {} removal failed: {e}", tb.info_hash));
                    }
                }
            }
        }

        let mut files_deleted = 0usize;
        let mut files_skipped_protected = 0usize;
        let mut sidecars_deleted = 0usize;
        let mut deleted_file_ids = Vec::new();

        if opts.delete_files && !files.is_empty() {
            let file_paths: Vec<PathBuf> = files.iter().map(|mf| mf.path.clone()).collect();
            let nlinks: Vec<u64> = tokio::task::spawn_blocking(move || {
                file_paths
                    .into_iter()
                    .map(|p| {
                        StorageEngine::inspect_file(&p)
                            .map(|i| i.nlink)
                            .unwrap_or(1)
                    })
                    .collect()
            })
            .await
            .unwrap_or_else(|_| vec![1; files.len()]);

            for (mf, nlink) in files.iter().zip(nlinks.into_iter()) {
                let hnr_locked = mf.source_info_hash.as_ref().is_some_and(|h| {
                    bindings
                        .iter()
                        .any(|b| b.info_hash.eq_ignore_ascii_case(h) && b.hnr_protected)
                });
                let verdict = build_safety_verdict(nlink, hnr_locked);
                if !verdict.safe_to_delete_file && !opts.force_delete_protected {
                    files_skipped_protected += 1;
                    skipped_reasons.extend(verdict.reasons);
                    continue;
                }
                let path_clone = mf.path.clone();
                let roots_clone = roots.clone();
                let (removed_file, sc_removed) = tokio::task::spawn_blocking(move || {
                    if !is_path_strictly_inside_roots(&path_clone, &roots_clone) {
                        return (false, 0);
                    }
                    let sc = cleanup_matching_subtitle_sidecars_sync(&path_clone);
                    let ok = if path_clone.exists() {
                        std::fs::remove_file(&path_clone).is_ok()
                    } else {
                        true
                    };
                    (ok, sc)
                })
                .await
                .unwrap_or((false, 0));

                if removed_file {
                    let _ = self.db.remove_inode(&mf.path).await;
                    files_deleted += 1;
                    sidecars_deleted += sc_removed;
                    deleted_file_ids.push(mf.id.clone());
                } else {
                    files_skipped_protected += 1;
                    skipped_reasons.push(format!(
                        "file '{}' refused deletion (outside configured media roots or I/O error)",
                        mf.path.display()
                    ));
                }
            }
        }

        let mut folder_deleted = false;
        if opts.delete_empty_folder {
            let folder = item.root_path.clone();
            let roots_clone = roots.clone();
            let (f_del, sc_del) = tokio::task::spawn_blocking(move || {
                delete_empty_item_folder_sync(&folder, &roots_clone)
            })
            .await
            .unwrap_or((false, 0));
            folder_deleted = f_del;
            sidecars_deleted += sc_del;
        }

        let exclusion = if opts.add_import_exclusion {
            let ext_val = item
                .metadata_json
                .get("tvdb_id")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .map(|v| v.to_string())
                .or_else(|| {
                    item.metadata_json
                        .get("tmdb_id")
                        .and_then(Value::as_u64)
                        .filter(|&v| v > 0)
                        .map(|v| v.to_string())
                })
                .or_else(|| item.external_id.clone());
            ext_val.map(|ext| ImportExclusionRow {
                id: format!("monarr:ex:{}:{ext}", item.kind.as_str()),
                kind: item.kind,
                external_id: ext,
                title: item.title.trim().to_string(),
                year: item.year,
                created_at: Utc::now(),
            })
        } else {
            None
        };
        let exclusion_added = exclusion.is_some();

        let item_id_owned = item.id.clone();
        let kind = item.kind;
        let all_file_ids: Vec<String> = if deleted_file_ids.is_empty() {
            files.iter().map(|f| f.id.clone()).collect()
        } else {
            deleted_file_ids
        };
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let now_s = Utc::now().to_rfc3339();
                if let Some(ref ex) = exclusion {
                    tx.execute(
                        "INSERT OR REPLACE INTO import_exclusions
                            (id, kind, external_id, title, year, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            ex.id,
                            ex.kind.as_str(),
                            ex.external_id,
                            ex.title,
                            ex.year.map(i64::from),
                            ex.created_at.to_rfc3339(),
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                if kind == MediaKind::ChannelFeed {
                    let _ = tx.execute(
                        "UPDATE youtube_channels SET download_enabled = 0, updated_at = ?2 WHERE catalog_item_id = ?1",
                        params![item_id_owned, now_s],
                    );
                    for fid in &all_file_ids {
                        let _ = tx.execute(
                            "UPDATE youtube_videos SET status = 'deleted', media_file_id = NULL, updated_at = ?2 WHERE media_file_id = ?1",
                            params![fid, now_s],
                        );
                    }
                }
                tx.execute(
                    "DELETE FROM compat_id_map WHERE entity_kind = 'item' AND internal_id = ?1",
                    params![item_id_owned],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "DELETE FROM compat_id_map WHERE entity_kind = 'node' AND internal_id IN (SELECT id FROM catalog_nodes WHERE catalog_item_id = ?1)",
                    params![item_id_owned],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "DELETE FROM compat_id_map WHERE entity_kind = 'file' AND internal_id IN (SELECT id FROM media_files WHERE catalog_item_id = ?1)",
                    params![item_id_owned],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.execute(
                    "DELETE FROM catalog_items WHERE id = ?1",
                    params![item_id_owned],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;

        self.events.publish(MonarrEvent::CatalogItemDeleted {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            title: item.title.clone(),
            deleted_files: files_deleted,
            added_exclusion: exclusion_added,
            at: Utc::now(),
        });

        Ok(CatalogDeleteReport {
            catalog_item_id: item.id,
            kind: item.kind,
            title: item.title,
            deleted: true,
            files_deleted,
            files_skipped_protected,
            transfers_removed,
            transfers_skipped_protected,
            sidecars_deleted,
            folder_deleted,
            exclusion_added,
            skipped_reasons,
        })
    }

    pub async fn bulk_delete_catalog_items(
        &self,
        item_ids: &[String],
        opts: CatalogDeleteOptions,
    ) -> Result<BulkDeleteReport> {
        if item_ids.len() > MAX_BULK_ITEMS {
            return Err(MonarrError::Parse(format!(
                "bulk delete capped at {MAX_BULK_ITEMS} items per request (got {})",
                item_ids.len()
            )));
        }
        let mut results = Vec::with_capacity(item_ids.len());
        let mut deleted_count = 0usize;
        let mut failed_count = 0usize;
        for id in item_ids {
            match self.delete_catalog_item_with_files(id, opts.clone()).await {
                Ok(rep) => {
                    deleted_count += 1;
                    results.push(BulkDeleteItemResult {
                        catalog_item_id: id.clone(),
                        ok: true,
                        error: None,
                        report: Some(rep),
                    });
                }
                Err(e) => {
                    failed_count += 1;
                    results.push(BulkDeleteItemResult {
                        catalog_item_id: id.clone(),
                        ok: false,
                        error: Some(e.to_string()),
                        report: None,
                    });
                }
            }
        }
        Ok(BulkDeleteReport {
            requested: item_ids.len(),
            deleted_count,
            failed_count,
            results,
        })
    }

    pub async fn delete_media_file_and_reset_status(
        &self,
        item_id: &str,
        file_id: &str,
        opts: FileDeleteOptions,
    ) -> Result<FileDeleteReport> {
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        if !self
            .mutation_policy()
            .allows_destructive_delete(item.kind, opts.delete_from_disk)
        {
            return Err(MonarrError::Policy(format!(
                "runtime mutations are locked in config; file delete for '{}' refused",
                item.title
            )));
        }
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let mf = files
            .into_iter()
            .find(|f| f.id == file_id)
            .ok_or_else(|| MonarrError::NotFound(format!("media file '{file_id}' not found")))?;
        let old_path_str = mf.path.to_string_lossy().to_string();

        let bindings = self
            .db
            .list_transfer_bindings_for_item(&item.id)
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

        let mut deleted_from_disk = false;
        let mut superseded = false;
        let mut sidecars_deleted = 0usize;
        let mut skipped_protected = false;
        let mut reasons = verdict.reasons.clone();

        if opts.delete_from_disk {
            if verdict.safe_to_delete_file || opts.force_delete_protected {
                let roots = self.configured_media_roots(item.kind);
                let p = mf.path.clone();
                let (ok, sc) = tokio::task::spawn_blocking(move || {
                    if !is_path_strictly_inside_roots(&p, &roots) {
                        return (false, 0);
                    }
                    let sc = cleanup_matching_subtitle_sidecars_sync(&p);
                    let ok = if p.exists() {
                        std::fs::remove_file(&p).is_ok()
                    } else {
                        true
                    };
                    (ok, sc)
                })
                .await
                .unwrap_or((false, 0));
                if ok {
                    let _ = self.db.remove_inode(&mf.path).await;
                    self.db.delete_media_file(&mf.id).await?;
                    deleted_from_disk = true;
                    sidecars_deleted = sc;
                } else {
                    skipped_protected = true;
                    reasons.push("file path outside configured media roots".to_string());
                }
            } else {
                self.db.mark_media_file_superseded(&mf.id).await?;
                superseded = true;
                skipped_protected = true;
            }
        } else {
            self.db.delete_media_file(&mf.id).await?;
            superseded = true;
        }

        // Reconcile episode nodes & item status
        let now = Utc::now();
        if item.kind == MediaKind::Tv {
            let mut nodes = self
                .db
                .list_catalog_nodes(&item.id)
                .await
                .unwrap_or_default();
            let mut dirty = Vec::new();
            for n in &mut nodes {
                if n.node_kind == CatalogNodeKind::Episode
                    && n.domain_meta.get("episode_file_id").and_then(Value::as_str)
                        == Some(mf.id.as_str())
                {
                    if let Some(obj) = n.domain_meta.as_object_mut() {
                        obj.remove("episode_file_id");
                    }
                    n.cutoff_met = false;
                    n.status = if n.monitored {
                        NodeStatus::Wanted
                    } else {
                        NodeStatus::Unmonitored
                    };
                    n.updated_at = now;
                    dirty.push(n.clone());
                }
            }
            if !dirty.is_empty() {
                let _ = self.db.upsert_catalog_nodes_batch(&dirty).await;
            }
            let next_status = {
                #[cfg(feature = "tv")]
                {
                    SonarrDomain::compute_tv_item_status(&nodes, item.monitored, now).to_string()
                }
                #[cfg(not(feature = "tv"))]
                {
                    if nodes.iter().any(|n| n.status == NodeStatus::Available) {
                        "partial".to_string()
                    } else if item.monitored {
                        "wanted".to_string()
                    } else {
                        "unmonitored".to_string()
                    }
                }
            };
            if item.status != next_status {
                item.status = next_status;
                item.updated_at = now;
                let _ = self.db.upsert_catalog_item(&item).await;
            }
        } else {
            let remaining = self
                .db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap_or_default();
            if remaining.is_empty() {
                let next_status = if item.monitored {
                    "wanted".to_string()
                } else {
                    "unmonitored".to_string()
                };
                if item.status != next_status {
                    item.status = next_status;
                    item.updated_at = now;
                    let _ = self.db.upsert_catalog_item(&item).await;
                }
            }
        }

        if deleted_from_disk || superseded {
            self.events.publish(MonarrEvent::MediaFileDeleted {
                catalog_item_id: item.id.clone(),
                media_file_id: mf.id.clone(),
                old_path: old_path_str,
                replaced_by_upgrade: false,
                at: now,
            });
        }

        Ok(FileDeleteReport {
            catalog_item_id: item.id,
            media_file_id: mf.id,
            deleted_from_disk,
            superseded,
            sidecars_deleted,
            skipped_protected,
            reasons,
            item_status_after: item.status,
        })
    }

    // -------------------------------------------------------------------------
    // A-Z Wall Projection & Delay/Release/Quality/CF Profile CRUD Helpers
    // -------------------------------------------------------------------------

    pub async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Vec<CatalogWallItem>> {
        let items = self.db.list_catalog_items(Some(kind)).await?;
        let tags_map = self.db.list_all_item_tags().await.unwrap_or_default();
        let nodes = self
            .db
            .list_catalog_nodes_for_kind(kind)
            .await
            .unwrap_or_default();
        let mut ep_counts: HashMap<String, (usize, usize)> = HashMap::new();
        for n in nodes {
            if n.node_kind == CatalogNodeKind::Episode {
                let e = ep_counts.entry(n.catalog_item_id).or_insert((0, 0));
                e.1 += 1;
                if n.status == NodeStatus::Available {
                    e.0 += 1;
                }
            }
        }
        let mut wall: Vec<CatalogWallItem> = items
            .into_iter()
            .map(|it| {
                let sort_title = strip_sort_article(&it.title);
                let alpha_bucket = alpha_bucket_for_sort_title(&sort_title);
                let poster_url = it
                    .metadata_json
                    .get("poster_url")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let (avail, total) = ep_counts.get(&it.id).copied().unwrap_or((0, 0));
                CatalogWallItem {
                    id: it.id.clone(),
                    kind: it.kind,
                    title: it.title,
                    sort_title,
                    alpha_bucket,
                    year: it.year,
                    status: it.status,
                    monitored: it.monitored,
                    poster_url,
                    quality_profile: it.quality_profile,
                    tags: tags_map.get(&it.id).cloned().unwrap_or_default(),
                    episode_file_count: avail,
                    total_episode_count: total,
                    media_info_badges: Vec::new(),
                }
            })
            .collect();
        wall.sort_by(|a, b| {
            a.sort_title
                .to_ascii_lowercase()
                .cmp(&b.sort_title.to_ascii_lowercase())
                .then_with(|| a.year.cmp(&b.year))
        });
        Ok(wall)
    }

    pub async fn upsert_delay_profile_record(
        &self,
        row: &DelayProfileRow,
    ) -> Result<DelayProfileRow> {
        self.ensure_domain_mutation_allowed(row.kind, "upsert_delay_profile")?;
        self.db.upsert_delay_profile(row).await?;
        Ok(row.clone())
    }

    pub async fn delete_delay_profile_record(&self, id: &str) -> Result<usize> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "delete_delay_profile")?;
        let pid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM delay_profiles WHERE id = ?1", params![pid])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn upsert_release_profile_record(
        &self,
        row: &ReleaseProfileRow,
    ) -> Result<ReleaseProfileRow> {
        self.ensure_domain_mutation_allowed(row.kind, "upsert_release_profile")?;
        self.db.upsert_release_profile(row).await?;
        Ok(row.clone())
    }

    pub async fn delete_release_profile_record(&self, id: &str) -> Result<usize> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "delete_release_profile")?;
        let pid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM release_profiles WHERE id = ?1", params![pid])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn delete_quality_profile_record(&self, id: &str) -> Result<usize> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "delete_quality_profile")?;
        let pid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM quality_profiles WHERE id = ?1", params![pid])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }

    pub async fn delete_custom_format_record(&self, id: &str) -> Result<usize> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "delete_custom_format")?;
        let cid = id.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM custom_formats WHERE id = ?1", params![cid])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
    }
}

#[cfg(feature = "tv")]
impl MediaManager {
    pub async fn update_tv_series(
        &self,
        item_id: &str,
        patch: TvSeriesEditPatch,
    ) -> Result<CatalogItem> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "update_tv_series")?;
        let mut item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("series '{item_id}' not found")))?;
        if item.kind != MediaKind::Tv {
            return Err(MonarrError::Config(format!(
                "catalog item '{item_id}' is {}, not tv",
                item.kind.as_str()
            )));
        }

        if let Some(mon) = patch.monitored {
            item.monitored = mon;
        }
        if let Some(ref qp) = patch.quality_profile {
            let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;
            let resolved = profiles
                .iter()
                .find(|p| p.id == *qp || p.name.eq_ignore_ascii_case(qp))
                .map(|p| p.name.clone())
                .unwrap_or_else(|| qp.trim().to_string());
            if !resolved.is_empty() {
                item.quality_profile = resolved;
            }
        }
        if let Some(ref rp) = patch.root_path {
            let trimmed = rp.trim();
            if !trimmed.is_empty() {
                let target_root = PathBuf::from(trimmed);
                let target_item_path = target_root.join(sanitize_folder_name(&item.title));
                self.validate_compat_media_paths(MediaKind::Tv, &target_root, &target_item_path)
                    .await?;
                if !item.metadata_json.is_object() {
                    item.metadata_json = json!({});
                }
                if let Some(obj) = item.metadata_json.as_object_mut() {
                    obj.insert("root_folder_path".to_string(), json!(trimmed));
                }
                item.root_path = target_item_path;
            }
        }
        if !item.metadata_json.is_object() {
            item.metadata_json = json!({});
        }
        if let Some(obj) = item.metadata_json.as_object_mut() {
            if let Some(ref st) = patch.series_type {
                let norm = match SeriesType::parse(st) {
                    SeriesType::Daily => "daily",
                    SeriesType::Anime => "anime",
                    SeriesType::Standard => "standard",
                };
                obj.insert("series_type".to_string(), json!(norm));
            }
            if let Some(sf) = patch.season_folder {
                obj.insert("season_folder".to_string(), json!(sf));
            }
            if let Some(usn) = patch.use_scene_numbering {
                obj.insert("use_scene_numbering".to_string(), json!(usn));
            }
            if let Some(ref mni) = patch.monitor_new_items {
                let norm = if mni.trim().eq_ignore_ascii_case("none") {
                    "none"
                } else {
                    "all"
                };
                obj.insert("monitor_new_items".to_string(), json!(norm));
            }
            if let Some(ms) = patch.monitor_specials {
                obj.insert("monitor_specials".to_string(), json!(ms));
            }
        }

        item.updated_at = Utc::now();
        self.db.upsert_catalog_item(&item).await?;
        if let Some(ref tags) = patch.tags {
            self.db.set_item_tags(&item.id, tags).await?;
        }
        Ok(item)
    }

    pub async fn bulk_edit_tv_series(&self, req: TvBulkEditRequest) -> Result<BulkEditReport> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "bulk_edit_tv_series")?;
        if req.item_ids.len() > MAX_BULK_ITEMS {
            return Err(MonarrError::Parse(format!(
                "bulk edit capped at {MAX_BULK_ITEMS} items per request"
            )));
        }
        let mut updated_count = 0usize;
        let mut failed_count = 0usize;
        let mut errors = BTreeMap::new();
        for id in &req.item_ids {
            let mut tags_next = None;
            if !req.add_tags.is_empty() || !req.remove_tags.is_empty() {
                let mut current = self.db.list_item_tags(id).await.unwrap_or_default();
                for t in &req.add_tags {
                    if !current.iter().any(|c| c.eq_ignore_ascii_case(t)) {
                        current.push(t.clone());
                    }
                }
                current.retain(|c| !req.remove_tags.iter().any(|r| r.eq_ignore_ascii_case(c)));
                tags_next = Some(current);
            }
            let patch = TvSeriesEditPatch {
                monitored: req.monitored,
                quality_profile: req.quality_profile.clone(),
                root_path: req.root_path.clone(),
                tags: tags_next,
                series_type: req.series_type.clone(),
                season_folder: req.season_folder,
                ..Default::default()
            };
            match self.update_tv_series(id, patch).await {
                Ok(_) => updated_count += 1,
                Err(e) => {
                    failed_count += 1;
                    errors.insert(id.clone(), e.to_string());
                }
            }
        }
        Ok(BulkEditReport {
            requested: req.item_ids.len(),
            updated_count,
            failed_count,
            errors,
        })
    }

    pub async fn set_tv_season_monitored(
        &self,
        item_id: &str,
        season_number: i32,
        monitored: bool,
    ) -> Result<Value> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "set_tv_season_monitored")?;
        let item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("series '{item_id}' not found")))?;
        let mut nodes = self.db.list_catalog_nodes(&item.id).await?;
        let now = Utc::now();
        let mut updated_nodes = Vec::new();
        for mut n in nodes.drain(..) {
            if n.index_number == Some(season_number) {
                n.monitored = monitored;
                if !monitored && n.status == NodeStatus::Wanted {
                    n.status = NodeStatus::Unmonitored;
                } else if monitored && n.status == NodeStatus::Unmonitored {
                    n.status = NodeStatus::Wanted;
                }
                n.updated_at = now;
                updated_nodes.push(n);
            }
        }
        if !updated_nodes.is_empty() {
            self.db.upsert_catalog_nodes_batch(&updated_nodes).await?;
        }
        Ok(json!({
            "item_id": item_id,
            "season_number": season_number,
            "monitored": monitored,
            "nodes_updated": updated_nodes.len(),
        }))
    }

    /// Season-scoped TV provisioning contract consumed by `seerr-planner` (`RequestCatalogProvisioner`).
    /// Additively monitors requested seasons without unmonitoring already-monitored seasons.
    pub async fn provision_tv_request(&self, req: ProvisionTvRequest) -> Result<ProvisionTvResult> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "provision_tv_request")?;
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let existing = items.into_iter().find(|it| {
            req.tvdb_id.is_some_and(|tid| {
                it.metadata_json.get("tvdb_id").and_then(Value::as_u64) == Some(tid)
            }) || req.tmdb_id.is_some_and(|tid| {
                it.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tid)
            }) || (!req.title.trim().is_empty() && it.title.eq_ignore_ascii_case(req.title.trim()))
        });

        let (item, created) = if let Some(mut it) = existing {
            if !it.monitored {
                it.monitored = true;
                it.updated_at = Utc::now();
                self.db.upsert_catalog_item(&it).await?;
            }
            (it, false)
        } else {
            let root = req
                .root_path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| self.default_root_for(MediaKind::Tv));
            let now = Utc::now();
            let id = req
                .tvdb_id
                .map(|tid| format!("sonarr:{tid}"))
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let new_item = CatalogItem {
                id: id.clone(),
                kind: MediaKind::Tv,
                title: req.title.trim().to_string(),
                year: req.year,
                external_id: req.tvdb_id.map(|tid| format!("tvdb:{tid}")),
                monitored: true,
                quality_profile: req
                    .quality_profile
                    .clone()
                    .unwrap_or_else(|| "HD-1080p".to_string()),
                root_path: root.join(sanitize_folder_name(&req.title)),
                status: "wanted".to_string(),
                metadata_json: json!({
                    "tvdb_id": req.tvdb_id,
                    "tmdb_id": req.tmdb_id,
                    "imdb_id": req.imdb_id,
                    "root_folder_path": root.to_string_lossy(),
                }),
                created_at: now,
                updated_at: now,
            };
            self.db.upsert_catalog_item(&new_item).await?;
            if let Some(tid) = req.tvdb_id {
                let _ = self
                    .db
                    .upsert_external_id(&ExternalIdRef {
                        catalog_item_id: id.clone(),
                        scheme: ExternalIdScheme::Tvdb,
                        value: tid.to_string(),
                    })
                    .await;
            }
            if let Some(tid) = req.tmdb_id {
                let _ = self
                    .db
                    .upsert_external_id(&ExternalIdRef {
                        catalog_item_id: id.clone(),
                        scheme: ExternalIdScheme::Tmdb,
                        value: tid.to_string(),
                    })
                    .await;
            }
            let _ = self.refresh_single_tv_show_tvmaze(&new_item).await;
            (new_item, true)
        };

        let mut nodes = self.db.list_catalog_nodes(&item.id).await?;
        let requested_set: HashSet<i32> = req.seasons.iter().copied().collect();
        let now = Utc::now();
        let mut dirty = Vec::new();
        for n in &mut nodes {
            if n.index_number.is_some_and(|s| requested_set.contains(&s)) && !n.monitored {
                n.monitored = true;
                if n.status == NodeStatus::Unmonitored {
                    n.status = NodeStatus::Wanted;
                }
                n.updated_at = now;
                dirty.push(n.clone());
            }
        }
        if !dirty.is_empty() {
            self.db.upsert_catalog_nodes_batch(&dirty).await?;
        }

        let mut immediate_searched_seasons = Vec::new();
        let mut queued_for_hunt_seasons = Vec::new();
        let mut grabbed_count = 0usize;
        if req.search_now {
            for (idx, &s) in req.seasons.iter().enumerate() {
                if idx < 3 {
                    immediate_searched_seasons.push(s);
                    let s_node_id = nodes
                        .iter()
                        .find(|n| {
                            matches!(
                                n.node_kind,
                                CatalogNodeKind::Season | CatalogNodeKind::Special
                            ) && n.index_number == Some(s)
                        })
                        .map(|n| n.id.clone());
                    if let Ok(res) = self.sonarr_compat_search_item(&item.id, s_node_id).await {
                        if res.get("grabbed").and_then(Value::as_bool) == Some(true) {
                            grabbed_count += 1;
                        }
                    }
                } else {
                    queued_for_hunt_seasons.push(s);
                }
            }
        }

        Ok(ProvisionTvResult {
            catalog_item_id: item.id,
            created,
            monitored_seasons: req.seasons,
            immediate_searched_seasons,
            queued_for_hunt_seasons,
            grabbed_count,
        })
    }

    /// Bounded backlog hunter executing real `SonarrDomain::build_sonarr_search_queries`
    /// with `IndexerSearchIntent::BacklogHunt` (protecting BTN's interactive reserve) and
    /// grouping `>=3` missing episodes in a season into a single season-pack hunt.
    pub async fn run_tv_backlog_hunt(
        &self,
        batch_limit: usize,
        dry_run_override: Option<bool>,
    ) -> Result<TvBacklogHuntReport> {
        static HUNT_COOLDOWNS: OnceLock<Mutex<HashMap<String, DateTime<Utc>>>> = OnceLock::new();
        let dry_run = dry_run_override.unwrap_or_else(|| self.media_cfg().tv_automation_dry_run);
        if !dry_run {
            self.ensure_domain_mutation_allowed(MediaKind::Tv, "run_tv_backlog_hunt")?;
        }

        let now = Utc::now();
        let eff_limit = batch_limit.clamp(1, 50);
        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let canary_ids = self.media_cfg().tv_canary_item_ids;
        let canary_only = !canary_ids.is_empty();

        let all_scene = self.db.list_scene_mappings(None).await.unwrap_or_default();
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
        let custom_formats = self.load_custom_formats_for(MediaKind::Tv).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Tv).await;
        let release_profiles = self.load_release_profiles_for(MediaKind::Tv).await;

        let mut targets_considered = 0usize;
        let mut searched_count = 0usize;
        let mut grabbed_count = 0usize;
        let mut skipped_cooldown = 0usize;
        let mut errors = BTreeMap::new();

        for item in items
            .into_iter()
            .filter(|i| i.monitored && (!canary_only || canary_ids.contains(&i.id)))
        {
            if searched_count >= eff_limit {
                break;
            }
            let nodes = self
                .db
                .list_catalog_nodes(&item.id)
                .await
                .unwrap_or_default();
            let hunt_targets = SonarrDomain::group_missing_episodes_for_hunt(&nodes, now);
            if hunt_targets.is_empty() {
                continue;
            }
            let ids = self
                .db
                .list_external_ids(&item.id)
                .await
                .unwrap_or_default();
            let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
            let profile = self
                .resolve_arr_quality_profile(MediaKind::Tv, &item.quality_profile)
                .await;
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
            let (existing_by_node, queue_by_node) =
                Self::build_tv_item_snapshots(&item.id, &files, &file_details, &all_bindings);

            for target in hunt_targets {
                if searched_count >= eff_limit {
                    break;
                }
                targets_considered += 1;
                let (cooldown_key, target_node_ref) = match &target {
                    TvHuntTarget::SeasonPack {
                        season_number,
                        season_node_id,
                        ..
                    } => (
                        format!("{}:s{season_number:02}", item.id),
                        season_node_id
                            .as_ref()
                            .and_then(|nid| nodes.iter().find(|n| &n.id == nid)),
                    ),
                    TvHuntTarget::Episode { node_id, .. } => {
                        (node_id.clone(), nodes.iter().find(|n| &n.id == node_id))
                    }
                };

                {
                    let map = HUNT_COOLDOWNS.get_or_init(|| Mutex::new(HashMap::new()));
                    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
                    guard.retain(|_, ts| (now - *ts) < ChronoDuration::hours(24));
                    if guard.contains_key(&cooldown_key) {
                        skipped_cooldown += 1;
                        continue;
                    }
                    if guard.len() >= 2048 {
                        if let Some(oldest_k) = guard
                            .iter()
                            .min_by_key(|(_, ts)| *ts)
                            .map(|(k, _)| k.clone())
                        {
                            guard.remove(&oldest_k);
                        }
                    }
                    guard.insert(cooldown_key.clone(), now);
                }

                let queries = SonarrDomain::build_sonarr_search_queries(
                    &item,
                    target_node_ref,
                    &ids,
                    &all_scene,
                );
                let mut candidates = Vec::new();
                for q in &queries {
                    let rep = self
                        .indexers
                        .search_with_intent(q, IndexerSearchIntent::BacklogHunt)
                        .await;
                    candidates.extend(rep.results);
                    if !candidates.is_empty() {
                        break;
                    }
                }
                searched_count += 1;

                let decisions = SonarrDomain::evaluate_sonarr_candidates(
                    &item,
                    &nodes,
                    target_node_ref,
                    &candidates,
                    &profile,
                    &custom_formats,
                    &delay_profile,
                    &release_profiles,
                    &all_scene,
                    &item_tags,
                    &bl_hashes,
                    &bl_titles,
                    &existing_by_node,
                    &queue_by_node,
                    false,
                );
                if let Some(best) = decisions.into_iter().find(|d| d.decision.approved) {
                    if !dry_run {
                        let eval = score_explanation_from_sonarr_decision(
                            &best.candidate.title,
                            &best.decision,
                            &profile,
                        );
                        match self
                            .grab_candidate_for_item(
                                &item.id,
                                best.target_node_ids,
                                &best.candidate,
                                &eval,
                                Some(self.media_cfg().tv_download_category),
                            )
                            .await
                        {
                            Ok(_) => grabbed_count += 1,
                            Err(e) => {
                                errors.insert(cooldown_key, e.to_string());
                            }
                        }
                    }
                }
            }
        }

        Ok(TvBacklogHuntReport {
            dry_run,
            targets_considered,
            searched_count,
            grabbed_count,
            skipped_cooldown,
            errors,
        })
    }

    /// Handle `MonarrEvent::TransferFailed` for TV items: blocklist the failed release
    /// and run at most 2 bounded replacement searches per `(catalog_item_id, node_id)` per 24h.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_tv_transfer_failed(
        &self,
        info_hash: &str,
        catalog_item_id: Option<&str>,
        node_ids: &[String],
        release_title: &str,
        reason: &str,
        should_blocklist: bool,
        already_blocklisted: bool,
        auto_retry: bool,
    ) -> Result<Value> {
        let mut blocklisted_now = false;
        if should_blocklist && !already_blocklisted {
            let entry = BlocklistEntryRow {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: catalog_item_id.map(ToOwned::to_owned),
                node_ids: node_ids.to_vec(),
                source_title: release_title.to_string(),
                info_hash: Some(info_hash.to_ascii_lowercase()),
                protocol: "torrent".to_string(),
                indexer: None,
                quality_json: json!({}),
                languages_json: json!([]),
                message: Some(reason.to_string()),
                created_at: Utc::now(),
            };
            let _ = self.db.insert_blocklist_entry(&entry).await;
            let _ = self
                .db
                .mark_transfer_binding_blocklisted(info_hash, reason)
                .await;
            blocklisted_now = true;
        }

        let mut retried_nodes = 0usize;
        let mut skipped_cap = 0usize;
        let mut grabbed = 0usize;

        if auto_retry && self.mutation_policy().allows_kind(MediaKind::Tv) {
            if let Some(cid) = catalog_item_id {
                let target_nodes: Vec<String> = if node_ids.is_empty() {
                    self.db
                        .list_catalog_nodes(cid)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|n| {
                            n.node_kind == CatalogNodeKind::Episode
                                && n.monitored
                                && n.status != NodeStatus::Available
                        })
                        .take(1)
                        .map(|n| n.id)
                        .collect()
                } else {
                    node_ids.to_vec()
                };

                let now = Utc::now();
                for nid in target_nodes {
                    let allowed = {
                        let tracker =
                            TV_FAILED_RETRY_TRACKER.get_or_init(|| Mutex::new(HashMap::new()));
                        let mut guard = tracker.lock().unwrap_or_else(|e| e.into_inner());
                        guard.retain(|_, times| {
                            times.retain(|t| (now - *t) < ChronoDuration::hours(24));
                            !times.is_empty()
                        });
                        if guard.len() >= 1024 {
                            if let Some(k) = guard.keys().next().cloned() {
                                guard.remove(&k);
                            }
                        }
                        let times = guard.entry((cid.to_string(), nid.clone())).or_default();
                        if times.len() >= 2 {
                            false
                        } else {
                            times.push(now);
                            true
                        }
                    };
                    if !allowed {
                        skipped_cap += 1;
                        continue;
                    }
                    retried_nodes += 1;
                    if let Ok(res) = self.sonarr_compat_search_item(cid, Some(nid)).await {
                        if res.get("grabbed").and_then(Value::as_bool) == Some(true) {
                            grabbed += 1;
                        }
                    }
                }
            }
        }

        Ok(json!({
            "info_hash": info_hash,
            "blocklisted_now": blocklisted_now,
            "retried_nodes": retried_nodes,
            "skipped_cap": skipped_cap,
            "grabbed": grabbed,
        }))
    }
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
                ..TransferInfo::default()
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
        let plex_app = Router::new()
            .route(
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
                ..TransferInfo::default()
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
        assert!(db
            .get_catalog_item("sonarr:399999")
            .await
            .unwrap()
            .is_none());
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

    #[tokio::test]
    async fn import_lists_honor_import_exclusions_and_auto_add_false_and_caps() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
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

        // Provider payload parsing across Trakt/TMDB/MDBList/Plex/RSS/IMDb
        let trakt = br#"[{"show":{"title":"The Bear","year":2022,"ids":{"tvdb":403294,"imdb":"tt14452776"}}}]"#;
        let parsed_trakt = parse_import_list_payload("trakt", MediaKind::Tv, trakt).unwrap();
        assert_eq!(parsed_trakt.len(), 1);
        assert_eq!(parsed_trakt[0].scheme, "tvdb");
        assert_eq!(parsed_trakt[0].external_id, "403294");

        let plex = br#"{"MediaContainer":{"Metadata":[{"title":"Andor","year":2022,"type":"show","Guid":[{"id":"tvdb://399999"}]}]}}"#;
        let parsed_plex = parse_import_list_payload("plex_watchlist", MediaKind::Tv, plex).unwrap();
        assert_eq!(parsed_plex[0].external_id, "399999");

        // Upsert import list with enable_auto_add = false (Kometa chart-only mode)
        let chart_list = mgr
            .upsert_import_list(ImportListUpsertRequest {
                id: Some("chart-1".into()),
                name: "Trending Chart".into(),
                kind: "tv".into(),
                provider: "trakt".into(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".into(),
                quality_profile: "HD-1080p".into(),
                root_path: tv_root.to_string_lossy().to_string(),
                tags: vec!["chart".into()],
                config_json: json!({}),
                vault_secret_key: None,
                sync_interval_secs: Some(3600),
            })
            .await
            .unwrap();
        let rep_chart = mgr
            .sync_import_list_with_candidates(&chart_list, parsed_trakt.clone(), None)
            .await
            .unwrap();
        assert_eq!(rep_chart.stored_count, 1);
        assert_eq!(rep_chart.added_count, 0);
        assert!(mgr
            .list_items(Some(MediaKind::Tv))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            mgr.list_import_list_items("chart-1").await.unwrap().len(),
            1
        );

        // Exclusion blocks auto-add while non-excluded candidate is added
        mgr.add_import_exclusion(MediaKind::Tv, "399999", "Andor", Some(2022))
            .await
            .unwrap();
        let auto_list = mgr
            .upsert_import_list(ImportListUpsertRequest {
                id: Some("auto-1".into()),
                name: "Auto List".into(),
                kind: "tv".into(),
                provider: "trakt".into(),
                enabled: true,
                enable_auto_add: true,
                search_on_add: false,
                monitor_mode: "all".into(),
                quality_profile: "HD-1080p".into(),
                root_path: tv_root.to_string_lossy().to_string(),
                tags: vec!["auto".into()],
                config_json: json!({}),
                vault_secret_key: None,
                sync_interval_secs: Some(3600),
            })
            .await
            .unwrap();
        let combined = vec![parsed_plex[0].clone(), parsed_trakt[0].clone()];
        let rep_auto = mgr
            .sync_import_list_with_candidates(&auto_list, combined, None)
            .await
            .unwrap();
        assert_eq!(rep_auto.excluded_count, 1);
        assert_eq!(rep_auto.added_count, 1);
        let tv_items = mgr.list_items(Some(MediaKind::Tv)).await.unwrap();
        assert_eq!(tv_items.len(), 1);
        assert_eq!(tv_items[0].title, "The Bear");

        // Verify <= 100 run history pruning & delete
        for i in 0..105 {
            let run = ImportListRunRecord {
                id: format!("run-{i:03}"),
                list_id: "auto-1".into(),
                status: "ok".into(),
                fetched_count: 1,
                added_count: 0,
                excluded_count: 0,
                error: None,
                started_at: Utc::now() + Duration::seconds(i),
                finished_at: Utc::now() + Duration::seconds(i),
            };
            mgr.record_import_list_run(&run, None).await.unwrap();
        }
        let runs = mgr.list_import_list_runs(None, 200).await.unwrap();
        assert_eq!(runs.len(), MAX_IMPORT_LIST_RUNS);
        assert!(mgr.delete_import_list("chart-1").await.unwrap());
    }

    #[tokio::test]
    async fn mediainfo_cache_and_ffprobe_parser_and_fingerprint_invalidation() {
        let ffprobe_sample = br#"{
            "format": { "format_name": "matroska,webm", "duration": "3245.5" },
            "streams": [
                {
                    "index": 0, "codec_type": "video", "codec_name": "hevc",
                    "width": 3840, "height": 2160, "pix_fmt": "yuv420p10le",
                    "avg_frame_rate": "24000/1001", "bit_rate": "18000000",
                    "color_transfer": "smpte2084", "color_primaries": "bt2020",
                    "side_data_list": [{ "side_data_type": "DOVI configuration record" }]
                },
                {
                    "index": 1, "codec_type": "audio", "codec_name": "truehd",
                    "profile": "Dolby TrueHD + Dolby Atmos", "channels": 8,
                    "channel_layout": "7.1", "sample_rate": "48000",
                    "disposition": { "default": 1 },
                    "tags": { "language": "eng", "title": "TrueHD Atmos 7.1" }
                },
                {
                    "index": 2, "codec_type": "subtitle", "codec_name": "subrip",
                    "disposition": { "default": 0, "forced": 0, "hearing_impaired": 1 },
                    "tags": { "language": "eng", "title": "English SDH" }
                }
            ]
        }"#;
        let parsed = parse_ffprobe_json(ffprobe_sample).unwrap();
        assert_eq!(parsed.container.as_deref(), Some("matroska"));
        assert_eq!(parsed.video_codec.as_deref(), Some("x265"));
        assert_eq!(parsed.video_bit_depth, Some(10));
        assert_eq!(parsed.video_dynamic_range.as_deref(), Some("HDR"));
        assert_eq!(parsed.video_dynamic_range_type.as_deref(), Some("DV HDR10"));
        assert_eq!(parsed.audio_codec.as_deref(), Some("TRUEHD"));
        assert_eq!(parsed.audio_channels.as_deref(), Some("7.1"));
        assert!(parsed.audio_atmos);
        assert_eq!(parsed.subtitle_languages, vec!["eng".to_string()]);
        assert!(parsed.subtitle_tracks[0].hearing_impaired);

        // Cache hit & invalidation on DB + header fallback
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mkv_path = dir.path().join("sample.mkv");
        let mut mkv_bytes = vec![0x1A, 0x45, 0xDF, 0xA3];
        mkv_bytes.extend_from_slice(b"V_MPEGH/ISO/HEVC_A_EAC3");
        std::fs::write(&mkv_path, &mkv_bytes).unwrap();

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().to_path_buf(),
                ffprobe_bin: "monarr-nonexistent-ffprobe-binary".into(),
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
            id: "tv-mi".into(),
            kind: MediaKind::Tv,
            title: "ProbeShow".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("ProbeShow"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-mi-1".into(),
            catalog_item_id: "tv-mi".into(),
            path: mkv_path.clone(),
            size_bytes: mkv_bytes.len() as u64,
            dev: 0,
            ino: 0,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        assert_eq!(mgr.list_unprobed_media_files(10).await.unwrap().len(), 1);

        let probed = mgr
            .probe_and_cache_mediainfo("mf-mi-1", "tv-mi", MediaKind::Tv, &mkv_path, None)
            .await
            .unwrap();
        assert_eq!(probed.probe_source, "container_header");
        assert_eq!(probed.video_codec.as_deref(), Some("x265"));
        assert_eq!(probed.audio_codec.as_deref(), Some("EAC3"));
        assert!(mgr.list_unprobed_media_files(10).await.unwrap().is_empty());

        // Cached summary returned via load_mediainfo_map_for_item and episodefile compat JSON
        let ef_json = mgr.sonarr_compat_episode_files(None, None).await.unwrap();
        assert_eq!(ef_json[0]["mediaInfo"]["videoCodec"], "x265");

        // Changing file size invalidates fingerprint and triggers re-probe
        let mut updated_bytes = mkv_bytes.clone();
        updated_bytes.extend_from_slice(b"_extra_bytes");
        std::fs::write(&mkv_path, &updated_bytes).unwrap();
        let fp_new = compute_path_mediainfo_fingerprint(&mkv_path).unwrap();
        let (_, _, fp_old) = mgr
            .get_media_file_mediainfo("mf-mi-1")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(fp_old.as_deref(), Some(fp_new.as_str()));
        let reprobed = mgr
            .probe_and_cache_mediainfo("mf-mi-1", "tv-mi", MediaKind::Tv, &mkv_path, None)
            .await
            .unwrap();
        assert_eq!(reprobed.probe_source, "container_header");
    }

    #[tokio::test]
    async fn unified_delete_option_b_shadow_read_only_and_status_reset() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                movie_root: movie_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events.clone(),
        );
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: false,
            allow_movies_in_shadow: false,
        });

        let now = Utc::now();
        let mv_dir = movie_root.join("Dune (2021)");
        std::fs::create_dir_all(&mv_dir).unwrap();
        let mv_file = mv_dir.join("Dune (2021).mkv");
        let mv_sub = mv_dir.join("Dune (2021).en.srt");
        std::fs::write(&mv_file, b"movie").unwrap();
        std::fs::write(&mv_sub, b"sub").unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "mv-1".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("tmdb:438631".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: mv_dir.clone(),
            status: "available".into(),
            metadata_json: json!({ "tmdb_id": 438631 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-mv-1".into(),
            catalog_item_id: "mv-1".into(),
            path: mv_file.clone(),
            size_bytes: 5,
            dev: 0,
            ino: 0,
            quality_label: "Bluray-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        // Preview reflects locked state + db_only_allowed = true
        let prev = mgr.catalog_delete_preview("mv-1").await.unwrap();
        assert!(prev.mutations_locked);
        assert!(prev.db_only_allowed);
        assert_eq!(prev.sidecar_count, 1);

        // Destructive delete fails closed in Shadow Read-Only mode
        assert!(matches!(
            mgr.delete_catalog_item_with_files(
                "mv-1",
                CatalogDeleteOptions {
                    delete_files: true,
                    ..Default::default()
                }
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        // Unlock mutations -> file delete resets Movie status from "available" to "wanted"
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: false,
            ..Default::default()
        });
        let f_rep = mgr
            .delete_media_file_and_reset_status(
                "mv-1",
                "mf-mv-1",
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: false,
                },
            )
            .await
            .unwrap();
        assert!(f_rep.deleted_from_disk);
        assert_eq!(f_rep.sidecars_deleted, 1);
        assert_eq!(f_rep.item_status_after, "wanted");
        assert!(!mv_file.exists());
        assert!(!mv_sub.exists());

        // Lock again -> DB-only untrack + exclusion is ALLOWED even in Shadow Read-Only mode!
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: false,
            allow_movies_in_shadow: false,
        });
        let del_rep = mgr
            .delete_catalog_item_with_files(
                "mv-1",
                CatalogDeleteOptions {
                    delete_files: false,
                    delete_empty_folder: false,
                    remove_transfers: false,
                    add_import_exclusion: true,
                    force_delete_protected: false,
                },
            )
            .await
            .unwrap();
        assert!(del_rep.deleted);
        assert!(del_rep.exclusion_added);
        assert!(db.is_excluded(MediaKind::Movie, "438631").await.unwrap());
    }

    #[tokio::test]
    async fn tvmaze_specials_s00_and_incremental_cursor_no_starvation() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().to_path_buf(),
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
        // Seed 30 continuing shows to verify incremental cursor orders unrefreshed shows without 25-cap drop
        for i in 0..30 {
            let refreshed = if i < 25 {
                Some((now - Duration::hours(2)).to_rfc3339())
            } else {
                None
            };
            db.upsert_catalog_item(&CatalogItem {
                id: format!("tv-cur-{i:02}"),
                kind: MediaKind::Tv,
                title: format!("Show {i:02}"),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: dir.path().join(format!("Show {i:02}")),
                status: "wanted".into(),
                metadata_json: json!({
                    "series_status": "continuing",
                    "metadata_refreshed_at": refreshed,
                }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        let batch = mgr
            .list_tv_items_for_metadata_refresh(now - Duration::hours(1), 10)
            .await
            .unwrap();
        assert_eq!(batch.len(), 10);
        // The 5 never-refreshed shows (25..30) come first instead of being starved behind 0..25!
        let batch_ids: Vec<&str> = batch.iter().map(|i| i.id.as_str()).collect();
        assert!(batch_ids[..5].iter().all(|id| id.starts_with("tv-cur-2")));

        // Verify S00 specials deterministic sync (including number: null TVMaze specials)
        let show = mgr.db.get_catalog_item("tv-cur-25").await.unwrap().unwrap();
        let tvmaze_eps = vec![
            json!({ "id": 1001, "season": 1, "number": 1, "name": "Pilot", "airstamp": "2024-01-01T00:00:00Z", "type": "regular" }),
            json!({ "id": 1002, "season": 1, "number": null, "name": "Behind the Scenes", "airstamp": "2024-01-08T00:00:00Z", "type": "significant_special" }),
            json!({ "id": 1003, "season": 0, "number": 2, "name": "Holiday Special", "airstamp": "2024-12-25T00:00:00Z", "type": "insignificant_special" }),
        ];
        let count = mgr
            .sync_tv_episodes_from_tvmaze_array(&show, &tvmaze_eps)
            .await
            .unwrap();
        assert_eq!(count, 5); // S01, S01E01, S00, S00E02, S00E01 (or S00E03)
        let nodes = db.list_catalog_nodes(&show.id).await.unwrap();
        let s00_eps: Vec<&CatalogNode> = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.index_number == Some(0))
            .collect();
        assert_eq!(s00_eps.len(), 2);
        assert!(s00_eps.iter().any(|e| e.title == "Behind the Scenes"));
        assert!(s00_eps.iter().any(|e| e.title == "Holiday Special"));
    }

    #[tokio::test]
    async fn release_push_respects_blocklist_and_existing_cf_score_and_retry_cap() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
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
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-rp".into(),
            kind: MediaKind::Tv,
            title: "The Pitt".into(),
            year: Some(2025),
            external_id: Some("tvdb:444111".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.join("The Pitt"),
            status: "wanted".into(),
            metadata_json: json!({ "tvdb_id": 444111 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "tv-rp:s01e01".into(),
            catalog_item_id: "tv-rp".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "7:00 A.M.".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Wall item strips leading "The "
        let wall = mgr.list_catalog_wall_items(MediaKind::Tv).await.unwrap();
        assert_eq!(wall[0].sort_title, "Pitt");
        assert_eq!(wall[0].alpha_bucket, 'P');

        // Blocklist entry rejects release_push!
        db.insert_blocklist_entry(&BlocklistEntryRow {
            id: "bl-1".into(),
            catalog_item_id: Some("tv-rp".into()),
            node_ids: vec!["tv-rp:s01e01".into()],
            source_title: "The.Pitt.S01E01.1080p.WEB-DL-BAD".into(),
            info_hash: Some("deadbeef0001".into()),
            protocol: "torrent".into(),
            indexer: Some("BTN".into()),
            quality_json: json!({}),
            languages_json: json!([]),
            message: Some("corrupt".into()),
            created_at: now,
        })
        .await
        .unwrap();
        let push_res = mgr
            .sonarr_compat_release_push(json!({
                "title": "The.Pitt.S01E01.1080p.WEB-DL-BAD",
                "downloadUrl": "https://example.com/dl/1.torrent",
                "infoHash": "deadbeef0001",
                "protocol": "torrent",
            }))
            .await
            .unwrap();
        assert_eq!(push_res[0]["approved"], false);

        // Failed download auto-retry caps at 2 per (item, node) per 24h
        let r1 = mgr
            .handle_tv_transfer_failed(
                "hash-1",
                Some("tv-rp"),
                &["tv-rp:s01e01".into()],
                "The.Pitt.S01E01.720p-FAIL1",
                "stalled",
                true,
                false,
                true,
            )
            .await
            .unwrap();
        assert_eq!(r1["blocklisted_now"], true);
        assert_eq!(r1["retried_nodes"], 1);
        let r2 = mgr
            .handle_tv_transfer_failed(
                "hash-2",
                Some("tv-rp"),
                &["tv-rp:s01e01".into()],
                "The.Pitt.S01E01.720p-FAIL2",
                "stalled",
                true,
                false,
                true,
            )
            .await
            .unwrap();
        assert_eq!(r2["retried_nodes"], 1);
        let r3 = mgr
            .handle_tv_transfer_failed(
                "hash-3",
                Some("tv-rp"),
                &["tv-rp:s01e01".into()],
                "The.Pitt.S01E01.720p-FAIL3",
                "stalled",
                true,
                false,
                true,
            )
            .await
            .unwrap();
        assert_eq!(r3["retried_nodes"], 0);
        assert_eq!(r3["skipped_cap"], 1);

        // Additive season provisioning preserves already-monitored seasons
        let prov = mgr
            .provision_tv_request(ProvisionTvRequest {
                title: "The Pitt".into(),
                tvdb_id: Some(444111),
                seasons: vec![1, 2],
                search_now: false,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!prov.created);
        assert_eq!(prov.monitored_seasons, vec![1, 2]);
    }

    fn build_test_tv_manager(tv_root: PathBuf) -> (Database, MediaManager) {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        (db, mgr)
    }

    #[tokio::test]
    async fn load_all_mediainfo_map_paginates_across_chunks_and_skips_null_or_corrupt_rows() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root).unwrap();
        let (db, mgr) = build_test_tv_manager(tv_root.clone());

        assert!(mgr.load_all_mediainfo_map().await.unwrap().is_empty());

        let now = Utc::now();
        let now_s = now.to_rfc3339();
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-mi-chunk".into(),
            kind: MediaKind::Tv,
            title: "ChunkShow".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.join("ChunkShow"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let total_valid = 1050usize;
        db.with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            {
                let mut mf_stmt = tx
                    .prepare(
                        "INSERT INTO media_files
                            (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at)
                         VALUES (?1, 'tv-mi-chunk', ?2, 1024, 0, 0, 'WEBDL-1080p', 100, ?3)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut mfd_stmt = tx
                    .prepare(
                        "INSERT INTO media_file_details
                            (media_file_id, node_ids_json, quality_json, custom_formats_json,
                             languages_json, updated_at, mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint)
                         VALUES (?1, '[]', '{}', '[]', '[]', ?2, ?3, ?4, ?5)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                for i in 0..total_valid {
                    let fid = format!("mi-{i:04}");
                    let path = format!("/tv/ChunkShow/ep-{i:04}.mkv");
                    let summary = MediaInfoSummary {
                        video_codec: Some(if i % 2 == 0 { "x265" } else { "x264" }.into()),
                        video_width: Some(1920 + (i % 100) as u32),
                        video_height: Some(1080),
                        probe_source: "ffprobe".into(),
                        ..Default::default()
                    };
                    let json_s = serde_json::to_string(&summary).unwrap();
                    mf_stmt
                        .execute(params![fid, path, now_s])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    mfd_stmt
                        .execute(params![fid, now_s, Some(json_s), Some(&now_s), Some("fp")])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }

                // Corrupt JSON placed at sorted index 499 (500th row, exact chunk-1 boundary)
                // and NULL mediainfo_json rows to verify cursor progression and filtering.
                for (fid, json_opt, probed_opt) in [
                    ("mi-0498-corrupt", Some("{not-valid-json"), Some(now_s.as_str())),
                    ("mi-0500-null", None, None),
                    ("mi-1049-null", None, None),
                ] {
                    let path = format!("/tv/ChunkShow/{fid}.mkv");
                    mf_stmt
                        .execute(params![fid, path, now_s])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    mfd_stmt
                        .execute(params![fid, now_s, json_opt, probed_opt, Some("fp")])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let all = mgr.load_all_mediainfo_map().await.unwrap();
        assert_eq!(all.len(), total_valid);
        assert!(!all.contains_key("mi-0498-corrupt"));
        assert!(!all.contains_key("mi-0500-null"));
        assert!(!all.contains_key("mi-1049-null"));
        assert_eq!(all["mi-0000"].video_codec.as_deref(), Some("x265"));
        assert_eq!(all["mi-0498"].video_width, Some(1920 + 98));
        assert_eq!(all["mi-0499"].video_codec.as_deref(), Some("x264"));
        assert_eq!(all["mi-0500"].video_width, Some(1920));
        assert_eq!(all["mi-1000"].video_width, Some(1920));
        assert_eq!(all["mi-1049"].video_width, Some(1920 + 49));

        let per_item = mgr
            .load_mediainfo_map_for_item("tv-mi-chunk")
            .await
            .unwrap();
        assert_eq!(per_item.len(), total_valid);
        assert!(!per_item.contains_key("mi-0498-corrupt"));
        assert_eq!(per_item["mi-0499"].video_width, all["mi-0499"].video_width);
        assert_eq!(per_item["mi-1049"].video_codec, all["mi-1049"].video_codec);
    }

    #[tokio::test]
    async fn sonarr_compat_episodes_and_episode_files_cover_series_scope_mediainfo_and_indexed_lookups(
    ) {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        std::fs::create_dir_all(&tv_root).unwrap();
        std::fs::create_dir_all(&movie_root).unwrap();
        let (db, mgr) = build_test_tv_manager(tv_root.clone());

        let now = Utc::now();
        let s1_root = tv_root.join("Andor");
        let s2_root = tv_root.join("Severance");
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:1001".into(),
            kind: MediaKind::Tv,
            title: "Andor".into(),
            year: Some(2022),
            external_id: Some("tvdb:399999".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: s1_root.clone(),
            status: "available".into(),
            metadata_json: json!({ "sonarr_id": 1001, "tvdb_id": 399999 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:2002".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: s2_root.clone(),
            status: "available".into(),
            metadata_json: json!({ "sonarr_id": 2002, "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "tmdb:550".into(),
            kind: MediaKind::Movie,
            title: "Fight Club".into(),
            year: Some(1999),
            external_id: Some("tmdb:550".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: movie_root.join("Fight Club (1999)"),
            status: "available".into(),
            metadata_json: json!({ "tmdb_id": 550 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let s1_e1_node = CatalogNode {
            id: "sonarr:1001:s01e01".into(),
            catalog_item_id: "sonarr:1001".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Kassa".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(30)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": "mf-1001-e1", "tvdb_id": 9101 }),
            created_at: now,
            updated_at: now,
        };
        // Linked strictly via MediaFileDetailsRow.node_ids (no domain_meta.episode_file_id)
        let s1_e2_node = CatalogNode {
            id: "sonarr:1001:s01e02".into(),
            catalog_item_id: "sonarr:1001".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "That Would Be Me".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(23)),
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({ "tvdb_id": 9102 }),
            created_at: now,
            updated_at: now,
        };
        let s2_e1_node = CatalogNode {
            id: "sonarr:2002:s02e01".into(),
            catalog_item_id: "sonarr:2002".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Hello Ms Cobel".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(10)),
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({ "episode_file_id": "mf-2002-e1", "tvdb_id": 9201 }),
            created_at: now,
            updated_at: now,
        };
        let s2_e2_node = CatalogNode {
            id: "sonarr:2002:s02e02".into(),
            catalog_item_id: "sonarr:2002".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(2),
            title: "Goodbye Mrs Selvig".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(3)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "tvdb_id": 9202 }),
            created_at: now,
            updated_at: now,
        };
        for node in [&s1_e1_node, &s1_e2_node, &s2_e1_node, &s2_e2_node] {
            db.upsert_catalog_node(node).await.unwrap();
        }

        let mf_1_1 = MediaFileEntry {
            id: "mf-1001-e1".into(),
            catalog_item_id: "sonarr:1001".into(),
            path: s1_root.join("Season 01/Andor - S01E01.mkv"),
            size_bytes: 1_100_000,
            dev: 0,
            ino: 0,
            quality_label: "WEBDL-1080p".into(),
            score: 120,
            source_info_hash: None,
            imported_at: now,
        };
        let mf_1_2 = MediaFileEntry {
            id: "mf-1001-e2".into(),
            catalog_item_id: "sonarr:1001".into(),
            path: s1_root.join("Season 01/Andor - S01E02.mkv"),
            size_bytes: 1_200_000,
            dev: 0,
            ino: 0,
            quality_label: "WEBDL-720p".into(),
            score: 80,
            source_info_hash: None,
            imported_at: now,
        };
        let mf_2_1 = MediaFileEntry {
            id: "mf-2002-e1".into(),
            catalog_item_id: "sonarr:2002".into(),
            path: s2_root.join("Season 02/Severance - S02E01.mkv"),
            size_bytes: 2_100_000,
            dev: 0,
            ino: 0,
            quality_label: "WEBDL-2160p".into(),
            score: 200,
            source_info_hash: None,
            imported_at: now,
        };
        let mf_movie = MediaFileEntry {
            id: "mf-movie-550".into(),
            catalog_item_id: "tmdb:550".into(),
            path: movie_root.join("Fight Club (1999)/Fight Club (1999).mkv"),
            size_bytes: 4_000_000,
            dev: 0,
            ino: 0,
            quality_label: "Bluray-1080p".into(),
            score: 150,
            source_info_hash: None,
            imported_at: now,
        };
        for mf in [&mf_1_1, &mf_1_2, &mf_2_1, &mf_movie] {
            db.insert_media_file(mf).await.unwrap();
        }

        let qm_1080 =
            serde_json::to_value(parse_episode_title("Andor.S01E01.1080p.WEB-DL-NTb").quality)
                .unwrap();
        let qm_720 =
            serde_json::to_value(parse_episode_title("Andor.S01E02.720p.WEB-DL-FLUX").quality)
                .unwrap();
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: "mf-1001-e1".into(),
            node_ids: vec![s1_e1_node.id.clone()],
            quality_json: qm_1080,
            custom_formats_json: json!([{ "id": 1, "name": "x265" }]),
            release_group: Some("NTb".into()),
            scene_name: Some("Andor.S01E01.1080p.WEB-DL-NTb".into()),
            edition: None,
            languages_json: json!([{ "id": 1, "name": "English" }]),
            original_file_path: None,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: "mf-1001-e2".into(),
            node_ids: vec![s1_e2_node.id.clone()],
            quality_json: qm_720,
            custom_formats_json: json!([]),
            release_group: Some("FLUX".into()),
            scene_name: Some("Andor.S01E02.720p.WEB-DL-FLUX".into()),
            edition: None,
            languages_json: json!([{ "id": 1, "name": "English" }]),
            original_file_path: None,
            updated_at: now,
        })
        .await
        .unwrap();

        // Write mediainfo rows AFTER details upserts; mf-2002-e1 gets an empty node_ids_json='[]'
        // row so sonarr_compat_episode_files exercises the domain_meta["episode_file_id"] fallback.
        mgr.update_media_file_mediainfo(
            "mf-1001-e1",
            &MediaInfoSummary {
                video_codec: Some("x265".into()),
                audio_codec: Some("EAC3".into()),
                video_width: Some(1920),
                video_height: Some(1080),
                probe_source: "ffprobe".into(),
                ..Default::default()
            },
            "fp-1-1",
        )
        .await
        .unwrap();
        mgr.update_media_file_mediainfo(
            "mf-1001-e2",
            &MediaInfoSummary {
                video_codec: Some("x264".into()),
                audio_codec: Some("AAC".into()),
                video_width: Some(1280),
                video_height: Some(720),
                probe_source: "ffprobe".into(),
                ..Default::default()
            },
            "fp-1-2",
        )
        .await
        .unwrap();
        mgr.update_media_file_mediainfo(
            "mf-2002-e1",
            &MediaInfoSummary {
                video_codec: Some("av1".into()),
                audio_codec: Some("TRUEHD".into()),
                video_width: Some(3840),
                video_height: Some(2160),
                probe_source: "ffprobe".into(),
                ..Default::default()
            },
            "fp-2-1",
        )
        .await
        .unwrap();
        mgr.update_media_file_mediainfo(
            "mf-movie-550",
            &MediaInfoSummary {
                video_codec: Some("x265".into()),
                probe_source: "ffprobe".into(),
                ..Default::default()
            },
            "fp-mv-550",
        )
        .await
        .unwrap();

        let ef1_id = sonarr_compat_episode_file_id(&mf_1_1);
        let ef2_id = sonarr_compat_episode_file_id(&mf_1_2);
        let ef3_id = sonarr_compat_episode_file_id(&mf_2_1);
        let ep2_id = sonarr_compat_episode_id(&s1_e2_node);

        // 1. sonarr_compat_episodes(None, ..., include_episode_file = false)
        let all_eps_no_file = mgr
            .sonarr_compat_episodes(None, None, None, false)
            .await
            .unwrap();
        assert_eq!(all_eps_no_file.len(), 4);
        assert!(all_eps_no_file
            .iter()
            .all(|ep| ep.get("episodeFile").is_none()));
        let by_tvdb_no_file: HashMap<u64, &Value> = all_eps_no_file
            .iter()
            .map(|ep| (ep["tvdbId"].as_u64().unwrap(), ep))
            .collect();
        assert_eq!(by_tvdb_no_file[&9101]["hasFile"], true);
        assert_eq!(by_tvdb_no_file[&9101]["episodeFileId"], ef1_id);
        assert_eq!(by_tvdb_no_file[&9102]["hasFile"], true);
        assert_eq!(by_tvdb_no_file[&9102]["episodeFileId"], ef2_id);
        assert_eq!(by_tvdb_no_file[&9201]["hasFile"], true);
        assert_eq!(by_tvdb_no_file[&9201]["episodeFileId"], ef3_id);
        assert_eq!(by_tvdb_no_file[&9202]["hasFile"], false);
        assert_eq!(by_tvdb_no_file[&9202]["episodeFileId"], 0);

        // 2. sonarr_compat_episodes(None, ..., include_episode_file = true)
        let all_eps_with_file = mgr
            .sonarr_compat_episodes(None, None, None, true)
            .await
            .unwrap();
        assert_eq!(all_eps_with_file.len(), 4);
        let by_tvdb_with_file: HashMap<u64, &Value> = all_eps_with_file
            .iter()
            .map(|ep| (ep["tvdbId"].as_u64().unwrap(), ep))
            .collect();
        assert_eq!(
            by_tvdb_with_file[&9101]["episodeFile"]["mediaInfo"]["videoCodec"],
            "x265"
        );
        assert_eq!(
            by_tvdb_with_file[&9101]["episodeFile"]["mediaInfo"]["resolution"],
            "1920x1080"
        );
        assert_eq!(
            by_tvdb_with_file[&9101]["episodeFile"]["releaseGroup"],
            "NTb"
        );
        assert_eq!(
            by_tvdb_with_file[&9101]["episodeFile"]["qualityCutoffNotMet"],
            false
        );
        assert_eq!(
            by_tvdb_with_file[&9102]["episodeFile"]["mediaInfo"]["videoCodec"],
            "x264"
        );
        assert_eq!(
            by_tvdb_with_file[&9102]["episodeFile"]["qualityCutoffNotMet"],
            true
        );
        assert_eq!(
            by_tvdb_with_file[&9201]["episodeFile"]["mediaInfo"]["videoCodec"],
            "av1"
        );
        assert_eq!(by_tvdb_with_file[&9201]["episodeFile"]["seasonNumber"], 2);
        assert!(by_tvdb_with_file[&9202].get("episodeFile").is_none());

        // 3. sonarr_compat_episodes(Some(series_id), ..., include_episode_file = false/true)
        let s1_eps_no_file = mgr
            .sonarr_compat_episodes(Some(1001), None, None, false)
            .await
            .unwrap();
        assert_eq!(s1_eps_no_file.len(), 2);
        for ep in &s1_eps_no_file {
            let tvdb = ep["tvdbId"].as_u64().unwrap();
            assert_eq!(ep, by_tvdb_no_file[&tvdb]);
        }

        let s1_eps_with_file = mgr
            .sonarr_compat_episodes(Some(1001), None, None, true)
            .await
            .unwrap();
        assert_eq!(s1_eps_with_file.len(), 2);
        for ep in &s1_eps_with_file {
            let tvdb = ep["tvdbId"].as_u64().unwrap();
            assert_eq!(ep, by_tvdb_with_file[&tvdb]);
        }

        // Filter by episode_ids and episode_file_id with series_id = Some / None
        let filtered_by_ep_id = mgr
            .sonarr_compat_episodes(Some(1001), Some(vec![ep2_id]), None, true)
            .await
            .unwrap();
        assert_eq!(filtered_by_ep_id.len(), 1);
        assert_eq!(filtered_by_ep_id[0]["tvdbId"], 9102);

        let filtered_by_ef_id = mgr
            .sonarr_compat_episodes(None, None, Some(ef1_id), true)
            .await
            .unwrap();
        assert_eq!(filtered_by_ef_id.len(), 1);
        assert_eq!(filtered_by_ef_id[0]["tvdbId"], 9101);

        // 4. sonarr_compat_episode_files(None, None) & series_id = Some(...)
        let all_files = mgr.sonarr_compat_episode_files(None, None).await.unwrap();
        assert_eq!(all_files.len(), 3);
        let files_by_fid: HashMap<u64, &Value> = all_files
            .iter()
            .map(|f| (f["id"].as_u64().unwrap(), f))
            .collect();
        assert_eq!(
            files_by_fid[&ef1_id],
            &by_tvdb_with_file[&9101]["episodeFile"]
        );
        assert_eq!(
            files_by_fid[&ef2_id],
            &by_tvdb_with_file[&9102]["episodeFile"]
        );
        assert_eq!(
            files_by_fid[&ef3_id],
            &by_tvdb_with_file[&9201]["episodeFile"]
        );
        assert_eq!(files_by_fid[&ef3_id]["seasonNumber"], 2);
        assert_eq!(files_by_fid[&ef3_id]["qualityCutoffNotMet"], true);

        let s1_files = mgr
            .sonarr_compat_episode_files(Some(1001), None)
            .await
            .unwrap();
        assert_eq!(s1_files.len(), 2);
        for f in &s1_files {
            let fid = f["id"].as_u64().unwrap();
            assert_eq!(f, files_by_fid[&fid]);
        }

        let s2_files = mgr
            .sonarr_compat_episode_files(Some(2002), None)
            .await
            .unwrap();
        assert_eq!(s2_files.len(), 1);
        assert_eq!(&s2_files[0], files_by_fid[&ef3_id]);

        let filtered_files = mgr
            .sonarr_compat_episode_files(None, Some(vec![ef2_id]))
            .await
            .unwrap();
        assert_eq!(filtered_files.len(), 1);
        assert_eq!(&filtered_files[0], files_by_fid[&ef2_id]);
    }

    async fn collect_stream_json_array(
        mut rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>>>,
    ) -> (Vec<Value>, usize) {
        let mut raw = Vec::new();
        let mut chunk_count = 0usize;
        while let Some(chunk) = rx.recv().await {
            let bytes = chunk.expect("stream chunk error");
            chunk_count += 1;
            raw.extend_from_slice(&bytes);
        }
        let parsed: Value = serde_json::from_slice(&raw).expect("stream output must be valid JSON");
        (
            parsed.as_array().expect("expected JSON array").clone(),
            chunk_count,
        )
    }

    fn index_by_u64_id(rows: &[Value]) -> HashMap<u64, &Value> {
        rows.iter()
            .map(|row| (row["id"].as_u64().expect("numeric id"), row))
            .collect()
    }

    #[tokio::test]
    async fn sonarr_compat_episode_and_file_streams_match_dom_json_and_chunk_cleanly() {
        let dir = tempdir().unwrap();
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root).unwrap();
        let (db, mgr) = build_test_tv_manager(tv_root.clone());

        let now = Utc::now();
        let s1_root = tv_root.join("Show Alpha");
        let s2_root = tv_root.join("Show Beta");
        for (sid_num, title, root) in [
            (3001_u64, "Show Alpha", &s1_root),
            (3002_u64, "Show Beta", &s2_root),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: format!("sonarr:{sid_num}"),
                kind: MediaKind::Tv,
                title: title.into(),
                year: Some(2024),
                external_id: Some(format!("tvdb:{sid_num}")),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: root.clone(),
                status: "available".into(),
                metadata_json: json!({ "sonarr_id": sid_num, "tvdb_id": sid_num }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        // Seed multi-episode file in series 1 (e1 & e2 share mf-3001-e12), unlinked episode e3,
        // and >120 episodes across two series with 600-byte overviews so stream crosses 64 KiB chunks.
        let long_overview = "O".repeat(600);
        let qm_1080 =
            serde_json::to_value(parse_episode_title("Show.S01E01.1080p.WEB-DL-NTb").quality)
                .unwrap();

        let mut s1_e1_id = 0_u64;
        let mut s1_e2_id = 0_u64;
        let mut s2_last_ep_id = 0_u64;
        let mut shared_ef_id = 0_u64;
        let mut s2_last_ef_id = 0_u64;

        for ep_num in 1..=70_i32 {
            let mf_id = if ep_num <= 2 {
                "mf-3001-multi".to_string()
            } else if ep_num == 3 {
                String::new()
            } else {
                format!("mf-3001-e{ep_num:02}")
            };
            let mut domain_meta = json!({
                "tvdb_id": 50_000 + ep_num,
                "overview": format!("{long_overview}-{ep_num}"),
                "absolute_episode_number": ep_num,
                "scene_season_number": 1,
                "scene_episode_number": ep_num,
                "scene_absolute_episode_number": ep_num,
            });
            if ep_num == 1 {
                domain_meta["episode_file_id"] = json!("mf-3001-multi");
            }
            let node = CatalogNode {
                id: format!("sonarr:3001:s01e{ep_num:02}"),
                catalog_item_id: "sonarr:3001".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Alpha Ep {ep_num}"),
                monitored: ep_num % 2 == 1,
                air_or_release_at: Some(now - Duration::days(i64::from(100 - ep_num))),
                status: if mf_id.is_empty() {
                    NodeStatus::Wanted
                } else {
                    NodeStatus::Available
                },
                cutoff_met: ep_num % 3 == 0,
                domain_meta,
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_node(&node).await.unwrap();
            let eid = sonarr_compat_episode_id(&node);
            if ep_num == 1 {
                s1_e1_id = eid;
            } else if ep_num == 2 {
                s1_e2_id = eid;
            }

            if ep_num == 1 {
                let mf = MediaFileEntry {
                    id: "mf-3001-multi".into(),
                    catalog_item_id: "sonarr:3001".into(),
                    path: s1_root.join("Season 01/Show.Alpha.S01E01E02.mkv"),
                    size_bytes: 2_500_000,
                    dev: 0,
                    ino: 0,
                    quality_label: "WEBDL-1080p".into(),
                    score: 125,
                    source_info_hash: None,
                    imported_at: now,
                };
                shared_ef_id = sonarr_compat_episode_file_id(&mf);
                db.insert_media_file(&mf).await.unwrap();
                db.upsert_media_file_details(&MediaFileDetailsRow {
                    media_file_id: mf.id.clone(),
                    node_ids: vec!["sonarr:3001:s01e01".into(), "sonarr:3001:s01e02".into()],
                    quality_json: qm_1080.clone(),
                    custom_formats_json: json!([{ "id": 1, "name": "NTb" }]),
                    release_group: Some("NTb".into()),
                    scene_name: Some("Show.Alpha.S01E01E02.1080p.WEB-DL-NTb".into()),
                    edition: None,
                    languages_json: json!([{ "id": 1, "name": "English" }]),
                    original_file_path: None,
                    updated_at: now,
                })
                .await
                .unwrap();
                mgr.update_media_file_mediainfo(
                    &mf.id,
                    &MediaInfoSummary {
                        video_codec: Some("x265".into()),
                        audio_codec: Some("EAC3".into()),
                        video_width: Some(1920),
                        video_height: Some(1080),
                        video_fps: Some(23.976),
                        duration_secs: Some(2715.0),
                        audio_channels_raw: Some(6),
                        audio_languages: vec!["eng".into()],
                        subtitle_languages: vec!["eng".into(), "spa".into()],
                        probe_source: "ffprobe".into(),
                        ..Default::default()
                    },
                    "fp-multi",
                )
                .await
                .unwrap();
            } else if ep_num >= 4 {
                let mf = MediaFileEntry {
                    id: mf_id.clone(),
                    catalog_item_id: "sonarr:3001".into(),
                    path: s1_root.join(format!("Season 01/Show.Alpha.S01E{ep_num:02}.mkv")),
                    size_bytes: 1_500_000 + u64::from(ep_num as u32),
                    dev: 0,
                    ino: 0,
                    quality_label: "WEBDL-1080p".into(),
                    score: 100,
                    source_info_hash: None,
                    imported_at: now,
                };
                db.insert_media_file(&mf).await.unwrap();
                db.upsert_media_file_details(&MediaFileDetailsRow {
                    media_file_id: mf.id.clone(),
                    node_ids: vec![node.id.clone()],
                    quality_json: qm_1080.clone(),
                    custom_formats_json: json!([]),
                    release_group: None,
                    scene_name: Some(format!("Show.Alpha.S01E{ep_num:02}.1080p")),
                    edition: None,
                    languages_json: json!([]),
                    original_file_path: None,
                    updated_at: now,
                })
                .await
                .unwrap();
            }
        }

        for ep_num in 1..=60_i32 {
            let mf_id = format!("mf-3002-e{ep_num:02}");
            let node = CatalogNode {
                id: format!("sonarr:3002:s01e{ep_num:02}"),
                catalog_item_id: "sonarr:3002".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Beta Ep {ep_num}"),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({
                    "tvdb_id": 60_000 + ep_num,
                    "episode_file_id": mf_id,
                    "overview": format!("{long_overview}-beta-{ep_num}"),
                }),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_node(&node).await.unwrap();
            s2_last_ep_id = sonarr_compat_episode_id(&node);

            let mf = MediaFileEntry {
                id: mf_id,
                catalog_item_id: "sonarr:3002".into(),
                path: s2_root.join(format!("Season 01/Show.Beta.S01E{ep_num:02}.mkv")),
                size_bytes: 1_900_000,
                dev: 0,
                ino: 0,
                quality_label: "WEBDL-1080p".into(),
                score: 110,
                source_info_hash: None,
                imported_at: now,
            };
            s2_last_ef_id = sonarr_compat_episode_file_id(&mf);
            db.insert_media_file(&mf).await.unwrap();
        }

        // 1. All series, include_episode_file = false (multi-chunk)
        let dom_all_no_file = mgr
            .sonarr_compat_episodes(None, None, None, false)
            .await
            .unwrap();
        let (stream_all_no_file, chunks_no_file) = collect_stream_json_array(
            mgr.sonarr_compat_episodes_stream(None, None, None, false)
                .await
                .unwrap(),
        )
        .await;
        assert!(
            chunks_no_file >= 2,
            "expected multi-chunk stream (>64 KiB), got {chunks_no_file} chunks"
        );
        assert_eq!(stream_all_no_file, dom_all_no_file);

        // 2. All series, include_episode_file = true (multi-chunk, nested episodeFile + mediaInfo)
        let dom_all_with_file = mgr
            .sonarr_compat_episodes(None, None, None, true)
            .await
            .unwrap();
        let (stream_all_with_file, chunks_with_file) = collect_stream_json_array(
            mgr.sonarr_compat_episodes_stream(None, None, None, true)
                .await
                .unwrap(),
        )
        .await;
        assert!(
            chunks_with_file >= 2,
            "expected multi-chunk stream (>64 KiB), got {chunks_with_file} chunks"
        );
        assert_eq!(stream_all_with_file, dom_all_with_file);

        // 3. Single series scope (false & true)
        for inc in [false, true] {
            let dom_s1 = mgr
                .sonarr_compat_episodes(Some(3001), None, None, inc)
                .await
                .unwrap();
            let (stream_s1, _) = collect_stream_json_array(
                mgr.sonarr_compat_episodes_stream(Some(3001), None, None, inc)
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(stream_s1, dom_s1);
        }

        // 4. episode_ids filter (including duplicates + early exit on series 1 and cross-series)
        for ids in [
            vec![s1_e1_id, s1_e1_id, s1_e2_id],
            vec![s1_e1_id, s2_last_ep_id],
            Vec::new(),
        ] {
            let dom = mgr
                .sonarr_compat_episodes(None, Some(ids.clone()), None, true)
                .await
                .unwrap();
            let (streamed, _) = collect_stream_json_array(
                mgr.sonarr_compat_episodes_stream(None, Some(ids), None, true)
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(streamed, dom);
        }

        // 5. episode_file_id filter (multi-episode file emits BOTH episodes of series 1)
        let dom_ef = mgr
            .sonarr_compat_episodes(None, None, Some(shared_ef_id), true)
            .await
            .unwrap();
        let (stream_ef, _) = collect_stream_json_array(
            mgr.sonarr_compat_episodes_stream(None, None, Some(shared_ef_id), true)
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(dom_ef.len(), 2);
        assert_eq!(stream_ef, dom_ef);

        // 6. episode_files (series_id = None, Some(3001), Some(3002), and file_ids)
        let dom_files_all = mgr.sonarr_compat_episode_files(None, None).await.unwrap();
        let (stream_files_all, chunks_files) = collect_stream_json_array(
            mgr.sonarr_compat_episode_files_stream(None, None)
                .await
                .unwrap(),
        )
        .await;
        assert!(
            chunks_files >= 2 || dom_files_all.len() >= 100,
            "expected multi-chunk or full episode files, got {chunks_files} chunks"
        );
        assert_eq!(stream_files_all.len(), dom_files_all.len());
        let dom_files_by_id = index_by_u64_id(&dom_files_all);
        let stream_files_by_id = index_by_u64_id(&stream_files_all);
        assert_eq!(stream_files_by_id.len(), dom_files_by_id.len());
        for (fid, dom_val) in &dom_files_by_id {
            assert_eq!(stream_files_by_id[fid], *dom_val);
        }

        for sid in [3001_u64, 3002_u64] {
            let dom_s_files = mgr
                .sonarr_compat_episode_files(Some(sid), None)
                .await
                .unwrap();
            let (stream_s_files, _) = collect_stream_json_array(
                mgr.sonarr_compat_episode_files_stream(Some(sid), None)
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(stream_s_files, dom_s_files);
        }

        let dom_filtered_files = mgr
            .sonarr_compat_episode_files(
                None,
                Some(vec![shared_ef_id, shared_ef_id, s2_last_ef_id]),
            )
            .await
            .unwrap();
        let (stream_filtered_files, _) = collect_stream_json_array(
            mgr.sonarr_compat_episode_files_stream(
                None,
                Some(vec![shared_ef_id, shared_ef_id, s2_last_ef_id]),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(stream_filtered_files.len(), dom_filtered_files.len());
        let dom_filt_map = index_by_u64_id(&dom_filtered_files);
        let stream_filt_map = index_by_u64_id(&stream_filtered_files);
        assert_eq!(stream_filt_map, dom_filt_map);

        // 7. Invalid series_id fails synchronously before spawning -> NotFound
        assert!(matches!(
            mgr.sonarr_compat_episodes_stream(Some(999_999), None, None, false)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            mgr.sonarr_compat_episode_files_stream(Some(999_999), None)
                .await,
            Err(MonarrError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn tv_import_list_override_blocks_ssrf_and_token_exfil() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                plex_token: Some(SecretString::new("secret-plex-token")),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        type SeenHeaders = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;
        let seen: SeenHeaders = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen);
        let trap_app = Router::new().fallback(get(move |headers: HeaderMap| {
            let log = Arc::clone(&seen_c);
            async move {
                let px = headers
                    .get("X-Plex-Token")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                let tk = headers
                    .get("trakt-api-key")
                    .and_then(|v| v.to_str().ok())
                    .map(ToOwned::to_owned);
                log.lock().unwrap().push((px, tk));
                axum::Json(json!([]))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, trap_app).await;
        });

        let now = Utc::now();
        for (provider, url, cfg_extra) in [
            ("plex_watchlist", format!("http://{addr}/steal"), json!({})),
            (
                "plex_watchlist",
                format!("http://localhost:{}/steal", addr.port()),
                json!({}),
            ),
            (
                "plex_watchlist",
                "http://169.254.169.254/latest/meta-data/".to_string(),
                json!({}),
            ),
            (
                "trakt",
                format!("http://{addr}/steal"),
                json!({ "client_id": "secret-trakt-id" }),
            ),
        ] {
            let mut cfg = cfg_extra;
            cfg.as_object_mut()
                .unwrap()
                .insert("url".to_string(), json!(url));
            let rec = ImportListRecord {
                id: format!("test-{provider}"),
                name: "Test".into(),
                kind: "tv".into(),
                provider: provider.into(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".into(),
                quality_profile: "default".into(),
                root_path: dir.path().join("tv").to_string_lossy().to_string(),
                tags: Vec::new(),
                config_json: cfg,
                vault_secret_key: None,
                sync_interval_secs: 3600,
                last_synced_at: None,
                last_error: None,
                created_at: now,
                updated_at: now,
            };
            let err = mgr.fetch_import_list_candidates(&rec).await.unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected SSRF Policy error for provider={provider} url={url}, got {err}"
            );
        }
        assert!(
            seen.lock().unwrap().is_empty(),
            "SSRF trap server must never be contacted or receive tokens"
        );

        // Credential attachment policy for public url_override and cross-origin redirects.
        let plex_official =
            Url::parse("https://discover.provider.plex.tv/library/sections/watchlist/all").unwrap();
        let plex_attacker = Url::parse("https://evil.example/watchlist").unwrap();
        let plex_http =
            Url::parse("http://discover.provider.plex.tv/library/sections/watchlist/all").unwrap();
        assert!(should_attach_import_list_credentials(
            "plex_watchlist",
            &plex_official,
            false,
            true
        ));
        assert!(should_attach_import_list_credentials(
            "plex_watchlist",
            &plex_official,
            true,
            true
        ));
        assert!(!should_attach_import_list_credentials(
            "plex_watchlist",
            &plex_official,
            false,
            false
        ));
        assert!(!should_attach_import_list_credentials(
            "plex_watchlist",
            &plex_attacker,
            true,
            true
        ));
        assert!(!should_attach_import_list_credentials(
            "plex_watchlist",
            &plex_http,
            true,
            true
        ));

        let trakt_official = Url::parse("https://api.trakt.tv/shows/trending").unwrap();
        let trakt_attacker = Url::parse("https://evil.example/trakt").unwrap();
        assert!(should_attach_import_list_credentials(
            "trakt",
            &trakt_official,
            false,
            true
        ));
        assert!(should_attach_import_list_credentials(
            "trakt",
            &trakt_official,
            true,
            true
        ));
        assert!(!should_attach_import_list_credentials(
            "trakt",
            &trakt_official,
            true,
            false
        ));
        assert!(!should_attach_import_list_credentials(
            "trakt",
            &trakt_attacker,
            true,
            true
        ));
    }
}
