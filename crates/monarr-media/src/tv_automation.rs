use crate::catalog_seeding::CatalogDeleteGuard;
use crate::sonarr_radarr::InteractiveSearchRequest;
use crate::{build_safety_verdict, MediaManager};
#[cfg(feature = "tv")]
use chrono::Duration as ChronoDuration;
use chrono::{DateTime, Utc};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{
    SeriesStatus, SeriesType, SonarrDomain, SonarrSeriesMeta, TvHuntTarget,
};
#[cfg(feature = "tv")]
use monarr_core::irc_locator::AnnounceDownloadResolver;
use monarr_core::{
    mediainfo_fingerprint, CatalogItem, CatalogNode, CatalogNodeKind, ExternalIdRef,
    ExternalIdScheme, MediaAudioTrack, MediaInfoSummary, MediaKind, MediaSubtitleTrack,
    MonarrError, MonarrEvent, NodeStatus, Result, SafetyDisposition, TransferBinding,
    TransferBindingState,
};
#[cfg(feature = "tv")]
use monarr_core::{IndexerSearchIntent, ReleaseCandidate, SearchQuery, TransferBackend};
use monarr_db::{
    rusqlite::{params, CachedStatement, OptionalExtension, Params},
    Database, DelayProfileRow, ImportExclusionRow, MediaFileEntry, ReleaseProfileRow,
};
#[cfg(feature = "tv")]
use monarr_db::{BlocklistEntryRow, MediaFileDetailsRow, TvEpisodeFileNodeMeta, TvSeasonAggregate};
use monarr_kernel::{AdmissionKind, SharedAdmissionController};
#[cfg(feature = "tv")]
use monarr_scoring::{
    normalize_search_title, parse_episode_title, parse_release, ArrQuality, ArrQualityProfile,
    CustomFormat, CustomFormatHit, DelayProfile, DownloadDecision, ParsedEpisodeInfo, QualityModel,
    ReleaseProfile, ScoreExplanation, UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
#[cfg(feature = "tv")]
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;
#[cfg(feature = "tv")]
use std::time::Instant;
#[cfg(feature = "tv")]
use tracing::debug;
use tracing::{info, warn};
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
        policy_revision: decision.policy_revision.clone(),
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QueueSelection {
    item_id: String,
    binding_id: String,
    hash: String,
    driver: monarr_core::TransferBackendKind,
    instance: String,
    remote: String,
    added_at: DateTime<Utc>,
}

impl QueueSelection {
    fn key(kind: MediaKind, id: u64) -> String {
        format!("compat.queue.v1.{}.{id}", kind.as_str())
    }

    pub(crate) fn from_row(t: &monarr_core::TransferInfo, b: Option<&TransferBinding>) -> Self {
        Self {
            item_id: b.map(|b| b.catalog_item_id.clone()).unwrap_or_default(),
            binding_id: b.map(|b| b.id.clone()).unwrap_or_default(),
            hash: t.info_hash.to_ascii_lowercase(),
            driver: t.backend,
            instance: t.instance_id.to_ascii_lowercase(),
            remote: t.id.clone(),
            added_at: t.added_at,
        }
    }
}

pub(crate) use monarr_core::deterministic_compat_id;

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
    sonarr_compat_episode_id_from_meta(&node.id, &node.domain_meta)
}

fn sonarr_compat_episode_id_from_meta(node_id: &str, domain_meta: &Value) -> u64 {
    if let Some(id) = domain_meta
        .get("sonarr_episode_id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
    {
        return id;
    }
    deterministic_compat_id(node_id, 100_000_000)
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

#[cfg(feature = "tv")]
pub(crate) fn tv_series_matches_title(
    parsed: &ParsedEpisodeInfo,
    cand_tvdb: Option<u64>,
    item: &CatalogItem,
    meta: &SonarrSeriesMeta,
    alt_titles: &[String],
) -> bool {
    SonarrDomain::title_matches_series(parsed, cand_tvdb, item, meta, alt_titles)
}

/// RSS submits the entire release. Never represent a pack as a subset of
/// the episodes it may contain or reinterpret a partial-season title as full.
#[cfg(feature = "tv")]
fn rss_complete_tv_coverage(
    title: &str,
    targets: &[String],
    nodes: &[CatalogNode],
    mappings: &[monarr_db::SceneMappingRow],
) -> bool {
    let resolved: HashSet<_> = targets.iter().collect();
    if resolved.is_empty() || resolved.len() != targets.len() {
        return false;
    }
    let parsed = parse_episode_title(title);
    if parsed.is_partial_season {
        return false;
    }
    if !parsed.full_season {
        let count = parsed
            .episode_numbers
            .len()
            .max(parsed.absolute_episode_numbers.len());
        return count == 0 || count == targets.len();
    }
    let mut seasons = HashSet::new();
    let mut covered = 0;
    for raw in parsed.season_numbers {
        let season = mappings
            .iter()
            .find(|m| m.scene_season_number == Some(raw))
            .and_then(|m| m.season_number)
            .unwrap_or(raw);
        if !seasons.insert(season) {
            return false;
        }
        let mut episodes = Vec::new();
        for n in nodes.iter().filter(|n| n.index_number == Some(season)) {
            match n.node_kind {
                CatalogNodeKind::Episode => {
                    if !resolved.contains(&n.id) {
                        return false;
                    }
                    episodes.push(n.secondary_index);
                }
                CatalogNodeKind::Season | CatalogNodeKind::Special
                    if !n.monitored || n.status == NodeStatus::Unmonitored =>
                {
                    return false
                }
                _ => {}
            }
        }
        episodes.sort_unstable();
        if episodes.is_empty()
            || episodes
                .iter()
                .enumerate()
                .any(|(i, ep)| *ep != Some(i as i32 + 1))
        {
            return false;
        }
        covered += episodes.len();
    }
    covered == targets.len()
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

    /// YouTube series use the TV episode tree, never an indiscriminate channel import.
    #[cfg(feature = "tv")]
    pub fn youtube_series(item: &CatalogItem) -> bool {
        item.kind == MediaKind::Tv && crate::is_youtube_origin(&item.root_path, &item.metadata_json)
    }

    #[cfg(feature = "tv")]
    pub async fn youtube_tv_reservations(
        &self,
        item: &CatalogItem,
        completed_item: Option<&str>,
    ) -> Result<Option<HashSet<String>>> {
        if item.kind != MediaKind::Tv
            || (!Self::youtube_series(item) && !self.media_cfg().youtube_tv_auto_link)
            || (self.is_stream_deferred() && completed_item != Some(item.id.as_str()))
            || !self.failed_search_root_available(item).await
        {
            return Ok(None);
        }
        self.verify_automation_guard(self.automation_guard(MediaKind::Tv), &item.id, &[])
            .await?;
        self.tv_rss_reserved(&item.id).await
    }

    /// A pending submission may have no binding yet, and an identity hold
    /// disappears from ordinary disk snapshots. Unknown scope holds the item.
    #[cfg(feature = "tv")]
    async fn tv_rss_reserved(&self, item_id: &str) -> Result<Option<HashSet<String>>> {
        let item_id = item_id.to_owned();
        self.db
            .with_conn(move |conn| {
                Ok(
                    monarr_db::video_reservations::VideoReservations::read(conn, &item_id)?
                        .tv_nodes(),
                )
            })
            .await
    }

    #[cfg(feature = "tv")]
    async fn tv_rss_blocklist(&self) -> Result<(HashSet<String>, HashSet<String>)> {
        // A release blocked under another series still applies. Only the hash and
        // title are needed here, not every binding's episode list and score details.
        let (mut hashes, mut titles) = self
            .db
            .with_conn(|conn| {
                let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT info_hash, release_title FROM transfer_bindings WHERE blocklisted <> 0",
                    )
                    .map_err(db_err)?;
                let mut rows = stmt.query([]).map_err(db_err)?;
                let mut hashes = HashSet::new();
                let mut titles = HashSet::new();
                while let Some(row) = rows.next().map_err(db_err)? {
                    hashes.insert(row.get::<_, String>(0).map_err(db_err)?.to_ascii_lowercase());
                    titles.insert(row.get::<_, String>(1).map_err(db_err)?);
                }
                Ok((hashes, titles))
            })
            .await?;
        for entry in self.db.list_blocklist_entries(None).await? {
            if let Some(hash) = entry.info_hash {
                hashes.insert(hash.to_ascii_lowercase());
            }
            titles.insert(entry.source_title);
        }
        Ok((hashes, titles))
    }

    /// Automated TV RSS sync + canary missing-episode search cycle scored against the full
    /// Sonarr Decision Engine (quality profile + 77 custom formats + delay profiles + blocklist).
    #[cfg(feature = "tv")]
    pub async fn run_tv_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<TvRssSyncReport> {
        let guard = self.automation_guard(MediaKind::Tv);
        let storage = self.storage_resolution().await?;
        let _rss = self.rss_locks[0].lock().await;
        let started = Instant::now();
        let cfg = self.media_cfg();
        let dry_run = dry_run_override.unwrap_or(cfg.tv_automation_dry_run);
        if !dry_run {
            self.ensure_domain_mutation_allowed(MediaKind::Tv, "run_tv_rss_sync_cycle")?;
        }
        let canary_ids = crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids);
        let canary_only = !canary_ids.is_empty();

        let all_tv = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let monitored_items: Vec<CatalogItem> = all_tv
            .into_iter()
            .filter(|i| !cfg.youtube_tv_auto_download || !Self::youtube_series(i))
            .filter(|i| i.monitored && (!canary_only || canary_ids.contains(&i.id)))
            .collect();

        let sources = self.rss_sources().await?;
        let rss_report = self
            .indexers
            .search_with_intent(
                &SearchQuery {
                    text: None,
                    kind: Some(MediaKind::Tv),
                    categories: vec![5000, 5030, 5040, 5045, 5070],
                    limit: Some(100),
                    ..Default::default()
                },
                IndexerSearchIntent::RssSync,
            )
            .await;

        let mut pending = self
            .pending_releases(
                MediaKind::Tv,
                sources,
                &rss_report.queried_indexers,
                &rss_report.errors,
            )
            .await?;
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
                    continue;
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
                    let item_matched_rss = all_candidates.iter().any(|c| {
                        let parsed = parse_episode_title(&c.title);
                        let meta = SonarrSeriesMeta::from_catalog_item(item);
                        let alts: Vec<String> = scene_mappings
                            .iter()
                            .map(|sm| sm.parse_term.clone())
                            .collect();
                        tv_series_matches_title(&parsed, None, item, &meta, &alts)
                    });
                    if item_matched_rss && q.tvdb_id.is_none() && q.text.is_some() {
                        continue;
                    }
                    let rep = self
                        .indexers
                        .search_with_intent(&q, IndexerSearchIntent::RssSync)
                        .await;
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

        // Partition candidates against monitored series before hitting DB per series.
        let mut cands_by_item: HashMap<String, Vec<ReleaseCandidate>> = HashMap::new();
        for cand in all_candidates {
            let parsed = parse_episode_title(&cand.title);
            for item in &monitored_items {
                let meta = SonarrSeriesMeta::from_catalog_item(item);
                let alt_titles: Vec<String> = meta
                    .tvdb_id
                    .map(|tid| {
                        all_scene_mappings
                            .iter()
                            .filter(|sm| sm.tvdb_id == tid)
                            .map(|sm| sm.parse_term.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                if tv_series_matches_title(&parsed, cand.tvdb_id, item, &meta, &alt_titles) {
                    cands_by_item
                        .entry(item.id.clone())
                        .or_default()
                        .push(cand.clone());
                }
            }
        }

        for item in &monitored_items {
            let mut candidates = cands_by_item.remove(&item.id).unwrap_or_default();
            pending.merge(&item.id, &mut candidates);
            if !candidates.is_empty() {
                cands_by_item.insert(item.id.clone(), candidates);
            }
        }
        let mut evaluated_matches = 0usize;
        let mut skipped = 0usize;
        let mut would_grab = Vec::new();
        let mut grabbed = Vec::new();
        let mut cycle_grabbed_nodes: HashSet<String> = HashSet::new();

        let (tv_profiles, tv_qdefs, (bl_hashes, bl_titles)) = if cands_by_item.is_empty() {
            Default::default()
        } else {
            (
                self.db.list_quality_profiles(Some(MediaKind::Tv)).await?,
                self.db.list_quality_definitions(MediaKind::Tv).await?,
                self.tv_rss_blocklist().await?,
            )
        };

        for item in &monitored_items {
            let Some(item_cands) = cands_by_item.get(&item.id) else {
                continue;
            };
            // A feed match needs the complete inventory of just this series, including
            // any episodes outside the release that affect season-pack coverage.
            let nodes = self.db.list_catalog_nodes(&item.id).await?;
            let item_tags = self.db.list_item_tags(&item.id).await?;
            let mut profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Tv,
                &item.quality_profile,
                &tv_profiles,
                &tv_qdefs,
            );
            if let Some(target) = storage {
                crate::wanted_search::storage::require_resolution(&mut profile, target);
            }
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

            let (existing_by_node, queue_by_node) = {
                let files = self.db.list_media_files(Some(item.id.clone())).await?;
                let details = self.db.list_media_file_details_for_item(&item.id).await?;
                let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;
                Self::build_tv_item_snapshots(
                    &item.id,
                    &files,
                    &details,
                    &bindings,
                    &profile,
                    &custom_formats,
                )
            };

            let Some(reserved) = self.tv_rss_reserved(&item.id).await? else {
                skipped += item_cands.len();
                continue;
            };
            let requested = item.metadata_json.get("requested_seasons");
            let wanted: HashSet<_> = nodes
                .iter()
                .filter(|n| {
                    n.node_kind == CatalogNodeKind::Episode
                        && n.monitored
                        && !reserved.contains(&n.id)
                        && (storage.is_none() || !existing_by_node.contains_key(&n.id))
                        && requested.is_none_or(|list| {
                            list.as_array().is_some_and(|seasons| {
                                n.index_number.is_some_and(|s| {
                                    seasons.iter().any(|v| v.as_i64() == Some(i64::from(s)))
                                })
                            })
                        })
                        && match n.status {
                            NodeStatus::Wanted
                            | NodeStatus::Missing
                            | NodeStatus::Corrupt
                            | NodeStatus::Upgradeable => true,
                            NodeStatus::Available => {
                                existing_by_node.get(&n.id).is_some_and(|disk| {
                                    !n.cutoff_met
                                || (profile.upgrade_allowed
                                    && UpgradableSpecification::custom_format_cutoff_not_met_for_disk(
                                        &profile,
                                        &custom_formats,
                                        disk.custom_format_score,
                                    ))
                                })
                            }
                            _ => false,
                        }
                })
                .map(|n| &n.id)
                .collect();

            let mut decisions = SonarrDomain::evaluate_sonarr_candidates(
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
            decisions.retain(|d| {
                if !d.target_node_ids.iter().all(|id| wanted.contains(id))
                    || !rss_complete_tv_coverage(
                        &d.candidate.title,
                        &d.target_node_ids,
                        &nodes,
                        &scene_mappings,
                    )
                {
                    skipped += 1;
                    return false;
                }
                pending.consider(
                    &item.id,
                    &d.target_node_ids,
                    &d.candidate,
                    &d.decision,
                    &delay_profile,
                )
            });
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
                if dec
                    .target_node_ids
                    .iter()
                    .any(|id| cycle_grabbed_nodes.contains(id))
                {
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
                    "policy_revision": dec.decision.policy_revision,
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
                    let _item_lock = self.lock_item_dispatch(&item.id).await;
                    let Some(latest_reserved) = self.tv_rss_reserved(&item.id).await? else {
                        skipped += 1;
                        continue;
                    };
                    if dec
                        .target_node_ids
                        .iter()
                        .any(|id| latest_reserved.contains(id))
                    {
                        skipped += 1;
                        continue;
                    }
                    if let Err(err) = pending.ensure_source(self, &dec.candidate.indexer_id).await {
                        warn!(
                            series = %item.title,
                            release = %dec.candidate.title,
                            error = %err,
                            "TV RSS source changed before dispatch (skipping candidate)"
                        );
                        errors.insert(
                            format!("{}:{}", item.id, dec.candidate.title),
                            err.to_string(),
                        );
                        skipped += 1;
                        continue;
                    }
                    // A lost reply must not dispatch an overlapping fallback in
                    // this pass. Later passes also check durable reservations.
                    cycle_grabbed_nodes.extend(dec.target_node_ids.iter().cloned());
                    match crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
                        .scope(
                            IndexerSearchIntent::RssSync,
                            self.grab_automated_candidate(
                                guard,
                                &item.id,
                                dec.target_node_ids.clone(),
                                &dec.candidate,
                                &eval,
                                Some(cfg.tv_download_category.clone()),
                            ),
                        )
                        .await
                    {
                        Ok(binding) => {
                            pending.fulfilled(&item.id, &dec.target_node_ids);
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

        pending.save(self, dry_run).await?;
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
            canary_only: !crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids)
                .is_empty(),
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
    pub(crate) fn build_tv_item_snapshots(
        item_id: &str,
        files: &[MediaFileEntry],
        file_details: &[MediaFileDetailsRow],
        all_bindings: &[TransferBinding],
        profile: &ArrQualityProfile,
        formats: &[CustomFormat],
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
                custom_format_score: det
                    .and_then(|d| crate::sonarr_radarr::local_format_points(d, profile, formats))
                    .unwrap_or(f.score),
                release_group: det
                    .and_then(|d| d.release_group.clone())
                    .or(parsed.release_group),
            };
            if let Some(d) = det {
                for nid in &d.node_ids {
                    if existing_by_node.get(nid).is_none_or(|old| {
                        crate::sonarr_radarr::snapshot_rank(old, profile)
                            < crate::sonarr_radarr::snapshot_rank(&snap, profile)
                    }) {
                        existing_by_node.insert(nid.clone(), snap.clone());
                    }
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
                    if queue_by_node.get(nid).is_none_or(|old| {
                        crate::sonarr_radarr::snapshot_rank(old, profile)
                            < crate::sonarr_radarr::snapshot_rank(&snap, profile)
                    }) {
                        queue_by_node.insert(nid.clone(), snap.clone());
                    }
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
        let guard = self.automation_guard(MediaKind::Tv);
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
        let matched_items: Vec<&CatalogItem> = monitored_items
            .iter()
            .copied()
            .filter(|it| {
                let meta = SonarrSeriesMeta::from_catalog_item(it);
                let alt_titles: Vec<String> = meta
                    .tvdb_id
                    .map(|tid| {
                        all_scene_mappings
                            .iter()
                            .filter(|sm| sm.tvdb_id == tid)
                            .map(|sm| sm.parse_term.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                tv_series_matches_title(&parsed, None, it, &meta, &alt_titles)
            })
            .collect();
        if matched_items.len() != 1 {
            if matched_items.len() > 1 {
                debug!(
                    release = %title,
                    count = matched_items.len(),
                    "skipping ambiguous IRC TV announce matching multiple series"
                );
            }
            return Ok(None);
        }
        let item = matched_items[0];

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
        if cfg.youtube_tv_auto_download && Self::youtube_series(item) {
            return Ok(None);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "handle_irc_announce_tv")?;
        let canary_ids = crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids);
        if !canary_ids.is_empty() && !canary_ids.contains(&item.id) {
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
            .search_quality_profile(MediaKind::Tv, &item.quality_profile)
            .await?;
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

        let (existing_by_node, queue_by_node) = Self::build_tv_item_snapshots(
            &item.id,
            &files,
            &file_details,
            &all_bindings,
            &profile,
            &custom_formats,
        );

        let requested_seasons: Option<Vec<i32>> = item
            .metadata_json
            .get("requested_seasons")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_i64().and_then(|n| i32::try_from(n).ok()))
                    .collect()
            })
            .filter(|v: &Vec<i32>| !v.is_empty());
        let has_wanted = resolved_node_ids.iter().any(|nid| {
            nodes.iter().find(|n| &n.id == nid).is_some_and(|n| {
                requested_seasons
                    .as_ref()
                    .is_none_or(|seasons| n.index_number.is_some_and(|s| seasons.contains(&s)))
                    && n.monitored
                    && (n.status != NodeStatus::Available
                        || !n.cutoff_met
                        || (profile.upgrade_allowed
                            && existing_by_node.get(nid).is_some_and(|disk| {
                                UpgradableSpecification::custom_format_cutoff_not_met_for_disk(
                                    &profile,
                                    &custom_formats,
                                    disk.custom_format_score,
                                )
                            })))
            })
        });
        if !has_wanted {
            return Ok(None);
        }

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
            std::slice::from_ref(&synthetic),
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
                    let rep = self
                        .indexers
                        .search_with_intent(q, IndexerSearchIntent::RacerAnnounce)
                        .await;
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
        let (latest_existing, latest_queue) = Self::build_tv_item_snapshots(
            &item.id,
            &files,
            &file_details,
            &latest_bindings,
            &profile,
            &custom_formats,
        );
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

        let _item_lock = self.lock_item_dispatch(&item.id).await;
        let Some(reserved) = self.tv_rss_reserved(&item.id).await? else {
            debug!(
                series = %item.title,
                release = %title,
                "skipping IRC announce grab: item has ambiguous active reservation"
            );
            return Ok(None);
        };
        if dec.target_node_ids.iter().any(|id| reserved.contains(id)) {
            debug!(
                series = %item.title,
                release = %title,
                "skipping IRC announce grab: target episode already reserved"
            );
            return Ok(None);
        }

        let binding = crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
            .scope(
                IndexerSearchIntent::RacerAnnounce,
                self.grab_automated_candidate(
                    guard,
                    &item.id,
                    dec.target_node_ids.clone(),
                    &dec.candidate,
                    &eval,
                    Some(effective_category),
                ),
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
                           AND COALESCE(json_extract(metadata_json, '$.episode_tvdb_conflict_at'), '') < ?1
                           AND (external_id IS NOT NULL OR json_extract(metadata_json,'$.local_release_title') IS NULL)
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
                    if let Err(e) = mgr.reconcile_tv_identities().await {
                        warn!(error=%e, "TV identity reconciliation deferred after metadata refresh");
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

        if refreshed > 0 {
            self.reconcile_tv_identities().await?;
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
    fn select_tvmaze_search_show(item: &CatalogItem, search_val: &Value) -> Option<Value> {
        let rows = search_val.as_array()?;
        let item_key = crate::canonical_title_key(&item.title);
        if item_key.is_empty() {
            return None;
        }
        let item_year = item.year.map(i64::from).filter(|&y| y > 0);
        let mut matched_id: Option<u64> = None;
        let mut matched_show: Option<Value> = None;

        for entry in rows {
            let Some(show) = entry.get("show") else {
                continue;
            };
            let Some(id) = show.get("id").and_then(Value::as_u64).filter(|&id| id > 0) else {
                continue;
            };
            let Some(name) = show.get("name").and_then(Value::as_str) else {
                continue;
            };
            let show_key = crate::canonical_title_key(name);
            if show_key.is_empty() || item_key != show_key {
                continue;
            }
            if let Some(expected_year) = item_year {
                let premiered_year = show
                    .get("premiered")
                    .and_then(Value::as_str)
                    .and_then(|s| s.get(..4))
                    .and_then(|y| y.parse::<i64>().ok());
                if premiered_year != Some(expected_year) {
                    continue;
                }
            }
            match matched_id {
                None => {
                    matched_id = Some(id);
                    matched_show = Some(show.clone());
                }
                Some(prev_id) if prev_id == id => {}
                Some(_) => return None,
            }
        }

        matched_show
    }

    // A shared alias can establish local file coverage, but cannot choose
    // which episode tree a provider should return. Check all IDs before using
    // even a cached TVMaze ID, or trying any fallback provider.
    #[cfg(feature = "tv")]
    async fn check_episode_tvdb_ids(
        &self,
        item: &CatalogItem,
        refs: &[ExternalIdRef],
    ) -> Result<()> {
        let parse = |raw: &str| raw.trim().parse::<u64>().ok();
        let inline = ["tvdb_id", "tvdbId", "tvdb"].into_iter().filter_map(|key| {
            let value = &item.metadata_json[key];
            value.as_u64().or_else(|| value.as_str().and_then(parse))
        });
        let primary = item
            .external_id
            .as_deref()
            .and_then(|value| value.split_once(':'))
            .filter(|(scheme, _)| scheme.trim().eq_ignore_ascii_case("tvdb"))
            .and_then(|(_, value)| parse(value));
        let linked = refs
            .iter()
            .filter(|r| r.scheme == ExternalIdScheme::Tvdb)
            .filter_map(|r| parse(&r.value));
        let mut ids = inline.chain(primary).chain(linked).filter(|&id| id > 0);
        if let Some(first) = ids.next() {
            if ids.any(|id| id != first) {
                // Respect the normal retry interval without claiming success
                // or writing back a stale catalog snapshot over operator edits.
                let id = item.id.clone();
                self.db
                    .with_conn(move |conn| {
                        conn.execute(
                            "UPDATE catalog_items SET metadata_json=json_set(metadata_json,
                           '$.episode_tvdb_conflict_at',?2) WHERE id=?1 AND kind='tv'",
                            params![id, Utc::now().to_rfc3339()],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))
                    })
                    .await?;
                warn!(series_id=%item.id, "Episode refresh paused because TVDB IDs conflict");
                return Err(MonarrError::Policy(
                    "Conflicting TVDB IDs. Episode refresh paused until the series identity is resolved.".into()
                ));
            }
        }
        Ok(())
    }

    #[cfg(feature = "tv")]
    pub(crate) async fn refresh_single_tv_show_tvmaze(&self, item: &CatalogItem) -> Result<usize> {
        if item.external_id.is_none() && item.metadata_json["local_release_title"].is_string() {
            return Err(MonarrError::Policy(
                "Link this local release to a series ID before refreshing episodes.".into(),
            ));
        }
        let ext_ids = self.db.list_external_ids(&item.id).await?;
        self.check_episode_tvdb_ids(item, &ext_ids).await?;
        let (tmdb_id, tvdb_id, mut tvmaze_id, imdb) =
            crate::metadata::resolve_external_ids(item, &ext_ids);
        let tvdb = tvdb_id.map(|n| n.to_string());
        let has_verified_provider_id = tvdb.is_some() || imdb.is_some() || tmdb_id.is_some();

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
                None if !has_verified_provider_id => self
                    .tvmaze_get_json(&format!(
                        "https://api.tvmaze.com/search/shows?q={}",
                        crate::urlencoding_simple(&item.title)
                    ))
                    .await
                    .ok()
                    .and_then(|v| Self::select_tvmaze_search_show(item, &v)),
                None => None,
            };
            if let Some(show_val) = show_val {
                let id = show_val
                    .get("id")
                    .and_then(Value::as_u64)
                    .filter(|&id| id > 0)
                    .ok_or_else(|| {
                        MonarrError::Parse("tvmaze show response missing valid positive id".into())
                    })?;
                let returned_tvdb = show_val
                    .pointer("/externals/thetvdb")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                    .map(|v| v.to_string());
                if let (Some(existing), Some(returned)) =
                    (tvdb.as_deref(), returned_tvdb.as_deref())
                {
                    if existing != returned {
                        return Err(MonarrError::Parse(format!(
                            "tvmaze show {id} tvdb mismatch: expected {existing}, got {returned}"
                        )));
                    }
                }
                let returned_imdb = show_val
                    .pointer("/externals/imdb")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let (Some(existing), Some(returned)) = (imdb.as_deref(), returned_imdb) {
                    if !existing.eq_ignore_ascii_case(returned) {
                        return Err(MonarrError::Parse(format!(
                            "tvmaze show {id} imdb mismatch: expected {existing}, got {returned}"
                        )));
                    }
                }

                tvmaze_id = Some(id);
                resolved_poster_url = show_val
                    .pointer("/image/original")
                    .or_else(|| show_val.pointer("/image/medium"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| s.starts_with("https://"))
                    .map(ToOwned::to_owned);
                if let Some(tid_str) = returned_tvdb {
                    let _ = self
                        .db
                        .upsert_external_id(&ExternalIdRef {
                            catalog_item_id: item.id.clone(),
                            scheme: ExternalIdScheme::Tvdb,
                            value: tid_str,
                        })
                        .await;
                }
                if let Some(iid) = returned_imdb {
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
            let fill =
                |obj: &mut serde_json::Map<String, Value>, key: &str, value: Option<&str>| {
                    let empty = obj
                        .get(key)
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty());
                    match value.filter(|_| empty) {
                        Some(value) => {
                            obj.insert(key.to_string(), json!(value));
                            true
                        }
                        None => false,
                    }
                };
            let _ = self
                .db
                .edit_catalog_metadata(&item.id, move |item| {
                    let Some(obj) = item.metadata_json.as_object_mut() else {
                        return false;
                    };
                    let mut changed = !obj.contains_key("tvmaze_id");
                    if changed {
                        obj.insert("tvmaze_id".to_string(), json!(maze_id));
                    }
                    changed |= fill(obj, "poster_url", resolved_poster_url.as_deref());
                    changed |= fill(obj, "overview", resolved_overview.as_deref());
                    changed |= fill(obj, "network", resolved_network.as_deref());
                    changed
                })
                .await;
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
        let mut existing_ep_by_coord: HashMap<(i32, i32), CatalogNode> = HashMap::new();
        let mut ambiguous_coords: HashSet<(i32, i32)> = HashSet::new();
        let mut existing_special_by_maze_id: HashMap<u64, CatalogNode> = HashMap::new();
        let mut ambiguous_special_maze_ids: HashSet<u64> = HashSet::new();
        let reviewed = |node: &CatalogNode| {
            node.domain_meta
                .get("reviewed_episode_order")
                .and_then(Value::as_bool)
                == Some(true)
        };
        let maze_identity = |node: &CatalogNode| {
            node.domain_meta
                .get("tvmaze_episode_id")
                .and_then(Value::as_u64)
                .filter(|&id| id > 0)
        };
        let mut reviewed_maze_ids = HashSet::new();
        let mut used_node_ids: HashSet<String> = HashSet::with_capacity(existing_nodes.len());
        let mut existing_special_nums: HashMap<String, i32> = HashMap::new();
        let mut max_existing_special_ep: i32 = 0;

        for n in &existing_nodes {
            used_node_ids.insert(n.id.clone());
            by_key.insert(
                (n.node_kind, n.index_number.unwrap_or(0), n.secondary_index),
                n.clone(),
            );
            if n.node_kind == CatalogNodeKind::Episode {
                if let (Some(s_n), Some(ep_n)) = (n.index_number, n.secondary_index) {
                    if existing_ep_by_coord
                        .insert((s_n, ep_n), n.clone())
                        .is_some()
                    {
                        ambiguous_coords.insert((s_n, ep_n));
                    }
                    if reviewed(n) {
                        reviewed_maze_ids.extend(maze_identity(n));
                    }
                    if s_n == 0 {
                        max_existing_special_ep = max_existing_special_ep.max(ep_n);
                        existing_special_nums.insert(n.id.clone(), ep_n);
                        if let Some(mid) = maze_identity(n) {
                            if existing_special_by_maze_id.insert(mid, n.clone()).is_some() {
                                ambiguous_special_maze_ids.insert(mid);
                            }
                        }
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
        let season_default = |number: i32| {
            if let Some(seasons) = item
                .metadata_json
                .get("requested_seasons")
                .and_then(Value::as_array)
            {
                item.monitored
                    && seasons
                        .iter()
                        .any(|s| s.as_i64() == Some(i64::from(number)))
            } else if number == 0 {
                meta.monitor_specials
            } else {
                default_monitored
            }
        };
        let now = Utc::now();

        // Validate and normalize TVMaze episodes before any mutation.
        struct ParsedMazeEp<'a> {
            ep: &'a Value,
            ep_type: Option<&'a str>,
            maze_id: Option<u64>,
            raw_s: i32,
            raw_e: i32,
            is_special: bool,
        }

        let mut parsed_eps: Vec<ParsedMazeEp<'_>> = Vec::with_capacity(eps_arr.len());
        let mut seen_maze_ids: HashSet<u64> = HashSet::with_capacity(eps_arr.len());
        let mut vacating_special_ids: HashSet<String> = HashSet::new();
        let mut used_special_nums: HashSet<i32> = HashSet::new();

        for ep in eps_arr {
            if !ep.is_object() {
                return Err(MonarrError::Parse(
                    "tvmaze episode entry must be an object".into(),
                ));
            }
            let maze_id = match ep.get("id") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let id = v.as_u64().filter(|&id| id > 0).ok_or_else(|| {
                        MonarrError::Parse("tvmaze episode id must be a positive integer".into())
                    })?;
                    if !seen_maze_ids.insert(id) {
                        return Err(MonarrError::Policy(format!(
                            "duplicate tvmaze episode id {id} in refresh batch"
                        )));
                    }
                    if ambiguous_special_maze_ids.contains(&id) {
                        return Err(MonarrError::Policy(format!(
                            "ambiguous existing special mapping for tvmaze episode id {id}"
                        )));
                    }
                    Some(id)
                }
            };
            let raw_s = match ep.get("season") {
                None | Some(Value::Null) => 0,
                Some(v) => v
                    .as_i64()
                    .and_then(|s| i32::try_from(s).ok())
                    .filter(|&s| s >= 0)
                    .ok_or_else(|| {
                        MonarrError::Parse(
                            "tvmaze episode season must be a non-negative integer".into(),
                        )
                    })?,
            };
            let raw_e = match ep.get("number") {
                None | Some(Value::Null) => 0,
                Some(v) => v
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|&n| n >= 0)
                    .ok_or_else(|| {
                        MonarrError::Parse(
                            "tvmaze episode number must be a non-negative integer".into(),
                        )
                    })?,
            };
            let ep_type = ep.get("type").and_then(Value::as_str);
            let is_special = raw_s == 0
                || matches!(
                    ep_type,
                    Some("significant_special" | "insignificant_special")
                );
            if is_special && raw_e > 0 && raw_s == 0 {
                used_special_nums.insert(raw_e);
                if let Some(mid) = maze_id {
                    if let Some(existing) = existing_special_by_maze_id.get(&mid) {
                        if existing.secondary_index != Some(raw_e) && !reviewed(existing) {
                            vacating_special_ids.insert(existing.id.clone());
                        }
                    }
                }
            }
            parsed_eps.push(ParsedMazeEp {
                ep,
                ep_type,
                maze_id,
                raw_s,
                raw_e,
                is_special,
            });
        }

        for (node_id, &ep_n) in &existing_special_nums {
            if !vacating_special_ids.contains(node_id) {
                used_special_nums.insert(ep_n);
            }
        }

        type NormalizedMazeEp<'a> = (i32, i32, &'a Value, Option<&'a str>, Option<u64>);
        let mut normalized: Vec<NormalizedMazeEp<'_>> = Vec::with_capacity(parsed_eps.len());
        let mut unnumbered_specials: Vec<ParsedMazeEp<'_>> = Vec::new();
        for p in parsed_eps {
            if p.is_special {
                if p.raw_e > 0 && p.raw_s == 0 {
                    normalized.push((0, p.raw_e, p.ep, p.ep_type, p.maze_id));
                } else {
                    unnumbered_specials.push(p);
                }
            } else if p.raw_s > 0 && p.raw_e > 0 {
                normalized.push((p.raw_s, p.raw_e, p.ep, p.ep_type, p.maze_id));
            }
        }

        unnumbered_specials.sort_by_key(|p| {
            let air =
                p.ep.get("airstamp")
                    .and_then(Value::as_str)
                    .or_else(|| p.ep.get("airdate").and_then(Value::as_str))
                    .unwrap_or("9999-12-31")
                    .to_string();
            (air, p.maze_id.unwrap_or(u64::MAX))
        });
        let mut next_special_ep = max_existing_special_ep.checked_add(1);
        for p in unnumbered_specials {
            let assigned = if let Some(existing_num) = p
                .maze_id
                .and_then(|mid| existing_special_by_maze_id.get(&mid))
                .and_then(|n| n.secondary_index)
            {
                existing_num
            } else {
                let mut candidate = next_special_ep;
                while let Some(n) = candidate {
                    if !used_special_nums.contains(&n) {
                        break;
                    }
                    candidate = n.checked_add(1);
                }
                let num = candidate.ok_or_else(|| {
                    MonarrError::Parse("special episode numbers exhausted".into())
                })?;
                used_special_nums.insert(num);
                next_special_ep = num.checked_add(1);
                num
            };
            normalized.push((0, assigned, p.ep, p.ep_type, p.maze_id));
        }

        let mut seen_coords: HashSet<(i32, i32)> = HashSet::with_capacity(normalized.len());
        for &(s_num, e_num, _, _, _) in &normalized {
            if !seen_coords.insert((s_num, e_num)) {
                return Err(MonarrError::Policy(format!(
                    "duplicate episode coordinate S{s_num:02}E{e_num:02} in refresh batch"
                )));
            }
        }

        let mut resolutions: Vec<Option<CatalogNode>> = Vec::with_capacity(normalized.len());
        for &(s_num, e_num, _, _, maze_id) in &normalized {
            if ambiguous_coords.contains(&(s_num, e_num)) {
                return Err(MonarrError::Policy(format!(
                    "ambiguous existing coordinate S{s_num:02}E{e_num:02}"
                )));
            }

            if s_num == 0 {
                if let Some(mid) = maze_id {
                    if let Some(existing) = existing_special_by_maze_id.get(&mid) {
                        if let Some(occ) = existing_ep_by_coord.get(&(0, e_num)) {
                            if occ.id != existing.id && !vacating_special_ids.contains(&occ.id) {
                                return Err(MonarrError::Policy(format!(
                                    "S00E{e_num:02} already occupied by node {}",
                                    occ.id
                                )));
                            }
                        }
                        resolutions.push(Some(existing.clone()));
                        continue;
                    }
                }
            }

            if let Some(occ) = existing_ep_by_coord.get(&(s_num, e_num)) {
                if s_num == 0 && vacating_special_ids.contains(&occ.id) {
                    resolutions.push(None);
                    continue;
                }
                if let (Some(mid), Some(occ_mid)) = (maze_id, maze_identity(occ)) {
                    if mid != occ_mid {
                        return Err(MonarrError::Policy(format!(
                            "S{s_num:02}E{e_num:02} owned by tvmaze_episode_id {occ_mid}, cannot assign {mid}"
                        )));
                    }
                }
                resolutions.push(Some(occ.clone()));
            } else {
                resolutions.push(None);
            }
        }

        let mut batch: Vec<CatalogNode> = Vec::new();
        let mut seen_seasons: HashSet<i32> = HashSet::new();

        for ((s_num, e_num, ep, ep_type, tvmaze_ep_id), resolved) in
            normalized.into_iter().zip(resolutions)
        {
            // Provider orders can disagree for the same season. Apply this only
            // after batch validation so a conflicting provider ID still fails.
            if let Some(node) = resolved.as_ref().filter(|n| reviewed(n)) {
                if node.index_number != Some(s_num)
                    || node.secondary_index != Some(e_num)
                    || maze_identity(node) != tvmaze_ep_id
                    || ep.get("name").and_then(Value::as_str) != Some(node.title.as_str())
                {
                    continue;
                }
            } else if tvmaze_ep_id.is_some_and(|id| reviewed_maze_ids.contains(&id)) {
                // A moved provider ID must not create a second copy of a reviewed episode.
                continue;
            }
            if seen_seasons.insert(s_num)
                && !by_key.contains_key(&(CatalogNodeKind::Season, s_num, None))
                && !by_key.contains_key(&(CatalogNodeKind::Special, s_num, None))
            {
                let season_mon = season_default(s_num);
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
            // The timestamp loses the local date that daily releases are named after.
            let air_date = ep
                .get("airdate")
                .and_then(Value::as_str)
                .filter(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok());
            let runtime = ep.get("runtime").and_then(Value::as_u64).unwrap_or(0);
            let overview = ep
                .get("summary")
                .and_then(Value::as_str)
                .map(strip_basic_html);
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

            if let Some(mut existing) = resolved {
                let mut changed = false;
                if existing.index_number != Some(s_num) {
                    existing.index_number = Some(s_num);
                    changed = true;
                }
                if existing.secondary_index != Some(e_num) {
                    existing.secondary_index = Some(e_num);
                    changed = true;
                }
                if existing.title != title && title != "Episode" {
                    existing.title = title;
                    changed = true;
                }
                if existing.air_or_release_at != air_dt && air_dt.is_some() {
                    existing.air_or_release_at = air_dt;
                    changed = true;
                }
                if !existing.domain_meta.is_object() {
                    existing.domain_meta = json!({});
                }
                if air_dt.is_some()
                    && existing.domain_meta.get("air_date").and_then(Value::as_str) != air_date
                {
                    existing.domain_meta["air_date"] = json!(air_date);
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
                let base_id = format!("{}:s{s_num:02}e{e_num:02}", item.id);
                let node_id = if !used_node_ids.contains(&base_id) {
                    base_id
                } else {
                    let mut candidate = match tvmaze_ep_id {
                        Some(mid) => format!("{base_id}:tvmaze:{mid}"),
                        None => format!("{base_id}:v2"),
                    };
                    let mut suffix = 2usize;
                    while used_node_ids.contains(&candidate) {
                        suffix += 1;
                        candidate = match tvmaze_ep_id {
                            Some(mid) => format!("{base_id}:tvmaze:{mid}:{suffix}"),
                            None => format!("{base_id}:v{suffix}"),
                        };
                    }
                    candidate
                };
                used_node_ids.insert(node_id.clone());

                let season_monitored = by_key
                    .get(&(CatalogNodeKind::Season, s_num, None))
                    .or_else(|| by_key.get(&(CatalogNodeKind::Special, s_num, None)))
                    .map(|s| s.monitored)
                    .unwrap_or_else(|| season_default(s_num));
                batch.push(CatalogNode {
                    id: node_id,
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
                        "air_date": air_date,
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
        let now = Utc::now();
        let stamped = self
            .db
            .edit_catalog_metadata(&item.id, move |item| {
                if !item.metadata_json.is_object() {
                    item.metadata_json = json!({});
                }
                if let Some(obj) = item.metadata_json.as_object_mut() {
                    obj.remove("episode_tvdb_conflict_at");
                    obj.insert("metadata_refreshed_at".to_string(), json!(now.to_rfc3339()));
                }
                true
            })
            .await;
        let Ok((current, _)) = stamped else { return };
        match self.db.list_catalog_nodes(&item.id).await {
            Ok(nodes) if !nodes.is_empty() => {
                let status = SonarrDomain::compute_tv_item_status(&nodes, current.monitored, now)
                    .to_string();
                let id = item.id.clone();
                let _ = self
                    .db
                    .with_conn(move |conn| {
                        Database::set_catalog_item_status_conn(conn, &id, &status, now)
                    })
                    .await;
            }
            _ => {}
        }
    }

    #[cfg(feature = "tv")]
    async fn refresh_tv_episodes_fallback(
        &self,
        item: &CatalogItem,
        ext_ids: &[ExternalIdRef],
    ) -> Result<usize> {
        self.check_episode_tvdb_ids(item, ext_ids).await?;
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
                    if let Ok(found) = tmdb_client.find_by_external_id(tvdb_s, "tvdb_id").await {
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
        let mut validated_base = monarr_kernel::validate_http_url_with_policy(
            base_url.trim().trim_end_matches('/'),
            monarr_core::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        validated_base.set_query(None);
        validated_base.set_fragment(None);

        let mut synthetic_eps = Vec::new();
        let mut season_nums: Vec<i32> = detail.seasons.iter().map(|s| s.season_number).collect();
        if !season_nums.contains(&0) {
            season_nums.insert(0, 0);
        }
        for s_num in season_nums {
            self.tmdb_limiter.acquire().await;
            let mut url = validated_base.clone();
            {
                let Ok(mut segs) = url.path_segments_mut() else {
                    continue;
                };
                segs.pop_if_empty();
                segs.push("tv");
                segs.push(&tmdb_id.to_string());
                segs.push("season");
                segs.push(&s_num.to_string());
            }
            url.query_pairs_mut().append_pair("api_key", &api_key);
            let tmdb_http = self.tmdb_http_client_for(Some(base_url.as_str()));
            let Ok(resp) = tmdb_http
                .get(url)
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
                        "id": Value::Null,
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

        let mut token = self.tvdb_v4_token(&api_key, false).await?;
        let mut synthetic_eps = Vec::new();
        let mut page = 0u32;
        let mut retried_401 = false;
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
            if resp.status() == reqwest::StatusCode::UNAUTHORIZED && !retried_401 {
                retried_401 = true;
                token = self.tvdb_v4_token(&api_key, true).await?;
                continue;
            }
            if !resp.status().is_success() {
                break;
            }
            let body: Value = monarr_kernel::read_bounded_json(resp, 8 * 1024 * 1024)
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
                    "id": Value::Null,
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
    async fn tvdb_v4_token(&self, api_key: &str, force_refresh: bool) -> Result<String> {
        use sha2::{Digest, Sha256};
        /// Cached `(jwt, expires_at)` keyed by `(sha256(api_key), base_url)`.
        type TvdbJwtCache = Mutex<HashMap<(String, String), (String, DateTime<Utc>)>>;
        static TVDB_JWT_CACHE: OnceLock<TvdbJwtCache> = OnceLock::new();
        let login_url = "https://api4.thetvdb.com/v4/login";
        let key_hash = hex::encode(Sha256::digest(api_key.as_bytes()));
        let cache_key = (key_hash, login_url.to_string());
        let cache = TVDB_JWT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if !force_refresh {
            if let Ok(guard) = cache.lock() {
                if let Some((tok, exp)) = guard.get(&cache_key) {
                    if *exp > Utc::now() + ChronoDuration::minutes(5) {
                        return Ok(tok.clone());
                    }
                }
            }
        } else if let Ok(mut guard) = cache.lock() {
            guard.remove(&cache_key);
        }
        let resp = self
            .http
            .post(login_url)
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
        let body: Value = monarr_kernel::read_bounded_json(resp, 1024 * 1024)
            .await
            .map_err(|e| MonarrError::Parse(format!("TVDB login JSON error: {e}")))?;
        let token = body
            .pointer("/data/token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("TVDB login missing token".into()))?
            .to_string();
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 16 {
                guard.clear();
            }
            guard.insert(
                cache_key,
                (token.clone(), Utc::now() + ChronoDuration::hours(24)),
            );
        }
        Ok(token)
    }

    #[cfg(not(feature = "tv"))]
    pub async fn refresh_tv_series_metadata(&self, _item_id: Option<&str>) -> Result<Value> {
        Err(MonarrError::ModuleUnavailable("media-tv".into()))
    }

    async fn tvmaze_get_json(&self, url: &str) -> Result<Value> {
        #[cfg(test)]
        let owned_url: Option<String> = if let Some(ref base) = self.tvmaze_test_base {
            let base = base.trim_end_matches('/');
            let Some(rest) = url.strip_prefix("https://api.tvmaze.com") else {
                return Err(MonarrError::Network(
                    "TVMaze test override rejected unexpected host".into(),
                ));
            };
            Some(format!("{base}{rest}"))
        } else {
            None
        };
        #[cfg(test)]
        let url = owned_url.as_deref().unwrap_or(url);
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
        let default_qp_id = profiles.first().map_or(1, |p| p.compat_id);

        let shows: Vec<Value> = if let Some(tvdb_str) = trimmed.strip_prefix("tvdb:") {
            let val = tvdb_str.trim();
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                Vec::new()
            } else if let Ok(mut u) = url::Url::parse("https://api.tvmaze.com/lookup/shows") {
                u.query_pairs_mut().append_pair("thetvdb", val);
                match self.tvmaze_get_json(u.as_str()).await {
                    Ok(v) => vec![v],
                    Err(_) => Vec::new(),
                }
            } else {
                Vec::new()
            }
        } else if let Some(imdb_str) = trimmed.strip_prefix("imdb:") {
            let val = imdb_str.trim();
            if val.is_empty()
                || !val
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                Vec::new()
            } else if let Ok(mut u) = url::Url::parse("https://api.tvmaze.com/lookup/shows") {
                u.query_pairs_mut().append_pair("imdb", val);
                match self.tvmaze_get_json(u.as_str()).await {
                    Ok(v) => vec![v],
                    Err(_) => Vec::new(),
                }
            } else {
                Vec::new()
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
    pub(crate) fn catalog_item_to_sonarr_json_with_data(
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
            .find(|p| p.name.eq_ignore_ascii_case(&item.quality_profile))
            .or_else(|| profiles.first())
            .map_or(1, |p| p.compat_id);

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
    pub(crate) async fn resolve_sonarr_series_item(&self, sid: u64) -> Result<CatalogItem> {
        if let Some(iid) = self.db.resolve_compat_id("sonarr", "item", sid).await? {
            return match self.db.get_catalog_item(&iid).await? {
                Some(item) if item.kind == MediaKind::Tv => Ok(item),
                _ => Err(MonarrError::NotFound(format!(
                    "sonarr compat series {sid} not found"
                ))),
            };
        }
        let mut matches = self
            .db
            .list_catalog_items(Some(MediaKind::Tv))
            .await?
            .into_iter()
            .filter(|it| sonarr_compat_series_id(it) == sid);
        let Some(first) = matches.next() else {
            return Err(MonarrError::NotFound(format!(
                "sonarr compat series {sid} not found"
            )));
        };
        if matches.next().is_some() {
            return Err(MonarrError::Parse(format!(
                "ambiguous sonarr compat series {sid}"
            )));
        }
        let _ = self
            .db
            .get_or_assign_compat_id("sonarr", "item", &first.id, Some(sid))
            .await;
        Ok(first)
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
                    .find(|p| p.compat_id == pid)
                    .map(|p| p.name.clone())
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
        let safe_title = crate::sanitize_filename(&title);
        let folder_name = match year {
            Some(y) if y > 0 => format!("{safe_title} ({y})"),
            _ => safe_title,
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
                let _ = mgr
                    .sonarr_compat_search_item_with_intent(
                        &id_clone,
                        None,
                        IndexerSearchIntent::BacklogHunt,
                    )
                    .await;
            });
        }

        let mut dto = self.catalog_item_to_sonarr_json(&item, &profiles).await;
        dto["id"] = json!(self.sonarr_series_id_for(&item).await);
        Ok(dto)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_series_update(&self, id: u64, body: Value) -> Result<Value> {
        let mut item = self.resolve_sonarr_series_item(id).await?;
        let previous_profile = item.quality_profile.clone();
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;

        if let Some(mon) = body.get("monitored").and_then(Value::as_bool) {
            item.monitored = mon;
        }
        if let Some(pid) = body.get("qualityProfileId").and_then(Value::as_u64) {
            if let Some(row) = profiles.iter().find(|p| p.compat_id == pid) {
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
                .unwrap_or_else(|| self.media_cfg().tv_root);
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
        if item.quality_profile != previous_profile {
            monarr_scoring::refresh_tv_series_cutoffs(&self.db, &item.id).await?;
        }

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
            // Clients send back the whole series they read. Only a season that differs from
            // what that read reports is an edit. The rest must not reset its episodes.
            let stored: HashMap<i32, bool> =
                Self::compute_aggregates_from_nodes(&nodes, Utc::now())
                    .into_iter()
                    .map(|s| (s.season_number, s.season_monitored))
                    .collect();
            let mut season_mon_map = HashMap::new();
            for s in seasons {
                if let (Some(sn), Some(mon)) = (
                    s.get("seasonNumber").and_then(Value::as_i64),
                    s.get("monitored").and_then(Value::as_bool),
                ) {
                    if stored
                        .get(&(sn as i32))
                        .is_some_and(|&current| current != mon)
                    {
                        season_mon_map.insert(sn as i32, mon);
                    }
                }
            }
            nodes.retain(|n| {
                n.index_number
                    .is_some_and(|sn| season_mon_map.contains_key(&sn))
            });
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

        let preferences = self
            .db
            .verified_episode_preferences(
                series_id
                    .and_then(|_| target_items.first())
                    .map(|it| it.id.clone()),
            )
            .await?;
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
        let badges = if include_episode_file {
            self.db
                .monarr_verified_files(
                    &all_files.iter().map(|mf| mf.id.clone()).collect::<Vec<_>>(),
                )
                .await?
        } else {
            HashMap::new()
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
            let file_id_by_node_id = index_node_to_file_ids(
                details
                    .iter()
                    .map(|d| (d.media_file_id.as_str(), d.node_ids.as_slice()))
                    .chain(
                        links
                            .iter()
                            .map(|(fid, node_ids)| (fid.as_str(), node_ids.as_slice())),
                    ),
                &files_by_id,
                &preferences,
            );

            for n in &nodes {
                let Some((eid, dto)) = resolve_matching_episode_dto(
                    &it,
                    sid,
                    n,
                    episode_ids.as_deref(),
                    episode_file_id,
                    include_episode_file,
                    &badges,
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
        let preferences = self
            .db
            .verified_episode_preferences(
                series_id
                    .and_then(|_| target_items.first())
                    .map(|it| it.id.clone()),
            )
            .await?;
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
                    let badges = if include_episode_file {
                        match db
                            .monarr_verified_files(
                                &files.iter().map(|mf| mf.id.clone()).collect::<Vec<_>>(),
                            )
                            .await
                        {
                            Ok(m) => m,
                            Err(e) => {
                                let _ = tx.send(Err(e)).await;
                                return;
                            }
                        }
                    } else {
                        HashMap::new()
                    };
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
                    let file_id_by_node_id = index_node_to_file_ids(
                        details
                            .iter()
                            .map(|d| (d.media_file_id.as_str(), d.node_ids.as_slice())),
                        &files_by_id,
                        &preferences,
                    );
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
                            &badges,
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

            let badges = self
                .db
                .monarr_verified_files(
                    &files
                        .iter()
                        .filter(|mf| {
                            file_ids
                                .as_ref()
                                .is_none_or(|ids| ids.contains(&sonarr_compat_episode_file_id(mf)))
                        })
                        .map(|mf| mf.id.clone())
                        .collect::<Vec<_>>(),
                )
                .await?;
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
                let mut dto =
                    build_sonarr_episode_file_dto(&it, sid, mf, det, season_num, cutoff_met, mi);
                dto.monarr_verified = mf.is_monarr_verified(&badges);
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

                    let badges = match db
                        .monarr_verified_files(
                            &files
                                .iter()
                                .filter(|mf| {
                                    wanted_file_set.as_ref().is_none_or(|ids| {
                                        ids.contains(&sonarr_compat_episode_file_id(mf))
                                    })
                                })
                                .map(|mf| mf.id.clone())
                                .collect::<Vec<_>>(),
                        )
                        .await
                    {
                        Ok(m) => m,
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                    };
                    for mf in &files {
                        let fid = sonarr_compat_episode_file_id(mf);
                        if let Some(ref set) = wanted_file_set {
                            if !set.contains(&fid) {
                                continue;
                            }
                        }
                        let mut dto = build_episode_file_dto_for_entry(
                            &it,
                            sid,
                            mf,
                            &details_by_file_id,
                            &nodes_by_id,
                            &nodes_by_episode_file_id,
                            &mediainfo_map,
                        );
                        dto.monarr_verified = mf.is_monarr_verified(&badges);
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
    pub async fn sonarr_compat_episode_file_update_batch(
        &self,
        updates: Vec<(u64, Value)>,
    ) -> Result<Vec<Value>> {
        self.ensure_domain_mutation_allowed(
            MediaKind::Tv,
            "sonarr_compat_episode_file_update_batch",
        )?;
        crate::domain_automation::validate_file_update_batch_envelope(&updates)?;

        let items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        let item_by_id: HashMap<String, CatalogItem> = items
            .into_iter()
            .filter(|it| it.kind == MediaKind::Tv && !it.kind.is_restricted())
            .map(|it| (it.id.clone(), it))
            .collect();
        let compat_ids = self
            .db
            .list_compat_id_map("sonarr", "item")
            .await
            .unwrap_or_default();
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Tv)).await?;
        let qdefs = self
            .db
            .list_quality_definitions(MediaKind::Tv)
            .await
            .unwrap_or_default();

        let active_files = self.db.list_media_files_for_kind(MediaKind::Tv).await?;
        let files_by_internal_id: HashMap<String, MediaFileEntry> = active_files
            .into_iter()
            .map(|mf| (mf.id.clone(), mf))
            .collect();
        let details_by_item = self
            .db
            .list_media_file_details_for_kind(MediaKind::Tv)
            .await
            .unwrap_or_default();
        let mut details_by_file_id: HashMap<String, MediaFileDetailsRow> = HashMap::new();
        for rows in details_by_item.into_values() {
            for row in rows {
                details_by_file_id.insert(row.media_file_id.clone(), row);
            }
        }
        let mediainfo_map = self.load_all_tv_mediainfo_map().await.unwrap_or_default();
        let mut nodes_by_item: HashMap<String, Vec<CatalogNode>> = HashMap::new();
        let now = Utc::now();

        struct PreparedEpisodeUpdate {
            item: CatalogItem,
            sid: u64,
            mf: MediaFileEntry,
            row: MediaFileDetailsRow,
            season_number: Option<i32>,
            cutoff_met: bool,
        }
        let mut prepared = Vec::with_capacity(updates.len());
        let mut rows_to_upsert = Vec::with_capacity(updates.len());
        let mut nodes_to_update: HashMap<String, CatalogNode> = HashMap::new();

        for (fid, payload) in updates {
            let resolved = self.db.resolve_compat_id("sonarr", "file", fid).await?;
            let mf = resolved
                .as_deref()
                .and_then(|iid| files_by_internal_id.get(iid))
                .or_else(|| {
                    files_by_internal_id
                        .values()
                        .find(|f| sonarr_compat_episode_file_id(f) == fid)
                })
                .cloned()
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("sonarr episodefile {fid} not found"))
                })?;
            let item = item_by_id.get(&mf.catalog_item_id).ok_or_else(|| {
                MonarrError::NotFound(format!("sonarr episodefile {fid} not found"))
            })?;
            let sid = compat_ids
                .get(&item.id)
                .copied()
                .unwrap_or_else(|| sonarr_compat_series_id(item));
            let existing = details_by_file_id.get(&mf.id);

            if !nodes_by_item.contains_key(&item.id) {
                let nodes = self
                    .db
                    .list_catalog_nodes(&item.id)
                    .await
                    .unwrap_or_default();
                nodes_by_item.insert(item.id.clone(), nodes);
            }
            let item_nodes = nodes_by_item
                .get(&item.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let linked_nodes: Vec<&CatalogNode> = item_nodes
                .iter()
                .filter(|n| {
                    n.node_kind == CatalogNodeKind::Episode
                        && (existing.is_some_and(|d| d.node_ids.iter().any(|nid| nid == &n.id))
                            || n.domain_meta.get("episode_file_id").and_then(Value::as_str)
                                == Some(mf.id.as_str()))
                })
                .collect();
            let first_node = linked_nodes.first().copied();
            let season_number = first_node.and_then(|n| n.index_number);
            let mut cutoff_met = first_node.map(|n| n.cutoff_met).unwrap_or(true);
            let linked_ep_ids: Vec<u64> = linked_nodes
                .iter()
                .map(|n| sonarr_compat_episode_id(n))
                .collect();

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
            let current_media_info = mediainfo_map
                .get(&mf.id)
                .and_then(|mi| serde_json::to_value(build_sonarr_mediainfo_dto(mi)).ok());
            let obj = payload.as_object().ok_or_else(|| {
                MonarrError::Parse("episodefile payload must be a JSON object".into())
            })?;
            crate::domain_automation::validate_immutable_file_fields(
                obj,
                &crate::domain_automation::ImmutableFileExpectations {
                    path: &path_str,
                    relative_path: Some(&rel_path),
                    original_file_path: existing.and_then(|d| d.original_file_path.as_deref()),
                    size: mf.size_bytes,
                    series_id: Some(sid),
                    movie_id: None,
                    artist_id: None,
                    album_id: None,
                    season_number: Some(season_number.unwrap_or(1)),
                    episode_ids: Some(&linked_ep_ids),
                    media_info: current_media_info.as_ref(),
                    audio_tags: None,
                },
            )?;
            let _ = crate::domain_automation::validate_optional_indexer_flags(obj)?;

            let mut row = existing.cloned().unwrap_or_else(|| {
                let parsed = parse_episode_title(&path_str);
                MediaFileDetailsRow {
                    media_file_id: mf.id.clone(),
                    node_ids: linked_nodes.iter().map(|n| n.id.clone()).collect(),
                    quality_json: serde_json::to_value(&parsed.quality)
                        .unwrap_or_else(|_| json!({})),
                    custom_formats_json: json!([]),
                    release_group: None,
                    scene_name: None,
                    edition: None,
                    languages_json: json!([{ "id": 1, "name": "English" }]),
                    original_file_path: None,
                    updated_at: now,
                }
            });

            if let Some(q_val) = obj.get("quality").filter(|v| !v.is_null()) {
                let parsed_qm =
                    crate::domain_automation::parse_validated_video_quality(q_val, false)?;
                row.quality_json = serde_json::to_value(&parsed_qm)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                let profile = Self::resolve_arr_quality_profile_from_rows(
                    MediaKind::Tv,
                    &item.quality_profile,
                    &profiles,
                    &qdefs,
                );
                cutoff_met =
                    !UpgradableSpecification::quality_cutoff_not_met(&profile, &parsed_qm, None);
                for node in &linked_nodes {
                    let mut updated_node = (*node).clone();
                    updated_node.cutoff_met = cutoff_met;
                    updated_node.updated_at = now;
                    nodes_to_update.insert(updated_node.id.clone(), updated_node);
                }
            }
            if let Some(l_val) = obj.get("languages").filter(|v| !v.is_null()) {
                row.languages_json = crate::domain_automation::parse_validated_languages(l_val)?;
            }
            if let Some(rg) = crate::domain_automation::validate_optional_file_meta_string(
                obj,
                "releaseGroup",
                128,
            )? {
                row.release_group = rg;
            }
            if let Some(sn) =
                crate::domain_automation::validate_optional_file_meta_string(obj, "sceneName", 256)?
            {
                row.scene_name = sn;
            }
            if let Some(ed) =
                crate::domain_automation::validate_optional_file_meta_string(obj, "edition", 128)?
            {
                row.edition = ed;
            }
            row.updated_at = now;

            rows_to_upsert.push(row.clone());
            prepared.push(PreparedEpisodeUpdate {
                item: item.clone(),
                sid,
                mf,
                row,
                season_number,
                cutoff_met,
            });
        }

        self.db
            .upsert_media_file_details_batch(&rows_to_upsert)
            .await?;
        if !nodes_to_update.is_empty() {
            let node_batch: Vec<CatalogNode> = nodes_to_update.into_values().collect();
            self.db.upsert_catalog_nodes_batch(&node_batch).await?;
        }

        let badges = self
            .db
            .monarr_verified_files(&prepared.iter().map(|p| p.mf.id.clone()).collect::<Vec<_>>())
            .await?;
        let mut out = Vec::with_capacity(prepared.len());
        for p in &prepared {
            let mi = mediainfo_map.get(&p.mf.id);
            let mut dto = build_sonarr_episode_file_dto(
                &p.item,
                p.sid,
                &p.mf,
                Some(&p.row),
                p.season_number,
                p.cutoff_met,
                mi,
            );
            dto.monarr_verified = p.mf.is_monarr_verified(&badges);
            out.push(serde_json::to_value(dto).map_err(|e| MonarrError::Internal(e.to_string()))?);
        }
        Ok(out)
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
            "reasons": rep.reasons,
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
        self.sonarr_compat_search_item_with_intent(
            item_id,
            target_node_id,
            IndexerSearchIntent::Interactive,
        )
        .await
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_search_item_with_intent(
        &self,
        item_id: &str,
        target_node_id: Option<String>,
        intent: IndexerSearchIntent,
    ) -> Result<Value> {
        if intent != IndexerSearchIntent::Interactive
            && self.media_cfg().youtube_tv_auto_download
            && self
                .db
                .get_catalog_item(item_id)
                .await?
                .as_ref()
                .is_some_and(Self::youtube_series)
        {
            return Ok(json!({
                "grabbed": false,
                "deferred": true,
                "reason": "youtube_official_channels"
            }));
        }
        let rep = if intent == IndexerSearchIntent::Interactive {
            self.interactive_search(
                item_id,
                InteractiveSearchRequest {
                    node_id: target_node_id,
                    season: None,
                    profile: None,
                    user_invoked: Some(true),
                    ..Default::default()
                },
            )
            .await?
        } else {
            self.backlog_search(
                item_id,
                InteractiveSearchRequest {
                    node_id: target_node_id,
                    season: None,
                    profile: None,
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?
        };
        let rep_empty = rep.results.is_empty();
        if let Some(best) = rep.results.into_iter().find(|r| r.approved) {
            let (targets, eval) = self
                .review_manual_grab(
                    &rep.item.id,
                    &best.candidate,
                    None,
                    best.target_node_ids,
                    false,
                )
                .await?;
            let binding = crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
                .scope(
                    intent,
                    self.grab_candidate_for_item(
                        &rep.item.id,
                        targets,
                        &best.candidate,
                        &eval,
                        Some(self.media_cfg().tv_download_category),
                    ),
                )
                .await?;
            return Ok(json!({
                "grabbed": true,
                "info_hash": binding.info_hash,
                "release_title": binding.release_title,
            }));
        }
        let deferred_all = crate::sonarr_radarr::catalog_review::search_report_deferred_all(
            &rep.queried_indexers,
            &rep.errors,
            rep_empty,
        );
        if deferred_all {
            return Ok(json!({ "grabbed": false, "deferred": true }));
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
        let preview_only = crate::domain_automation::command_preview(body, &cmd_norm)?;
        match cmd_norm.as_str() {
            "rsssync" => {
                let rep = self
                    .run_tv_rss_sync_cycle(preview_only.then_some(true))
                    .await?;
                Ok(json!({ "rss_sync": rep }))
            }
            "refreshseries" | "renameseries" => {
                let sid = body
                    .get("seriesId")
                    .and_then(Value::as_u64)
                    .filter(|id| *id > 0)
                    .ok_or_else(|| MonarrError::Parse(format!("{name} requires seriesId")))?;
                let it = self.resolve_sonarr_series_item(sid).await?;
                if cmd_norm == "refreshseries" {
                    return self.refresh_tv_series_metadata(Some(&it.id)).await;
                }
                if body.get("files").is_some() || body.get("fileIds").is_some() {
                    return Err(MonarrError::Parse(
                        "unsupported live or partial series rename".into(),
                    ));
                }
                if preview_only {
                    let preview = self.preview_rename(&it.id).await?;
                    return Ok(json!({ "status": "preview", "preview": preview }));
                }
                if body.get("dryRun").and_then(Value::as_bool) == Some(false) {
                    self.ensure_domain_mutation_allowed(MediaKind::Tv, "rename_series_files")?;
                    let renamed = self.apply_rename(&it.id, false).await?;
                    return Ok(json!({ "results": [renamed] }));
                }
                Err(MonarrError::Parse(
                    "unsupported live or partial series rename".into(),
                ))
            }
            "missingepisodesearch" => {
                self.ensure_domain_mutation_allowed(MediaKind::Tv, "missing_episode_search")?;
                let filter_item_id = match body.get("seriesId") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let sid = v.as_u64().filter(|id| *id > 0).ok_or_else(|| {
                            MonarrError::Parse("MissingEpisodeSearch invalid seriesId".into())
                        })?;
                        Some(self.resolve_sonarr_series_item(sid).await?.id)
                    }
                };
                // Snapshot all aired missing monitored episodes before grabs change wanted state.
                let now = Utc::now();
                let mut offset = 0usize;
                let page_size = 500usize;
                let mut targets: Vec<(String, String)> = Vec::new();
                loop {
                    let (total, rows) = self
                        .db
                        .list_sonarr_compat_wanted_page(false, now, page_size, offset)
                        .await?;
                    let fetched = rows.len();
                    for row in rows {
                        if filter_item_id
                            .as_ref()
                            .is_some_and(|fid| fid != &row.catalog_item_id)
                        {
                            continue;
                        }
                        targets.push((row.catalog_item_id, row.node_id));
                    }
                    offset = offset.saturating_add(fetched);
                    if fetched == 0 || offset >= total {
                        break;
                    }
                }
                let mut results = Vec::new();
                for (item_id, node_id) in targets.into_iter().take(200) {
                    let _dispatch = self.lock_item_dispatch(&item_id).await;
                    results.push(
                        self.sonarr_compat_search_item_with_intent(
                            &item_id,
                            Some(node_id),
                            IndexerSearchIntent::BacklogHunt,
                        )
                        .await?,
                    );
                }
                Ok(json!({ "results": results }))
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
                    .and_then(Value::as_u64)
                    .and_then(|id| i32::try_from(id).ok())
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
                        ) && n.index_number == Some(snum)
                    })
                    .map(|n| n.id.clone())
                    .ok_or_else(|| MonarrError::NotFound(format!("season {snum}")))?;
                self.sonarr_compat_search_item(&it.id, Some(s_node_id))
                    .await
            }
            "episodesearch" => {
                let ids =
                    crate::domain_automation::command_target_ids(body, "episodeId", "episodeIds")?;
                let mut targets = HashMap::new();
                for it in self.db.list_catalog_items(Some(MediaKind::Tv)).await? {
                    for n in self.db.list_catalog_nodes(&it.id).await? {
                        let id = sonarr_compat_episode_id(&n);
                        if n.node_kind == CatalogNodeKind::Episode
                            && ids.contains(&id)
                            && targets.insert(id, (it.id.clone(), n.id)).is_some()
                        {
                            return Err(MonarrError::Parse(format!("ambiguous episode {id}")));
                        }
                    }
                }
                if targets.len() != ids.len() {
                    return Err(MonarrError::NotFound("missing episode target".into()));
                }
                let mut grabbed = Vec::new();
                for id in ids {
                    let (item_id, node_id) = &targets[&id];
                    grabbed.push(
                        self.sonarr_compat_search_item(item_id, Some(node_id.clone()))
                            .await?,
                    );
                }
                Ok(json!({ "results": grabbed }))
            }
            "rescanseries" => {
                if body.get("seriesId").is_none() && body.get("seriesIds").is_none() {
                    return Err(MonarrError::Parse(format!(
                        "unsupported sonarr command '{name}'"
                    )));
                }
                if body.get("path").is_some() {
                    return Err(MonarrError::Parse(format!(
                        "{name} does not accept a path parameter"
                    )));
                }
                let ids =
                    crate::domain_automation::command_target_ids(body, "seriesId", "seriesIds")?;
                if ids.len() != 1 {
                    return Err(MonarrError::Parse(format!(
                        "unsupported broad {name} target"
                    )));
                }
                let it = self.resolve_sonarr_series_item(ids[0]).await?;
                let scan = self.rescan_video_item(&it, preview_only).await?;
                if preview_only {
                    Ok(json!({ "status": "preview", "scan": scan }))
                } else {
                    Ok(json!({ "scan": scan }))
                }
            }
            "downloadedepisodesscan" => {
                let path = self.command_scan_path(body, name)?;
                if !preview_only {
                    return Err(MonarrError::Parse(
                        "unsupported live DownloadedEpisodesScan".into(),
                    ));
                }
                let preview = self
                    .manual_import_preview(&path, Some(MediaKind::Tv))
                    .await?;
                Ok(json!({ "status": "preview", "scan": preview }))
            }
            _ => {
                warn!(command = %name, "unsupported *arr compat command");
                Err(MonarrError::Parse(format!(
                    "unsupported sonarr command '{name}'"
                )))
            }
        }
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_release_push(&self, body: Value) -> Result<Value> {
        let cfg = self.media_cfg();
        if !cfg.tv_automation_enabled || cfg.tv_automation_dry_run {
            return Ok(json!([{
                "approved": false,
                "rejections": [if !cfg.tv_automation_enabled {
                    "TV automation disabled"
                } else {
                    "TV automation is in dry_run mode"
                }]
            }]));
        }
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "sonarr_compat_release_push")?;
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
        let canary_ids = crate::wanted_search::normalized_canary_ids(&cfg.tv_canary_item_ids);
        let canary_only = !canary_ids.is_empty();
        let matched = items.into_iter().find(|it| {
            if !it.monitored
                || (cfg.youtube_tv_auto_download && Self::youtube_series(it))
                || (canary_only && !canary_ids.contains(&it.id))
            {
                return false;
            }
            let meta = SonarrSeriesMeta::from_catalog_item(it);
            let alt: Vec<String> = meta
                .tvdb_id
                .map(|tid| {
                    all_scene
                        .iter()
                        .filter(|sm| sm.tvdb_id == tid)
                        .map(|sm| sm.parse_term.clone())
                        .collect()
                })
                .unwrap_or_default();
            tv_series_matches_title(&parsed, None, it, &meta, &alt)
        });
        let Some(item) = matched else {
            return Ok(json!([{
                "approved": false,
                "rejections": ["Unknown Series"]
            }]));
        };
        let _dispatch_guard = self.lock_item_dispatch(&item.id).await;
        let Some(reserved_nodes) = self.tv_rss_reserved(&item.id).await? else {
            return Ok(json!([{ "approved": false, "rejections": ["Reservation unavailable"] }]));
        };
        let requested_seasons: Option<Vec<i32>> = item
            .metadata_json
            .get("requested_seasons")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_i64().and_then(|n| i32::try_from(n).ok()))
                    .collect()
            })
            .filter(|v: &Vec<i32>| !v.is_empty());

        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let profile = self
            .search_quality_profile(MediaKind::Tv, &item.quality_profile)
            .await?;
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
            bl_titles.insert(b.source_title.to_ascii_lowercase());
        }
        for tb in &all_bindings {
            if tb.blocklisted {
                bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                bl_titles.insert(tb.release_title.to_ascii_lowercase());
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
        let (existing_by_node, queue_by_node) = Self::build_tv_item_snapshots(
            &item.id,
            &files,
            &file_details,
            &all_bindings,
            &profile,
            &custom_formats,
        );
        let item_meta = SonarrSeriesMeta::from_catalog_item(&item);
        let series_scene: Vec<_> = item_meta
            .tvdb_id
            .map(|tid| {
                all_scene
                    .iter()
                    .filter(|sm| sm.tvdb_id == tid)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let decisions = SonarrDomain::evaluate_sonarr_candidates(
            &item,
            &nodes,
            None,
            std::slice::from_ref(&cand),
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &series_scene,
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
        if dec.target_node_ids.is_empty() {
            return Ok(
                json!([{ "approved": false, "rejections": ["No target episodes matched"] }]),
            );
        }
        if dec
            .target_node_ids
            .iter()
            .any(|id| reserved_nodes.contains(id))
        {
            return Ok(
                json!([{ "approved": false, "rejections": ["Target episode already reserved"] }]),
            );
        }
        if let Some(ref allowed_seasons) = requested_seasons {
            let in_scope = dec.target_node_ids.iter().all(|tid| {
                nodes
                    .iter()
                    .find(|n| n.id == *tid)
                    .and_then(|n| n.index_number)
                    .is_some_and(|s| allowed_seasons.contains(&s))
            });
            if !in_scope {
                return Ok(
                    json!([{ "approved": false, "rejections": ["Outside requested seasons"] }]),
                );
            }
        }
        let eval = score_explanation_from_sonarr_decision(&cand.title, &dec.decision, &profile);
        let binding = crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
            .scope(
                IndexerSearchIntent::RssSync,
                self.grab_candidate_for_item(
                    &item.id,
                    dec.target_node_ids,
                    &cand,
                    &eval,
                    Some(cfg.tv_download_category),
                ),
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
        let transfer_holds = self.db.list_transfer_holds().await.unwrap_or_default();
        let mut binding_map: HashMap<String, Vec<&TransferBinding>> =
            HashMap::with_capacity(bindings.len());
        for b in &bindings {
            if b.blocklisted || b.state == TransferBindingState::Blocklisted {
                continue;
            }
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

        struct QueuedTransfer<'a> {
            transfer: monarr_core::TransferInfo,
            matched_item: Option<&'a CatalogItem>,
            matched_binding: Option<&'a TransferBinding>,
        }

        let tv_cat = self.media_cfg().tv_download_category;
        let mut queued = Vec::new();
        let mut lookup_node_ids = Vec::new();
        for t in transfers {
            let is_tv_cat = t
                .category
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&tv_cat));
            let hash_key = t.info_hash.to_ascii_lowercase();
            let binding = binding_map.get(&hash_key).and_then(|list| {
                list.iter()
                    .copied()
                    .find(|b| {
                        b.state != TransferBindingState::Held
                            && item_map.contains_key(&b.catalog_item_id)
                    })
                    .or_else(|| {
                        list.iter()
                            .copied()
                            .find(|b| item_map.contains_key(&b.catalog_item_id))
                    })
                    .or_else(|| {
                        list.iter()
                            .copied()
                            .find(|b| b.state != TransferBindingState::Held)
                    })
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
            let matched_binding = binding.filter(|_| matched_item.is_some());
            if let (Some(_), Some(b)) = (matched_item, matched_binding) {
                if let Some(first_node) = b.node_ids.first() {
                    lookup_node_ids.push(first_node.clone());
                }
            }
            queued.push(QueuedTransfer {
                transfer: t,
                matched_item,
                matched_binding,
            });
        }

        let mut episode_id_map: HashMap<(String, String), u64> = HashMap::new();
        if !lookup_node_ids.is_empty() {
            let mut unique_ids: Vec<String> = lookup_node_ids
                .into_iter()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            unique_ids.sort();
            for chunk in unique_ids.chunks(100) {
                let chunk_ids = chunk.to_vec();
                let placeholders = (1..=chunk_ids.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "SELECT id, catalog_item_id, domain_meta_json
                     FROM catalog_nodes
                     WHERE id IN ({placeholders})
                       AND node_kind = 'episode'
                       AND NOT EXISTS (
                           SELECT 1 FROM catalog_items
                           WHERE id = catalog_nodes.catalog_item_id
                             AND monarr_restricted_kind(kind)
                       )"
                );
                let rows = self
                    .db
                    .with_conn(move |conn| {
                        let mut stmt = conn
                            .prepare_cached(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mapped = stmt
                            .query_map(
                                monarr_db::rusqlite::params_from_iter(chunk_ids.iter()),
                                |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, String>(1)?,
                                        r.get::<_, String>(2)?,
                                    ))
                                },
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                        let mut out = Vec::new();
                        for r in mapped {
                            out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                        }
                        Ok(out)
                    })
                    .await?;
                for (node_id, catalog_item_id, meta_json) in rows {
                    if !item_map.contains_key(&catalog_item_id) {
                        continue;
                    }
                    let meta: Value =
                        serde_json::from_str(&meta_json).unwrap_or_else(|_| json!({}));
                    let ep_id = sonarr_compat_episode_id_from_meta(&node_id, &meta);
                    episode_id_map.insert((catalog_item_id, node_id), ep_id);
                }
            }
        }

        let mut records = Vec::with_capacity(queued.len());
        let mut observations = Vec::with_capacity(queued.len());
        for entry in queued {
            let t = entry.transfer;
            let series_id = entry.matched_item.map(|it| {
                compat_map
                    .get(&it.id)
                    .copied()
                    .unwrap_or_else(|| sonarr_compat_series_id(it))
            });
            let episode_id = entry.matched_item.and_then(|it| {
                entry
                    .matched_binding
                    .and_then(|b| b.node_ids.first())
                    .and_then(|nid| episode_id_map.get(&(it.id.clone(), nid.clone())).copied())
            });
            let size_left = ((t.total_bytes as f64) * (1.0_f64 - t.progress).max(0.0)) as u64;
            let parsed = parse_episode_title(&t.name);
            observations.push(QueueSelection::from_row(&t, entry.matched_binding));
            let durable_hold = entry
                .matched_binding
                .and_then(|b| transfer_holds.get(&b.id));
            let is_held = durable_hold.is_some()
                || entry
                    .matched_binding
                    .is_some_and(|b| b.state == TransferBindingState::Held);
            let mut rec = json!({
                "id": deterministic_compat_id(&t.info_hash, 1),
                "seriesId": series_id,
                "episodeId": episode_id,
                "title": t.name,
                "size": t.total_bytes,
                "sizeleft": size_left,
                "status": if t.progress >= 1.0 { "completed" } else { "downloading" },
                "trackedDownloadStatus": if is_held { "warning" } else { "ok" },
                "trackedDownloadState": if is_held {
                    "importBlocked"
                } else if t.progress >= 1.0 {
                    "importPending"
                } else {
                    "downloading"
                },
                "protocol": if t.backend == monarr_core::TransferBackendKind::Usenet {"usenet"} else {"torrent"},
                "downloadClientInstance": t.instance_id,
                "indexer": t.tracker_domain,
                "downloadId": t.info_hash.to_ascii_uppercase(),
                "quality": {
                    "quality": { "id": parsed.quality.quality.sonarr_id(), "name": parsed.quality.quality.title() },
                    "revision": parsed.quality.revision,
                },
            });
            if is_held {
                let code = durable_hold
                    .and_then(|h| h.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("import_held");
                let reason = durable_hold
                    .and_then(|h| h.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("Import held pending operator review.");
                if let Some(obj) = rec.as_object_mut() {
                    obj.insert("errorMessage".to_owned(), json!(reason));
                    obj.insert(
                        "statusMessages".to_owned(),
                        json!([{ "title": code, "messages": [reason] }]),
                    );
                }
            }
            records.push(rec);
        }
        self.assign_queue_ids(MediaKind::Tv, &mut records, observations)
            .await?;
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
                "airDate": r.air_date.or_else(|| {
                    r.air_or_release_at.map(|d| d.format("%Y-%m-%d").to_string())
                }),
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
    monarr_verified: bool,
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

/// Map each episode `node_id` to its current verified output.
///
/// Only file IDs present in the active `files_by_id` set qualify, so superseded or unknown
/// rows never win. A verified resolution choice wins only on its own episode.
/// In its absence, keep the ordinary newest-output rule for upgrades and packs.
#[cfg(feature = "tv")]
pub(crate) fn index_node_to_file_ids<'a>(
    links: impl IntoIterator<Item = (&'a str, &'a [String])>,
    files_by_id: &HashMap<String, MediaFileEntry>,
    preferences: &HashMap<String, String>,
) -> HashMap<&'a str, &'a str> {
    let mut file_id_by_node_id: HashMap<&'a str, &'a str> = HashMap::new();
    for (fid, node_ids) in links {
        let Some(file) = files_by_id.get(fid) else {
            continue;
        };
        for nid in node_ids {
            file_id_by_node_id
                .entry(nid.as_str())
                .and_modify(|held| {
                    let preferred = preferences.get(nid).map(String::as_str);
                    if preferred == Some(fid)
                        || (preferred != Some(*held)
                            && files_by_id
                                .get(*held)
                                .is_none_or(|current| is_newer_episode_output(file, current)))
                    {
                        *held = fid;
                    }
                })
                .or_insert(fid);
        }
    }
    file_id_by_node_id
}

/// Deterministic current output order matching the media file cursor. Newest import first,
/// then higher score, then the larger file ID.
#[cfg(feature = "tv")]
fn is_newer_episode_output(candidate: &MediaFileEntry, current: &MediaFileEntry) -> bool {
    (
        candidate.imported_at,
        candidate.score,
        candidate.id.as_str(),
    ) > (current.imported_at, current.score, current.id.as_str())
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
        monarr_verified: false,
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
    badges: &HashMap<String, MediaFileEntry>,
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
    // An explicit mapping counts only while it names an active file, and a newer verified
    // output linked to the same episode replaces it.
    let explicit = n
        .domain_meta
        .get("episode_file_id")
        .and_then(Value::as_str)
        .and_then(|id| files_by_id.get(id));
    let indexed = file_id_by_node_id
        .get(n.id.as_str())
        .and_then(|id| files_by_id.get(*id));
    let mf_row = match (explicit, indexed) {
        (Some(e), Some(i)) if is_newer_episode_output(i, e) => Some(i),
        (Some(e), _) => Some(e),
        (None, i) => i,
    };
    let ef_compat_id = mf_row.map(sonarr_compat_episode_file_id).unwrap_or(0);
    if let Some(wanted_ef) = episode_file_id {
        if ef_compat_id != wanted_ef {
            return None;
        }
    }
    let episode_file = if include_episode_file {
        mf_row.map(|mf| {
            let det = details_by_file_id.get(mf.id.as_str()).copied();
            let mut dto = build_sonarr_episode_file_dto(
                item,
                sid,
                mf,
                det,
                n.index_number,
                n.cutoff_met,
                mediainfo_map.get(&mf.id),
            );
            dto.monarr_verified = mf.is_monarr_verified(badges);
            dto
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
            air_date: SonarrDomain::episode_air_date(n).map(|d| d.to_string()),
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
pub(crate) fn sonarr_compat_episode_json_for_node(
    item: &CatalogItem,
    series_id: u64,
    node: &CatalogNode,
    files_by_id: &HashMap<String, MediaFileEntry>,
    details: &[MediaFileDetailsRow],
    preferences: &HashMap<String, String>,
) -> Option<Value> {
    if node.node_kind != CatalogNodeKind::Episode || node.catalog_item_id != item.id {
        return None;
    }
    let details_by_file_id = index_details_by_file_id(details);
    let file_id_by_node_id = index_node_to_file_ids(
        details
            .iter()
            .map(|d| (d.media_file_id.as_str(), d.node_ids.as_slice())),
        files_by_id,
        preferences,
    );
    let empty_mediainfo = HashMap::new();
    let (_, dto) = resolve_matching_episode_dto(
        item,
        series_id,
        node,
        None,
        None,
        false,
        &HashMap::new(),
        files_by_id,
        &details_by_file_id,
        &file_id_by_node_id,
        &empty_mediainfo,
    )?;
    serde_json::to_value(dto).ok()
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

pub(crate) const MAX_IMPORT_LIST_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMPORT_LIST_ITEMS: usize = 2000;
const MAX_IMPORT_LIST_RUNS: usize = 100;
const MAX_BULK_ITEMS: usize = 200;

fn sanitize_folder_name(name: &str) -> String {
    crate::sanitize_filename(name)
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
    // Only a known layout with the matching speaker count can override
    // the traditional count-based guess about the subwoofer channel.
    let layout = channel_layout.unwrap_or_default().trim();
    channels.map(|count| match (count, layout) {
        (3, "3.0" | "3.0(back)") => "3.0".to_string(),
        (4, "3.1") => "3.1".to_string(),
        (5, "4.1") => "4.1".to_string(),
        (6, "6.0" | "6.0(front)" | "hexagonal") => "6.0".to_string(),
        (7, "6.1" | "6.1(back)" | "6.1(front)") => "6.1".to_string(),
        (8, "8.0" | "octagonal") => "8.0".to_string(),
        (3, _) => "2.1".to_string(),
        (6, _) => "5.1".to_string(),
        (8, _) => "7.1".to_string(),
        _ => format!("{count}.0"),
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

    Ok(summarize_probe(&root, "ffprobe"))
}

fn summarize_probe(root: &Value, source: &str) -> MediaInfoSummary {
    let mut summary = MediaInfoSummary {
        probe_source: source.to_string(),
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
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut video_found = false;
    let mut primary_audio_set = false;
    let mut audio_langs = Vec::new();
    let mut sub_langs = Vec::new();

    for st in streams {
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
                let channels_raw = st
                    .get("channels")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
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
    summary
}

/// Keep a partial summary when the native inventory cannot establish every stream.
pub fn probe_container_header(path: &Path) -> Result<MediaInfoSummary> {
    let header = monarr_probe::probe_header(path).map_err(|e| {
        MonarrError::Storage(format!(
            "container header probe failed to read '{}': {e}",
            path.display()
        ))
    })?;
    if let Some(report) = header.partial {
        let mut summary = summarize_probe(&report, "container_header");
        // Header-only results have no verified colour transfer or side data.
        summary.video_dynamic_range = None;
        summary.video_dynamic_range_type = None;
        return Ok(summary);
    }
    let buf = header.prefix;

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

/// Use the native projection for PCM/WAVE and RF64, FLAC, Ogg Opus or
/// Vorbis, MP3 and AAC-LC MP4. Other media use the shared container inventory
/// with a bounded header fallback for summary display only.
pub async fn probe_mediainfo_file(
    path: &Path,
    ffprobe_bin: &str,
    admission: Option<&SharedAdmissionController>,
) -> Result<MediaInfoSummary> {
    let ctrl = shared_admission_or_default(admission);
    let _permit = ctrl.acquire(AdmissionKind::DiskProbe).await?;

    let native = match path.extension() {
        Some(ext)
            if ext.eq_ignore_ascii_case("wav")
                || ext.eq_ignore_ascii_case("wave")
                || ext.eq_ignore_ascii_case("rf64") =>
        {
            Some(("wav", "native_pcm"))
        }
        Some(ext) if ext.eq_ignore_ascii_case("flac") => Some(("flac", "native_flac")),
        Some(ext) if ext.eq_ignore_ascii_case("mp3") => Some(("mp3", "native_mp3")),
        Some(ext) if ext.eq_ignore_ascii_case("opus") || ext.eq_ignore_ascii_case("ogg") => {
            Some(("ogg", "native_opus"))
        }
        Some(ext) if ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("mp4") => {
            Some(("mov,mp4,m4a,3gp,3g2,mj2", "native_m4a"))
        }
        _ => None,
    };
    if let Some((format, source)) = native {
        let p = path.to_path_buf();
        let timing = if source == "native_m4a" && ffprobe_bin != "native" {
            monarr_probe::Mp4Timing::for_ffprobe(Path::new(ffprobe_bin)).await
        } else {
            monarr_probe::Mp4Timing::default()
        };
        if let Some(report) =
            tokio::task::spawn_blocking(move || monarr_probe::probe_with_mp4_timing(&p, timing))
                .await
                .map_err(|e| MonarrError::Storage(format!("native probe task failed: {e}")))??
                .filter(|v| v["format"]["format_name"] == format)
        {
            // Ogg identifies the container. The identification packet
            // determines the codec even when a file has an .opus suffix.
            let source = if format == "ogg" && report["streams"][0]["codec_name"] == "vorbis" {
                "native_vorbis"
            } else {
                source
            };
            return Ok(summarize_probe(&report, source));
        }
    }

    if let Ok(out) = monarr_probe::ffprobe(
        Path::new(ffprobe_bin),
        path,
        monarr_probe::Profile::Metadata,
    )
    .await
    {
        if let Ok(mut summary) = parse_ffprobe_json(&out.stdout) {
            summary.probe_source = "native_container".into();
            return Ok(summary);
        }
    }
    let p = path.to_path_buf();
    tokio::task::spawn_blocking(move || probe_container_header(&p))
        .await
        .map_err(|e| MonarrError::Storage(format!("header probe task failed: {e}")))?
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
    pub disposition: SafetyDisposition,
    pub review_digest: String,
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

#[derive(Debug, Serialize)]
pub struct BulkCatalogDeletePreview {
    pub disposition: SafetyDisposition,
    pub db_only_allowed: bool,
    pub review_digest: String,
    pub items: Vec<CatalogDeletePreview>,
}

fn catalog_review_digest(value: &impl Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(value).map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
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
    pub bucket_id: Option<String>,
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
pub struct VideoBulkEditRequest {
    pub item_ids: Vec<String>,
    pub monitored: Option<bool>,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    pub series_type: Option<String>,
    pub season_folder: Option<bool>,
    pub monitor_type: Option<String>,
    pub monitor_new_items: Option<String>,
    pub monitor_specials: Option<bool>,
    pub use_scene_numbering: Option<bool>,
    pub bucket_id: Option<String>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    pub expected_tags: BTreeMap<String, Vec<String>>,
}

pub type TvBulkEditRequest = VideoBulkEditRequest;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkEditReport {
    pub requested: usize,
    pub updated_count: usize,
    pub failed_count: usize,
    pub errors: BTreeMap<String, String>,
    #[serde(default)]
    pub tag_sets: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvisionTvRequest {
    pub catalog_item_id: Option<String>,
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

fn is_subtitle_sidecar_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "srt" | "ass" | "ssa" | "vtt" | "sub" | "idx" | "smi"
    )
}

#[derive(Debug, Clone)]
struct PrecomputedSubtitleSidecar {
    path: PathBuf,
    root: PathBuf,
    file_name: String,
    identity: monarr_storage::FileIdentity,
}

fn stem_matches_sidecar_prefix(video_stem: &str, sidecar_name: &str) -> bool {
    let sidecar_lower = sidecar_name.to_ascii_lowercase();
    let stem_lower = video_stem.to_ascii_lowercase();
    sidecar_lower.len() > stem_lower.len()
        && sidecar_lower.starts_with(&stem_lower)
        && sidecar_lower.as_bytes()[stem_lower.len()] == b'.'
}

fn inspect_regular_unshared_sidecar_sync(path: &Path) -> Option<monarr_storage::FileIdentity> {
    let sym_meta = std::fs::symlink_metadata(path).ok()?;
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return None;
    }
    let id = StorageEngine::inspect_file(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if id.ino == 0
            || sym_meta.dev() != id.dev
            || sym_meta.ino() != id.ino
            || sym_meta.len() != id.size_bytes
            || sym_meta.nlink() != id.nlink
        {
            return None;
        }
    }
    if id.nlink != 1 {
        return None;
    }
    Some(id)
}

fn inspect_verified_catalog_file_sync(
    file: &MediaFileEntry,
    roots: &[PathBuf],
) -> Result<monarr_storage::FileIdentity> {
    let Some(root) = roots.iter().find(|r| {
        file.path != **r
            && file.path.starts_with(r)
            && is_path_strictly_inside_roots(&file.path, std::slice::from_ref(r))
    }) else {
        return Err(MonarrError::Policy(
            "file outside configured media roots".into(),
        ));
    };
    if let Ok(rel) = file.path.strip_prefix(root) {
        let mut cur = root.to_path_buf();
        let comps: Vec<_> = rel.components().collect();
        for comp in comps.iter().take(comps.len().saturating_sub(1)) {
            cur.push(comp.as_os_str());
            let meta = std::fs::symlink_metadata(&cur).map_err(|e| {
                MonarrError::Storage(format!("stat failed for '{}': {e}", cur.display()))
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(MonarrError::Policy(
                    "catalog file parent directory is not a regular directory".into(),
                ));
            }
        }
    }
    let sym_meta = std::fs::symlink_metadata(&file.path).map_err(|e| {
        MonarrError::Storage(format!("stat failed for '{}': {e}", file.path.display()))
    })?;
    if sym_meta.file_type().is_symlink() || !sym_meta.file_type().is_file() {
        return Err(MonarrError::Policy(format!(
            "catalog file '{}' is not a regular file",
            file.path.display()
        )));
    }
    let id = StorageEngine::inspect_file(&file.path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.ino == 0
            || id.ino == 0
            || sym_meta.dev() != id.dev
            || sym_meta.ino() != id.ino
            || sym_meta.len() != id.size_bytes
            || sym_meta.nlink() != id.nlink
        {
            return Err(MonarrError::Policy(
                "catalog file identity changed or unavailable".into(),
            ));
        }
    }
    if (id.dev, id.ino, id.size_bytes) != (file.dev, file.ino, file.size_bytes) {
        return Err(MonarrError::Policy(
            "catalog file identity changed or unavailable".into(),
        ));
    }
    Ok(id)
}

fn has_alternate_sibling_video_stem_sync(
    parent: &Path,
    video_path: &Path,
    sidecar_name: &str,
) -> bool {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return true;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p == video_path || !is_media_video_extension(&p) {
            continue;
        }
        if let Some(other_stem) = p.file_stem().and_then(|s| s.to_str()) {
            if stem_matches_sidecar_prefix(other_stem, sidecar_name) {
                return true;
            }
        }
    }
    false
}

fn find_matching_subtitle_sidecar_candidates_sync(
    video_path: &Path,
    roots: &[PathBuf],
) -> Vec<PrecomputedSubtitleSidecar> {
    if !is_path_strictly_inside_roots(video_path, roots) {
        return Vec::new();
    }
    let Some(parent) = video_path.parent() else {
        return Vec::new();
    };
    let Ok(parent_meta) = std::fs::symlink_metadata(parent) else {
        return Vec::new();
    };
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Vec::new();
    }
    let Some(stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut other_video_stems = Vec::new();
    let mut raw_candidates = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p == video_path {
            continue;
        }
        if is_media_video_extension(&p) {
            if let Some(other_stem) = p.file_stem().and_then(|s| s.to_str()) {
                other_video_stems.push(other_stem.to_string());
            }
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(ext) = p.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_subtitle_sidecar_ext(ext) || !stem_matches_sidecar_prefix(stem, fname) {
            continue;
        }
        let fname = fname.to_string();
        raw_candidates.push((p, fname));
    }

    let mut out = Vec::new();
    for (p, fname) in raw_candidates {
        if other_video_stems
            .iter()
            .any(|other| stem_matches_sidecar_prefix(other, &fname))
        {
            continue;
        }
        let Some(root) = roots.iter().find(|r| {
            p != **r
                && p.starts_with(r)
                && is_path_strictly_inside_roots(&p, std::slice::from_ref(r))
        }) else {
            continue;
        };
        let Some(identity) = inspect_regular_unshared_sidecar_sync(&p) else {
            continue;
        };
        out.push(PrecomputedSubtitleSidecar {
            path: p,
            root: root.clone(),
            file_name: fname,
            identity,
        });
    }
    out
}

fn revalidate_precomputed_subtitle_sidecar_sync(
    video_path: &Path,
    cand: &PrecomputedSubtitleSidecar,
    roots: &[PathBuf],
) -> bool {
    if !roots.iter().any(|r| r == &cand.root)
        || !is_path_strictly_inside_roots(&cand.path, std::slice::from_ref(&cand.root))
    {
        return false;
    }
    let Some(parent) = cand.path.parent() else {
        return false;
    };
    let Ok(parent_meta) = std::fs::symlink_metadata(parent) else {
        return false;
    };
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return false;
    }
    if has_alternate_sibling_video_stem_sync(parent, video_path, &cand.file_name) {
        return false;
    }
    let Some(live) = inspect_regular_unshared_sidecar_sync(&cand.path) else {
        return false;
    };
    live == cand.identity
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

fn delete_empty_item_folder_sync(
    folder: &Path,
    deleted_file_paths: &[PathBuf],
    roots: &[PathBuf],
) -> bool {
    if !is_path_strictly_inside_roots(folder, roots) {
        return false;
    }
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    for file_path in deleted_file_paths {
        let mut cur = file_path.parent();
        while let Some(dir) = cur {
            if dir == folder || !dir.starts_with(folder) {
                break;
            }
            dirs.insert(dir.to_path_buf());
            cur = dir.parent();
        }
    }
    dirs.insert(folder.to_path_buf());

    let mut ordered: Vec<PathBuf> = dirs.into_iter().collect();
    ordered.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });

    let mut folder_deleted = false;
    for dir in ordered {
        let Some(root) = roots.iter().find(|r| dir != **r && dir.starts_with(r)) else {
            continue;
        };
        if matches!(
            StorageEngine::remove_empty_directory_under_root(root, &dir),
            Ok(true)
        ) && dir == folder
        {
            folder_deleted = true;
        }
    }
    folder_deleted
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

fn validate_import_list_request_user_id(
    provider: &str,
    enable_auto_add: bool,
    config_json: &Value,
) -> Result<Option<String>> {
    let Some(raw) = config_json.get("request_user_id") else {
        return Ok(None);
    };
    if !provider.trim().eq_ignore_ascii_case("plex_watchlist") {
        return Err(MonarrError::Policy(
            "request_user_id is only supported for plex_watchlist import lists".into(),
        ));
    }
    if enable_auto_add {
        return Err(MonarrError::Policy(
            "request_user_id cannot be used when enable_auto_add is true".into(),
        ));
    }
    let Some(s) = raw.as_str() else {
        return Err(MonarrError::Parse(
            "request_user_id must be a valid UUID string".into(),
        ));
    };
    if s.is_empty() || s != s.trim() || Uuid::parse_str(s).is_err() {
        return Err(MonarrError::Parse(
            "request_user_id must be a valid UUID string".into(),
        ));
    }
    Ok(Some(s.to_string()))
}

fn validate_watchlist_candidate(cand: &ImportListCandidate) -> Option<(&'static str, String)> {
    let expected_scheme = match cand.kind {
        MediaKind::Tv => "tvdb",
        MediaKind::Movie => "tmdb",
        _ => return None,
    };
    if !cand.scheme.trim().eq_ignore_ascii_case(expected_scheme) {
        return None;
    }
    let ext = cand.external_id.trim();
    if cand.external_id != ext
        || ext.is_empty()
        || ext.starts_with('0')
        || !ext.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    ext.parse::<i64>().ok().filter(|&n| n > 0)?;
    Some((expected_scheme, ext.to_string()))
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
                let mut tvdb: Option<String> = None;
                let mut tmdb: Option<String> = None;
                let mut imdb: Option<String> = None;
                let mut tvdb_conflict = false;
                let mut tmdb_conflict = false;
                let mut imdb_conflict = false;
                if let Some(gs) = guids {
                    let record = |slot: &mut Option<String>, conflict: &mut bool, val: &str| {
                        let v = val.trim();
                        if v.is_empty() {
                            return;
                        }
                        match slot {
                            Some(existing) if existing != v => *conflict = true,
                            None => *slot = Some(v.to_string()),
                            _ => {}
                        }
                    };
                    for g in gs {
                        if let Some(id_s) = g.get("id").and_then(Value::as_str) {
                            if let Some(rest) = id_s.strip_prefix("tvdb://") {
                                record(&mut tvdb, &mut tvdb_conflict, rest);
                            } else if let Some(rest) = id_s.strip_prefix("tmdb://") {
                                record(&mut tmdb, &mut tmdb_conflict, rest);
                            } else if let Some(rest) = id_s.strip_prefix("imdb://") {
                                record(&mut imdb, &mut imdb_conflict, rest);
                            }
                        }
                    }
                }
                let found = if tvdb_conflict || tmdb_conflict || imdb_conflict {
                    None
                } else if kind == MediaKind::Movie {
                    tmdb.map(|v| ("tmdb".to_string(), v))
                        .or_else(|| imdb.map(|v| ("imdb".to_string(), v)))
                        .or_else(|| tvdb.map(|v| ("tvdb".to_string(), v)))
                } else {
                    tvdb.map(|v| ("tvdb".to_string(), v))
                        .or_else(|| tmdb.map(|v| ("tmdb".to_string(), v)))
                        .or_else(|| imdb.map(|v| ("imdb".to_string(), v)))
                };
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
    let decoded = db.with_conn_map(
        move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT mfd.media_file_id, mfd.mediainfo_json
                     FROM media_file_details mfd
                     INNER JOIN media_files mf ON mf.id = mfd.media_file_id
                     INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                     WHERE mf.catalog_item_id = ?1 AND mf.superseded = 0 AND mfd.mediainfo_json IS NOT NULL
                       AND NOT monarr_restricted_kind(c.kind)",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            collect_mediainfo_raw_rows(&mut stmt, params![iid])
        },
        |raw| Ok(decode_mediainfo_rows(raw)),
    )
    .await?;
    let ids: Vec<_> = decoded.iter().map(|(id, _)| id.clone()).collect();
    let active = db.indexed_media_files(&ids).await?;
    Ok(decoded
        .into_iter()
        .filter(|(id, _)| active.get(id).is_some_and(|f| f.catalog_item_id == item_id))
        .collect())
}

impl MediaManager {
    // -------------------------------------------------------------------------
    // MediaInfo Probe Cache (Migration 0020)
    // -------------------------------------------------------------------------

    pub async fn get_media_file_mediainfo(
        &self,
        media_file_id: &str,
    ) -> Result<Option<(MediaInfoSummary, Option<DateTime<Utc>>, Option<String>)>> {
        if self.db.verified_media_file(media_file_id).await?.is_none() {
            return Ok(None);
        }
        let fid = media_file_id.to_string();
        self.db
            .with_conn(move |conn| {
                let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint
                         FROM media_file_details d
                         JOIN media_files f ON f.id = d.media_file_id
                         JOIN catalog_items c ON c.id = f.catalog_item_id
                         WHERE d.media_file_id = ?1 AND f.superseded = 0 AND NOT monarr_restricted_kind(c.kind)",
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
        self.db
            .save_verified_mediainfo(media_file_id, info, fingerprint)
            .await
    }

    pub async fn list_unprobed_media_files(&self, limit: usize) -> Result<Vec<MediaFileEntry>> {
        let eff_limit = limit.clamp(1, 500);
        self.db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT mf.id, mf.catalog_item_id, mf.path, mf.size_bytes, mf.dev, mf.ino,
                                mf.quality_label, mf.score, mf.source_info_hash, mf.imported_at
                         FROM media_files mf
                         INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                         LEFT JOIN media_file_details mfd ON mfd.media_file_id = mf.id
                         WHERE COALESCE(mf.superseded, 0) = 0
                           AND NOT monarr_restricted_kind(c.kind)
                           AND (mfd.mediainfo_probed_at IS NULL OR mfd.mediainfo_json IS NULL)
                         ORDER BY mf.imported_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| {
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
                    let entry = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    if monarr_core::types::is_restricted_catalog_path(&entry.path) {
                        continue;
                    }
                    out.push(entry);
                    if out.len() >= eff_limit {
                        break;
                    }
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
                                 INNER JOIN media_files mf ON mf.id = mfd.media_file_id
                                 INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                                 WHERE mfd.media_file_id > ?1 AND mfd.mediainfo_json IS NOT NULL
                                   AND mf.superseded = 0 AND NOT monarr_restricted_kind(c.kind)
                                 ORDER BY mfd.media_file_id ASC
                                 LIMIT ?2"
                            }
                            (false, false) => {
                                "SELECT mfd.media_file_id, mfd.mediainfo_json
                                 FROM media_file_details mfd
                                 INNER JOIN media_files mf ON mf.id = mfd.media_file_id
                                 INNER JOIN catalog_items c ON c.id = mf.catalog_item_id
                                 WHERE mfd.mediainfo_json IS NOT NULL
                                   AND mf.superseded = 0 AND NOT monarr_restricted_kind(c.kind)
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

            let ids: Vec<_> = decoded.iter().map(|(id, _)| id.clone()).collect();
            let active = self.db.indexed_media_files(&ids).await?;
            map.extend(
                decoded
                    .into_iter()
                    .filter(|(id, _)| active.contains_key(id)),
            );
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
        kind.ensure_public_catalog()?;
        if crate::is_restricted_catalog_path(path)
            || !self
                .db
                .verified_media_file(media_file_id)
                .await?
                .is_some_and(|f| f.catalog_item_id == catalog_item_id && f.path == path)
        {
            return Err(MonarrError::NotFound("media file".into()));
        }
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
        let config_json = if req.config_json.is_null() {
            json!({})
        } else {
            req.config_json
        };
        validate_import_list_request_user_id(&provider, req.enable_auto_add, &config_json)?;
        let root_path_clean = req.root_path.trim().to_string();
        if !root_path_clean.is_empty() {
            let rp = PathBuf::from(&root_path_clean);
            let target_kinds: Vec<MediaKind> = match kind.as_str() {
                "tv" => vec![MediaKind::Tv],
                "movie" => vec![MediaKind::Movie],
                _ => vec![MediaKind::Tv, MediaKind::Movie],
            };
            let mut valid = false;
            let mut last_err = None;
            for mk in target_kinds {
                let sample = rp.join("item");
                match self.validate_compat_media_paths(mk, &rp, &sample).await {
                    Ok(()) => {
                        valid = true;
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            if !valid {
                return Err(last_err.unwrap_or_else(|| {
                    MonarrError::Policy(
                        "import list root_path outside configured media roots".into(),
                    )
                }));
            }
        }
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
            config_json,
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
                    let mut url =
                        url::Url::parse(base.trim().trim_end_matches('/')).map_err(|e| {
                            MonarrError::Config(format!("invalid TMDB import list URL: {e}"))
                        })?;
                    {
                        let mut segs = url.path_segments_mut().map_err(|_| {
                            MonarrError::Config("TMDB base URL cannot be a base".into())
                        })?;
                        segs.pop_if_empty();
                        for seg in endpoint
                            .trim_start_matches('/')
                            .split('?')
                            .next()
                            .unwrap_or("")
                            .split('/')
                        {
                            if !seg.is_empty() && seg != "." && seg != ".." {
                                segs.push(seg);
                            }
                        }
                    }
                    if let Some((_, qs)) = endpoint.split_once('?') {
                        for (k, v) in url::form_urlencoded::parse(qs.as_bytes()) {
                            url.query_pairs_mut().append_pair(&k, &v);
                        }
                    }
                    url.query_pairs_mut().append_pair("api_key", &api_key);
                    url.to_string()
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

    async fn load_existing_import_ext_ids(&self) -> HashSet<(MediaKind, String)> {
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
        existing_ext
    }

    pub async fn sync_import_list_with_candidates(
        &self,
        list: &ImportListRecord,
        candidates: Vec<ImportListCandidate>,
        dry_run_override: Option<bool>,
    ) -> Result<ImportListSyncReport> {
        let request_user_id = validate_import_list_request_user_id(
            &list.provider,
            list.enable_auto_add,
            &list.config_json,
        )?;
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
        let dry_run = dry_run_override.unwrap_or(false);
        let stored_count = if dry_run {
            rows.len()
        } else {
            self.replace_import_list_items(&list.id, &rows).await?
        };

        let mut added_count = 0usize;
        let mut excluded_count = 0usize;
        let mut skipped_existing = 0usize;
        let mut searched_count = 0usize;

        if let Some(ref user_id) = request_user_id {
            if list.enabled {
                let submitter = if !dry_run {
                    Some(
                        self.watchlist_submitter()
                            .and_then(|w| w.upgrade())
                            .ok_or_else(|| {
                                MonarrError::Policy("watchlist submitter is not configured".into())
                            })?,
                    )
                } else {
                    None
                };
                let existing_ext = self.load_existing_import_ext_ids().await;
                let policy = self.mutation_policy();
                let mut seen_request_ids: HashSet<(MediaKind, String, String)> = HashSet::new();

                for cand in candidates.iter().take(MAX_IMPORT_LIST_ITEMS) {
                    if !list.kind.eq_ignore_ascii_case("any")
                        && !list.kind.eq_ignore_ascii_case(cand.kind.as_str())
                    {
                        continue;
                    }
                    let Some((norm_scheme, norm_ext)) = validate_watchlist_candidate(cand) else {
                        continue;
                    };
                    if !seen_request_ids.insert((
                        cand.kind,
                        norm_scheme.to_string(),
                        norm_ext.clone(),
                    )) {
                        continue;
                    }
                    let ext_key = format!("{norm_scheme}:{norm_ext}");
                    if self.db.is_excluded(cand.kind, &norm_ext).await?
                        || self.db.is_excluded(cand.kind, &ext_key).await?
                    {
                        excluded_count += 1;
                        continue;
                    }
                    if existing_ext.contains(&(cand.kind, ext_key))
                        || existing_ext.contains(&(cand.kind, norm_ext))
                    {
                        skipped_existing += 1;
                        continue;
                    }
                    if dry_run || !policy.allows_kind(cand.kind) {
                        continue;
                    }
                    if let Some(ref sub) = submitter {
                        sub.submit(list, cand, user_id).await?;
                    }
                }
            }
        } else if list.enabled && list.enable_auto_add {
            let mut existing_ext = self.load_existing_import_ext_ids().await;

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
                    self.default_root_for(cand.kind)?
                } else {
                    PathBuf::from(list.root_path.trim())
                };
                let item_root = base_root.join(sanitize_folder_name(&cand.title));
                self.validate_compat_media_paths(cand.kind, &base_root, &item_root)
                    .await?;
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
                    root_path: item_root,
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

                if !dry_run
                    && list.search_on_add
                    && searched_count < 5
                    && self
                        .ensure_search_released(&item_id, None, None)
                        .await
                        .is_ok()
                {
                    searched_count += 1;
                    match cand.kind {
                        #[cfg(feature = "tv")]
                        MediaKind::Tv => {
                            let _ = self
                                .sonarr_compat_search_item_with_intent(
                                    &item_id,
                                    None,
                                    IndexerSearchIntent::BacklogHunt,
                                )
                                .await;
                        }
                        #[cfg(feature = "movies")]
                        MediaKind::Movie => {
                            let _ = self
                                .radarr_compat_search_movie_with_intent(
                                    &item_id,
                                    IndexerSearchIntent::BacklogHunt,
                                )
                                .await;
                        }
                        _ => {}
                    }
                }
            }
        }

        if !dry_run {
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
        }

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
        let Ok(root) = self.default_root_for(kind) else {
            return Vec::new();
        };
        let mut roots = vec![
            root,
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

    pub(crate) async fn require_clear_catalog_identity(&self, item_id: &str) -> Result<()> {
        // The active acquisition scope must survive DB-only untracking too.
        // Check here before the first transfer removal, unlink or bulk mutation.
        if monarr_core::movie_owner::current()?.is_some_and(|o| o.item_id == item_id) {
            return Err(monarr_core::movie_owner::denied());
        }
        self.db.ensure_catalog_acquisition_allowed(item_id).await?;
        if self.db.catalog_item_has_identity_hold(item_id).await? {
            return Err(MonarrError::Policy(
                "catalog file identity changed, reconcile held files before removal".into(),
            ));
        }
        Ok(())
    }

    /// Legacy force flags cannot override live link or ownership checks.
    /// Wait for the identity-bound unlink before removing matching sidecars.
    pub(crate) async fn remove_catalog_output(
        &self,
        file: &MediaFileEntry,
        roots: &[PathBuf],
        _force: bool,
    ) -> Result<()> {
        if monarr_core::movie_owner::current()?
            .is_some_and(|o| o.item_id == file.catalog_item_id || o.overlaps(&file.path))
        {
            return Err(monarr_core::movie_owner::denied());
        }
        self.db
            .ensure_catalog_acquisition_allowed(&file.catalog_item_id)
            .await?;
        let root = roots
            .iter()
            .find(|r| file.path != **r && file.path.starts_with(r))
            .ok_or_else(|| MonarrError::Policy("file outside configured media roots".into()))?;
        let policy = monarr_core::DeletePolicy::SafeHardlink;
        let outcome = self
            .storage
            .delete_catalog_file_under_root(root, file, policy, false)
            .await?;
        if !outcome.deleted {
            return Err(MonarrError::Policy(outcome.reason));
        }
        Ok(())
    }

    async fn subtitle_sidecar_has_other_owner(
        &self,
        main_file: &MediaFileEntry,
        cand: &PrecomputedSubtitleSidecar,
    ) -> Result<bool> {
        let main_id = main_file.id.clone();
        let main_item_id = main_file.catalog_item_id.clone();
        let cand_path = cand.path.clone();
        let cand_path_str = cand_path.to_string_lossy().to_string();
        let cand_dev = i64::try_from(cand.identity.dev).unwrap_or(-1);
        let cand_ino = i64::try_from(cand.identity.ino).unwrap_or(-1);
        let cand_fname = cand.file_name.clone();
        let parent_dir = cand_path.parent().map(Path::to_path_buf);

        self.db
            .with_conn(move |conn| {
                let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let other_mf: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM media_files
                            WHERE id != ?1
                              AND (path = ?2 OR (?3 > 0 AND dev = ?4 AND ino = ?3))
                        )",
                        params![main_id, cand_path_str, cand_ino, cand_dev],
                        |r| r.get(0),
                    )
                    .map_err(err)?;
                if other_mf {
                    return Ok(true);
                }

                let other_sub: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM subtitle_tracks
                            WHERE path = ?1
                              AND (media_file_id != ?2 OR catalog_item_id != ?3)
                        )",
                        params![cand_path_str, main_id, main_item_id],
                        |r| r.get(0),
                    )
                    .map_err(err)?;
                if other_sub {
                    return Ok(true);
                }

                let other_cs: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM crossseed_records WHERE link_path = ?1)",
                        params![cand_path_str],
                        |r| r.get(0),
                    )
                    .map_err(err)?;
                if other_cs {
                    return Ok(true);
                }

                let other_yt: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM youtube_videos
                            WHERE file_path = ?1
                              AND (media_file_id IS NULL OR media_file_id != ?2)
                        )",
                        params![cand_path_str, main_id],
                        |r| r.get(0),
                    )
                    .map_err(err)?;
                if other_yt {
                    return Ok(true);
                }

                if let Some(ref pdir) = parent_dir {
                    let mut stmt = conn
                        .prepare_cached("SELECT path FROM media_files WHERE id != ?1")
                        .map_err(err)?;
                    let mf_paths = stmt
                        .query_map(params![main_id], |r| r.get::<_, String>(0))
                        .map_err(err)?;
                    for row in mf_paths {
                        let p_str = row.map_err(err)?;
                        let p = Path::new(&p_str);
                        if p.parent() == Some(pdir.as_path()) {
                            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                if stem_matches_sidecar_prefix(stem, &cand_fname) {
                                    return Ok(true);
                                }
                            }
                        }
                    }

                    let mut yt_stmt = conn
                        .prepare_cached(
                            "SELECT file_path FROM youtube_videos
                             WHERE file_path IS NOT NULL
                               AND (media_file_id IS NULL OR media_file_id != ?1)",
                        )
                        .map_err(err)?;
                    let yt_paths = yt_stmt
                        .query_map(params![main_id], |r| r.get::<_, String>(0))
                        .map_err(err)?;
                    for row in yt_paths {
                        let p_str = row.map_err(err)?;
                        let p = Path::new(&p_str);
                        if p.parent() == Some(pdir.as_path()) {
                            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                if stem_matches_sidecar_prefix(stem, &cand_fname) {
                                    return Ok(true);
                                }
                            }
                        }
                    }
                }

                Ok(false)
            })
            .await
    }

    async fn precompute_matching_subtitle_sidecars(
        &self,
        file: &MediaFileEntry,
        roots: &[PathBuf],
    ) -> Vec<PrecomputedSubtitleSidecar> {
        let path = file.path.clone();
        let roots_owned = roots.to_vec();
        let candidates = tokio::task::spawn_blocking(move || {
            find_matching_subtitle_sidecar_candidates_sync(&path, &roots_owned)
        })
        .await
        .unwrap_or_default();

        let mut verified = Vec::with_capacity(candidates.len());
        for cand in candidates {
            if self
                .subtitle_sidecar_has_other_owner(file, &cand)
                .await
                .unwrap_or(true)
            {
                continue;
            }
            verified.push(cand);
        }
        verified
    }

    async fn cleanup_precomputed_subtitle_sidecars(
        &self,
        file: &MediaFileEntry,
        roots: &[PathBuf],
        candidates: Vec<PrecomputedSubtitleSidecar>,
    ) -> usize {
        if candidates.is_empty() {
            return 0;
        }
        let video_path = file.path.clone();
        let roots_check = roots.to_vec();
        let video_gone = tokio::task::spawn_blocking(move || {
            !video_path.try_exists().unwrap_or(true)
                && is_path_strictly_inside_roots(&video_path, &roots_check)
        })
        .await
        .unwrap_or(false);
        if !video_gone {
            return 0;
        }

        let mut removed = 0usize;
        for cand in candidates {
            let video_path = file.path.clone();
            let cand_check = cand.clone();
            let roots_check = roots.to_vec();
            let valid_on_disk = tokio::task::spawn_blocking(move || {
                revalidate_precomputed_subtitle_sidecar_sync(&video_path, &cand_check, &roots_check)
            })
            .await
            .unwrap_or(false);
            if !valid_on_disk {
                continue;
            }
            if self
                .subtitle_sidecar_has_other_owner(file, &cand)
                .await
                .unwrap_or(true)
            {
                continue;
            }
            let cand_entry = MediaFileEntry {
                id: format!("sidecar:{}", Uuid::new_v4()),
                catalog_item_id: file.catalog_item_id.clone(),
                path: cand.path.clone(),
                size_bytes: cand.identity.size_bytes,
                dev: cand.identity.dev,
                ino: cand.identity.ino,
                quality_label: String::new(),
                score: 0,
                source_info_hash: None,
                imported_at: file.imported_at,
            };
            // Never extend force to companion sidecars: always bind identity and SafeHardlink.
            if let Ok(outcome) = self
                .storage
                .delete_catalog_file_under_root(
                    &cand.root,
                    &cand_entry,
                    monarr_core::DeletePolicy::SafeHardlink,
                    false,
                )
                .await
            {
                if outcome.deleted {
                    removed += 1;
                }
            }
        }
        removed
    }

    async fn remove_catalog_output_and_sidecars(
        &self,
        file: &MediaFileEntry,
        roots: &[PathBuf],
        force: bool,
    ) -> Result<usize> {
        let precomputed = self
            .precompute_matching_subtitle_sidecars(file, roots)
            .await;
        self.remove_catalog_output(file, roots, force).await?;
        Ok(self
            .cleanup_precomputed_subtitle_sidecars(file, roots, precomputed)
            .await)
    }

    /// Persist the observed identity behind each public integer. Resolve a
    /// numeric collision once and never repoint a stale browser's selection.
    #[cfg(any(feature = "tv", feature = "movies"))]
    pub(crate) async fn assign_queue_ids(
        &self,
        kind: MediaKind,
        records: &mut [Value],
        observations: Vec<QueueSelection>,
    ) -> Result<()> {
        let ids = self.db.with_conn(move |conn| {
            let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let tx = conn.transaction().map_err(err)?;
            let mut ids = Vec::with_capacity(observations.len());
            for row in observations {
                use monarr_core::TransferBackendKind;
                let label = match row.driver {
                    TransferBackendKind::Qbittorrent => "qBittorrent",
                    TransferBackendKind::Transmission => "Transmission",
                    TransferBackendKind::MonarrSwarm => "MonarrSwarm",
                    TransferBackendKind::Usenet if row.instance == "usenet" => "Monarr Usenet",
                    TransferBackendKind::Usenet => {
                        let driver = tx.query_row(
                            "SELECT driver FROM external_usenet_submissions
                             WHERE instance_id=?1 COLLATE NOCASE AND info_hash=?2 AND generation=?3",
                            params![row.instance,row.hash,row.added_at.to_rfc3339()],
                            |r| r.get::<_, Option<String>>(0),
                        ).optional().map_err(err)?.flatten();
                        match driver.as_deref() {
                            Some("sabnzbd") => "SABnzbd",
                            Some("nzbget") => "NZBGet",
                            _ => "Usenet",
                        }
                    }
                };
                if row.binding_id.is_empty() || row.driver == TransferBackendKind::Usenet {
                    ids.push((None,label));
                    continue;
                }
                let payload = json!(&row).to_string();
                // Keep old hash-only IDs and read-only unbound rows outside this namespace.
                let mut id = deterministic_compat_id(&payload, 1_000_000_001);
                let mut assigned = false;
                for _ in 0..64 {
                    let key = QueueSelection::key(kind,id);
                    let prior = tx.query_row("SELECT value_json FROM kv_settings WHERE key=?1",
                        [&key], |r| r.get::<_,String>(0)).optional().map_err(err)?;
                    if let Some(existing) = prior {
                        if existing != payload { id += 1; continue; }
                    } else {
                        tx.execute("INSERT INTO kv_settings(key,value_json,updated_at) VALUES(?1,?2,?3)",
                            params![key,payload,Utc::now().to_rfc3339()]).map_err(err)?;
                    }
                    assigned = true;
                    break;
                }
                if !assigned { return Err(MonarrError::Policy("queue identity collision".into())); }
                ids.push((Some(id),label));
            }
            tx.commit().map_err(err)?;
            Ok(ids)
        }).await?;
        for (row, (id, label)) in records.iter_mut().zip(ids) {
            row["downloadClient"] = json!(label);
            if let Some(id) = id {
                row["id"] = json!(id);
            }
        }
        Ok(())
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    pub(crate) async fn compat_queue_action(
        &self,
        kind: MediaKind,
        queue_id: u64,
        remove: bool,
        blocklist: bool,
    ) -> Result<String> {
        self.ensure_domain_mutation_allowed(kind, "queue_delete_transfer")?;
        if !remove && !blocklist {
            return Err(MonarrError::Parse(
                "choose a client removal or blocklist action".into(),
            ));
        }
        let _guard = self.lock_transfer_publication().await;
        let hold = || {
            MonarrError::Policy("stale or unowned queue row, refresh and use scoped transfer controls with the current attempt reference".into())
        };
        let payload = self
            .db
            .get_kv(&QueueSelection::key(kind, queue_id))
            .await?
            .ok_or_else(hold)?;
        let selected: QueueSelection = serde_json::from_value(payload).map_err(|_| hold())?;
        let item = self
            .db
            .get_catalog_item(&selected.item_id)
            .await?
            .filter(|i| i.kind == kind)
            .ok_or_else(hold)?;
        self.require_clear_catalog_identity(&item.id).await?;
        let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;
        let target = bindings
            .iter()
            .find(|b| {
                b.id == selected.binding_id && b.info_hash.eq_ignore_ascii_case(&selected.hash)
            })
            .ok_or_else(hold)?;
        let owners = self
            .catalog_transfer_removal(
                &item.id,
                std::slice::from_ref(target),
                remove,
                Some(&selected),
            )
            .await?;
        let [owner] = owners.as_slice() else {
            return Err(hold());
        };
        let hold_binding_id = selected.binding_id.clone();
        if blocklist {
            // Never blocklist a new owner of a reused hash. A confirmed removal
            // has already transitioned this exact binding to held.
            let job = owner.job_id.clone();
            self.db.with_conn(move |conn| {
                let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx=conn.transaction().map_err(err)?;
                let now=Utc::now().to_rfc3339();
                let reason="Removed from compatibility queue";
                let n=tx.execute("UPDATE transfer_bindings SET blocklisted=1,state='blocklisted',blocklist_reason=?5,updated_at=?6
                    WHERE id=?1 AND catalog_item_id=?2 AND info_hash=?3 AND attempt_id=?4 AND blocklisted=0 AND hnr_protected=0
                    AND EXISTS(SELECT 1 FROM torrent_attempts WHERE job_id=?4 AND info_hash=?3
                      AND ((?7 AND ended_at IS NOT NULL AND end_reason='removed' AND transfer_bindings.state='held')
                        OR (NOT ?7 AND ended_at IS NULL AND transfer_bindings.state!='held')))
                    AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?3 AND job_id!=?4 AND ended_at IS NULL)",
                    params![selected.binding_id, selected.item_id, selected.hash, job,reason,now,remove]).map_err(err)?;
                if n!=1 {return Err(hold());}
                tx.execute("INSERT INTO blocklist_entries(id,catalog_item_id,node_ids_json,source_title,info_hash,protocol,indexer,quality_json,languages_json,message,created_at)
                    SELECT ?1,catalog_item_id,node_ids_json,release_title,info_hash,'torrent',indexer_id,'{}','[]',?2,?3 FROM transfer_bindings WHERE id=?4",
                    params![Uuid::new_v4().to_string(),reason,now,selected.binding_id]).map_err(err)?;
                tx.commit().map_err(err)
            }).await?;
        }
        let _ = self.db.clear_transfer_hold(&hold_binding_id).await;
        Ok(item.id)
    }

    #[cfg(feature = "tv")]
    pub async fn sonarr_compat_queue_delete(
        &self,
        queue_id: u64,
        remove_from_client: bool,
        blocklist: bool,
    ) -> Result<Value> {
        self.compat_queue_action(MediaKind::Tv, queue_id, remove_from_client, blocklist)
            .await?;
        Ok(json!({"id":queue_id,"removedFromClient":remove_from_client,"blocklisted":blocklist}))
    }

    // A catalog or compatibility queue ID cannot disambiguate generations.
    // Detach only a uniquely bound torrent. Never send a client-side file
    // deletion here, even when the catalog file policy permits forced unlink.
    async fn catalog_transfer_removal(
        &self,
        item_id: &str,
        bindings: &[TransferBinding],
        execute: bool,
        selection: Option<&QueueSelection>,
    ) -> Result<Vec<monarr_db::TorrentAttempt>> {
        use monarr_core::DeletePolicy;
        let hold = || {
            MonarrError::Policy(
            "catalog transfer ownership or removal unconfirmed, inspect the client and use scoped transfer controls with the current attempt reference".into(),
        )
        };
        let item = item_id.to_owned();
        let pending: bool = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE ended_at IS NULL
                  AND remote_id IS NULL AND json_extract(target_json,'$.catalog_item_id')=?1)",
                    [item],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        if pending {
            return Err(hold());
        }
        if bindings.is_empty() {
            return Ok(Vec::new());
        }
        let mut owners = HashMap::new();
        let mut hashes = Vec::with_capacity(bindings.len());
        for b in bindings {
            let hash = b.info_hash.to_ascii_lowercase();
            if b.catalog_item_id != item_id
                || b.hnr_protected
                || b.blocklisted
                || b.state == TransferBindingState::Held
                || owners.contains_key(&hash)
                || hash.len() != 40
                || !hash.bytes().all(|c| c.is_ascii_hexdigit())
            {
                return Err(hold());
            }
            let owner = if selection.is_some() {
                self.db.torrent_attempt(&hash).await
            } else {
                self.db.legacy_transfer_write(&hash).await
            }
            .map_err(|_| hold())?
            .ok_or_else(hold)?;
            let rows = self
                .db
                .bindings_for_attempt(&hash, Some(&owner.job_id))
                .await?;
            let [current] = rows.as_slice() else {
                return Err(hold());
            };
            if current.id != b.id
                || current.catalog_item_id != item_id
                || current.hnr_protected
                || current.blocklisted
                || current.updated_at != b.updated_at
            {
                return Err(hold());
            }
            let client = self
                .transfers
                .backend_for_instance(&owner.instance_id)
                .await
                .ok_or_else(hold)?;
            if !client.owns_attempt(&owner.reference()?) {
                return Err(hold());
            }
            owners.insert(hash.clone(), (owner, client));
            hashes.push(hash);
        }
        // The router checks a fresh inventory from every endpoint and validates
        // all targets before the first command. Duplicate live hashes are held.
        self.transfers
            .remove_transfers_checked(
                &self.storage,
                None,
                &hashes,
                DeletePolicy::TorrentOnly,
                !execute,
                |t| {
                    if t.is_private
                        || t.state == monarr_core::TransferState::Seeding
                        || selection.is_some_and(|s| {
                            bindings.len() != 1
                                || &QueueSelection::from_row(t, Some(&bindings[0])) != s
                                || (t.progress >= 1.0
                                    && bindings[0].state == TransferBindingState::Seeding)
                        })
                        || t.tracker_domain
                            .as_deref()
                            .is_some_and(monarr_clients::is_strict_whitelist_tracker_domain)
                        || !owners
                            .get(&t.info_hash.to_ascii_lowercase())
                            .is_some_and(|(owner, _)| owner.owns_live_row(t))
                    {
                        return Err(hold());
                    }
                    Ok(())
                },
            )
            .await
            .map_err(|_| hold())?;
        if execute {
            for (owner, client) in owners.values() {
                let current = self
                    .transfers
                    .backend_for_instance(&owner.instance_id)
                    .await
                    .ok_or_else(hold)?;
                if !std::sync::Arc::ptr_eq(&current, client)
                    || client
                        .removal_inventory(false)
                        .await
                        .map_err(|_| hold())?
                        .iter()
                        .any(|t| t.info_hash.eq_ignore_ascii_case(&owner.info_hash))
                {
                    return Err(hold());
                }
            }
            for (owner, _) in owners.values() {
                self.db.confirm_torrent_removal(&owner.reference()?).await?;
            }
        }
        Ok(owners.into_values().map(|(owner, _)| owner).collect())
    }

    pub async fn catalog_delete_preview(&self, item_id: &str) -> Result<CatalogDeletePreview> {
        let guard = CatalogDeleteGuard::load(self, &[item_id.to_owned()]).await?;
        self.catalog_delete_evidence(item_id, &guard).await
    }

    async fn catalog_delete_evidence(
        &self,
        item_id: &str,
        guard: &CatalogDeleteGuard,
    ) -> Result<CatalogDeletePreview> {
        let inventory = &guard.inventory;
        let available = guard.available;
        self.require_clear_catalog_identity(item_id).await?;
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;
        let removal_hold = self
            .catalog_transfer_removal(&item.id, &bindings, false, None)
            .await
            .err()
            .map(|error| error.to_string());

        let mut uncertain = !available
            || bindings
                .iter()
                .any(|b| !inventory.contains_key(&b.info_hash.to_ascii_lowercase()))
            || (removal_hold.is_some() && !bindings.iter().any(|b| b.hnr_protected));
        let mut revisions = Vec::new();
        for binding in &bindings {
            let live = inventory.get(&binding.info_hash.to_ascii_lowercase());
            revisions.push((
                &binding.id,
                binding.updated_at,
                live.map(|t| (&t.instance_id, &t.id, t.added_at, t.is_private)),
            ));
        }
        let roots = self.configured_media_roots(item.kind);
        let files_for_inspect = files.clone();
        let roots_for_inspect = roots.clone();
        let inspections: Vec<Result<monarr_storage::FileIdentity>> =
            tokio::task::spawn_blocking(move || {
                files_for_inspect
                    .iter()
                    .map(|mf| inspect_verified_catalog_file_sync(mf, &roots_for_inspect))
                    .collect()
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("delete preview fs task failed: {e}")))?;

        let mut preview_files = Vec::with_capacity(files.len());
        let mut total_bytes = 0u64;
        let mut reclaimable_bytes = 0u64;
        let mut protected_file_count = 0usize;
        let mut sidecar_paths = BTreeMap::new();
        let mut identities = Vec::new();

        for (mf, inspection) in files.into_iter().zip(inspections) {
            total_bytes = total_bytes.saturating_add(mf.size_bytes);
            let hnr_locked = guard.hnr_locked(&mf);
            match inspection {
                Ok(identity) => {
                    let siblings = guard.hashes(&mf).to_vec();
                    let unverified = siblings.iter().any(|hash| {
                        !bindings
                            .iter()
                            .any(|b| b.info_hash.eq_ignore_ascii_case(hash))
                            || !inventory.contains_key(&hash.to_ascii_lowercase())
                    });
                    uncertain |= unverified;
                    identities.push((identity.clone(), mf.imported_at, siblings));
                    for cand in self
                        .precompute_matching_subtitle_sidecars(&mf, &roots)
                        .await
                    {
                        sidecar_paths.insert(cand.path, cand.identity);
                    }
                    let mut verdict = guard.verdict(&mf, identity.nlink);
                    if unverified && available {
                        crate::hold_unverified_provenance(&mut verdict);
                    }
                    if verdict.safe_to_delete_file {
                        reclaimable_bytes = reclaimable_bytes.saturating_add(mf.size_bytes);
                    } else {
                        protected_file_count += 1;
                    }
                    preview_files.push(CatalogDeletePreviewFile {
                        media_file_id: mf.id,
                        path: mf.path.to_string_lossy().to_string(),
                        size_bytes: mf.size_bytes,
                        nlink: identity.nlink,
                        hnr_locked,
                        safe_to_delete: verdict.safe_to_delete_file,
                        reasons: verdict.reasons,
                    });
                }
                Err(err) => {
                    uncertain = true;
                    protected_file_count += 1;
                    let mut reasons = vec![err.to_string()];
                    reasons.extend(guard.verdict(&mf, 1).reasons);
                    preview_files.push(CatalogDeletePreviewFile {
                        media_file_id: mf.id,
                        path: mf.path.to_string_lossy().to_string(),
                        size_bytes: mf.size_bytes,
                        nlink: 0,
                        hnr_locked,
                        safe_to_delete: false,
                        reasons,
                    });
                }
            }
        }
        let sidecar_count = sidecar_paths.len();

        let mut linked_transfers = Vec::new();
        let mut seen_hashes = HashSet::new();
        for tb in &bindings {
            let h_low = tb.info_hash.to_ascii_lowercase();
            if !seen_hashes.insert(h_low.clone()) {
                continue;
            }
            let mut verdict = build_safety_verdict(1, tb.hnr_protected);
            if let Some(reason) = &removal_hold {
                verdict.reasons.push(reason.clone());
            }
            linked_transfers.push(CatalogDeletePreviewTransfer {
                info_hash: tb.info_hash.clone(),
                name: tb.release_title.clone(),
                hnr_locked: tb.hnr_protected,
                safe_to_remove: removal_hold.is_none() && verdict.safe_to_delete_file,
                reasons: verdict.reasons,
            });
        }

        let policy = self.mutation_policy();
        let locked = !policy.allows_kind(item.kind);
        let disposition = if uncertain {
            SafetyDisposition::Unknown
        } else if locked || protected_file_count > 0 || removal_hold.is_some() {
            SafetyDisposition::Protected
        } else {
            SafetyDisposition::KnownSafe
        };
        let mut preview = CatalogDeletePreview {
            disposition,
            review_digest: String::new(),
            catalog_item_id: item.id,
            kind: item.kind,
            title: item.title,
            mutations_locked: locked,
            db_only_allowed: policy.allows_catalog_untrack_only(),
            files: preview_files,
            linked_transfers,
            total_bytes,
            reclaimable_bytes,
            folder_path: Some(item.root_path.to_string_lossy().to_string()),
            sidecar_count,
            protected_file_count,
        };
        preview.review_digest = catalog_review_digest(&(
            &preview,
            item.updated_at,
            identities,
            sidecar_paths,
            revisions,
            policy.lock_runtime_mutations,
            policy.allow_tv_in_shadow,
            policy.allow_movies_in_shadow,
        ))?;
        Ok(preview)
    }

    pub async fn delete_catalog_item_with_files(
        &self,
        item_id: &str,
        opts: CatalogDeleteOptions,
    ) -> Result<CatalogDeleteReport> {
        self.delete_catalog_item_reviewed(item_id, opts, None).await
    }

    /// A reviewed single removal has the same publication fence as the batch.
    /// A confirmation token alone cannot establish that the reviewed files still match.
    pub async fn delete_catalog_item_reviewed(
        &self,
        item_id: &str,
        opts: CatalogDeleteOptions,
        reviewed: Option<&str>,
    ) -> Result<CatalogDeleteReport> {
        let _publication = self.lock_transfer_publication().await;
        let guard = if reviewed.is_some() || opts.delete_files {
            CatalogDeleteGuard::load(self, &[item_id.to_owned()]).await?
        } else {
            CatalogDeleteGuard::default()
        };
        if let Some(digest) = reviewed {
            let current = self.catalog_delete_evidence(item_id, &guard).await?;
            let destructive =
                opts.delete_files || opts.delete_empty_folder || opts.remove_transfers;
            if current.review_digest != digest
                || current.disposition == SafetyDisposition::Unknown
                || !current.db_only_allowed
                || current.mutations_locked
                || (destructive && !current.disposition.is_known_safe())
            {
                return Err(MonarrError::Policy(
                    "catalog review changed or blocked, preview again".into(),
                ));
            }
        }
        self.delete_catalog_item_locked(item_id, opts, &guard).await
    }

    async fn delete_catalog_item_locked(
        &self,
        item_id: &str,
        opts: CatalogDeleteOptions,
        guard: &CatalogDeleteGuard,
    ) -> Result<CatalogDeleteReport> {
        let item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        self.require_clear_catalog_identity(item_id).await?;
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
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let bindings = self.db.list_transfer_bindings_for_item(&item.id).await?;

        let nlinks: Vec<u64> = if opts.delete_files && !files.is_empty() {
            guard.require_complete()?;
            let files_for_inspect = files.clone();
            let roots_for_inspect = roots.clone();
            tokio::task::spawn_blocking(move || -> Result<Vec<u64>> {
                files_for_inspect
                    .iter()
                    .map(|mf| {
                        inspect_verified_catalog_file_sync(mf, &roots_for_inspect)
                            .map(|id| id.nlink)
                    })
                    .collect()
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("delete inspect task failed: {e}")))??
        } else {
            Vec::new()
        };

        let transfers_removed = if opts.remove_transfers {
            if files.iter().any(|file| {
                file.source_info_hash.as_ref().is_some_and(|hash| {
                    !bindings
                        .iter()
                        .any(|b| b.info_hash.eq_ignore_ascii_case(hash))
                })
            }) {
                return Err(MonarrError::Policy(
                    "catalog source binding missing, use scoped transfer controls".into(),
                ));
            }
            self.catalog_transfer_removal(&item.id, &bindings, true, None)
                .await?
                .len()
        } else {
            0
        };
        let transfers_skipped_protected = 0;
        let mut skipped_reasons = Vec::new();

        let mut files_deleted = 0usize;
        let mut files_skipped_protected = 0usize;
        let mut sidecars_deleted = 0usize;
        let mut deleted_file_ids = Vec::new();
        let mut deleted_file_paths = Vec::new();

        if opts.delete_files && !files.is_empty() {
            for (mf, nlink) in files.iter().zip(nlinks) {
                let verdict = guard.verdict(mf, nlink);
                if !verdict.safe_to_delete_file {
                    files_skipped_protected += 1;
                    skipped_reasons.extend(verdict.reasons);
                    continue;
                }
                sidecars_deleted += self
                    .remove_catalog_output_and_sidecars(mf, &roots, opts.force_delete_protected)
                    .await?;
                files_deleted += 1;
                deleted_file_ids.push(mf.id.clone());
                deleted_file_paths.push(mf.path.clone());
            }
        }

        let mut folder_deleted = false;
        if opts.delete_empty_folder {
            let item_id_check = item.id.clone();
            let item_root_str = item.root_path.to_string_lossy().to_string();
            let shared_with_other: bool = self
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM catalog_items
                            WHERE id != ?1 AND root_path = ?2
                        )",
                        params![item_id_check, item_root_str],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await?;
            if !shared_with_other {
                let folder = item.root_path.clone();
                let roots_clone = roots.clone();
                folder_deleted = tokio::task::spawn_blocking(move || {
                    delete_empty_item_folder_sync(&folder, &deleted_file_paths, &roots_clone)
                })
                .await
                .unwrap_or(false);
            }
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
                    if kind == MediaKind::Tv {
                        // Keep-files removal must not resurrect a retired directory
                        // under its original filesystem ID on the next scan.
                        let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                        let mut locations=tx.prepare("SELECT root_path FROM tv_series_locations WHERE catalog_item_id=?1").map_err(err)?;
                        let roots=locations.query_map([&item_id_owned],|r|r.get::<_,String>(0)).map_err(err)?;
                        for root in roots {
                            let key=crate::normalize_path_key(std::path::Path::new(&root.map_err(err)?));
                            let id=format!("fs:tv:{:016x}",crate::fnv1a64(key.as_bytes()));
                            tx.execute("INSERT OR IGNORE INTO import_exclusions(id,kind,external_id,title,year,created_at)
                                       VALUES (?1,'tv',?2,?3,?4,?5)",params![format!("monarr:ex:tv:{id}"),id,ex.title,ex.year,now_s]).map_err(err)?;
                        }
                    }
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
                let deleted = tx.execute(
                    "DELETE FROM catalog_items WHERE id = ?1
                     AND NOT EXISTS (SELECT 1 FROM media_files
                                     WHERE catalog_item_id = ?1 AND superseded NOT IN (0,1))",
                    params![item_id_owned],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                if deleted != 1 {
                    return Err(MonarrError::Policy(
                        "catalog ownership changed during removal".into(),
                    ));
                }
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

    pub async fn bulk_catalog_delete_preview(
        &self,
        item_ids: &[String],
    ) -> Result<BulkCatalogDeletePreview> {
        Ok(self.bulk_catalog_delete_evidence(item_ids).await?.0)
    }

    async fn bulk_catalog_delete_evidence(
        &self,
        item_ids: &[String],
    ) -> Result<(BulkCatalogDeletePreview, CatalogDeleteGuard)> {
        if item_ids.is_empty()
            || item_ids.len() > MAX_BULK_ITEMS
            || item_ids.iter().any(|id| id.trim().is_empty())
            || item_ids.iter().collect::<HashSet<_>>().len() != item_ids.len()
        {
            return Err(MonarrError::Parse(format!(
                "review requires 1 to {MAX_BULK_ITEMS} distinct catalog IDs"
            )));
        }
        // Use the same inventory for the batch, including inaccessible mirrors.
        let guard = CatalogDeleteGuard::load(self, item_ids).await?;
        let mut items = Vec::with_capacity(item_ids.len());
        for id in item_ids {
            items.push(self.catalog_delete_evidence(id, &guard).await?);
        }
        // Unknown on any target also blocks a catalog-only action.
        let disposition = items
            .iter()
            .map(|item| item.disposition)
            .max()
            .unwrap_or(SafetyDisposition::Unknown);
        let db_only_allowed = disposition != SafetyDisposition::Unknown
            && items
                .iter()
                .all(|item| item.db_only_allowed && !item.mutations_locked);
        Ok((
            BulkCatalogDeletePreview {
                disposition,
                db_only_allowed,
                review_digest: catalog_review_digest(&items)?,
                items,
            },
            guard,
        ))
    }

    pub async fn bulk_delete_catalog_items(
        &self,
        item_ids: &[String],
        opts: CatalogDeleteOptions,
        reviewed: Option<&str>,
    ) -> Result<BulkDeleteReport> {
        let _publication = self.lock_transfer_publication().await;
        let (current, guard) = self.bulk_catalog_delete_evidence(item_ids).await?;
        if reviewed.is_some_and(|digest| digest != current.review_digest) {
            return Err(MonarrError::Policy(
                "catalog review changed, preview again".into(),
            ));
        }
        let destructive = opts.delete_files || opts.delete_empty_folder || opts.remove_transfers;
        if !current.db_only_allowed || (destructive && !current.disposition.is_known_safe()) {
            return Err(MonarrError::Policy(
                "catalog removal held by safety review".into(),
            ));
        }
        let mut results = Vec::with_capacity(item_ids.len());
        let mut deleted_count = 0usize;
        let mut failed_count = 0usize;
        for id in item_ids {
            match self
                .delete_catalog_item_locked(id, opts.clone(), &guard)
                .await
            {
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
        let _publication = self.lock_transfer_publication().await;
        let mut item =
            self.db.get_catalog_item(item_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("catalog item '{item_id}' not found"))
            })?;
        self.require_clear_catalog_identity(item_id).await?;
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

        let roots = self.configured_media_roots(item.kind);
        let nlink = if opts.delete_from_disk {
            let mf_for_inspect = mf.clone();
            let roots_for_inspect = roots.clone();
            tokio::task::spawn_blocking(move || {
                inspect_verified_catalog_file_sync(&mf_for_inspect, &roots_for_inspect)
                    .map(|i| i.nlink)
            })
            .await
            .map_err(|e| MonarrError::Internal(format!("delete inspect task failed: {e}")))??
        } else {
            1
        };
        let verdict = if opts.delete_from_disk {
            CatalogDeleteGuard::load(self, std::slice::from_ref(&item.id))
                .await?
                .require_complete()?
                .verdict(&mf, nlink)
        } else {
            build_safety_verdict(nlink, false)
        };

        let mut deleted_from_disk = false;
        let mut superseded = false;
        let mut sidecars_deleted = 0usize;
        let mut skipped_protected = false;
        let reasons = verdict.reasons.clone();

        let deleted_node_ids: HashSet<String> = if item.kind == MediaKind::Tv {
            self.db
                .get_media_file_details(&mf.id)
                .await
                .ok()
                .flatten()
                .map(|d| d.node_ids.into_iter().collect())
                .unwrap_or_default()
        } else {
            HashSet::new()
        };
        if opts.delete_from_disk {
            if verdict.safe_to_delete_file {
                sidecars_deleted = self
                    .remove_catalog_output_and_sidecars(&mf, &roots, opts.force_delete_protected)
                    .await?;
                if self.db.delete_media_file(&mf.id).await? != 1 {
                    return Err(MonarrError::Policy(
                        "catalog ownership changed during removal".into(),
                    ));
                }
                deleted_from_disk = true;
            } else {
                self.db.mark_media_file_superseded(&mf.id).await?;
                superseded = true;
                skipped_protected = true;
            }
        } else {
            if self.db.delete_media_file(&mf.id).await? != 1 {
                return Err(MonarrError::Policy(
                    "catalog ownership changed during removal".into(),
                ));
            }
            superseded = true;
        }

        // Reconcile episode nodes & item status
        let now = Utc::now();
        if item.kind == MediaKind::Tv {
            let remaining_covered: HashSet<String> = self
                .db
                .list_media_file_details_for_item(&item.id)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|d| d.media_file_id != mf.id)
                .flat_map(|d| d.node_ids)
                .collect();
            let mut nodes = self
                .db
                .list_catalog_nodes(&item.id)
                .await
                .unwrap_or_default();
            let mut dirty = Vec::new();
            for n in &mut nodes {
                let legacy_match = n.domain_meta.get("episode_file_id").and_then(Value::as_str)
                    == Some(mf.id.as_str());
                let native_match = deleted_node_ids.contains(&n.id);
                if n.node_kind == CatalogNodeKind::Episode
                    && (legacy_match || native_match)
                    && !remaining_covered.contains(&n.id)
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
        let policy = self.mutation_policy();
        let pid = id.to_string();
        self.db
            .with_conn(move |conn| {
                use monarr_db::rusqlite::{OptionalExtension, TransactionBehavior};
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let kind_raw: Option<String> = tx
                    .query_row(
                        "SELECT kind FROM delay_profiles WHERE id = ?1",
                        params![&pid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(kind_raw) = kind_raw else {
                    return Ok(0);
                };
                let kind = MediaKind::parse(&kind_raw).ok_or_else(|| {
                    MonarrError::Policy(format!("unknown delay profile kind '{kind_raw}'"))
                })?;
                policy.ensure_allowed(kind, "delete_delay_profile")?;
                let n = tx
                    .execute(
                        "DELETE FROM delay_profiles WHERE id = ?1 AND kind = ?2",
                        params![&pid, kind_raw],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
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
        let policy = self.mutation_policy();
        let pid = id.to_string();
        self.db
            .with_conn(move |conn| {
                use monarr_db::rusqlite::{OptionalExtension, TransactionBehavior};
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let kind_raw: Option<String> = tx
                    .query_row(
                        "SELECT kind FROM release_profiles WHERE id = ?1",
                        params![&pid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(kind_raw) = kind_raw else {
                    return Ok(0);
                };
                let kind = MediaKind::parse(&kind_raw).ok_or_else(|| {
                    MonarrError::Policy(format!("unknown release profile kind '{kind_raw}'"))
                })?;
                policy.ensure_allowed(kind, "delete_release_profile")?;
                let n = tx
                    .execute(
                        "DELETE FROM release_profiles WHERE id = ?1 AND kind = ?2",
                        params![&pid, kind_raw],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await
    }

    pub async fn delete_quality_profile_record(&self, id: &str) -> Result<usize> {
        let policy = self.mutation_policy();
        let pid = id.to_string();
        self.db
            .with_conn(move |conn| {
                use monarr_db::rusqlite::{OptionalExtension, TransactionBehavior};
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let kind_raw: Option<String> = tx
                    .query_row(
                        "SELECT kind FROM quality_profiles WHERE id = ?1",
                        params![&pid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(kind_raw) = kind_raw else {
                    return Ok(0);
                };
                let kind = MediaKind::parse(&kind_raw).ok_or_else(|| {
                    MonarrError::Policy(format!("unknown quality profile kind '{kind_raw}'"))
                })?;
                policy.ensure_allowed(kind, "delete_quality_profile")?;
                let n = tx
                    .execute(
                        "DELETE FROM quality_profiles WHERE id = ?1 AND kind = ?2",
                        params![&pid, kind_raw],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await
    }

    pub async fn delete_custom_format_record(&self, id: &str) -> Result<usize> {
        let policy = self.mutation_policy();
        let cid = id.to_string();
        self.db
            .with_conn(move |conn| {
                use monarr_db::rusqlite::{OptionalExtension, TransactionBehavior};
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let kind_raw: Option<String> = tx
                    .query_row(
                        "SELECT kind FROM custom_formats WHERE id = ?1",
                        params![&cid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let Some(kind_raw) = kind_raw else {
                    return Ok(0);
                };
                let kind = MediaKind::parse(&kind_raw).ok_or_else(|| {
                    MonarrError::Policy(format!("unknown custom format kind '{kind_raw}'"))
                })?;
                policy.ensure_allowed(kind, "delete_custom_format")?;
                let n = tx
                    .execute(
                        "DELETE FROM custom_formats WHERE id = ?1 AND kind = ?2",
                        params![&cid, kind_raw],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await
    }
}

#[cfg(feature = "tv")]
impl MediaManager {
    /// Resolve each episode to at most one active file, regardless of the order
    /// of the detail rows. Retained packs must not shadow a newer replacement.
    pub async fn current_episode_files(
        &self,
        item_id: &str,
    ) -> Result<HashMap<String, Vec<String>>> {
        let files = self
            .db
            .list_media_files(Some(item_id.to_string()))
            .await?
            .into_iter()
            .map(|file| (file.id.clone(), file))
            .collect();
        let details = self.db.list_media_file_details_for_item(item_id).await?;
        let preferences = self
            .db
            .verified_episode_preferences(Some(item_id.to_owned()))
            .await?;
        let links = index_node_to_file_ids(
            details
                .iter()
                .map(|d| (d.media_file_id.as_str(), d.node_ids.as_slice())),
            &files,
            &preferences,
        );
        let mut nodes = HashMap::<String, Vec<String>>::new();
        for (node_id, file_id) in links {
            nodes
                .entry(file_id.to_owned())
                .or_default()
                .push(node_id.to_owned());
        }
        // Include local aliases in the read-only provenance view without transferring ownership.
        let episodes = self.db.list_catalog_nodes(item_id).await?;
        for (node_id, file) in self.dated_tv_aliases(&episodes).await? {
            if file.catalog_item_id == item_id {
                nodes.entry(file.id).or_default().push(node_id);
            }
        }
        for ids in nodes.values_mut() {
            ids.sort();
            ids.dedup();
        }
        Ok(nodes)
    }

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

        let previous_profile = item.quality_profile.clone();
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
                if target_item_path != item.root_path {
                    let active_files = self.db.list_media_files(Some(item.id.clone())).await?;
                    if patch.move_files && !active_files.is_empty() {
                        return Err(MonarrError::Policy(
                            "moving series files across roots is not yet supported; relocate files before changing root_path".into(),
                        ));
                    }
                    if !active_files.is_empty() {
                        return Err(MonarrError::Policy(
                            "cannot change series root_path while active media files exist under the old root".into(),
                        ));
                    }
                }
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

        let valid_bucket: Option<Option<&str>> = if let Some(ref raw_bid) = patch.bucket_id {
            let bid = raw_bid.trim();
            if bid.is_empty() {
                Some(None)
            } else {
                if self.db.get_library_bucket(bid).await?.is_none() {
                    return Err(MonarrError::NotFound(format!("bucket '{bid}' not found")));
                }
                Some(Some(bid))
            }
        } else {
            None
        };

        item.updated_at = Utc::now();
        self.db.upsert_catalog_item(&item).await?;
        if let Some(bucket_opt) = valid_bucket {
            self.db
                .set_catalog_item_bucket(&item.id, bucket_opt)
                .await?;
        }
        if item.quality_profile != previous_profile {
            monarr_scoring::refresh_tv_series_cutoffs(&self.db, &item.id).await?;
        }
        if let Some(ref tags) = patch.tags {
            self.db.set_item_tags(&item.id, tags).await?;
        }
        Ok(item)
    }
}

#[cfg(feature = "tv")]
fn validate_bulk_monitor_type(raw: &str) -> Result<&'static str> {
    let norm = raw.trim().to_ascii_lowercase().replace(['-', '_'], "");
    match norm.as_str() {
        "all" => Ok("all"),
        "future" => Ok("future"),
        "missing" => Ok("missing"),
        "existing" => Ok("existing"),
        "firstseason" => Ok("first_season"),
        "lastseason" | "latestseason" => Ok("last_season"),
        "pilot" => Ok("pilot"),
        "recent" => Ok("recent"),
        "monitorspecials" => Ok("monitor_specials"),
        "unmonitorspecials" => Ok("unmonitor_specials"),
        "none" => Ok("none"),
        _ => Err(MonarrError::Parse(format!("invalid monitor_type '{raw}'"))),
    }
}

#[cfg(feature = "tv")]
fn validate_bulk_series_type(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "standard" => Ok("standard"),
        "daily" => Ok("daily"),
        "anime" => Ok("anime"),
        _ => Err(MonarrError::Parse(format!("invalid series_type '{raw}'"))),
    }
}

#[cfg(feature = "tv")]
fn validate_bulk_monitor_new_items(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all" => Ok("all"),
        "none" => Ok("none"),
        _ => Err(MonarrError::Parse(format!(
            "invalid monitor_new_items '{raw}'"
        ))),
    }
}

#[cfg(any(feature = "tv", feature = "movies"))]
impl MediaManager {
    #[cfg(feature = "tv")]
    pub async fn bulk_edit_tv_series(&self, req: TvBulkEditRequest) -> Result<BulkEditReport> {
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "bulk_edit_tv_series")?;
        self.bulk_edit_video(MediaKind::Tv, req).await
    }

    #[cfg(feature = "movies")]
    pub async fn bulk_edit_movie_tags(&self, req: VideoBulkEditRequest) -> Result<BulkEditReport> {
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "bulk_edit_movie_tags")?;
        self.bulk_edit_video(MediaKind::Movie, req).await
    }

    async fn bulk_edit_video(
        &self,
        kind: MediaKind,
        req: VideoBulkEditRequest,
    ) -> Result<BulkEditReport> {
        let has_tags = !req.add_tags.is_empty() || !req.remove_tags.is_empty();
        let has_patch_fields = req.monitored.is_some()
            || req.quality_profile.is_some()
            || req.root_path.is_some()
            || req.series_type.is_some()
            || req.season_folder.is_some()
            || req.monitor_new_items.is_some()
            || req.monitor_specials.is_some()
            || req.use_scene_numbering.is_some();
        let has_fields = has_patch_fields || req.monitor_type.is_some() || req.bucket_id.is_some();
        if kind == MediaKind::Movie && has_fields {
            return Err(MonarrError::Parse(
                "Choose only tags to add or remove for movies.".into(),
            ));
        }
        if req.item_ids.is_empty()
            || req.item_ids.iter().any(|id| id.trim().is_empty())
            || req.item_ids.iter().collect::<HashSet<_>>().len() != req.item_ids.len()
            || !(has_tags || has_fields)
        {
            return Err(MonarrError::Parse(
                "Select distinct item_ids and an edit to apply".into(),
            ));
        }
        if req.item_ids.len() > MAX_BULK_ITEMS {
            return Err(MonarrError::Parse(format!(
                "bulk edit capped at {MAX_BULK_ITEMS} items per request"
            )));
        }
        #[cfg(feature = "tv")]
        let valid_monitor_type = req
            .monitor_type
            .as_deref()
            .map(validate_bulk_monitor_type)
            .transpose()?;
        #[cfg(feature = "tv")]
        let valid_series_type = req
            .series_type
            .as_deref()
            .map(validate_bulk_series_type)
            .transpose()?;
        #[cfg(feature = "tv")]
        let valid_monitor_new = req
            .monitor_new_items
            .as_deref()
            .map(validate_bulk_monitor_new_items)
            .transpose()?;
        #[cfg(feature = "tv")]
        let valid_bucket: Option<Option<&str>> = if let Some(ref raw) = req.bucket_id {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                if self.db.get_library_bucket(trimmed).await?.is_none() {
                    return Err(MonarrError::NotFound(format!(
                        "bucket '{trimmed}' not found"
                    )));
                }
                Some(Some(trimmed))
            }
        } else {
            None
        };
        let mut updated_count = 0usize;
        let mut failed_count = 0usize;
        let mut errors = BTreeMap::new();
        let mut tag_sets = BTreeMap::new();
        for id in &req.item_ids {
            let result: Result<()> = async {
                #[cfg(feature = "tv")]
                if has_patch_fields {
                    let patch = TvSeriesEditPatch {
                        monitored: req.monitored,
                        quality_profile: req.quality_profile.clone(),
                        root_path: req.root_path.clone(),
                        series_type: valid_series_type.map(ToOwned::to_owned),
                        season_folder: req.season_folder,
                        monitor_new_items: valid_monitor_new.map(ToOwned::to_owned),
                        monitor_specials: req.monitor_specials,
                        use_scene_numbering: req.use_scene_numbering,
                        ..Default::default()
                    };
                    self.update_tv_series(id, patch).await?;
                } else if valid_monitor_type.is_some() || valid_bucket.is_some() {
                    let item =
                        self.db.get_catalog_item(id).await?.ok_or_else(|| {
                            MonarrError::NotFound(format!("series '{id}' not found"))
                        })?;
                    if item.kind != MediaKind::Tv {
                        return Err(MonarrError::Config(format!(
                            "catalog item '{id}' is {}, not tv",
                            item.kind.as_str()
                        )));
                    }
                }
                #[cfg(feature = "tv")]
                if let Some(mt) = valid_monitor_type {
                    self.apply_series_monitoring(id, mt).await?;
                }
                #[cfg(feature = "tv")]
                if let Some(bucket_opt) = valid_bucket {
                    self.db.set_catalog_item_bucket(id, bucket_opt).await?;
                }
                if has_tags {
                    let labels = self
                        .db
                        .edit_video_tags(
                            kind,
                            id,
                            &req.add_tags,
                            &req.remove_tags,
                            req.expected_tags.get(id),
                        )
                        .await?;
                    tag_sets.insert(id.clone(), labels);
                }
                Ok(())
            }
            .await;
            match result {
                Ok(_) => updated_count += 1,
                Err(e) => {
                    failed_count += 1;
                    errors.insert(id.clone(), e.to_string());
                }
            }
        }
        Ok(BulkEditReport {
            requested: req.item_ids.len(),
            tag_sets,
            updated_count,
            failed_count,
            errors,
        })
    }
}

#[cfg(feature = "tv")]
impl MediaManager {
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
        let guard = self.automation_guard(MediaKind::Tv);
        self.ensure_domain_mutation_allowed(MediaKind::Tv, "provision_tv_request")?;
        if req.seasons.iter().any(|&season| season < 0) {
            return Err(MonarrError::Parse("invalid negative TV season".into()));
        }
        let mut requested = req.seasons.clone();
        requested.sort_unstable();
        requested.dedup();
        let whole_series = requested.is_empty();
        let existing = if let Some(id) = req.catalog_item_id.as_deref() {
            Some(
                self.db
                    .get_catalog_item(id)
                    .await?
                    .filter(|it| it.kind == MediaKind::Tv)
                    .ok_or_else(|| MonarrError::NotFound(format!("TV series '{id}' not found")))?,
            )
        } else {
            self.db
                .list_catalog_items(Some(MediaKind::Tv))
                .await?
                .into_iter()
                .find(|it| {
                    req.tvdb_id.is_some_and(|tid| {
                        it.metadata_json.get("tvdb_id").and_then(Value::as_u64) == Some(tid)
                            || it.external_id.as_deref() == Some(&format!("tvdb:{tid}"))
                    }) || req.tmdb_id.is_some_and(|tid| {
                        it.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tid)
                            || it.external_id.as_deref() == Some(&format!("tmdb:{tid}"))
                    }) || (req.tvdb_id.is_none()
                        && req.tmdb_id.is_none()
                        && !req.title.trim().is_empty()
                        && it.title.eq_ignore_ascii_case(req.title.trim())
                        && req
                            .year
                            .is_none_or(|y| it.year.is_none_or(|year| year == y)))
                })
        };

        let (item, created) = if let Some(mut it) = existing {
            // Preserve earlier additive requests across metadata refreshes. Existing
            // unrestricted series retain their configured default for new seasons.
            if let Some(obj) = it.metadata_json.as_object_mut() {
                if whole_series {
                    obj.remove("requested_seasons");
                } else if let Some(scope) = obj.get_mut("requested_seasons") {
                    let mut seasons: Vec<i32> = serde_json::from_value(scope.clone())
                        .map_err(|e| MonarrError::Parse(e.to_string()))?;
                    seasons.extend_from_slice(&requested);
                    seasons.sort_unstable();
                    seasons.dedup();
                    *scope = json!(seasons);
                }
            }
            it.monitored = true;
            it.updated_at = Utc::now();
            self.db.upsert_catalog_item(&it).await?;
            (it, false)
        } else {
            let root = req
                .root_path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| self.media_cfg().tv_root);
            let series_path = root.join(sanitize_folder_name(&req.title));
            self.validate_compat_media_paths(MediaKind::Tv, &root, &series_path)
                .await?;
            let now = Utc::now();
            let id = req
                .tvdb_id
                .map(|tid| format!("sonarr:{tid}"))
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let mut new_item = CatalogItem {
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
                root_path: series_path,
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
            if !whole_series {
                new_item.metadata_json["requested_seasons"] = json!(requested);
            }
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
            (new_item, true)
        };

        let mut nodes = self.db.list_catalog_nodes(&item.id).await?;
        if !nodes
            .iter()
            .any(|n| n.node_kind == CatalogNodeKind::Episode)
        {
            if let Err(e) = self.refresh_single_tv_show_tvmaze(&item).await {
                warn!(item_id = %item.id, error = %e, "TV request awaiting episode metadata");
            }
            nodes = self.db.list_catalog_nodes(&item.id).await?;
        }
        if whole_series {
            requested.extend(
                nodes
                    .iter()
                    .filter_map(|n| n.index_number.filter(|&s| s > 0)),
            );
            requested.sort_unstable();
            requested.dedup();
        }
        let requested_set: HashSet<i32> = requested.iter().copied().collect();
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

        let cfg = self.media_cfg();
        let eligible: HashSet<_> = nodes
            .iter()
            .filter(|n| {
                n.node_kind == CatalogNodeKind::Episode
                    && n.monitored
                    && matches!(n.status, NodeStatus::Wanted | NodeStatus::Missing)
                    && n.air_or_release_at.is_some_and(|at| at <= now)
            })
            .filter_map(|n| n.index_number)
            .filter(|season| requested_set.contains(season))
            .collect();
        let mut immediate_searched_seasons = Vec::new();
        let mut queued_for_hunt_seasons = Vec::new();
        let mut grabbed_count = 0;
        if req.search_now {
            if cfg.tv_automation_enabled && !eligible.is_empty() {
                let (report, searched) = self
                    .hunt_tv_targets(
                        guard,
                        3,
                        cfg.tv_automation_dry_run,
                        Some((&item.id, &eligible)),
                    )
                    .await?;
                immediate_searched_seasons = searched;
                grabbed_count = report.grabbed_count;
            }
            queued_for_hunt_seasons.extend(requested.iter().copied().filter(|season| {
                !immediate_searched_seasons.contains(season)
                    && (eligible.contains(season)
                        || !nodes.iter().any(|n| {
                            n.node_kind == CatalogNodeKind::Episode
                                && n.index_number == Some(*season)
                        }))
            }));
        }

        Ok(ProvisionTvResult {
            catalog_item_id: item.id,
            created,
            monitored_seasons: requested,
            immediate_searched_seasons,
            queued_for_hunt_seasons,
            grabbed_count,
        })
    }

    pub(crate) async fn run_tv_backlog_loop(&self, cancel: tokio_util::sync::CancellationToken) {
        let mut delay = Duration::from_secs(120);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            delay = self.tv_backlog_cycle().await;
        }
    }

    async fn tv_backlog_cycle(&self) -> Duration {
        const NORMAL: Duration = Duration::from_secs(15 * 60);
        // Bound catalog scans even when the provider serves cached results.
        const MIN_SCAN: Duration = Duration::from_secs(30);
        let cfg = self.media_cfg();
        if !cfg.tv_automation_enabled || self.is_stream_deferred() {
            return NORMAL;
        }
        // Local evidence is useful even while a remote indexer is cooling down.
        // Reconcile before selecting targets so existing videos are never retried
        // merely because the scheduler saw the outage first.
        if !cfg.tv_automation_dry_run
            && self
                .ensure_domain_mutation_allowed(MediaKind::Tv, "reconcile_paired_tv_files")
                .is_ok()
        {
            match self.reconcile_paired_tv_files().await {
                Ok(0) => {}
                Ok(updated) => info!(updated, "Reconciled paired TV episode files"),
                Err(err) => warn!(error = %err, "Paired TV file reconciliation failed"),
            }
        }
        if !cfg.tv_automation_dry_run
            && self
                .ensure_domain_mutation_allowed(MediaKind::Tv, "reconcile_dated_tv_files")
                .is_ok()
        {
            match self.reconcile_dated_tv_files().await {
                Ok(0) => {}
                Ok(updated) => info!(updated, "Reconciled dated TV episode files"),
                Err(err) => warn!(error = %err, "Dated TV file reconciliation failed"),
            }
        }
        let ready = if cfg.tv_automation_dry_run {
            None
        } else {
            self.indexers.tv_backlog_ready_in().await
        };
        // Reserve room for both the lookup and the torrent. Readiness is a hint:
        // every actual send still uses the shared BacklogHunt gate.
        if let Some(wait) = ready.filter(|wait| !wait.is_zero()) {
            return wait.clamp(Duration::from_secs(1), NORMAL);
        }
        // A stalled transfer may already be waiting for this same refill.
        // Leave its turn intact, then recompute readiness on the next cycle.
        let _turn = if ready.is_some() {
            let Ok(turn) = self.tv_hunt_turn.try_lock() else {
                return MIN_SCAN;
            };
            Some(turn)
        } else {
            None
        };
        let batch = if ready.is_some() { 1 } else { 3 };
        match self.run_tv_backlog_hunt(batch, None).await {
            Ok(report) => {
                info!(
                    dry_run = report.dry_run,
                    searched = report.searched_count,
                    grabbed = report.grabbed_count,
                    errors = report.errors.len(),
                    "periodic TV backlog search completed"
                );
                if ready.is_some() && (report.searched_count > 0 || !report.errors.is_empty()) {
                    return self
                        .indexers
                        .tv_backlog_ready_in()
                        .await
                        .unwrap_or(NORMAL)
                        .clamp(MIN_SCAN, NORMAL);
                }
            }
            Err(err) => warn!(error = %err, "periodic TV backlog search failed"),
        }
        NORMAL
    }

    /// Bounded backlog hunter executing real `SonarrDomain::build_sonarr_search_queries`
    /// with `IndexerSearchIntent::BacklogHunt` (protecting BTN's interactive reserve) and
    /// grouping `>=3` missing episodes in a season into a single season-pack hunt.
    pub async fn run_tv_backlog_hunt(
        &self,
        batch_limit: usize,
        dry_run_override: Option<bool>,
    ) -> Result<TvBacklogHuntReport> {
        let guard = self.automation_guard(MediaKind::Tv);
        let dry_run = dry_run_override.unwrap_or_else(|| self.media_cfg().tv_automation_dry_run);
        let (report, _) = self
            .hunt_tv_targets(guard, batch_limit, dry_run, None)
            .await?;
        Ok(report)
    }

    pub(crate) fn tv_hunt_download_deferred(error: &MonarrError) -> bool {
        // Only an indexer throttle before submission is safe to defer here.
        // A policy refusal or an ambiguous client response keeps the cooldown.
        match error {
            MonarrError::RateLimited { .. } => true,
            MonarrError::Indexer { message, .. } => {
                message.starts_with("circuit breaker open until ")
                    || message.starts_with("circuit open until ")
                    || message.starts_with("download failed with HTTP 429 ")
            }
            _ => false,
        }
    }

    // Read once per cycle. This only informs priority and cooldown skips.
    // A target still needs an atomic claim and a fresh reservation check.
    async fn tv_hunt_history(&self) -> Result<HashMap<String, String>> {
        self.db
            .with_conn(|conn| {
                let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT key, updated_at FROM kv_settings WHERE key GLOB 'tv.hunt.false.*'",
                    )
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(db_err)?;
                rows.collect::<std::result::Result<HashMap<_, _>, _>>()
                    .map_err(db_err)
            })
            .await
    }

    // A combined broadcast is safe only if the parsed release names exactly two
    // adjacent missing episodes matching the requested episode or season.
    fn eligible_episode_pair(
        title: &str,
        ids: &[String],
        requested: &CatalogNode,
        nodes: &[CatalogNode],
        missing: &HashSet<String>,
    ) -> bool {
        if ids.len() != 2 || ids[0] == ids[1] || !ids.iter().all(|id| missing.contains(id)) {
            return false;
        }
        let parsed = parse_episode_title(title);
        let ([season], [a, b]) = (
            parsed.season_numbers.as_slice(),
            parsed.episode_numbers.as_slice(),
        ) else {
            return false;
        };
        parsed.release_type == monarr_scoring::ReleaseType::MultiEpisode
            && !parsed.is_split_episode
            && match requested.node_kind {
                CatalogNodeKind::Episode => ids.contains(&requested.id),
                CatalogNodeKind::Season => requested.index_number == Some(*season),
                _ => false,
            }
            && a.abs_diff(*b) == 1
            && [a, b].iter().all(|number| {
                nodes.iter().any(|n| {
                    ids.contains(&n.id)
                        && n.node_kind == CatalogNodeKind::Episode
                        && n.index_number == Some(*season)
                        && n.secondary_index == Some(**number)
                })
            })
    }

    async fn hunt_tv_targets(
        &self,
        guard: crate::AutomationGuard,
        batch_limit: usize,
        dry_run: bool,
        scope: Option<(&str, &HashSet<i32>)>,
    ) -> Result<(TvBacklogHuntReport, Vec<i32>)> {
        const TV_HUNT_CURSOR_KEY: &str = "tv.hunt.cursor.v1";
        const TV_HUNT_DEFERRED_KEY: &str = "tv.hunt.deferred.v1";

        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        struct TvHuntCursor {
            item_id: String,
            season_number: i32,
            episode_number: i32,
            target_key: String,
        }

        struct PreparedHuntItem {
            item: CatalogItem,
            nodes: Vec<CatalogNode>,
            ids: Vec<ExternalIdRef>,
            item_tags: Vec<String>,
            delay_profile: DelayProfile,
            profile: ArrQualityProfile,
            existing_by_node: HashMap<String, monarr_scoring::ExistingMediaSnapshot>,
            queue_by_node: HashMap<String, monarr_scoring::ExistingMediaSnapshot>,
            missing: HashSet<String>,
            hunt_targets: Vec<TvHuntTarget>,
        }

        let mut searched_seasons = Vec::new();
        if !dry_run {
            self.ensure_domain_mutation_allowed(MediaKind::Tv, "run_tv_backlog_hunt")?;
        }

        let now = Utc::now();
        let eff_limit = batch_limit.clamp(1, 50);
        let storage = self.storage_resolution().await?;
        let mut items = self.db.list_catalog_items(Some(MediaKind::Tv)).await?;
        items.sort_by(|a, b| a.id.cmp(&b.id));
        let canary_ids =
            crate::wanted_search::normalized_canary_ids(&self.media_cfg().tv_canary_item_ids);
        let canary_only = !canary_ids.is_empty();

        let all_scene = self.db.list_scene_mappings(None).await?;
        let blocklist_rows = self.db.list_blocklist_entries(None).await?;
        let all_bindings = self.db.list_all_transfer_bindings().await?;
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

        let saved_cursor: Option<TvHuntCursor> = if scope.is_none() {
            self.db
                .get_kv(TV_HUNT_CURSOR_KEY)
                .await?
                .and_then(|v| serde_json::from_value(v).ok())
        } else {
            None
        };
        let mut deferred_keys: Vec<String> = if scope.is_none() && !dry_run {
            self.db
                .get_kv(TV_HUNT_DEFERRED_KEY)
                .await?
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let deferred_set: HashSet<String> = deferred_keys.iter().cloned().collect();

        // Give recently aired, still missing episodes their own searches even
        // when older gaps would otherwise group them into a season pack.
        let mut recent = HashSet::new();
        let priority_window = ChronoDuration::hours(48);
        let recent_since = now - priority_window;
        let live_backlog = scope.is_none() && !dry_run;
        let recoveries = if live_backlog {
            self.indexers.tv_backlog_recoveries().await?
        } else {
            Vec::new()
        };
        let mut recovery_targets = HashMap::new();
        let mut prepared_items = Vec::new();
        let official_only = self.media_cfg().youtube_tv_auto_download;
        for item in items.into_iter().filter(|i| {
            i.monitored
                && (!official_only || !Self::youtube_series(i))
                && (!canary_only || canary_ids.contains(&i.id))
                && scope.is_none_or(|(id, _)| i.id == id)
        }) {
            if !self.failed_search_root_available(&item).await {
                continue;
            }
            let reserved = if scope.is_none() {
                let Some(r) = self.tv_rss_reserved(&item.id).await? else {
                    continue;
                };
                Some(r)
            } else {
                None
            };
            let nodes = self.db.list_catalog_nodes(&item.id).await?;
            let mut profile = self
                .resolve_arr_quality_profile(MediaKind::Tv, &item.quality_profile)
                .await;
            if let Some(target) = storage {
                crate::wanted_search::storage::require_resolution(&mut profile, target);
            }
            let files = self.db.list_media_files(Some(item.id.clone())).await?;
            let file_details = self.db.list_media_file_details_for_item(&item.id).await?;
            let (existing_by_node, queue_by_node) = Self::build_tv_item_snapshots(
                &item.id,
                &files,
                &file_details,
                &all_bindings,
                &profile,
                &custom_formats,
            );
            let requested = if scope.is_none() {
                item.metadata_json.get("requested_seasons")
            } else {
                None
            };
            let mut wanted: Vec<_> = nodes
                .iter()
                .filter_map(|node| {
                    if node.node_kind != CatalogNodeKind::Episode {
                        return Some(node.clone());
                    }
                    if scope.is_some_and(|(_, seasons)| {
                        !node.index_number.is_some_and(|s| seasons.contains(&s))
                    }) {
                        return None;
                    }
                    // A verified date-based file can belong to a sibling catalog
                    // entry and so be absent from this series' disk snapshots.
                    if node.domain_meta[crate::dated_tv::KEY].as_str().is_some() {
                        return None;
                    }
                    if reserved.as_ref().is_some_and(|r| r.contains(&node.id)) {
                        return None;
                    }
                    if requested.is_some_and(|list| {
                        !list.as_array().is_some_and(|seasons| {
                            node.index_number.is_some_and(|s| {
                                seasons.iter().any(|v| v.as_i64() == Some(i64::from(s)))
                            })
                        })
                    }) {
                        return None;
                    }
                    if scope.is_some() {
                        return matches!(node.status, NodeStatus::Wanted | NodeStatus::Missing)
                            .then(|| node.clone());
                    }
                    // Storage owns existing copies. Do not spend the
                    // regular missing-episode budget on them as well.
                    if storage.is_some() && matches!(node.status, NodeStatus::Available | NodeStatus::Upgradeable)
                        && existing_by_node.contains_key(&node.id)
                    {
                        return None;
                    }
                    match node.status {
                        NodeStatus::Wanted
                        | NodeStatus::Missing
                        | NodeStatus::Corrupt
                        | NodeStatus::Upgradeable => Some(node.clone()),
                        NodeStatus::Available => existing_by_node
                            .get(&node.id)
                            .is_some_and(|disk| {
                                !node.cutoff_met
                                    || (profile.upgrade_allowed
                                        && UpgradableSpecification::custom_format_cutoff_not_met_for_disk(
                                            &profile,
                                            &custom_formats,
                                            disk.custom_format_score,
                                        ))
                            })
                            .then(|| {
                                let mut cloned = node.clone();
                                cloned.status = NodeStatus::Upgradeable;
                                cloned
                            }),
                        _ => None,
                    }
                })
                .collect();
            // Keep the eligible set across pack grouping and priority passes.
            // A release may satisfy a second gap even if it was last searched
            // separately, but must never drag an upgrade or queued file along.
            let missing = wanted
                .iter()
                .filter(|node| {
                    node.node_kind == CatalogNodeKind::Episode
                        && node.monitored
                        && matches!(node.status, NodeStatus::Wanted | NodeStatus::Missing)
                        && node.air_or_release_at.is_some_and(|air| air <= now)
                        && !existing_by_node.contains_key(&node.id)
                        && !queue_by_node.contains_key(&node.id)
                })
                .map(|node| node.id.clone())
                .collect();
            let mut hunt_targets = Vec::new();
            if scope.is_none() {
                // Preserve simultaneous streaming binge-drop seasons for season-pack grouping:
                // only peel off recently-aired episodes individually when fewer than 3 episodes
                // in that season aired in the 48h window (or the season already has non-recent gaps).
                let mut recent_by_season: HashMap<i32, usize> = HashMap::new();
                let mut aired_missing_by_season: HashMap<i32, usize> = HashMap::new();
                for node in &wanted {
                    if node.node_kind == CatalogNodeKind::Episode
                        && node.monitored
                        && matches!(node.status, NodeStatus::Wanted | NodeStatus::Missing)
                        && node.air_or_release_at.is_some_and(|air| air <= now)
                    {
                        if let Some(s) = node.index_number {
                            *aired_missing_by_season.entry(s).or_default() += 1;
                            let Some(air) = node.air_or_release_at else {
                                continue;
                            };
                            // One make-up lookup if the normal 48-hour priority expired
                            // while this TV provider was down. Older gaps stay grouped.
                            if air < recent_since
                                && !existing_by_node.contains_key(&node.id)
                                && !queue_by_node.contains_key(&node.id)
                            {
                                let windows: Vec<_> = recoveries
                                    .iter()
                                    .filter(|w| {
                                        air >= w.failed_at - priority_window
                                            && air <= w.recovered_at - priority_window
                                    })
                                    .collect();
                                if !windows.is_empty() {
                                    recovery_targets.insert(node.id.clone(), windows);
                                }
                            }
                            if air >= recent_since || recovery_targets.contains_key(&node.id) {
                                *recent_by_season.entry(s).or_default() += 1;
                            }
                        }
                    }
                }
                wanted.retain(|node| {
                    if node.node_kind == CatalogNodeKind::Episode
                        && node.monitored
                        && matches!(node.status, NodeStatus::Wanted | NodeStatus::Missing)
                        && (node
                            .air_or_release_at
                            .is_some_and(|air| (recent_since..=now).contains(&air))
                            || recovery_targets.contains_key(&node.id))
                    {
                        let binge_season = node.index_number.is_some_and(|s| {
                            let recent_cnt = recent_by_season.get(&s).copied().unwrap_or(0);
                            let total_cnt = aired_missing_by_season.get(&s).copied().unwrap_or(0);
                            recent_cnt >= 3 && recent_cnt == total_cnt
                        });
                        if binge_season {
                            return true;
                        }
                        recent.insert(node.id.clone());
                        hunt_targets.push(TvHuntTarget::Episode {
                            node_id: node.id.clone(),
                            season_number: node.index_number.unwrap_or(0),
                            episode_number: node.secondary_index.unwrap_or(0),
                        });
                        return false;
                    }
                    true
                });
            }
            hunt_targets.extend(SonarrDomain::group_missing_episodes_for_hunt(&wanted, now));
            if hunt_targets.is_empty() {
                continue;
            }
            hunt_targets.sort_by(|a, b| {
                let key = |t: &TvHuntTarget| match t {
                    TvHuntTarget::SeasonPack { season_number, .. } => (
                        *season_number,
                        0,
                        format!("{}:s{season_number:02}", item.id),
                    ),
                    TvHuntTarget::Episode {
                        node_id,
                        season_number,
                        episode_number,
                    } => (*season_number, *episode_number, node_id.clone()),
                };
                key(a).cmp(&key(b))
            });
            let ids = self
                .db
                .list_external_ids(&item.id)
                .await
                .unwrap_or_default();
            let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
            prepared_items.push(PreparedHuntItem {
                item,
                nodes,
                ids,
                item_tags,
                delay_profile,
                profile,
                existing_by_node,
                queue_by_node,
                missing,
                hunt_targets,
            });
        }

        let mut targets_considered = 0usize;
        let mut searched_count = 0usize;
        let mut grabbed_count = 0usize;
        let mut skipped_cooldown = 0usize;
        let mut errors = BTreeMap::new();
        let mut last_searched_cursor: Option<TvHuntCursor> = None;
        let mut hit_limit = false;
        let mut had_deferral = false;

        // Prioritize one completely missing season that has never been searched.
        // Keep the cursor for ordinary searches and retries in catalog order.
        let mut submitted = HashSet::new();
        let history = if live_backlog {
            self.tv_hunt_history().await?
        } else {
            HashMap::new()
        };
        let mut first_pack = None;
        let mut eligible_keys = HashSet::new();
        for prep in &prepared_items {
            for target in &prep.hunt_targets {
                let (season, ids, has_season) = match target {
                    TvHuntTarget::Episode { node_id, .. } => {
                        eligible_keys.insert(node_id.clone());
                        continue;
                    }
                    TvHuntTarget::SeasonPack {
                        season_number,
                        season_node_id,
                        episode_node_ids,
                    } => (*season_number, episode_node_ids, season_node_id.is_some()),
                };
                let key = format!("{}:s{season:02}", prep.item.id);
                eligible_keys.insert(key.clone());
                if !live_backlog
                    || !has_season
                    || deferred_set.contains(&key)
                    || history.contains_key(&format!("tv.hunt.false.{key}"))
                    || ids.iter().any(|id| prep.queue_by_node.contains_key(id))
                {
                    continue;
                }
                // Hunt targets already exclude future, unmonitored and reserved
                // episodes. Compare with the entire catalog season before boosting it.
                let episodes = prep.nodes.iter().filter(|node| {
                    node.node_kind == CatalogNodeKind::Episode && node.index_number == Some(season)
                });
                if episodes.clone().count() != ids.len()
                    || !episodes
                        .clone()
                        .all(|n| matches!(n.status, NodeStatus::Wanted | NodeStatus::Missing))
                {
                    continue;
                }
                if let Some(air) = episodes.filter_map(|n| n.air_or_release_at).max() {
                    if first_pack.as_ref().is_none_or(|(date, _)| air > *date) {
                        first_pack = Some((air, key));
                    }
                }
            }
        }
        deferred_keys.retain(|k| eligible_keys.contains(k));

        // Priority passes do not advance the older backlog cursor.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum HuntPass {
            Recent,
            DeferredFirst,
            FirstPack,
            AfterCursor,
            WrapBeforeCursor,
        }
        let mut passes = Vec::new();
        if !recent.is_empty() {
            passes.push(HuntPass::Recent);
        }
        if !deferred_set.is_empty() {
            passes.push(HuntPass::DeferredFirst);
        }
        if first_pack.is_some() {
            passes.push(HuntPass::FirstPack);
        }
        passes.push(HuntPass::AfterCursor);
        if saved_cursor.is_some() {
            passes.push(HuntPass::WrapBeforeCursor);
        }

        for pass in passes {
            if had_deferral || hit_limit {
                break;
            }
            if pass == HuntPass::WrapBeforeCursor && searched_count > 0 {
                break;
            }
            for prep in &prepared_items {
                if hit_limit || had_deferral {
                    break;
                }
                for target in &prep.hunt_targets {
                    let (season, episode_number, cooldown_key, target_id, node_ids) = match target {
                        TvHuntTarget::SeasonPack {
                            season_number,
                            season_node_id,
                            episode_node_ids,
                        } => (
                            *season_number,
                            0,
                            format!("{}:s{season_number:02}", prep.item.id),
                            season_node_id.as_ref().or_else(|| episode_node_ids.first()),
                            episode_node_ids.as_slice(),
                        ),
                        TvHuntTarget::Episode {
                            node_id,
                            season_number,
                            episode_number,
                        } => (
                            *season_number,
                            *episode_number,
                            node_id.clone(),
                            Some(node_id),
                            std::slice::from_ref(node_id),
                        ),
                    };
                    let is_recent = recent.contains(&cooldown_key);
                    let is_deferred = deferred_set.contains(&cooldown_key);
                    let is_first_pack = first_pack
                        .as_ref()
                        .is_some_and(|(_, key)| *key == cooldown_key);
                    let in_pass = match pass {
                        HuntPass::Recent => is_recent,
                        HuntPass::DeferredFirst => !is_recent && is_deferred,
                        HuntPass::FirstPack => is_first_pack,
                        _ => !is_recent && !is_deferred && !is_first_pack,
                    };
                    if !in_pass {
                        continue;
                    }
                    let cursor_key = TvHuntCursor {
                        item_id: prep.item.id.clone(),
                        season_number: season,
                        episode_number,
                        target_key: cooldown_key.clone(),
                    };
                    if matches!(pass, HuntPass::AfterCursor | HuntPass::WrapBeforeCursor) {
                        if let Some(ref saved) = saved_cursor {
                            if pass == HuntPass::AfterCursor && &cursor_key <= saved {
                                continue;
                            }
                            if pass == HuntPass::WrapBeforeCursor && &cursor_key > saved {
                                break;
                            }
                        }
                    }
                    if (scope.is_some() && searched_seasons.contains(&season))
                        || node_ids
                            .iter()
                            .any(|id| submitted.contains(id) || prep.queue_by_node.contains_key(id))
                    {
                        continue;
                    }
                    let Some(target_node) =
                        target_id.and_then(|id| prep.nodes.iter().find(|n| &n.id == id))
                    else {
                        continue;
                    };
                    if searched_count >= eff_limit {
                        hit_limit = true;
                        break;
                    }
                    // Some imports have episode rows without a parent season.
                    // Keep the pack scope for search and scoring. Only real episode
                    // IDs from prep.nodes may be bound to the resulting transfer.
                    let season_scope;
                    let target_node = if matches!(target, TvHuntTarget::SeasonPack { .. })
                        && target_node.node_kind == CatalogNodeKind::Episode
                    {
                        season_scope = CatalogNode {
                            node_kind: CatalogNodeKind::Season,
                            secondary_index: None,
                            ..target_node.clone()
                        };
                        &season_scope
                    } else {
                        target_node
                    };
                    let target_node_ref = Some(target_node);
                    targets_considered += 1;

                    // One atomic claim per target survives restarts and prevents
                    // simultaneous request and background workers spending the same quota.
                    let key = format!("tv.hunt.{dry_run}.{cooldown_key}");
                    let key_for_claim = key.clone();
                    let claim_ts = now.to_rfc3339();
                    let claim_ts_db = claim_ts.clone();
                    // A release can be indexed well after airtime. Retry recent
                    // misses within the existing batch and provider budgets.
                    let cooldown = ChronoDuration::hours(if is_recent { 2 } else { 24 });
                    let recovery = recovery_targets.get(&cooldown_key);
                    // A post-recovery claim already spent the one retry. The same
                    // atomic timestamp check fences concurrent and restarted workers.
                    let mut cutoff = now - cooldown;
                    if let Some(windows) = recovery {
                        if let Some(at) = windows.iter().map(|w| w.recovered_at).max() {
                            cutoff = cutoff.min(at - ChronoDuration::nanoseconds(1));
                        }
                    }
                    let cutoff_iso = cutoff.to_rfc3339();
                    // Avoid a write transaction per cooling target on every fast tick.
                    if history.get(&key).is_some_and(|ts| ts > &cutoff_iso) {
                        skipped_cooldown += 1;
                        continue;
                    }
                    let claimed = self
                        .db
                        .with_conn(move |conn| {
                            conn.execute(
                                "INSERT INTO kv_settings(key, value_json, updated_at) VALUES (?1, 'true', ?2)
                                 ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at
                                 WHERE kv_settings.updated_at <= ?3",
                                params![key_for_claim, claim_ts_db, cutoff_iso],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))
                        })
                        .await?;
                    if claimed == 0 {
                        skipped_cooldown += 1;
                        continue;
                    }

                    let queries = SonarrDomain::build_sonarr_search_queries(
                        &prep.item,
                        target_node_ref,
                        &prep.ids,
                        &all_scene,
                    );
                    let id_auth_ids = if queries.len() > 1 {
                        self.indexers.id_authoritative_indexer_ids().await
                    } else {
                        HashSet::new()
                    };
                    let mut skip_on_fallback = HashSet::new();
                    let mut candidates = Vec::new();
                    let mut any_query_ran = queries.is_empty();
                    let mut last_deferred_msg: Option<String> = None;
                    for (idx, mut q) in queries.into_iter().enumerate() {
                        if let Some(windows) = recovery {
                            q.indexer_ids = windows.iter().map(|w| w.indexer_id.clone()).collect();
                        }
                        let is_text_fallback = q.tvdb_id.is_none()
                            && q.imdb_id.is_none()
                            && q.tmdb_id.is_none()
                            && q.text.is_some();
                        let rep = if is_text_fallback && !skip_on_fallback.is_empty() {
                            self.indexers
                                .search_with_intent_excluding(
                                    &q,
                                    IndexerSearchIntent::BacklogHunt,
                                    &skip_on_fallback,
                                )
                                .await
                        } else {
                            self.indexers
                                .search_with_intent(&q, IndexerSearchIntent::BacklogHunt)
                                .await
                        };
                        if !is_text_fallback {
                            for (id, msg) in &rep.errors {
                                if crate::sonarr_radarr::catalog_review::is_transient_indexer_deferral_msg(msg) {
                                    skip_on_fallback.insert(id.clone());
                                }
                            }
                            for id in &rep.queried_indexers {
                                if id_auth_ids.contains(id) {
                                    skip_on_fallback.insert(id.clone());
                                }
                            }
                        }
                        if is_text_fallback
                            && !skip_on_fallback.is_empty()
                            && rep.queried_indexers.is_empty()
                            && rep.errors.is_empty()
                        {
                            continue;
                        }
                        if recovery.is_some() {
                            for id in &q.indexer_ids {
                                let outcome = match rep.errors.get(id) {
                                    Some(msg) if monarr_indexers::is_permanent_auth_error(msg) => "authentication_failed",
                                    Some(msg) if crate::sonarr_radarr::catalog_review::is_transient_indexer_deferral_msg(msg) => "deferred",
                                    Some(_) => "failed",
                                    None if rep.queried_indexers.contains(id) => "searched",
                                    None => "skipped",
                                };
                                info!(
                                    node_id = %cooldown_key, indexer = %id, query = idx + 1, outcome,
                                    results = rep.results.iter().filter(|r| &r.indexer_id == id).count(),
                                    "TV recovery episode search"
                                );
                            }
                        }
                        let deferred =
                            crate::sonarr_radarr::catalog_review::search_report_deferred_all(
                                &rep.queried_indexers,
                                &rep.errors,
                                rep.results.is_empty(),
                            );
                        // A provider that just lost authorization again has not
                        // returned a miss. Leave this retry available behind its gate.
                        let auth_blocked = recovery.is_some()
                            && !rep.queried_indexers.is_empty()
                            && rep.queried_indexers.iter().all(|id| {
                                rep.errors.get(id).is_some_and(|msg|
                                    monarr_indexers::is_permanent_auth_error(msg)
                                    || crate::sonarr_radarr::catalog_review::is_transient_indexer_deferral_msg(msg))
                            });
                        if !deferred && !auth_blocked {
                            any_query_ran = true;
                        } else if last_deferred_msg.is_none() {
                            last_deferred_msg = rep.errors.values().next().cloned();
                        }
                        candidates.extend(rep.results);
                        if !candidates.is_empty() {
                            break;
                        }
                    }
                    // Both the search and the payload request spend indexer quota.
                    // Release only this worker's claim if either step is deferred.
                    let defer = |deferred_keys: &mut Vec<String>, reason: String| {
                        errors.insert(cooldown_key.clone(), reason);
                        if scope.is_none() && !dry_run && !deferred_keys.contains(&cooldown_key) {
                            deferred_keys.push(cooldown_key.clone());
                        }
                        had_deferral = true;
                        self.db.with_conn(move |conn| {
                            conn.execute(
                                "DELETE FROM kv_settings WHERE key = ?1 AND updated_at = ?2",
                                params![key, claim_ts],
                            )
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                            Ok(())
                        })
                    };
                    if candidates.is_empty() && !any_query_ran {
                        let reason = last_deferred_msg
                            .unwrap_or_else(|| "backlog hunt deferred on indexer quota".into());
                        defer(&mut deferred_keys, reason).await?;
                        break;
                    }
                    deferred_keys.retain(|k| k != &cooldown_key);
                    if scope.is_some() {
                        searched_seasons.push(season);
                    }
                    searched_count += 1;
                    if matches!(pass, HuntPass::AfterCursor | HuntPass::WrapBeforeCursor) {
                        last_searched_cursor = Some(cursor_key);
                    }

                    let hunt_meta = SonarrSeriesMeta::from_catalog_item(&prep.item);
                    let series_scene: Vec<_> = hunt_meta
                        .tvdb_id
                        .map(|tid| {
                            all_scene
                                .iter()
                                .filter(|sm| sm.tvdb_id == tid)
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    let decisions = SonarrDomain::evaluate_sonarr_candidates(
                        &prep.item,
                        &prep.nodes,
                        target_node_ref,
                        &candidates,
                        &prep.profile,
                        &custom_formats,
                        &prep.delay_profile,
                        &release_profiles,
                        &series_scene,
                        &prep.item_tags,
                        &bl_hashes,
                        &bl_titles,
                        &prep.existing_by_node,
                        &prep.queue_by_node,
                        false,
                    );
                    // A series-page pair is a gap fill, even when found during
                    // a season hunt whose targets also include quality upgrades.
                    let needs_pair_check =
                        |d: &monarr_arr::domains::sonarr::SonarrCandidateDecision| {
                            d.target_node_ids.iter().any(|id| !node_ids.contains(id))
                                || (d.target_node_ids.len() == 2
                                    && d.candidate.extra.contains_key("btn_series_fallback")
                                    && !parse_episode_title(&d.candidate.title).full_season)
                        };
                    let best = decisions.iter().find(|d| {
                        d.decision.approved
                            && !d.decision.temporarily_rejected
                            && !d.target_node_ids.is_empty()
                            && !d.target_node_ids.iter().any(|id| submitted.contains(id))
                            && (!needs_pair_check(d)
                                || Self::eligible_episode_pair(
                                    &d.candidate.title,
                                    &d.target_node_ids,
                                    target_node,
                                    &prep.nodes,
                                    &prep.missing,
                                ))
                    });
                    if recovery.is_some() {
                        let mut reasons = BTreeMap::new();
                        for d in &decisions {
                            for rejection in &d.decision.rejections {
                                *reasons
                                    .entry(format!("{:?}", rejection.reason))
                                    .or_insert(0) += 1;
                            }
                        }
                        info!(node_id = %cooldown_key, candidates = candidates.len(),
                              selected = best.is_some(), rejected = ?reasons, "TV recovery episode decision");
                    }
                    if let Some(best) = best {
                        if !dry_run {
                            let eval = score_explanation_from_sonarr_decision(
                                &best.candidate.title,
                                &best.decision,
                                &prep.profile,
                            );
                            let _item_lock = self.lock_item_dispatch(&prep.item.id).await;
                            let Some(latest_reserved) = self.tv_rss_reserved(&prep.item.id).await?
                            else {
                                continue;
                            };
                            if best
                                .target_node_ids
                                .iter()
                                .any(|id| latest_reserved.contains(id))
                            {
                                continue;
                            }
                            if recovery.is_some() || needs_pair_check(best) {
                                let fresh = self.db.list_catalog_nodes(&prep.item.id).await?;
                                if !best.target_node_ids.iter().all(|id| {
                                    fresh.iter().any(|n| {
                                        &n.id == id
                                            && n.monitored
                                            && n.air_or_release_at.is_some_and(|at| at <= now)
                                            && matches!(
                                                n.status,
                                                NodeStatus::Wanted | NodeStatus::Missing
                                            )
                                            && n.domain_meta[crate::dated_tv::KEY]
                                                .as_str()
                                                .is_none()
                                    })
                                }) {
                                    continue;
                                }
                            }
                            match crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
                                .scope(
                                    IndexerSearchIntent::BacklogHunt,
                                    self.grab_automated_candidate(
                                        guard,
                                        &prep.item.id,
                                        best.target_node_ids.clone(),
                                        &best.candidate,
                                        &eval,
                                        Some(self.media_cfg().tv_download_category),
                                    ),
                                )
                                .await
                            {
                                Ok(binding) => {
                                    submitted.extend(binding.node_ids.iter().cloned());
                                    grabbed_count += 1;
                                    info!(
                                        binding_id = %binding.id,
                                        indexer = %best.candidate.indexer_id,
                                        episodes = binding.node_ids.len(),
                                        scheduled = scope.is_none(),
                                        "TV backlog submitted release"
                                    );
                                }
                                Err(e) if Self::tv_hunt_download_deferred(&e) => {
                                    defer(&mut deferred_keys, e.to_string()).await?;
                                    break;
                                }
                                Err(e) => {
                                    errors.insert(cooldown_key, e.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        if scope.is_none() && !dry_run {
            if deferred_keys.is_empty() {
                self.db.delete_kv(TV_HUNT_DEFERRED_KEY).await?;
            } else {
                self.db
                    .set_kv(TV_HUNT_DEFERRED_KEY, &json!(deferred_keys))
                    .await?;
            }
            let next_val = if hit_limit || had_deferral {
                last_searched_cursor
                    .or(saved_cursor)
                    .map(|c| json!(c))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            self.db.set_kv(TV_HUNT_CURSOR_KEY, &next_val).await?;
        }

        Ok((
            TvBacklogHuntReport {
                dry_run,
                targets_considered,
                searched_count,
                grabbed_count,
                skipped_cooldown,
                errors,
            },
            searched_seasons,
        ))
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
        let zero_outcome = |skip_reason: &str| {
            json!({
                "info_hash": info_hash,
                "blocklisted_now": false,
                "retried_nodes": 0,
                "skipped_cap": 0,
                "grabbed": 0,
                "skipped_reason": skip_reason,
            })
        };

        if !self.mutation_policy().allows_kind(MediaKind::Tv) {
            return Ok(zero_outcome("mutation_policy_disallowed"));
        }

        let norm_hash = info_hash.trim().to_ascii_lowercase();
        if norm_hash.is_empty() {
            return Ok(zero_outcome("missing_info_hash"));
        }

        let bindings = self.db.find_transfer_bindings_by_hash(&norm_hash).await?;
        let mut bound_items: HashSet<&str> = bindings
            .iter()
            .map(|b| b.catalog_item_id.as_str())
            .collect();
        if bound_items.len() > 1 {
            return Ok(zero_outcome("ambiguous_target"));
        }
        let supplied_cid = catalog_item_id.map(str::trim).filter(|cid| !cid.is_empty());
        let resolved_item_id: Option<String> = if let Some(cid) = supplied_cid {
            if let Some(&bound_cid) = bound_items.iter().next() {
                if bound_cid != cid {
                    return Ok(zero_outcome("conflicting_target_binding"));
                }
            }
            Some(cid.to_string())
        } else {
            bound_items.drain().next().map(ToOwned::to_owned)
        };
        let Some(item_id) = resolved_item_id else {
            return Ok(zero_outcome("missing_target"));
        };
        let Some(item) = self.db.get_catalog_item(&item_id).await? else {
            return Ok(zero_outcome("missing_item"));
        };
        if item.kind != MediaKind::Tv {
            return Ok(zero_outcome("non_tv_item"));
        }
        self.db.ensure_catalog_acquisition_allowed(&item.id).await?;
        if !self.failed_search_root_available(&item).await {
            return Ok(zero_outcome("library_root_unavailable"));
        }

        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let item_node_ids: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        let raw_node_ids: Vec<String> = if !node_ids.is_empty() {
            node_ids.to_vec()
        } else {
            bindings
                .iter()
                .flat_map(|b| b.node_ids.iter().cloned())
                .collect()
        };
        let mut seen = HashSet::new();
        let mut resolved_node_ids = Vec::new();
        for nid in raw_node_ids {
            if !item_node_ids.contains(nid.as_str()) {
                return Ok(zero_outcome("foreign_node_id"));
            }
            if seen.insert(nid.clone()) {
                resolved_node_ids.push(nid);
            }
        }

        let target_nodes: Vec<String> =
            if auto_retry && item.monitored && self.torrent_repair_enabled(&item) {
                if !resolved_node_ids.is_empty() {
                    resolved_node_ids
                        .iter()
                        .filter(|nid| {
                            nodes.iter().any(|n| {
                                &n.id == *nid
                                    && n.catalog_item_id == item.id
                                    && n.node_kind == CatalogNodeKind::Episode
                                    && n.monitored
                                    && n.status != NodeStatus::Available
                            })
                        })
                        .cloned()
                        .collect()
                } else {
                    let eligible: Vec<&CatalogNode> = nodes
                        .iter()
                        .filter(|n| {
                            n.node_kind == CatalogNodeKind::Episode
                                && n.monitored
                                && n.status != NodeStatus::Available
                        })
                        .collect();
                    if eligible.len() == 1 {
                        vec![eligible[0].id.clone()]
                    } else {
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
        let need_mark_bindings =
            (should_blocklist || already_blocklisted) && bindings.iter().any(|b| !b.blocklisted);
        let blocklist_entry =
            (should_blocklist && !already_blocklisted).then(|| BlocklistEntryRow {
                id: Uuid::new_v4().to_string(),
                catalog_item_id: Some(item.id.clone()),
                node_ids: resolved_node_ids.clone(),
                source_title: release_title.to_string(),
                info_hash: Some(norm_hash.clone()),
                protocol: "torrent".to_string(),
                indexer: None,
                quality_json: json!({}),
                languages_json: json!([]),
                message: Some(reason.to_string()),
                created_at: Utc::now(),
            });
        let (blocklisted_now, _, plan) = self
            .db
            .commit_catalog_failure(
                blocklist_entry,
                &norm_hash,
                &item.id,
                release_title,
                reason,
                need_mark_bindings,
                target_nodes.into_iter().map(Some).collect(),
            )
            .await?;
        if blocklisted_now {
            self.events.publish(MonarrEvent::ReleaseBlocklisted {
                info_hash: norm_hash.clone(),
                catalog_item_id: Some(item.id.clone()),
                release_title: release_title.to_string(),
                reason: reason.to_string(),
                at: Utc::now(),
            });
        }

        let retried_nodes = plan.admitted;
        let skipped_cap = plan.skipped_cap;
        let mut grabbed = 0usize;
        if let Some(id) = plan.id {
            for _ in 0..retried_nodes {
                grabbed += usize::from(Box::pin(self.run_torrent_repair(&id)).await?);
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
        AddTransferRequest, DeletePolicy, EventBus, ImportMode, TransferAction,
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
            let info_hash = TransferRouter::extract_info_hash_from_request(&req).unwrap();
            let info = TransferInfo {
                id: format!("tv-{info_hash}"),
                info_hash,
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
    async fn restricted_catalog_is_hidden_before_writes_metadata_discovery_and_events() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let movies = dir.path().join("movies");
        let legacy = movies.join("AdUlT/movies");
        let path = legacy.join("Synthetic (2024)/Synthetic (2024).mkv");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"synthetic").unwrap();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movies.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
            TransferRouter::new(ExternalClientsConfig::default()),
            events.clone(),
        );
        let kind = MediaKind::Adult;
        assert!(!mgr.mutation_policy().allows_kind(kind));
        assert!(!mgr.mutation_policy().allows_destructive_delete(kind, false));
        assert!(mgr.default_root_for(kind).is_err());
        assert!(mgr.configured_media_roots(kind).is_empty());
        let req = crate::AddCatalogRequest {
            kind,
            title: "Synthetic".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: Some(movies.clone()),
        };
        assert!(mgr.add_item(req.clone()).await.is_err());
        assert!(mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Movie,
                root_path: Some(legacy.clone()),
                ..req
            })
            .await
            .is_err());
        assert!(mgr.metadata_lookup(kind, "Synthetic", None).await.is_err());
        assert!(mgr
            .manual_import_preview(&legacy, Some(MediaKind::Movie))
            .await
            .is_err());
        events.publish(MonarrEvent::CatalogItemAdded {
            catalog_item_id: "hidden".into(),
            kind,
            title: "Synthetic".into(),
            external_id: None,
            at: Utc::now(),
        });
        assert!(rx.try_recv().is_err());
        assert!(events.recent(10).is_empty());
        let mut roots = vec![movies, legacy.clone()];
        #[cfg(unix)]
        {
            let alias = dir.path().join("alias/movies");
            std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&legacy, &alias).unwrap();
            roots.push(alias);
        }
        assert!(crate::scan_filesystem_libraries(roots).items.is_empty());

        // Simulate a legacy database. An ordinary caller cannot read, rename,
        // claim or delete the retained record even with known IDs.
        let now = Utc::now();
        let mut item = CatalogItem {
            id: "hidden".into(),
            kind,
            title: "Synthetic".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: legacy,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        assert!(db.upsert_catalog_item(&item).await.is_err());
        item.kind = MediaKind::Movie;
        db.upsert_catalog_item(&item).await.unwrap();
        let file =
            MediaFileEntry::discovered("hidden", path.clone(), &std::fs::metadata(&path).unwrap());
        db.insert_media_file(&file).await.unwrap();
        let probe = MediaInfoSummary::default();
        // Path-component isolation already blocks probing and listing under AdUlT
        // even before the legacy row is reclassified to kind='adult'.
        assert!(mgr
            .update_media_file_mediainfo(&file.id, &probe, "fingerprint")
            .await
            .is_err());
        assert!(mgr.load_all_mediainfo_map().await.unwrap().is_empty());
        assert!(mgr.list_unprobed_media_files(20).await.unwrap().is_empty());
        let probe_json = serde_json::to_string(&probe).unwrap();
        let file_id_sql = file.id.clone();
        let now_sql = now.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_file_details
                 (media_file_id, node_ids_json, quality_json, custom_formats_json,
                  languages_json, updated_at, mediainfo_json, mediainfo_probed_at,
                  mediainfo_fingerprint)
                 VALUES (?1, '[]', '{}', '[]', '[]', ?2, ?3, NULL, 'fingerprint')",
                params![file_id_sql, now_sql, probe_json],
            )
            .and_then(|_| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = 'hidden'",
                    [],
                )
            })
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        assert!(db.get_catalog_item("hidden").await.unwrap().is_none());
        assert!(db
            .get_catalog_items_by_ids(&[item.id.clone()])
            .await
            .unwrap()
            .is_empty());
        assert!(db.list_catalog_items(None).await.unwrap().is_empty());
        assert!(db.list_catalog_items(Some(kind)).await.unwrap().is_empty());
        assert_eq!(db.count_all_catalog_items().await.unwrap(), 0);
        assert!(db.get_media_file(&file.id).await.unwrap().is_none());
        assert!(mgr.list_unprobed_media_files(20).await.unwrap().is_empty());
        assert!(mgr.load_all_mediainfo_map().await.unwrap().is_empty());
        assert!(mgr
            .load_mediainfo_map_for_item("hidden")
            .await
            .unwrap()
            .is_empty());
        assert!(mgr
            .get_media_file_mediainfo(&file.id)
            .await
            .unwrap()
            .is_none());
        assert!(mgr
            .update_media_file_mediainfo(&file.id, &probe, "changed")
            .await
            .is_err());
        assert!(db.list_media_files(None).await.unwrap().is_empty());
        assert!(db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap()
            .is_empty());
        assert!(mgr
            .interactive_search("hidden", Default::default())
            .await
            .is_err());
        assert!(db.upsert_catalog_item(&item).await.is_err());
        assert!(db.insert_media_file(&file).await.is_err());
        assert_eq!(db.delete_media_file(&file.id).await.unwrap(), 0);
        assert_eq!(db.delete_catalog_item("hidden").await.unwrap(), 0);
        assert_eq!(std::fs::read(path).unwrap(), b"synthetic");
    }

    /// Everything an ordinary caller can observe about the library, keyed so the
    /// same probes run whether or not the restricted twin exists.
    async fn restricted_collision_view(db: &Database, mgr: &MediaManager, movies: &Path) -> Value {
        fn keys<V>(map: HashMap<String, V>) -> Vec<String> {
            let mut keys: Vec<_> = map.into_keys().collect();
            keys.sort();
            keys
        }
        let mut scanned: Vec<_> = crate::scan_filesystem_libraries(vec![movies.to_path_buf()])
            .items
            .into_iter()
            .map(|i| (i.title, i.year, i.child_path))
            .collect();
        scanned.sort();
        json!({
            "items": mgr.list_items(None).await.unwrap(),
            "movies": mgr.list_items(Some(MediaKind::Movie)).await.unwrap(),
            "restricted": mgr.list_items(Some(MediaKind::Adult)).await.unwrap(),
            "wanted": mgr.list_wanted(None).await.unwrap(),
            "wall": mgr.list_catalog_wall_items(MediaKind::Movie).await.unwrap(),
            "restricted_wall": mgr.list_catalog_wall_items(MediaKind::Adult).await.unwrap(),
            "total": db.count_all_catalog_items().await.unwrap(),
            "tv_movie_totals": db.count_catalog_items().await.unwrap(),
            "by_id": db.get_catalog_item("hidden").await.unwrap(),
            "by_ids": db.get_catalog_items_by_ids(&["hidden".to_owned()]).await.unwrap(),
            "files": db
                .list_media_files(None)
                .await
                .unwrap()
                .into_iter()
                .map(|f| (f.id, f.catalog_item_id, f.path, f.size_bytes))
                .collect::<Vec<_>>(),
            "hidden_files": db.list_media_files(Some("hidden".into())).await.unwrap().len(),
            "hidden_file": db.get_media_file("hidden-file").await.unwrap().map(|f| f.path),
            "unprobed": mgr
                .list_unprobed_media_files(20)
                .await
                .unwrap()
                .into_iter()
                .map(|f| f.id)
                .collect::<Vec<_>>(),
            "probes": keys(mgr.load_all_mediainfo_map().await.unwrap()),
            "tv_probes": keys(mgr.load_all_tv_mediainfo_map().await.unwrap()),
            "hidden_item_probes": keys(mgr.load_mediainfo_map_for_item("hidden").await.unwrap()),
            "hidden_probe": mgr
                .get_media_file_mediainfo("hidden-file")
                .await
                .unwrap()
                .map(|(_, _, fingerprint)| fingerprint),
            "visible_probe": mgr
                .get_media_file_mediainfo("visible-file")
                .await
                .unwrap()
                .map(|(_, _, fingerprint)| fingerprint),
            "rank": mgr.search_and_rank("hidden").await.err().map(|e| e.to_string()),
            "interactive": mgr
                .interactive_search("hidden", Default::default())
                .await
                .err()
                .map(|e| e.to_string()),
            "delete_preview": mgr
                .catalog_delete_preview("hidden")
                .await
                .err()
                .map(|e| e.to_string()),
            "scan": scanned,
        })
    }

    /// P13-A. An ordinary title and a legacy restricted twin share a name, year and
    /// file name. Ordinary callers must see exactly the absent-twin library, before
    /// and after restart, with the twin's cached probe left unreachable.
    #[tokio::test]
    async fn restricted_name_collision_matches_absent_baseline_across_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let movies = dir.path().join("movies");
        let open = || {
            let db = Database::open(&db_path).unwrap();
            let events = EventBus::default();
            let mgr = MediaManager::new(
                MediaConfig {
                    movie_root: movies.clone(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
                TransferRouter::new(ExternalClientsConfig::default()),
                events,
            );
            (db, mgr)
        };
        let (db, mgr) = open();
        let visible = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Synthetic".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(movies.clone()),
            })
            .await
            .unwrap();
        let visible_path = movies.join("Synthetic (2024)/Synthetic (2024).mkv");
        std::fs::create_dir_all(visible_path.parent().unwrap()).unwrap();
        std::fs::write(&visible_path, b"ordinary").unwrap();
        let mut visible_file = MediaFileEntry::discovered(
            &visible.id,
            visible_path.clone(),
            &std::fs::metadata(&visible_path).unwrap(),
        );
        visible_file.id = "visible-file".into();
        db.insert_media_file(&visible_file).await.unwrap();
        let probe = MediaInfoSummary::default();
        mgr.update_media_file_mediainfo(&visible_file.id, &probe, "ordinary-probe")
            .await
            .unwrap();
        let absent = restricted_collision_view(&db, &mgr, &movies).await;
        assert_eq!(absent["items"].as_array().unwrap().len(), 1);
        assert_eq!(absent["items"][0]["id"], json!(visible.id));
        assert_eq!(absent["total"], json!(1));
        assert_eq!(absent["probes"], json!(["visible-file"]));
        assert_eq!(absent["visible_probe"], json!("ordinary-probe"));

        // A legacy install recorded the twin as a movie with the same identity
        // signals and probed it before it was reclassified.
        let legacy = movies.join("AdUlT/movies");
        let hidden_path = legacy.join("Synthetic (2024)/Synthetic (2024).mkv");
        std::fs::create_dir_all(hidden_path.parent().unwrap()).unwrap();
        std::fs::write(&hidden_path, b"synthetic").unwrap();
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "hidden".into(),
            kind: MediaKind::Movie,
            title: visible.title.clone(),
            year: visible.year,
            external_id: None,
            monitored: true,
            quality_profile: visible.quality_profile.clone(),
            root_path: legacy.clone(),
            status: "wanted".into(),
            metadata_json: json!({ "poster_url": "restricted-poster" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let mut hidden_file = MediaFileEntry::discovered(
            "hidden",
            hidden_path.clone(),
            &std::fs::metadata(&hidden_path).unwrap(),
        );
        hidden_file.id = "hidden-file".into();
        db.insert_media_file(&hidden_file).await.unwrap();
        // Path-level isolation already refuses probing a file under a restricted segment.
        assert!(mgr
            .update_media_file_mediainfo(&hidden_file.id, &probe, "restricted-probe")
            .await
            .is_err());
        assert!(!mgr
            .load_all_mediainfo_map()
            .await
            .unwrap()
            .contains_key("hidden-file"));
        // Also verify a second twin on an ordinary path is observable while Movie
        // and disappears identically once reclassified to 'adult'.
        let ordinary_twin_root = dir.path().join("legacy_ordinary");
        let ordinary_twin_path = ordinary_twin_root.join("Synthetic (2024)/Synthetic (2024).mkv");
        std::fs::create_dir_all(ordinary_twin_path.parent().unwrap()).unwrap();
        std::fs::write(&ordinary_twin_path, b"synthetic-ordinary-path").unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "hidden-ordinary".into(),
            kind: MediaKind::Movie,
            title: visible.title.clone(),
            year: visible.year,
            external_id: None,
            monitored: true,
            quality_profile: visible.quality_profile.clone(),
            root_path: ordinary_twin_root,
            status: "wanted".into(),
            metadata_json: json!({ "poster_url": "restricted-ordinary-poster" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let mut ordinary_twin_file = MediaFileEntry::discovered(
            "hidden-ordinary",
            ordinary_twin_path.clone(),
            &std::fs::metadata(&ordinary_twin_path).unwrap(),
        );
        ordinary_twin_file.id = "hidden-ordinary-file".into();
        db.insert_media_file(&ordinary_twin_file).await.unwrap();
        mgr.update_media_file_mediainfo(&ordinary_twin_file.id, &probe, "ordinary-twin-probe")
            .await
            .unwrap();
        // The catalog and probe queries are sensitive to an ordinary twin before reclassification.
        assert!(mgr
            .list_items(None)
            .await
            .unwrap()
            .iter()
            .any(|i| i.id == "hidden"));
        assert!(mgr
            .load_all_mediainfo_map()
            .await
            .unwrap()
            .contains_key("hidden-ordinary-file"));
        let probe_json = serde_json::to_string(&probe).unwrap();
        let now_sql = now.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO media_file_details
                 (media_file_id, node_ids_json, quality_json, custom_formats_json,
                  languages_json, updated_at, mediainfo_json, mediainfo_probed_at,
                  mediainfo_fingerprint)
                 VALUES ('hidden-file', '[]', '{}', '[]', '[]', ?1, ?2, NULL, 'restricted-probe')",
                params![now_sql, probe_json],
            )
            .and_then(|_| {
                conn.execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id IN ('hidden', 'hidden-ordinary')",
                    [],
                )
            })
            .and_then(|_| {
                conn.execute(
                    "UPDATE media_file_details SET mediainfo_probed_at = NULL
                     WHERE media_file_id IN ('hidden-file', 'hidden-ordinary-file')",
                    [],
                )
            })
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        // Same process and warm statement caches, then a cold restart.
        assert_eq!(restricted_collision_view(&db, &mgr, &movies).await, absent);
        drop((db, mgr));
        let (db, mgr) = open();
        assert_eq!(restricted_collision_view(&db, &mgr, &movies).await, absent);

        // Denial hides the twin without destroying it or its stale probe.
        let retained: (String, Option<String>) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT c.kind, d.mediainfo_fingerprint
                     FROM catalog_items c
                     JOIN media_files f ON f.catalog_item_id = c.id
                     JOIN media_file_details d ON d.media_file_id = f.id
                     WHERE c.id = 'hidden' AND f.id = 'hidden-file'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(
            retained,
            ("adult".to_owned(), Some("restricted-probe".to_owned()))
        );
        assert_eq!(std::fs::read(&hidden_path).unwrap(), b"synthetic");
        assert_eq!(std::fs::read(&visible_path).unwrap(), b"ordinary");
    }

    #[tokio::test]
    async fn tv_rss_delay_survives_outage_but_expires_and_rejects_rotated_credentials() -> Result<()>
    {
        tv_rss_delay_fixture(&["recover", "rotate", "expire"]).await
    }

    #[tokio::test]
    async fn tv_rss_delay_season_pack_rechecks_all_targets_before_competing_cycles() -> Result<()> {
        tv_rss_delay_fixture(&[
            "pack_full",
            "pack_unmonitored",
            "pack_unrequested",
            "pack_cutoff",
            "pack_held",
            "pack_unconfirmed",
            "pack_changed",
            "pack_better_single",
            "pack_release_profile",
        ])
        .await
    }

    #[test]
    fn tv_rss_delay_incomplete_inventory_and_partial_titles_never_claim_a_whole_season() {
        let mut nodes = SonarrDomain::build_season_nodes(
            "series",
            2,
            &[(1, "One".into(), None), (3, "Three".into(), None)],
            true,
        );
        let targets = vec!["series:s02e01".to_owned(), "series:s02e03".to_owned()];
        assert!(!rss_complete_tv_coverage(
            "Show.S02.COMPLETE",
            &targets,
            &nodes,
            &[]
        ));
        nodes[2].secondary_index = Some(2);
        assert!(!rss_complete_tv_coverage(
            "Show.S02.Part1.720p",
            &targets,
            &nodes,
            &[]
        ));
        assert!(!rss_complete_tv_coverage(
            "Show.S01-S02.720p",
            &targets,
            &nodes,
            &[]
        ));
        assert!(!rss_complete_tv_coverage(
            "Show.S02E01-E03.720p",
            &targets,
            &nodes,
            &[]
        ));
    }

    async fn tv_rss_delay_fixture(cases: &[&str]) -> Result<()> {
        let now = Utc::now();
        let hash = "aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111";
        let single_hash = "cccc3333dddd4444cccc3333dddd4444cccc3333";
        let feed = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
            <channel><item><title>Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP</title>
            <guid>release-1</guid><pubDate>{}</pubDate><link>magnet:?xt=urn:btih:{hash}</link>
            <enclosure url="magnet:?xt=urn:btih:{hash}" length="500000000" type="application/x-bittorrent" />
            <torznab:attr name="seeders" value="25"/><torznab:attr name="infohash" value="{hash}"/>
            </item></channel></rss>"#,
            (now - Duration::minutes(10)).to_rfc2822()
        );
        for &case in cases {
            let pack = case.starts_with("pack_");
            let dir = tempdir()?;
            let path = dir.path().join("library.db");
            let current = Arc::new(Mutex::new(if pack {
                feed.replace("S02E01", "S02.COMPLETE")
                    .replace("500000000", "1500000000")
            } else {
                feed.clone()
            }));
            let response = current.clone();
            let app = Router::new().route(
                "/api",
                get(move || async move {
                    let payload = response.lock().unwrap().clone();
                    if payload.is_empty() {
                        (axum::http::StatusCode::SERVICE_UNAVAILABLE, payload)
                    } else {
                        (axum::http::StatusCode::OK, payload)
                    }
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/api", listener.local_addr()?);
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let backend = Arc::new(MockTvBackend {
                transfers: Mutex::new(Vec::new()),
                save_root: dir.path().join("downloads"),
            });
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;
            let vault = monarr_core::SecretVault::from_raw_key([19; 32]);
            let reopen = |key: &str| -> Result<(Database, MediaManager)> {
                let db = Database::open(&path)?;
                let events = EventBus::default();
                let sources = IndexerHub::from_configs(
                    &[IndexerConfig {
                        id: "fixture".into(),
                        name: "Fixture".into(),
                        kind: IndexerKind::Torznab,
                        url: url.clone(),
                        api_key: Some(SecretString::new(key.to_owned())),
                        enabled: true,
                        categories: vec![5000],
                        requests_per_minute: 60,
                        burst: 10,
                        ..Default::default()
                    }],
                    db.clone(),
                    events.clone(),
                )?;
                let mgr = MediaManager::new(
                    MediaConfig {
                        tv_root: dir.path().join("tv"),
                        tv_download_category: "tv-sonarr".into(),
                        ..Default::default()
                    },
                    ImportMode::Copy,
                    db.clone(),
                    StorageEngine::new(db.clone()),
                    sources,
                    router.clone(),
                    events,
                );
                mgr.set_pending_release_vault(vault.clone());
                Ok((db, mgr))
            };
            let (db, mgr) = reopen("original-fixture-key")?;
            db.upsert_catalog_item(&CatalogItem {
                id: "sonarr:371980".into(),
                kind: MediaKind::Tv,
                title: "Severance".into(),
                year: Some(2022),
                external_id: Some("tvdb:371980".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().join("tv/Severance"),
                status: "wanted".into(),
                metadata_json: json!({"sonarr_id":1,"tvdb_id":371980}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            let mut nodes = SonarrDomain::build_season_nodes(
                "sonarr:371980",
                2,
                &[
                    (1, "Hello Ms Cobel".into(), Some(now - Duration::days(16))),
                    (2, "Goodbye".into(), Some(now - Duration::days(9))),
                    (3, "Three".into(), Some(now - Duration::days(2))),
                ],
                true,
            );
            nodes[1].domain_meta = json!({"sonarr_episode_id":101});
            let one = json!(["sonarr:371980:s02e01"]);
            let expected = if pack {
                json!([
                    "sonarr:371980:s02e01",
                    "sonarr:371980:s02e02",
                    "sonarr:371980:s02e03"
                ])
            } else {
                one.clone()
            };
            db.upsert_catalog_nodes_batch(if pack { &nodes } else { &nodes[1..2] })
                .await?;
            let delay = |minutes| monarr_db::DelayProfileRow {
                id: "wait".into(),
                name: "Wait".into(),
                kind: MediaKind::Tv,
                order_index: 0,
                profile_json: json!(monarr_scoring::DelayProfile {
                    kind: MediaKind::Tv,
                    torrent_delay_mins: minutes,
                    bypass_if_highest_quality: false,
                    ..Default::default()
                }),
                updated_at: now,
            };
            db.upsert_delay_profile(&delay(60)).await?;
            let initial = mgr.run_tv_rss_sync_cycle(Some(false)).await?;
            assert!(initial.grabbed.is_empty(), "{initial:?}");
            let key = "rss.pending.v1.tv";
            let stored = db.get_kv(key).await?.expect("delayed TV release");
            let (bytes, nonce): (Vec<u8>, Vec<u8>) = serde_json::from_value(stored).unwrap();
            let raw = vault.open(key, &bytes, &nonce)?;
            assert!(!raw.expose_secret().contains("original-fixture-key"));
            let mut holds: Value = serde_json::from_str(raw.expose_secret()).unwrap();
            assert_eq!(holds.as_array().unwrap().len(), 1);
            assert_eq!(holds[0]["nodes"], expected, "{case}");
            let held_rev = holds[0]["policy_revision"]
                .as_str()
                .expect("held policy_revision")
                .to_owned();
            assert!(!held_rev.is_empty(), "{case}");
            if case == "expire" {
                holds[0]["expires"] = json!(now - Duration::seconds(1));
                db.set_kv(key, &json!(vault.seal(key, &holds.to_string())?))
                    .await?;
            }
            drop((db, mgr));
            let (db, mgr) = reopen(if case == "rotate" {
                "replacement-fixture-key"
            } else {
                "original-fixture-key"
            })?;
            db.upsert_delay_profile(&delay(5)).await?;
            *current.lock().unwrap() = String::new();
            let outage = mgr.run_tv_rss_sync_cycle(Some(false)).await?;
            assert!(
                !outage.errors.is_empty() && outage.grabbed.is_empty(),
                "{outage:?}"
            );
            drop((db, mgr));
            // A later rollback to the old credential cannot revive an invalidated URL.
            let (db, mgr) = reopen("original-fixture-key")?;
            match case {
                "pack_unmonitored" | "pack_cutoff" => {
                    if case == "pack_unmonitored" {
                        nodes[2].monitored = false;
                    } else {
                        nodes[2].status = NodeStatus::Available;
                        nodes[2].cutoff_met = true;
                    }
                    db.upsert_catalog_node(&nodes[2]).await?;
                }
                "pack_unrequested" => {
                    let mut item = db.get_catalog_item("sonarr:371980").await?.unwrap();
                    item.metadata_json["requested_seasons"] = json!([1, 3]);
                    db.upsert_catalog_item(&item).await?;
                }
                "pack_changed" => {
                    let mut extra = nodes[3].clone();
                    extra.id = "sonarr:371980:s02e04".into();
                    extra.secondary_index = Some(4);
                    db.upsert_catalog_node(&extra).await?;
                }
                "pack_held" | "pack_unconfirmed" => {
                    let mut binding = TransferBinding {
                        id: "existing".into(),
                        info_hash: "d".repeat(40),
                        catalog_item_id: nodes[2].catalog_item_id.clone(),
                        node_ids: vec![nodes[2].id.clone()],
                        indexer_id: None,
                        release_title: "Severance.S02E02".into(),
                        grab_score: None,
                        grab_cf_score: 0,
                        grab_explanation: json!({}),
                        state: TransferBindingState::Snatched,
                        hnr_protected: false,
                        blocklisted: false,
                        blocklist_reason: None,
                        created_at: now,
                        updated_at: now,
                    };
                    if case == "pack_held" {
                        binding.state = TransferBindingState::Held;
                        db.upsert_transfer_binding(&binding).await?;
                    } else {
                        db.reserve_torrent(
                            backend.kind(),
                            backend.instance_id(),
                            Some("tv-sonarr".into()),
                            &binding,
                        )
                        .await?;
                    }
                }
                "pack_release_profile" => {
                    db.upsert_release_profile(&ReleaseProfileRow {
                        id: "rp-block-grp".into(),
                        name: "Block GRP".into(),
                        kind: MediaKind::Tv,
                        enabled: true,
                        profile_json: json!(ReleaseProfile {
                            id: "rp-block-grp".into(),
                            name: "Block GRP".into(),
                            enabled: true,
                            ignored: vec!["-GRP".into()],
                            ..Default::default()
                        }),
                        updated_at: now,
                    })
                    .await?;
                }
                _ => {}
            }
            let single = matches!(case, "pack_cutoff" | "pack_held" | "pack_better_single");
            *current.lock().unwrap() = if single {
                feed.replace(hash, single_hash)
                    .replace("release-1", "release-2")
                    .replace("720p", "1080p")
            } else {
                "<rss><channel></channel></rss>".into()
            };
            let stored = db.get_kv(key).await?;
            let preview = mgr.run_tv_rss_sync_cycle(Some(true)).await?;
            let count = usize::from(single || matches!(case, "recover" | "pack_full"));
            assert_eq!(preview.would_grab.len(), count, "{case} {preview:?}");
            assert_eq!(db.get_kv(key).await?, stored);
            let (a, b) = tokio::join!(
                mgr.run_tv_rss_sync_cycle(Some(false)),
                mgr.run_tv_rss_sync_cycle(Some(false))
            );
            let (a, b) = (a?, b?);
            assert!(
                a.errors.is_empty() && b.errors.is_empty(),
                "{case} {a:?} {b:?}"
            );
            let grabs: Vec<_> = a.grabbed.iter().chain(&b.grabbed).collect();
            assert_eq!(grabs.len(), count, "{case} {a:?} {b:?}");
            if count == 1 {
                let winner = if single { single_hash } else { hash };
                let targets = if single { one } else { expected };
                assert_eq!(grabs[0]["info_hash"], winner);
                assert_eq!(grabs[0]["target_node_ids"], targets);
                assert_eq!(preview.would_grab[0]["target_node_ids"], targets);
                let rev = grabs[0]["policy_revision"]
                    .as_str()
                    .expect("grabbed policy_revision");
                assert!(!rev.is_empty(), "{case}");
                assert_ne!(rev, held_rev, "{case}");
                assert_eq!(preview.would_grab[0]["policy_revision"], rev, "{case}");
                let bindings = db.find_transfer_bindings_by_hash(winner).await?;
                assert_eq!(bindings.len(), 1);
                assert_eq!(json!(bindings[0].node_ids), targets);
                assert_eq!(
                    bindings[0].grab_explanation["policy_revision"],
                    json!(rev),
                    "{case}"
                );
            }
            let (bytes, nonce): (Vec<u8>, Vec<u8>) =
                serde_json::from_value(db.get_kv(key).await?.unwrap()).unwrap();
            assert_eq!(
                vault.open(key, &bytes, &nonce)?.expose_secret(),
                "[]",
                "{case}"
            );
            assert!(mgr
                .run_tv_rss_sync_cycle(Some(false))
                .await?
                .grabbed
                .is_empty());
            assert_eq!(backend.list_transfers().await?.len(), count);
            server.abort();
        }
        Ok(())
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
      <link>magnet:?xt=urn:btih:aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111</link>
      <enclosure url="magnet:?xt=urn:btih:aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111" length="500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="leechers" value="2" />
      <torznab:attr name="infohash" value="aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111" />
    </item>
    <item>
      <title>Other.Show.S01E01.720p.WEB-DL-GRP</title>
      <guid>2</guid>
      <link>magnet:?xt=urn:btih:cccc3333dddd4444cccc3333dddd4444cccc3333</link>
      <enclosure url="magnet:?xt=urn:btih:cccc3333dddd4444cccc3333dddd4444cccc3333" length="400000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="20" />
      <torznab:attr name="infohash" value="cccc3333dddd4444cccc3333dddd4444cccc3333" />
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

        // An unrelated series has unreadable inventory, but its blocklisted hash
        // still vetoes the same release under the canary series.
        db.with_conn(|conn| {
            conn.execute_batch(
                "UPDATE catalog_nodes SET title = X'FF' WHERE id = 'sonarr:999999:s01e01';
                 INSERT INTO transfer_bindings
                    (id, info_hash, catalog_item_id, release_title, grab_explanation_json,
                     blocklisted, created_at, updated_at)
                 VALUES ('unrelated', 'AAAA1111BBBB2222AAAA1111BBBB2222AAAA1111',
                         'sonarr:999999', 'Other Show', X'FF', 1, '1', '1');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let blocked = mgr.run_tv_rss_sync_cycle(Some(true)).await.unwrap();
        assert!(blocked.would_grab.is_empty(), "{blocked:?}");
        assert!(blocked.evaluated_matches > 0);
        db.with_conn(|conn| {
            conn.execute_batch(
                "DELETE FROM transfer_bindings WHERE id = 'unrelated';
                 UPDATE catalog_nodes SET title = 'Pilot' WHERE id = 'sonarr:999999:s01e01';",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        // The quality-only wanted list is satisfied, while this profile still
        // permits a same-quality upgrade for a better custom format.
        let mut profile = ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        profile.name = "At cutoff".into();
        profile.id = "tv:test-cutoff".into();
        profile.cutoff_id = ArrQuality::Webdl720p.sonarr_id();
        profile.cutoff_format_score = 75;
        profile.min_upgrade_format_score = 25;
        profile.format_scores.insert("ATVP".into(), 75);
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind: MediaKind::Tv,
            source_app: None,
            profile_json: json!(profile),
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: "tv:atvp".into(),
            name: "ATVP".into(),
            kind: MediaKind::Tv,
            include_when_renaming: true,
            updated_at: now,
            specs_json: json!([monarr_scoring::CustomFormatSpecification {
                name: "ATVP".into(),
                required: true,
                negate: false,
                spec: monarr_scoring::CustomFormatSpecKind::ReleaseTitle {
                    pattern: "ATVP".into()
                },
            }]),
        })
        .await
        .unwrap();
        let mut item = db.get_catalog_item("sonarr:371980").await.unwrap().unwrap();
        item.quality_profile = profile.name.clone();
        db.upsert_catalog_item(&item).await.unwrap();
        let source = dir.path().join("Severance.S02E01.720p.WEB-DL-OLD.mkv");
        std::fs::write(&source, b"old").unwrap();
        let old = mgr
            .import_file_for_item(&item.id, &source, "Severance.S02E01.720p.WEB-DL-OLD", None)
            .await
            .unwrap();
        assert_eq!(
            db.get_media_file(&old.media_file_id)
                .await
                .unwrap()
                .unwrap()
                .score,
            0
        );
        assert!(db.list_catalog_nodes(&item.id).await.unwrap()[0].cutoff_met);
        let upgrade = mgr.run_tv_rss_sync_cycle(Some(true)).await.unwrap();
        assert_eq!(upgrade.would_grab.len(), 1, "{upgrade:?}");
        assert_eq!(upgrade.would_grab[0]["custom_format_score"], 75);
        assert!(backend.list_transfers().await.unwrap().is_empty());

        let live = mgr.run_tv_rss_sync_cycle(Some(false)).await.unwrap();
        assert!(!live.dry_run);
        assert_eq!(live.grabbed.len(), 1);
        assert_eq!(live.grabbed[0]["category"], "tv-sonarr");
        assert_eq!(
            db.list_transfer_bindings_for_item(&item.id).await.unwrap()[0].grab_cf_score,
            75
        );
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
                files: vec![monarr_core::TransferFile {
                    path: dl_file.clone(),
                    size_bytes: dl_file.metadata().unwrap().len(),
                    verified_bytes: dl_file.metadata().unwrap().len(),
                    progress: 1.0,
                    ..Default::default()
                }],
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

        assert!(mgr
            .process_completed_transfer(hash, &dl_dir)
            .await
            .unwrap()
            .is_empty());
        assert!(db.list_media_files(None).await.unwrap().is_empty());
        mgr.bind_transfer_files(
            hash,
            "sonarr:371980",
            vec![],
            vec!["sonarr:371980:s02e02".into()],
        )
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
      <link>magnet:?xt=urn:btih:aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111</link>
      <enclosure url="magnet:?xt=urn:btih:aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111" length="500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="1" />
      <torznab:attr name="tvdbid" value="371980" />
      <torznab:attr name="infohash" value="aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111" />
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
        assert_eq!(
            grabbed.info_hash,
            "aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111"
        );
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

        let identity = StorageEngine::inspect_file(&safe_ep_path).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "sonarr:ef:701".into(),
            catalog_item_id: "sonarr:399999".into(),
            path: safe_ep_path.clone(),
            size_bytes: 3,
            dev: identity.dev,
            ino: identity.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        let identity = StorageEngine::inspect_file(&hardlinked_ep_path).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "sonarr:ef:702".into(),
            catalog_item_id: "sonarr:399999".into(),
            path: hardlinked_ep_path.clone(),
            size_bytes: 3,
            dev: identity.dev,
            ino: identity.ino,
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

        // A single-link file can still belong to a torrent via the inode index
        // after its source tag and client row disappear.
        let protected = show_dir.join("Andor.S01E03.mkv");
        std::fs::write(&protected, b"kept").unwrap();
        let mut ep = MediaFileEntry::discovered(
            "sonarr:399999",
            protected.clone(),
            &protected.metadata().unwrap(),
        );
        ep.id = "sonarr:ef:703".into();
        db.insert_media_file(&ep).await.unwrap();
        db.with_conn(move|c|c.execute(
          "INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,source_transfer_hash,modified_at) VALUES('peer',?1,?2,1,4,?3,'1')",
          params![ep.dev,ep.ino,"cc".repeat(20)]
        ).map_err(|e|MonarrError::Database(e.to_string()))).await.unwrap();
        let preview = mgr
            .bulk_catalog_delete_preview(&["sonarr:399999".into()])
            .await
            .unwrap();
        assert_eq!(preview.items[0].reclaimable_bytes, 3);
        assert_eq!(preview.items[0].protected_file_count, 2);
        let del = mgr.sonarr_compat_episode_file_delete(703).await.unwrap();
        assert_eq!(del["deleted"], false);
        assert!(del["reasons"].to_string().contains("5 other seeders"));
        assert_eq!(std::fs::read(protected).unwrap(), b"kept");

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

        let scan_res = mgr
            .arr_compat_command_execute(
                "sonarr",
                json!({
                    "name": "DownloadedEpisodesScan", "path": scan_dir, "dryRun": true
                }),
            )
            .await
            .unwrap();
        assert_eq!(scan_res["status"], "preview");
        assert!(scan_res["monarrResult"]["scan"].is_array());
        for cmd in [
            "RefreshMonitoredDownloads",
            "CheckHealth",
            "MessagingCleanup",
            "Housekeeping",
            "Backup",
            "CleanUpRecycleBin",
            "ApplicationUpdateCheck",
            "RescanSeries",
            "RenameFiles",
            "DownloadedEpisodesScan",
        ] {
            let res = mgr
                .arr_compat_command_execute("sonarr", json!({ "name": cmd, "path": scan_dir }))
                .await;
            assert!(
                matches!(res, Err(MonarrError::Parse(reason)) if reason.starts_with("unsupported"))
            );
        }
        for body in [
            json!({"name":"RenameSeries"}),
            json!({"name":"EpisodeSearch", "episodeIds":[]}),
            json!({"name":"RefreshSeries", "seriesId":"bad"}),
        ] {
            assert!(matches!(
                mgr.arr_compat_command_execute("sonarr", body).await,
                Err(MonarrError::Parse(_))
            ));
        }
        assert!(matches!(mgr.arr_compat_command_execute("sonarr", json!({
            "name":"RenameSeries", "seriesId":added["id"]
        })).await, Err(MonarrError::Parse(reason)) if reason.starts_with("unsupported")));
        let commands = mgr.arr_compat_commands_list("sonarr").await.unwrap();
        assert_eq!(
            commands
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v["status"] == "failed" && v["result"] == "unsuccessful")
                .count(),
            14
        );
        assert_eq!(commands[0]["monarrResult"]["outcome"], "unsupported");
        assert_eq!(commands[1]["monarrResult"]["outcome"], "invalid");
        let preview = mgr
            .arr_compat_command_execute(
                "sonarr",
                json!({
                    "name":"RenameSeries", "seriesId":added["id"], "preview":true
                }),
            )
            .await
            .unwrap();
        assert_eq!(preview["status"], "preview");
        assert_eq!(preview["result"], "preview");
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
    async fn plex_watchlist_removal_across_restart_preserves_verified_catalog_and_emits_no_searches(
    ) {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("monarr.db");
        let tv_root = dir.path().join("tv");
        let show_dir = tv_root.join("Andor");
        let season_dir = show_dir.join("Season 01");
        std::fs::create_dir_all(&season_dir).unwrap();
        let ep_path = season_dir.join("Andor.S01E01.mkv");
        let ep_bytes = b"verified-andor-episode-bytes";
        std::fs::write(&ep_path, ep_bytes).unwrap();

        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let reopen = || -> (Database, MediaManager) {
            let db = Database::open(&db_path).unwrap();
            let storage = StorageEngine::new(db.clone());
            let events = EventBus::default();
            let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
            let mgr = MediaManager::new(
                MediaConfig {
                    tv_root: tv_root.clone(),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                storage,
                indexers,
                router.clone(),
                events,
            );
            (db, mgr)
        };

        let (db, mgr) = reopen();
        let now = Utc::now();

        // Synthetic catalog series linked with a real verified library file.
        let series_id = "plex-synth:399999";
        db.upsert_catalog_item(&CatalogItem {
            id: series_id.into(),
            kind: MediaKind::Tv,
            title: "Andor".into(),
            year: Some(2022),
            external_id: Some("tvdb:399999".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({ "tvdb_id": 399999 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: series_id.into(),
            scheme: ExternalIdScheme::Tvdb,
            value: "399999".into(),
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: format!("{series_id}:s01e01"),
            catalog_item_id: series_id.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Kassa".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(30)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": "mf-plex-andor-1" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let ep_identity = StorageEngine::inspect_file(&ep_path).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-plex-andor-1".into(),
            catalog_item_id: series_id.into(),
            path: ep_path.clone(),
            size_bytes: ep_identity.size_bytes,
            dev: ep_identity.dev,
            ino: ep_identity.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        assert!(db
            .verified_media_file("mf-plex-andor-1")
            .await
            .unwrap()
            .is_some());

        // Configured plex_watchlist with automatic search off (search_on_add = false).
        let plex_list = mgr
            .upsert_import_list(ImportListUpsertRequest {
                id: Some("plex-wl-1".into()),
                name: "Plex Watchlist".into(),
                kind: "tv".into(),
                provider: "plex_watchlist".into(),
                enabled: true,
                enable_auto_add: true,
                search_on_add: false,
                monitor_mode: "all".into(),
                quality_profile: "HD-1080p".into(),
                root_path: tv_root.to_string_lossy().to_string(),
                tags: vec!["plex".into()],
                config_json: json!({}),
                vault_secret_key: None,
                sync_interval_secs: Some(3600),
            })
            .await
            .unwrap();

        let plex_andor = br#"{"MediaContainer":{"Metadata":[{"title":"Andor","year":2022,"type":"show","Guid":[{"id":"tvdb://399999"}]}]}}"#;
        let andor_cands =
            parse_import_list_payload("plex_watchlist", MediaKind::Tv, plex_andor).unwrap();
        assert_eq!(andor_cands.len(), 1);

        let rep_initial = mgr
            .sync_import_list_with_candidates(&plex_list, andor_cands.clone(), None)
            .await
            .unwrap();
        assert_eq!(rep_initial.stored_count, 1);
        assert_eq!(rep_initial.added_count, 0);
        assert_eq!(rep_initial.skipped_existing, 1);
        assert_eq!(rep_initial.searched_count, 0);
        assert_eq!(
            mgr.list_import_list_items("plex-wl-1").await.unwrap().len(),
            1
        );

        // Duplicate refresh + second show: duplicates are skipped without repeated adds/searches.
        let plex_two = br#"{"MediaContainer":{"Metadata":[{"title":"Andor","year":2022,"type":"show","Guid":[{"id":"tvdb://399999"}]},{"title":"Severance","year":2022,"type":"show","Guid":[{"id":"tvdb://371980"}]}]}}"#;
        let two_cands =
            parse_import_list_payload("plex_watchlist", MediaKind::Tv, plex_two).unwrap();
        assert_eq!(two_cands.len(), 2);
        let dup_cands = vec![
            two_cands[0].clone(),
            two_cands[0].clone(),
            two_cands[1].clone(),
            two_cands[1].clone(),
        ];
        let rep_dup = mgr
            .sync_import_list_with_candidates(&plex_list, dup_cands, None)
            .await
            .unwrap();
        assert_eq!(rep_dup.added_count, 1);
        assert_eq!(rep_dup.skipped_existing, 3);
        assert_eq!(rep_dup.searched_count, 0);
        assert_eq!(
            mgr.list_import_list_items("plex-wl-1").await.unwrap().len(),
            2
        );

        // Partially failed refresh:
        // 1) Payload with missing Guid entry retains valid candidate and protected catalog.
        let partial_payload = br#"{"MediaContainer":{"Metadata":[{"title":"MissingGuidShow","year":2024,"type":"show"},{"title":"Andor","year":2022,"type":"show","Guid":[{"id":"tvdb://399999"}]}]}}"#;
        let partial_cands =
            parse_import_list_payload("plex_watchlist", MediaKind::Tv, partial_payload).unwrap();
        assert_eq!(partial_cands.len(), 1);
        assert_eq!(partial_cands[0].external_id, "399999");

        // 2) Failed sync_import_list (blocked local URL, zero external calls) records error
        //    while retaining existing list membership and protected catalog/files.
        mgr.upsert_import_list(ImportListUpsertRequest {
            id: Some("plex-wl-1".into()),
            name: "Plex Watchlist".into(),
            kind: "tv".into(),
            provider: "plex_watchlist".into(),
            enabled: true,
            enable_auto_add: true,
            search_on_add: false,
            monitor_mode: "all".into(),
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.to_string_lossy().to_string(),
            tags: vec!["plex".into()],
            config_json: json!({ "url": "http://127.0.0.1:1/watchlist" }),
            vault_secret_key: None,
            sync_interval_secs: Some(3600),
        })
        .await
        .unwrap();
        let failed_err = mgr.sync_import_list("plex-wl-1", None).await.unwrap_err();
        assert!(matches!(failed_err, MonarrError::Policy(_)));
        let failed_runs = mgr
            .list_import_list_runs(Some("plex-wl-1"), 5)
            .await
            .unwrap();
        assert_eq!(failed_runs[0].status, "error");
        assert_eq!(
            mgr.list_import_list_items("plex-wl-1").await.unwrap().len(),
            2
        );

        // Restart persistence, then remove Andor and finally empty the watchlist.
        drop((db, mgr));
        let (db, mgr) = reopen();
        let plex_list = mgr.get_import_list("plex-wl-1").await.unwrap().unwrap();

        let rep_remove_one = mgr
            .sync_import_list_with_candidates(&plex_list, vec![two_cands[1].clone()], None)
            .await
            .unwrap();
        assert_eq!(rep_remove_one.stored_count, 1);
        assert_eq!(rep_remove_one.added_count, 0);
        assert_eq!(rep_remove_one.searched_count, 0);
        let remaining_list = mgr.list_import_list_items("plex-wl-1").await.unwrap();
        assert_eq!(remaining_list.len(), 1);
        assert_eq!(remaining_list[0].external_id, "371980");

        let rep_empty = mgr
            .sync_import_list_with_candidates(&plex_list, Vec::new(), None)
            .await
            .unwrap();
        assert_eq!(rep_empty.stored_count, 0);
        assert_eq!(rep_empty.added_count, 0);
        assert_eq!(rep_empty.searched_count, 0);
        assert!(mgr
            .list_import_list_items("plex-wl-1")
            .await
            .unwrap()
            .is_empty());

        // Never deletes or unmonitors the catalog series, episode, or verified library file.
        let andor_after = db.get_catalog_item(series_id).await.unwrap().unwrap();
        assert!(andor_after.monitored);
        assert_eq!(andor_after.status, "available");
        let ep_after = db
            .list_catalog_nodes(series_id)
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.id == format!("{series_id}:s01e01"))
            .unwrap();
        assert!(ep_after.monitored);
        assert_eq!(ep_after.status, NodeStatus::Available);
        assert!(db
            .verified_media_file("mf-plex-andor-1")
            .await
            .unwrap()
            .is_some());
        assert_eq!(std::fs::read(&ep_path).unwrap(), ep_bytes);
        assert_eq!(mgr.list_items(Some(MediaKind::Tv)).await.unwrap().len(), 2);
        assert!(mgr
            .list_items(Some(MediaKind::Tv))
            .await
            .unwrap()
            .iter()
            .all(|i| i.monitored));

        // Never emits searches or transfers.
        assert!(backend.list_transfers().await.unwrap().is_empty());
        assert!(db.list_all_transfer_bindings().await.unwrap().is_empty());
    }

    #[test]
    fn native_pcm_summary_respects_matching_layouts_and_falls_back_to_count() {
        for (count, layout, expected) in [
            (3, "3.0(back)", "3.0"),
            (4, "3.1", "3.1"),
            (5, "4.1", "4.1"),
            (6, "6.0(front)", "6.0"),
            (6, "5.1(side)", "5.1"),
            (7, "6.1(back)", "6.1"),
            (8, "octagonal", "8.0"),
            (8, "7.1(wide-side)", "7.1"),
            (2, "7.1", "2.0"),
            (6, "3.1", "5.1"),
            (8, "unknown 5.1", "7.1"),
        ] {
            assert_eq!(
                format_audio_channels(Some(count), Some(layout)).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(format_audio_channels(None, Some("stereo")), None);
    }

    #[tokio::test]
    #[ignore = "generated RF64 fixtures require ffmpeg and ffprobe"]
    async fn native_pcm_summary_handles_rf64_and_defers_inconsistent_counts() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("surround.wav");
        assert!(tokio::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=sample_rate=48000",
                "-t",
                "0.125",
                "-c:a",
                "pcm_f32le",
                "-channel_layout",
                "hexagonal",
                "-rf64",
                "always"
            ])
            .arg(&path)
            .status()
            .await
            .unwrap()
            .success());
        let output =
            monarr_probe::ffprobe(Path::new("ffprobe"), &path, monarr_probe::Profile::Metadata)
                .await
                .unwrap();
        assert!(output.status.success());
        let mut expected = parse_ffprobe_json(&output.stdout).unwrap();
        assert_eq!(expected.audio_channels.as_deref(), Some("6.0"));
        expected.probe_source = "native_pcm".into();
        let mut bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"RF64");
        let missing = "monarr-nonexistent-ffprobe-binary";
        for ext in ["wav", "WAVE", "Rf64"] {
            let file = path.with_extension(ext);
            std::fs::write(&file, &bytes).unwrap();
            assert_eq!(
                probe_mediainfo_file(&file, missing, None).await.unwrap(),
                expected
            );
        }
        // A broken ds64 sample count must fall through when FFprobe is absent.
        bytes[36] ^= 1;
        std::fs::write(&path, bytes).unwrap();
        let fallback = probe_mediainfo_file(&path, missing, None).await.unwrap();
        assert_eq!(fallback.probe_source, "container_header");
        assert_eq!(fallback.audio_channels, None);
    }

    #[tokio::test]
    #[ignore = "generated MP3 fixtures require ffmpeg with libmp3lame and ffprobe"]
    async fn native_mp3_summary_matches_reference_and_defers_cover_art_or_unindexed_vbr() {
        let dir = tempdir().unwrap();
        for (name, source) in [
            ("stereo", "native_mp3"),
            ("mono", "native_mp3"),
            ("cover", "ffprobe"),
            ("unindexed", "ffprobe"),
        ] {
            let path = dir.path().join(format!("{name}.MP3"));
            let mut cmd = tokio::process::Command::new("ffmpeg");
            cmd.args(["-v", "error", "-f", "lavfi", "-i", "sine=sample_rate=44100"]);
            if name == "cover" {
                cmd.args([
                    "-f",
                    "lavfi",
                    "-i",
                    "color=blue:s=16x16:d=0.2",
                    "-map",
                    "0",
                    "-map",
                    "1",
                    "-c:v",
                    "png",
                    "-frames:v",
                    "1",
                    "-disposition:v",
                    "attached_pic",
                ]);
            }
            cmd.args([
                "-t",
                "1.23456",
                "-c:a",
                "libmp3lame",
                "-metadata",
                "title=Sample",
            ]);
            if name == "mono" {
                cmd.args(["-ac", "1", "-b:a", "64k"]);
            } else {
                cmd.args(["-ac", "2", "-q:a", "2"]);
            }
            if name == "unindexed" {
                cmd.args(["-write_xing", "0"]);
            }
            assert!(cmd.arg(&path).status().await.unwrap().success());
            let actual = probe_mediainfo_file(&path, "ffprobe", None).await.unwrap();
            assert_eq!(actual.probe_source, source, "{name}");
            let output =
                monarr_probe::ffprobe(Path::new("ffprobe"), &path, monarr_probe::Profile::Metadata)
                    .await
                    .unwrap();
            assert!(output.status.success());
            let mut reference = parse_ffprobe_json(&output.stdout).unwrap();
            reference.probe_source.clone_from(&actual.probe_source);
            assert_eq!(actual, reference);
        }
    }

    #[tokio::test]
    #[ignore = "generated AAC fixtures require ffmpeg and ffprobe on PATH"]
    async fn native_m4a_summary_matches_reference_and_defers_extra_streams() {
        let dir = tempdir().unwrap();
        for (i, (ext, channels, extra, source)) in [
            ("M4A", "1", "", "native_m4a"),
            ("mp4", "6", "", "native_m4a"),
            ("m4a", "2", "album", "native_m4a"),
            ("m4a", "2", "audio", "ffprobe"),
            ("m4a", "2", "cover", "ffprobe"),
            ("mp4", "2", "fragment", "ffprobe"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("music-{i}.{ext}"));
            let mut cmd = tokio::process::Command::new("ffmpeg");
            let (input, duration) = if extra == "album" {
                ("anoisesrc=seed=1:sample_rate=48000", "45")
            } else {
                ("sine=sample_rate=48000", "1.23456")
            };
            cmd.args(["-v", "error", "-f", "lavfi", "-i", input]);
            match extra {
                "album" => {
                    cmd.args([
                        "-movflags",
                        "+faststart",
                        "-b:a",
                        "320k",
                        "-metadata",
                        "album_artist=Sample",
                        "-metadata",
                        "track=4/10",
                        "-metadata",
                        "disc=1/2",
                    ]);
                }
                "audio" => {
                    cmd.args(["-map", "0", "-map", "0"]);
                }
                "cover" => {
                    cmd.args([
                        "-f",
                        "lavfi",
                        "-i",
                        "color=blue:s=16x16:d=0.2",
                        "-map",
                        "0",
                        "-map",
                        "1",
                        "-c:v",
                        "png",
                        "-frames:v",
                        "1",
                        "-disposition:v",
                        "attached_pic",
                    ]);
                }
                "fragment" => {
                    cmd.args(["-movflags", "+frag_keyframe+empty_moov"]);
                }
                _ => {}
            }
            assert!(cmd
                .args([
                    "-t",
                    duration,
                    "-c:a",
                    "aac",
                    "-ac",
                    channels,
                    "-metadata:s:a",
                    "language=fra"
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success());
            let actual = probe_mediainfo_file(&path, "ffprobe", None).await.unwrap();
            assert_eq!(actual.probe_source, source, "case {i}");
            let output =
                monarr_probe::ffprobe(Path::new("ffprobe"), &path, monarr_probe::Profile::Metadata)
                    .await
                    .unwrap();
            assert!(output.status.success());
            let mut reference = parse_ffprobe_json(&output.stdout).unwrap();
            reference.probe_source.clone_from(&actual.probe_source);
            assert_eq!(actual, reference);
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg with libopus and libvorbis, plus ffprobe on PATH"]
    async fn native_opus_summary_matches_reference_and_defers_other_streams() {
        let dir = tempdir().unwrap();
        for (ext, channels, mapping, source) in [
            ("OPUS", "1", "0", "native_opus"),
            ("ogg", "2", "0", "native_opus"),
            ("opus", "6", "1", "native_opus"),
            ("ogg", "8", "1", "native_opus"),
            ("opus", "6", "255", "ffprobe"),
            ("ogg", "2", "vorbis", "native_vorbis"),
            ("OGG", "6", "vorbis", "native_vorbis"),
        ] {
            let path = dir.path().join(format!("audio-{channels}-{mapping}.{ext}"));
            let mut command = tokio::process::Command::new("ffmpeg");
            command.args(["-v", "error", "-f", "lavfi", "-i"]);
            if mapping == "vorbis" {
                command.args(["sine=sample_rate=44100", "-c:a", "libvorbis"]);
            } else {
                command.args([
                    "sine=sample_rate=24000",
                    "-c:a",
                    "libopus",
                    "-mapping_family",
                    mapping,
                ]);
            }
            assert!(command
                .args([
                    "-t",
                    "1.23456",
                    "-ac",
                    channels,
                    "-metadata",
                    "TITLE=Test",
                    "-metadata:s:a",
                    "LANGUAGE=eng"
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success());
            let result = probe_mediainfo_file(&path, "ffprobe", None).await.unwrap();
            assert_eq!(result.probe_source, source);
            let output =
                monarr_probe::ffprobe(Path::new("ffprobe"), &path, monarr_probe::Profile::Metadata)
                    .await
                    .unwrap();
            assert!(output.status.success());
            let mut expected = parse_ffprobe_json(&output.stdout).unwrap();
            expected.probe_source.clone_from(&result.probe_source);
            assert_eq!(result, expected);
            assert_eq!(result.audio_languages, ["eng"]);
            assert_eq!(result.audio_tracks[0].title.as_deref(), Some("Test"));
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg and ffprobe on PATH"]
    async fn native_flac_summary_matches_reference_and_defers_cover_art() {
        let dir = tempdir().unwrap();
        for cover in [false, true] {
            let path = dir.path().join(format!("sample-{cover}.FLAC"));
            let mut cmd = tokio::process::Command::new("ffmpeg");
            cmd.args(["-v", "error", "-f", "lavfi", "-i", "sine=sample_rate=44100"]);
            if cover {
                cmd.args([
                    "-f",
                    "lavfi",
                    "-i",
                    "color=blue:s=16x16:d=0.2",
                    "-map",
                    "0",
                    "-map",
                    "1",
                    "-c:v",
                    "png",
                    "-frames:v",
                    "1",
                    "-disposition:v",
                    "attached_pic",
                ]);
            }
            assert!(cmd
                .args([
                    "-t",
                    "0.125",
                    "-ac",
                    "2",
                    "-c:a",
                    "flac",
                    "-metadata",
                    "title=fixture"
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success());
            let result = probe_mediainfo_file(&path, "ffprobe", None).await.unwrap();
            if cover {
                assert_eq!(result.probe_source, "ffprobe");
                assert_eq!(result.video_codec, None);
                assert_eq!(result.audio_codec.as_deref(), Some("FLAC"));
            } else {
                assert_eq!(result.probe_source, "native_flac");
                let output = monarr_probe::ffprobe(
                    Path::new("ffprobe"),
                    &path,
                    monarr_probe::Profile::Metadata,
                )
                .await
                .unwrap();
                assert!(output.status.success());
                let mut expected = parse_ffprobe_json(&output.stdout).unwrap();
                expected.probe_source.clone_from(&result.probe_source);
                assert_eq!(result, expected);
            }
        }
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
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            ..MediaFileEntry::discovered(
                "tv-mi",
                mkv_path.clone(),
                &std::fs::metadata(&mkv_path).unwrap(),
            )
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

        // A same-inode edit with the original length and mtime preserves the
        // old cheap fingerprint. The independent revision must still win.
        let modified = std::fs::metadata(&mkv_path).unwrap().modified().unwrap();
        let fp_old = compute_path_mediainfo_fingerprint(&mkv_path).unwrap();
        let mut updated_bytes = mkv_bytes.clone();
        updated_bytes[5] ^= 1;
        std::fs::write(&mkv_path, &updated_bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&mkv_path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let fp_new = compute_path_mediainfo_fingerprint(&mkv_path).unwrap();
        assert_eq!(fp_old, fp_new);
        assert!(mgr
            .probe_and_cache_mediainfo("mf-mi-1", "tv-mi", MediaKind::Tv, &mkv_path, None)
            .await
            .is_err());
        assert!(db.catalog_item_has_identity_hold("tv-mi").await.unwrap());

        // A subsequent rescan cannot restore cache or deletion authority.
        let changed = MediaFileEntry::discovered(
            "tv-mi",
            mkv_path.clone(),
            &std::fs::metadata(&mkv_path).unwrap(),
        );
        db.register_discovered_media(&[], vec![changed])
            .await
            .unwrap();
        assert!(mgr
            .update_media_file_mediainfo("mf-mi-1", &probed, &fp_new)
            .await
            .is_err());
        assert!(mgr
            .get_media_file_mediainfo("mf-mi-1")
            .await
            .unwrap()
            .is_none());
        assert!(mgr.load_all_mediainfo_map().await.unwrap().is_empty());
        assert!(mgr
            .load_mediainfo_map_for_item("tv-mi")
            .await
            .unwrap()
            .is_empty());
        assert!(mgr.catalog_delete_preview("tv-mi").await.is_err());
        assert!(mgr
            .delete_catalog_item_with_files(
                "tv-mi",
                CatalogDeleteOptions {
                    delete_files: true,
                    force_delete_protected: true,
                    ..Default::default()
                }
            )
            .await
            .is_err());
        assert!(db.get_catalog_item("tv-mi").await.unwrap().is_some());
        assert_eq!(std::fs::read(&mkv_path).unwrap(), updated_bytes);
    }

    #[tokio::test]
    async fn catalog_transfer_removal_requires_current_owner_and_confirmed_absence() -> Result<()> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct Client {
            name: &'static str,
            driver: TransferBackendKind,
            rows: Mutex<Vec<TransferInfo>>,
            detach: AtomicBool,
            calls: AtomicUsize,
        }
        impl Client {
            fn new(name: &'static str, driver: TransferBackendKind) -> Arc<Self> {
                Arc::new(Self {
                    name,
                    driver,
                    rows: Mutex::new(vec![]),
                    detach: AtomicBool::new(true),
                    calls: AtomicUsize::new(0),
                })
            }
            fn show(&self, row: Option<TransferInfo>) {
                *self.rows.lock().unwrap() = row.into_iter().collect();
            }
        }
        #[async_trait]
        impl TransferBackend for Client {
            fn kind(&self) -> TransferBackendKind {
                self.driver
            }
            fn name(&self) -> &str {
                self.name
            }
            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.rows.lock().unwrap().clone())
            }
            async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
                panic!("unsafe hash lookup")
            }
            async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
                panic!("unexpected add")
            }
            async fn control_transfer(
                &self,
                hash: &str,
                action: TransferAction,
                policy: DeletePolicy,
            ) -> Result<()> {
                assert_eq!(action, TransferAction::Remove);
                assert_eq!(policy, DeletePolicy::TorrentOnly);
                assert_eq!(self.rows.lock().unwrap()[0].info_hash, hash);
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.detach.load(Ordering::SeqCst) {
                    self.show(None);
                }
                Ok(())
            }
            async fn health_check(&self) -> Result<()> {
                Ok(())
            }
        }
        for case in [
            "catalog",
            "unconfirmed",
            "sonarr",
            #[cfg(feature = "movies")]
            "radarr",
        ] {
            let dir = tempdir()?;
            let root = dir.path().canonicalize()?;
            let db = Database::open_in_memory()?;
            let router = TransferRouter::new(Default::default());
            let driver = if case == "radarr" {
                TransferBackendKind::Transmission
            } else {
                TransferBackendKind::Qbittorrent
            };
            let first = Client::new("first", driver);
            let sibling = Client::new("sibling", driver);
            router.register_backend(first.clone()).await;
            router.register_backend(sibling.clone()).await;
            let events = EventBus::default();
            let mgr = MediaManager::new(
                MediaConfig {
                    tv_root: root.clone(),
                    movie_root: root.clone(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db.clone(), events.clone())?,
                router,
                events,
            );
            mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
                lock_runtime_mutations: false,
                allow_tv_in_shadow: false,
                allow_movies_in_shadow: false,
            });
            let now = Utc::now();
            let kind = if case == "radarr" {
                MediaKind::Movie
            } else {
                MediaKind::Tv
            };
            let folder = root.join("Example");
            std::fs::create_dir_all(&folder)?;
            let path = folder.join("Example.mkv");
            std::fs::write(&path, b"media")?;
            db.upsert_catalog_item(&CatalogItem {
                id: "item".into(),
                kind,
                title: "Example".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: folder,
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            let hash = "ab".repeat(20);
            let identity = StorageEngine::inspect_file(&path)?;
            db.insert_media_file(&MediaFileEntry {
                id: "file".into(),
                catalog_item_id: "item".into(),
                path: path.clone(),
                size_bytes: 5,
                dev: identity.dev,
                ino: identity.ino,
                quality_label: "1080p".into(),
                score: 100,
                source_info_hash: Some(hash.clone()),
                imported_at: now,
            })
            .await?;
            let binding = TransferBinding {
                id: "original".into(),
                info_hash: hash.clone(),
                catalog_item_id: "item".into(),
                node_ids: Vec::new(),
                indexer_id: Some("fixture".into()),
                release_title: "Example".into(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };
            let owner = db
                .reserve_torrent(first.kind(), first.name(), None, &binding)
                .await?;
            let opts = CatalogDeleteOptions {
                remove_transfers: true,
                delete_files: true,
                force_delete_protected: true,
                ..Default::default()
            };
            let delete = || mgr.delete_catalog_item_with_files("item", opts.clone());
            assert!(delete().await.is_err(), "unconfirmed submission");
            let live = TransferInfo {
                id: "remote".into(),
                instance_id: first.name.into(),
                backend: first.kind(),
                name: "Example".into(),
                state: TransferState::Downloading,
                files: vec![monarr_core::TransferFile {
                    index: 0,
                    path: root.join("downloading.mkv"),
                    size_bytes: 5,
                    verified_bytes: 0,
                    progress: 0.,
                    priority: Default::default(),
                }],
                tags: vec![owner.marker()],
                info_hash: hash.clone(),
                added_at: now,
                ..Default::default()
            };
            db.accept_torrent(&owner.job_id, &live).await?;
            for malformed in [
                vec![],
                vec![monarr_core::TransferFile {
                    path: "relative.mkv".into(),
                    ..live.files[0].clone()
                }],
            ] {
                first.show(Some(TransferInfo {
                    files: malformed,
                    ..live.clone()
                }));
                assert!(delete().await.is_err(), "incomplete transfer inventory");
                assert!(db.get_catalog_item("item").await?.is_some());
                assert!(path.exists());
            }
            first.show(None);
            sibling.show(Some(live.clone()));
            assert!(delete().await.is_err(), "sole sibling");
            first.show(Some(live.clone()));
            assert!(delete().await.is_err(), "ambiguous");
            sibling.show(None);
            for changed in [
                TransferInfo {
                    tags: vec![],
                    ..live.clone()
                },
                TransferInfo {
                    id: "replaced".into(),
                    ..live.clone()
                },
                TransferInfo {
                    is_private: true,
                    ..live.clone()
                },
            ] {
                first.show(Some(changed));
                assert!(
                    !mgr.catalog_delete_preview("item").await?.linked_transfers[0].safe_to_remove
                );
                assert!(delete().await.is_err());
            }
            assert_eq!(sibling.calls.load(Ordering::SeqCst), 0);
            assert_eq!(first.calls.load(Ordering::SeqCst), 0);
            assert_eq!(std::fs::read(&path)?, b"media");
            assert!(db.get_catalog_item("item").await?.is_some());
            assert_eq!(db.list_transfer_bindings_for_item("item").await?.len(), 1);
            first.show(Some(live.clone()));
            let preview = mgr.catalog_delete_preview("item").await?;
            assert!(preview.linked_transfers[0].safe_to_remove);
            assert!(!preview.files[0].safe_to_delete);
            assert_eq!(preview.reclaimable_bytes, 0);
            if case == "catalog" {
                // Detaching an incomplete public torrent cannot authorize file
                // deletion with unknown seeder counts, even with a force flag.
                let report = delete().await?;
                assert_eq!(report.transfers_removed, 1);
                assert!(report.deleted && path.exists());
                assert_eq!(report.files_skipped_protected, 1);
                assert!(report
                    .skipped_reasons
                    .iter()
                    .any(|r| r.contains("5 other seeders")));
            } else if case == "unconfirmed" {
                first.detach.store(false, Ordering::SeqCst);
                assert!(delete().await.is_err());
                assert!(db.active_attempt(&owner.reference()?).await.is_ok());
                assert_eq!(std::fs::read(&path)?, b"media");
                assert!(db.get_catalog_item("item").await?.is_some());
                assert_eq!(first.calls.load(Ordering::SeqCst), 1);
                continue;
            } else {
                let queue = || async {
                    #[cfg(feature = "movies")]
                    if kind == MediaKind::Movie {
                        return mgr.radarr_compat_queue().await;
                    }
                    mgr.sonarr_compat_queue().await
                };
                let action = |id| {
                    let mgr = &mgr;
                    async move {
                        #[cfg(feature = "movies")]
                        if kind == MediaKind::Movie {
                            return mgr.radarr_compat_queue_delete(id, true, true, true).await;
                        }
                        mgr.sonarr_compat_queue_delete(id, true, true).await
                    }
                };
                let snapshot = queue().await?;
                let displayed = &snapshot["records"][0];
                assert_eq!(displayed["protocol"], "torrent");
                assert_eq!(displayed["downloadClientInstance"], "first");
                assert_eq!(
                    displayed["downloadClient"],
                    if case == "radarr" {
                        "Transmission"
                    } else {
                        "qBittorrent"
                    }
                );
                let old = displayed["id"].as_u64().unwrap();
                first.show(Some(TransferInfo {
                    added_at: now + Duration::seconds(1),
                    ..live.clone()
                }));
                assert!(action(old).await.is_err(), "changed client creation time");
                db.confirm_torrent_removal(&owner.reference()?).await?;
                let next = db
                    .reserve_torrent(
                        first.kind(),
                        first.name(),
                        None,
                        &TransferBinding {
                            id: "replacement".into(),
                            ..binding
                        },
                    )
                    .await?;
                let new = TransferInfo {
                    tags: vec![next.marker()],
                    ..live
                };
                db.accept_torrent(&next.job_id, &new).await?;
                first.show(Some(new));
                let current = queue().await?["records"][0]["id"].as_u64().unwrap();
                assert_ne!(
                    current, old,
                    "same client, hash, timestamp and remote reference"
                );
                assert!(action(old).await.is_err());
                assert_eq!(first.calls.load(Ordering::SeqCst), 0);
                assert!(db.list_all_blocklist_entries().await?.is_empty());
                assert_eq!(action(current).await?["blocklisted"], true);
                assert_eq!(db.list_all_blocklist_entries().await?.len(), 1);
                assert!(action(current).await.is_err());
                assert_eq!(std::fs::read(&path)?, b"media");
                assert!(db.active_attempt(&next.reference()?).await.is_err());
            }
            assert!(db.active_attempt(&owner.reference()?).await.is_err());
            assert_eq!(first.calls.load(Ordering::SeqCst), 1);
        }
        Ok(())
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
        let unrelated_poster = mv_dir.join("poster.jpg");
        let unowned_sub = mv_dir.join("Other.en.srt");
        std::fs::write(&mv_file, b"movie").unwrap();
        std::fs::write(&mv_sub, b"sub").unwrap();
        std::fs::write(&unrelated_poster, b"poster").unwrap();
        std::fs::write(&unowned_sub, b"other-sub").unwrap();
        #[cfg(unix)]
        {
            let outside_sub = dir.path().join("outside.es.srt");
            std::fs::write(&outside_sub, b"outside").unwrap();
            std::os::unix::fs::symlink(&outside_sub, mv_dir.join("Dune (2021).es.srt")).unwrap();
            std::os::unix::fs::symlink(&mv_dir, mv_dir.join("loop_sub")).unwrap();
        }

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
        let identity = StorageEngine::inspect_file(&mv_file).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-mv-1".into(),
            catalog_item_id: "mv-1".into(),
            path: mv_file.clone(),
            size_bytes: 5,
            dev: identity.dev,
            ino: identity.ino,
            quality_label: "Bluray-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        // Preview reflects locked state + db_only_allowed = true; unowned sidecars & symlinks not counted
        let prev = mgr.catalog_delete_preview("mv-1").await.unwrap();
        assert!(prev.mutations_locked);
        assert!(prev.db_only_allowed);
        assert_eq!(prev.reclaimable_bytes, 5);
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
        let original = mv_file.with_extension("saved");
        std::fs::rename(&mv_file, &original).unwrap();
        std::fs::write(&mv_file, b"other").unwrap();
        let changed_prev = mgr.catalog_delete_preview("mv-1").await.unwrap();
        assert_eq!(changed_prev.reclaimable_bytes, 0);
        assert_eq!(changed_prev.protected_file_count, 1);
        assert_eq!(changed_prev.sidecar_count, 0);
        assert!(!changed_prev.files[0].safe_to_delete);
        assert_eq!(changed_prev.files[0].nlink, 0);
        assert!(mgr
            .delete_media_file_and_reset_status(
                "mv-1",
                "mf-mv-1",
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: true
                },
            )
            .await
            .is_err());
        assert_eq!(std::fs::read(&mv_file).unwrap(), b"other");
        assert_eq!(std::fs::read(&mv_sub).unwrap(), b"sub");
        assert!(db.get_media_file("mf-mv-1").await.unwrap().is_some());
        std::fs::rename(&original, &mv_file).unwrap();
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
    async fn tvmaze_conflicting_tvdb_ids_hold_cached_refresh_and_fallback() -> Result<()> {
        let dir = tempdir()?;
        let (db, mut mgr) = build_test_tv_manager(dir.path().to_owned());
        mgr.tvmaze_test_base = Some("http://127.0.0.1:1".into());
        let now = Utc::now();
        let mut item = CatalogItem {
            id: "different-trees".into(),
            kind: MediaKind::Tv,
            title: "Local series".into(),
            year: None,
            external_id: Some("TVDB:0419429".into()),
            monitored: true,
            quality_profile: "Default".into(),
            root_path: dir.path().join("Local series"),
            status: "partial".into(),
            metadata_json: json!({"tvdb_id":419429,"tvmaze_id":123}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;
        mgr.sync_tv_episodes_from_tvmaze_array(
            &item,
            &[json!({
                "id": 12, "season": 1, "number": 2, "name": "Original episode",
                "airstamp": "2020-04-01T00:00:00Z", "type": "regular"
            })],
        )
        .await?;
        let before = db.list_catalog_nodes(&item.id).await?;
        assert!(!before.is_empty());
        for id in ["419429", "322673"] {
            db.upsert_external_id(&ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Tvdb,
                value: id.into(),
            })
            .await?;
        }
        let refs = db.list_external_ids(&item.id).await?;
        let report = mgr.refresh_tv_series_metadata(None).await?;
        assert_eq!(report["episodes_upserted"], 0);
        assert!(report["errors"][&item.id]
            .as_str()
            .unwrap()
            .contains("Conflicting TVDB IDs"));
        assert!(mgr
            .list_tv_items_for_metadata_refresh(now - Duration::hours(12), 5)
            .await?
            .is_empty());
        let manual = mgr.refresh_tv_series_metadata(Some(&item.id)).await?;
        assert_eq!(manual["errors"], report["errors"]);
        assert!(matches!(
            mgr.refresh_tv_episodes_fallback(&item, &refs).await,
            Err(MonarrError::Policy(_))
        ));
        let fresh = db.get_catalog_item(&item.id).await?.unwrap();
        assert!(fresh.monitored);
        assert_eq!(fresh.title, item.title);
        assert!(fresh.metadata_json["metadata_refreshed_at"].is_null());
        assert_eq!(json!(db.list_catalog_nodes(&item.id).await?), json!(before));
        assert_eq!(json!(db.list_external_ids(&item.id).await?), json!(refs));

        let mut linked = refs.into_iter().find(|r| r.value == "322673").unwrap();
        item.metadata_json = json!({"tvdb_id":"322673"});
        assert!(mgr
            .check_episode_tvdb_ids(&item, std::slice::from_ref(&linked))
            .await
            .is_err());
        item.external_id = None;
        linked.value = "419429".into();
        assert!(mgr
            .check_episode_tvdb_ids(&item, std::slice::from_ref(&linked))
            .await
            .is_err());
        item.external_id = Some("tvdb:0322673".into());
        linked.value = "0".into();
        mgr.check_episode_tvdb_ids(&item, &[linked]).await?;
        Ok(())
    }

    #[tokio::test]
    async fn tvmaze_remake_disambiguates_by_year_and_skips_ambiguous_yearless() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mut mgr = MediaManager::new(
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

        let app = Router::new()
            .route(
                "/search/shows",
                get(|| async {
                    axum::Json(json!([
                        {
                            "score": 1.0,
                            "show": {
                                "id": 101,
                                "name": "The Office",
                                "premiered": "2001-07-09",
                                "externals": { "thetvdb": 78107, "imdb": "tt0290978" }
                            }
                        },
                        {
                            "score": 0.9,
                            "show": {
                                "id": 202,
                                "name": "The Office",
                                "premiered": "2005-03-24",
                                "externals": { "thetvdb": 73244, "imdb": "tt0386676" }
                            }
                        }
                    ]))
                }),
            )
            .route(
                "/shows/202",
                get(|| async {
                    axum::Json(json!({
                        "id": 202,
                        "name": "The Office",
                        "premiered": "2005-03-24",
                        "summary": "<p>US remake</p>",
                        "network": { "name": "NBC" }
                    }))
                }),
            )
            .route(
                "/shows/202/episodes",
                get(|| async {
                    axum::Json(json!([
                        {
                            "id": 9001,
                            "season": 1,
                            "number": 1,
                            "name": "Pilot (US)",
                            "airstamp": "2005-03-24T00:00:00Z",
                            "type": "regular"
                        }
                    ]))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        mgr.tvmaze_test_base = Some(format!("http://{addr}"));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now = Utc::now();
        let item_2005 = CatalogItem {
            id: "tv-remake-2005".into(),
            kind: MediaKind::Tv,
            title: "The Office".into(),
            year: Some(2005),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("The Office (2005)"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item_2005).await.unwrap();
        let count = mgr.refresh_single_tv_show_tvmaze(&item_2005).await.unwrap();
        assert_eq!(count, 2);

        let updated_2005 = db
            .get_catalog_item("tv-remake-2005")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            updated_2005
                .metadata_json
                .get("tvmaze_id")
                .and_then(Value::as_u64),
            Some(202)
        );
        let nodes_2005 = db.list_catalog_nodes("tv-remake-2005").await.unwrap();
        let ep = nodes_2005
            .iter()
            .find(|n| n.node_kind == CatalogNodeKind::Episode)
            .unwrap();
        assert_eq!(ep.title, "Pilot (US)");
        assert_eq!(
            ep.domain_meta
                .get("tvmaze_episode_id")
                .and_then(Value::as_u64),
            Some(9001)
        );

        let item_yearless = CatalogItem {
            id: "tv-remake-yearless".into(),
            kind: MediaKind::Tv,
            title: "The Office".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("The Office"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item_yearless).await.unwrap();
        assert!(mgr
            .refresh_single_tv_show_tvmaze(&item_yearless)
            .await
            .is_err());
        assert!(db
            .list_catalog_nodes("tv-remake-yearless")
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .list_external_ids("tv-remake-yearless")
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .get_catalog_item("tv-remake-yearless")
            .await
            .unwrap()
            .unwrap()
            .metadata_json
            .get("tvmaze_id")
            .is_none());

        // Primary external_id (TMDB/TVDB/IMDb) must not fall back to title search even when alias table is empty.
        let item_primary_ext = CatalogItem {
            id: "tv-remake-primary-ext".into(),
            kind: MediaKind::Tv,
            title: "The Office".into(),
            year: Some(2005),
            external_id: Some("tmdb:999999".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("The Office (TMDB)"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item_primary_ext).await.unwrap();
        assert!(mgr
            .refresh_single_tv_show_tvmaze(&item_primary_ext)
            .await
            .is_err());
        assert!(db
            .list_catalog_nodes("tv-remake-primary-ext")
            .await
            .unwrap()
            .is_empty());
        assert!(db
            .list_external_ids("tv-remake-primary-ext")
            .await
            .unwrap()
            .is_empty());

        // Canonical title matching uses exact canonical_title_key equality, not fuzzy matching.
        let search_payload = json!([
            { "show": { "id": 303, "name": "The Office!", "premiered": "2005-03-24" } }
        ]);
        assert!(MediaManager::select_tvmaze_search_show(&item_2005, &search_payload).is_some());
        let fuzzy_payload = json!([
            { "show": { "id": 304, "name": "The Office US", "premiered": "2005-03-24" } }
        ]);
        assert!(MediaManager::select_tvmaze_search_show(&item_2005, &fuzzy_payload).is_none());

        server.abort();

        // Malformed or contradictory cross-ref lookup responses are rejected before any mutation.
        let bad_lookup_app = Router::new().route(
            "/lookup/shows",
            get(|axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                if q.get("thetvdb").map(String::as_str) == Some("73245") {
                    axum::Json(json!({
                        "id": 0,
                        "name": "Bad ID Show",
                        "externals": { "imdb": "tt0386676" }
                    }))
                } else {
                    axum::Json(json!({
                        "id": 202,
                        "name": "Wrong TVDB Show",
                        "externals": { "thetvdb": 99999, "imdb": "tt0386676" }
                    }))
                }
            }),
        );
        let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad_addr = bad_listener.local_addr().unwrap();
        mgr.tvmaze_test_base = Some(format!("http://{bad_addr}"));
        let bad_server = tokio::spawn(async move {
            let _ = axum::serve(bad_listener, bad_lookup_app).await;
        });

        for (id, ext_id) in [
            ("tv-crossref-zero-id", "tvdb:73245"),
            ("tv-crossref-mismatch", "tvdb:73244"),
        ] {
            let bad_item = CatalogItem {
                id: id.into(),
                kind: MediaKind::Tv,
                title: "CrossRef".into(),
                year: Some(2005),
                external_id: Some(ext_id.into()),
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: dir.path().join(id),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_item(&bad_item).await.unwrap();
            assert!(mgr.refresh_single_tv_show_tvmaze(&bad_item).await.is_err());
            assert!(db.list_external_ids(id).await.unwrap().is_empty());
            assert!(db
                .get_catalog_item(id)
                .await
                .unwrap()
                .unwrap()
                .metadata_json
                .get("tvmaze_id")
                .is_none());
        }

        bad_server.abort();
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
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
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

        // Unavailable configured tv_root blocks blocklist writes and retry attempts
        let offline_tv_root = dir.path().join("tv-offline");
        std::fs::rename(&tv_root, &offline_tv_root).unwrap();
        let bl_before_unavailable = db
            .list_blocklist_entries(Some("tv-rp"))
            .await
            .unwrap()
            .len();
        let r_unavail = mgr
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
        assert_eq!(r_unavail["blocklisted_now"], false);
        assert_eq!(r_unavail["retried_nodes"], 0);
        assert_eq!(r_unavail["skipped_cap"], 0);
        assert_eq!(r_unavail["grabbed"], 0);
        assert_eq!(r_unavail["skipped_reason"], "library_root_unavailable");
        assert_eq!(
            db.list_blocklist_entries(Some("tv-rp"))
                .await
                .unwrap()
                .len(),
            bl_before_unavailable
        );
        std::fs::rename(&offline_tv_root, &tv_root).unwrap();
        assert!(!tv_root.join("The Pitt").exists());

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
        let bl_count_before_replay = db
            .list_blocklist_entries(None)
            .await
            .unwrap()
            .into_iter()
            .filter(|b| b.catalog_item_id.as_deref() == Some("tv-rp"))
            .count();
        let r1_replay = mgr
            .handle_tv_transfer_failed(
                "HASH-1",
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
        assert_eq!(r1_replay["blocklisted_now"], false);
        assert_eq!(r1_replay["retried_nodes"], 0);
        assert_eq!(r1_replay["skipped_cap"], 0);
        let bl_count_after_replay = db
            .list_blocklist_entries(None)
            .await
            .unwrap()
            .into_iter()
            .filter(|b| b.catalog_item_id.as_deref() == Some("tv-rp"))
            .count();
        assert_eq!(bl_count_after_replay, bl_count_before_replay);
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

        // Unmonitored episode node consumes no retry budget
        let mut unmon_node = CatalogNode {
            id: "tv-rp:s01e02".into(),
            catalog_item_id: "tv-rp".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "8:00 A.M.".into(),
            monitored: false,
            air_or_release_at: Some(now - Duration::days(1)),
            status: NodeStatus::Unmonitored,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&unmon_node).await.unwrap();
        let r_unmon = mgr
            .handle_tv_transfer_failed(
                "hash-unmon",
                Some("tv-rp"),
                &["tv-rp:s01e02".into()],
                "The.Pitt.S01E02.720p-FAIL",
                "stalled",
                false,
                false,
                true,
            )
            .await
            .unwrap();
        assert_eq!(r_unmon["retried_nodes"], 0);
        assert_eq!(r_unmon["skipped_cap"], 0);

        unmon_node.monitored = true;
        unmon_node.status = NodeStatus::Wanted;
        db.upsert_catalog_node(&unmon_node).await.unwrap();
        let r_mon1 = mgr
            .handle_tv_transfer_failed(
                "hash-mon-1",
                Some("tv-rp"),
                &["tv-rp:s01e02".into()],
                "The.Pitt.S01E02.720p-FAIL-M1",
                "stalled",
                false,
                false,
                true,
            )
            .await
            .unwrap();
        assert_eq!(r_mon1["retried_nodes"], 1);
        let r_mon2 = mgr
            .handle_tv_transfer_failed(
                "hash-mon-2",
                Some("tv-rp"),
                &["tv-rp:s01e02".into()],
                "The.Pitt.S01E02.720p-FAIL-M2",
                "stalled",
                false,
                false,
                true,
            )
            .await
            .unwrap();
        assert_eq!(r_mon2["retried_nodes"], 1);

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

    #[tokio::test]
    async fn tv_request_hunts_only_aired_episodes_and_resumes_backlog() {
        let dir = tempdir().unwrap();
        let (db, mgr) = build_test_tv_manager(dir.path().to_path_buf());
        let now = Utc::now();
        let item = CatalogItem {
            id: "requested-series".into(),
            kind: MediaKind::Tv,
            title: "Test Series".into(),
            year: Some(2020),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("Test Series"),
            status: "wanted".into(),
            metadata_json: json!({"requested_seasons": [2, 4]}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();
        let episodes: Vec<_> = (0..=6)
            .map(|season| {
                let air = match season {
                    5 => Some(now + Duration::days(30)),
                    6 => None,
                    _ => Some(now - Duration::days(30)),
                };
                json!({
                    "id": 100 + season, "season": season, "number": 1, "name": "Episode",
                    "airstamp": air, "type": "regular"
                })
            })
            .collect();
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &episodes)
            .await
            .unwrap();
        let request = ProvisionTvRequest {
            catalog_item_id: Some(item.id.clone()),
            title: "Alternate Title".into(),
            search_now: true,
            ..Default::default()
        };
        let added = mgr
            .provision_tv_request(ProvisionTvRequest {
                seasons: vec![3, 3],
                ..request.clone()
            })
            .await
            .unwrap();
        assert_eq!(added.monitored_seasons, [3]);
        assert!(added.immediate_searched_seasons.is_empty());
        let nodes = db.list_catalog_nodes(&item.id).await.unwrap();
        for node in nodes {
            assert_eq!(node.monitored, matches!(node.index_number, Some(2..=4)));
        }

        let mut cfg = mgr.media_cfg();
        cfg.tv_automation_enabled = true;
        cfg.tv_automation_dry_run = true;
        cfg.tv_canary_item_ids = vec!["other".into()];
        mgr.update_media_config(cfg.clone());
        let excluded = mgr.provision_tv_request(request.clone()).await.unwrap();
        assert!(excluded.immediate_searched_seasons.is_empty());
        cfg.tv_canary_item_ids = vec![item.id.clone()];
        mgr.update_media_config(cfg);
        let full = mgr.provision_tv_request(request).await.unwrap();
        assert_eq!(full.catalog_item_id, item.id);
        assert_eq!(full.monitored_seasons, [1, 2, 3, 4, 5, 6]);
        assert_eq!(full.immediate_searched_seasons, [1, 2, 3]);
        assert_eq!(full.queued_for_hunt_seasons, [4]);
        assert_eq!(full.grabbed_count, 0);
        let backlog = mgr.run_tv_backlog_hunt(3, None).await.unwrap();
        assert_eq!(backlog.skipped_cooldown, 3);
        assert_eq!(backlog.searched_count, 1);
        assert_eq!(
            mgr.run_tv_backlog_hunt(3, None)
                .await
                .unwrap()
                .searched_count,
            0
        );
    }

    #[tokio::test]
    async fn tv_backlog_prioritizes_new_airings_without_losing_older_work() -> Result<()> {
        let dir = tempdir()?;
        let (db, mgr) = build_test_tv_manager(dir.path().to_path_buf());
        let mut cfg = mgr.media_cfg();
        cfg.tv_automation_enabled = true;
        cfg.tv_automation_dry_run = false;
        mgr.update_media_config(cfg);
        let now = Utc::now();
        let item = CatalogItem {
            id: "recent".into(),
            kind: MediaKind::Tv,
            title: "Test Series".into(),
            year: Some(2020),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("Test Series"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        std::fs::create_dir_all(&item.root_path)?;
        db.upsert_catalog_item(&item).await?;
        let mut episodes = Vec::new();
        for number in 1..=6 {
            let air = match number {
                1..=3 => now - ChronoDuration::days(20),
                4 => now + ChronoDuration::hours(1),
                _ => now - ChronoDuration::minutes(30),
            };
            episodes.push(json!({
                "id": 100 + number, "season": 1, "number": number, "name": "Episode",
                "airstamp": air, "type": "regular"
            }));
        }
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &episodes)
            .await?;
        let mut nodes = db.list_catalog_nodes(&item.id).await?;
        for node in &mut nodes {
            if node.node_kind == CatalogNodeKind::Episode {
                node.monitored = node.secondary_index != Some(5);
                node.status = NodeStatus::Wanted;
                db.upsert_catalog_node(node).await?;
            }
        }
        let episode = nodes.iter().find(|n| n.secondary_index == Some(6)).unwrap();
        let key = format!("tv.hunt.false.{}", episode.id);
        let cursor = json!({
            "item_id": "z", "season_number": 1, "episode_number": 0, "target_key": "z:s01"
        });
        db.set_kv("tv.hunt.cursor.v1", &cursor).await?;
        db.set_kv("tv.hunt.deferred.v1", &json!(["recent:s01"]))
            .await?;
        let first = mgr.run_tv_backlog_hunt(1, None).await?;
        assert_eq!(first.searched_count, 1, "{first:?}");
        assert!(db.get_kv(&key).await?.is_some());
        assert_eq!(db.get_kv("tv.hunt.cursor.v1").await?, Some(cursor));
        assert!(db.get_kv("tv.hunt.false.recent:s01").await?.is_none());

        // While the new episode cools down, the older deferred pack gets its turn.
        let second = mgr.run_tv_backlog_hunt(1, None).await?;
        assert_eq!(second.searched_count, 1);
        assert!(db.get_kv("tv.hunt.false.recent:s01").await?.is_some());
        assert_eq!(mgr.run_tv_backlog_hunt(3, None).await?.searched_count, 0);

        // A clean miss is retried sooner than an old season.
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET updated_at = ?1 WHERE key LIKE 'tv.hunt.false.%'",
                params![(now - ChronoDuration::hours(3)).to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        assert_eq!(mgr.run_tv_backlog_hunt(3, None).await?.searched_count, 1);
        Ok(())
    }

    #[tokio::test]
    async fn tv_backlog_paces_btn_and_prioritizes_unsearched_whole_seasons() -> Result<()> {
        use axum::{routing::post, Json};
        use monarr_indexers::ControllableIndexerClock;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let calls = seen.clone();
        let app = Router::new().route(
            "/",
            post(move |Json(req): Json<Value>| {
                calls.lock().unwrap().push(req["params"][1].clone());
                async move {
                    let result = if req["params"][1] == json!({"tvdb": 1002}) {
                        json!({"results":1,"torrents":{"12":{
                            "Series":"Studio's Example Series", "Category":"Episode",
                            "ReleaseName":"Studios.Example.Series.S05E21E22.1080p.WEB-DL-GRP",
                            "Size":1253752981, "Seeders":11
                        }}})
                    } else {
                        json!({"results":0})
                    };
                    Json(json!({"id":req["id"], "result":result, "error":null}))
                }
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let dir = tempdir()?;
        let (db, mut mgr) = build_test_tv_manager(dir.path().to_owned());
        let now = Utc::now();
        let clock = Arc::new(ControllableIndexerClock::new(now));
        mgr.indexers = IndexerHub::from_configs_with_clock(
            &[IndexerConfig {
                id: "btn-rpc".into(),
                kind: IndexerKind::BtnJsonRpc,
                url,
                api_key: Some(SecretString::new("test")),
                categories: vec![5000],
                requests_per_minute: 2,
                burst: 2,
                ..Default::default()
            }],
            db.clone(),
            EventBus::default(),
            clock.clone(),
        )?;
        let mut cfg = mgr.media_cfg();
        cfg.tv_automation_enabled = true;
        cfg.tv_automation_dry_run = false;
        mgr.update_media_config(cfg);
        let item = CatalogItem {
            id: "series".into(),
            kind: MediaKind::Tv,
            title: "Example Series".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("Example Series"),
            status: "wanted".into(),
            metadata_json: json!({"tvdb_id":1001}),
            created_at: now,
            updated_at: now,
        };
        std::fs::create_dir_all(&item.root_path)?;
        db.upsert_catalog_item(&item).await?;
        let mut episodes = Vec::new();
        for season in 1..=3 {
            for number in 1..=4 {
                let air = if season == 3 && number == 4 {
                    now + ChronoDuration::days(1)
                } else {
                    now - ChronoDuration::days(40 - season * 10)
                };
                episodes.push(json!({
                    "id":season*10+number, "season":season, "number":number,
                    "name":"Episode", "airstamp":air, "type":"regular"
                }));
            }
        }
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &episodes)
            .await?;
        // Even with two available tokens, a scheduled backlog scan must
        // yield to recovery across manager clones. No provider call or claim.
        let recovery = mgr.clone();
        let turn = recovery.tv_hunt_turn.lock().await;
        assert_eq!(mgr.tv_backlog_cycle().await.as_secs(), 30);
        assert!(seen.lock().unwrap().is_empty());
        assert!(db.get_kv("tv.hunt.false.series:s02").await?.is_none());
        drop(turn);
        // S03 has a future episode. S02 is the newest wholly missing pack.
        // A clean miss spends the lookup and the title fallback, then stops.
        let wait = mgr.tv_backlog_cycle().await;
        assert_eq!(seen.lock().unwrap()[0]["name"], "Season 2");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(wait.as_secs(), 60);
        assert!(db.get_kv("tv.hunt.false.series:s02").await?.is_some());
        assert!(db.get_kv("tv.hunt.deferred.v1").await?.is_none());
        clock.advance_secs(30);
        assert_eq!(mgr.tv_backlog_cycle().await.as_secs(), 30);
        assert!(db.get_kv("tv.hunt.false.series:s01").await?.is_none());
        assert_eq!(seen.lock().unwrap().len(), 2);
        // Pending recovery waits for both tokens. Local readiness checks
        // spend neither request and can be cancelled without a claim.
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(25),
            recovery.wait_recovery_budget()
        )
        .await
        .is_err());
        clock.advance_secs(30);
        assert!(recovery.wait_recovery_budget().await);
        assert_eq!(seen.lock().unwrap().len(), 2);
        mgr.tv_backlog_cycle().await;
        assert_eq!(seen.lock().unwrap()[2]["name"], "Season 1");
        assert!(db.get_kv("tv.hunt.false.series:s01").await?.is_some());
        // Two episodes aged out of the 48h queue while the provider was down.
        // The other two gaps would normally force a season pack. Persisted
        // telemetry and claims must work even without an in-memory transition.
        let episodes: Vec<_> = (21..=24)
            .map(|n| {
                json!({
                    "id": 100+n, "season":5, "number":n, "name":"Episode",
                    "airstamp": now - ChronoDuration::hours(if n < 23 { 400 } else { 58 }),
                    "type":"regular"
                })
            })
            .collect();
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &episodes)
            .await?;
        db.with_conn(move |conn| {
            // E24 had an earlier clean miss. E23's last attempt was an auth failure.
            Database::record_indexer_event_at(
                conn,
                "btn-rpc",
                2,
                true,
                None,
                Some(0),
                now - ChronoDuration::hours(52),
            )?;
            for (hours, ty, ok) in [(42, 4, false), (15, 4, false), (4, 5, true), (3, 5, true)] {
                Database::record_indexer_event_at(
                    conn,
                    "btn-rpc",
                    ty,
                    ok,
                    None,
                    None,
                    now - ChronoDuration::hours(hours),
                )?;
            }
            conn.execute(
                "INSERT INTO kv_settings(key, value_json, updated_at)
                 VALUES ('tv.hunt.false.series:s05e23','true',?1),
                        ('tv.hunt.false.series:s05e24','true',?2)",
                params![
                    (now - ChronoDuration::hours(15)).to_rfc3339(),
                    (now - ChronoDuration::hours(52)).to_rfc3339()
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        for n in [23, 24] {
            let before = seen.lock().unwrap().len();
            clock.advance_secs(60);
            mgr.tv_backlog_cycle().await;
            assert_eq!(seen.lock().unwrap()[before]["name"], format!("S05E{n}"));
            assert!(db
                .get_kv(&format!("tv.hunt.false.series:s05e{n}"))
                .await?
                .is_some());
        }
        // Neither the ordinary two-hour cooldown nor another green probe
        // earns a second retry after a clean search following recovery.
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET updated_at=?1 WHERE key GLOB 'tv.hunt.false.series:s05e*'",
                params![(now - ChronoDuration::minutes(150)).to_rfc3339()],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Database::record_indexer_event_at(conn, "btn-rpc", 5, true, None, None, now)
        })
        .await?;
        let before = seen.lock().unwrap().len();
        clock.advance_secs(60);
        mgr.tv_backlog_cycle().await;
        assert!(seen.lock().unwrap()[before..]
            .iter()
            .all(|q| q["name"] != "S05E23" && q["name"] != "S05E24"));

        let nodes = db.list_catalog_nodes(&item.id).await?;
        let ep = nodes.iter().find(|n| n.id == "series:s05e23").unwrap();
        let pair = ["series:s05e23".to_owned(), "series:s05e24".to_owned()];
        for (release, accept) in [
            ("S05E23E24", true),
            ("S05", false),
            ("S05E22E23", false),
            ("S05E23E24E25", false),
            ("S04E23E24", false),
        ] {
            assert_eq!(
                MediaManager::eligible_episode_pair(
                    &format!("Example.Series.{release}.720p.WEB-DL"),
                    &pair,
                    ep,
                    &nodes,
                    &HashSet::from(pair.clone())
                ),
                accept,
                "{release}"
            );
        }
        assert!(!MediaManager::eligible_episode_pair(
            "Example.Series.S05E23E24.720p.WEB-DL",
            &pair,
            ep,
            &nodes,
            &HashSet::from([ep.id.clone()]),
        ));
        // Ordinary (non-recovery) paired broadcasts must survive the provider,
        // title check, profile scoring, and the same backlog scope check.
        let paired = CatalogItem {
            id: "paired".into(),
            metadata_json: json!({"tvdb_id":1002,"runtime":12}),
            ..item
        };
        db.upsert_catalog_item(&paired).await?;
        mgr.sync_tv_episodes_from_tvmaze_array(&paired, &episodes)
            .await?;
        let nodes = db.list_catalog_nodes(&paired.id).await?;
        let expected = ["paired:s05e21".to_owned(), "paired:s05e22".to_owned()];
        for id in &expected {
            clock.advance_secs(60);
            let report = mgr
                .backlog_search(
                    &paired.id,
                    InteractiveSearchRequest {
                        node_id: Some(id.clone()),
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(report.total_results, 1, "{:?}", report.errors);
            let row = &report.results[0];
            assert!(row.approved, "{:?}", row.rejections);
            assert_eq!(row.target_node_ids, expected);
            assert!(MediaManager::eligible_episode_pair(
                &row.candidate.title,
                &row.target_node_ids,
                nodes.iter().find(|n| n.id == *id).unwrap(),
                &nodes,
                &HashSet::from(expected.clone())
            ));
        }
        server.abort();
        Ok(())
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

    /// One aired season-one series. Every listed episode is monitored and wanted.
    async fn seed_series(
        db: &Database,
        root: &Path,
        profile: &str,
        episodes: &[(i32, i32)],
    ) -> Result<CatalogItem> {
        let now = Utc::now();
        let item = CatalogItem {
            id: "sonarr:7001".into(),
            kind: MediaKind::Tv,
            title: "Night Ferry".into(),
            year: Some(2024),
            external_id: Some("tvdb:7001".into()),
            monitored: true,
            quality_profile: profile.into(),
            root_path: root.join("Night Ferry"),
            status: "wanted".into(),
            metadata_json: json!({"sonarr_id": 7001, "tvdb_id": 7001}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;
        let node = |season: i32, episode: Option<i32>| CatalogNode {
            id: match episode {
                Some(e) => format!("{}:s{season:02}e{e:02}", item.id),
                None => format!("{}:s{season:02}", item.id),
            },
            catalog_item_id: item.id.clone(),
            parent_node_id: episode.map(|_| format!("{}:s{season:02}", item.id)),
            node_kind: if episode.is_some() {
                CatalogNodeKind::Episode
            } else {
                CatalogNodeKind::Season
            },
            index_number: Some(season),
            secondary_index: episode,
            title: format!("Crossing {}", episode.unwrap_or(0)),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(5)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let seasons: std::collections::BTreeSet<i32> = episodes.iter().map(|(s, _)| *s).collect();
        let mut nodes: Vec<CatalogNode> = seasons.into_iter().map(|s| node(s, None)).collect();
        nodes.extend(episodes.iter().map(|&(s, e)| node(s, Some(e))));
        db.upsert_catalog_nodes_batch(&nodes).await?;
        Ok(item)
    }

    async fn episode_node(db: &Database, suffix: &str) -> Result<CatalogNode> {
        Ok(db
            .list_catalog_nodes("sonarr:7001")
            .await?
            .into_iter()
            .find(|n| n.id == format!("sonarr:7001:{suffix}"))
            .expect("episode node"))
    }

    async fn run_sql(db: &Database, sql: &'static str) -> Result<()> {
        db.with_conn(move |c| {
            c.execute_batch(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    #[tokio::test]
    async fn series_put_applies_only_seasons_that_changed() -> Result<()> {
        let dir = tempdir()?;
        let (db, mgr) = build_test_tv_manager(dir.path().to_owned());
        let item = seed_series(&db, dir.path(), "Default", &[(1, 1), (1, 2), (2, 1)]).await?;
        let mut skipped = episode_node(&db, "s01e02").await?;
        skipped.monitored = false;
        skipped.status = NodeStatus::Unmonitored;
        db.upsert_catalog_node(&skipped).await?;

        // An *arr client reads the series, turns season two off and sends all of it back.
        let id = mgr.sonarr_series_id_for(&item).await;
        mgr.sonarr_compat_series_update(
            id,
            json!({"seasons": [
                {"seasonNumber": 1, "monitored": true},
                {"seasonNumber": 2, "monitored": false},
            ]}),
        )
        .await?;
        assert!(episode_node(&db, "s01e01").await?.monitored);
        let kept = episode_node(&db, "s01e02").await?;
        assert_eq!(
            (kept.monitored, kept.status),
            (false, NodeStatus::Unmonitored)
        );
        for changed in ["s02", "s02e01"] {
            assert!(!episode_node(&db, changed).await?.monitored, "{changed}");
        }

        // Turning the whole season off and on again is still an edit of its episodes.
        for monitored in [false, true] {
            mgr.sonarr_compat_series_update(
                id,
                json!({"seasons": [{"seasonNumber": 1, "monitored": monitored}]}),
            )
            .await?;
            assert_eq!(episode_node(&db, "s01e02").await?.monitored, monitored);
        }
        Ok(())
    }

    #[tokio::test]
    async fn profile_changes_judge_stored_episodes_again() -> Result<()> {
        use monarr_scoring::trash_sync::{save_editor_quality_profile, CanonicalQualityProfileRow};
        let dir = tempdir()?;
        let (db, mgr) = build_test_tv_manager(dir.path().join("tv"));
        let row = |id: &str, cutoff: ArrQuality| {
            let mut profile = ArrQualityProfile::preset("hd-bluray-web", MediaKind::Tv);
            profile.id = id.into();
            profile.name = id.into();
            profile.cutoff_id = cutoff.sonarr_id();
            CanonicalQualityProfileRow {
                id: id.into(),
                name: id.into(),
                kind: MediaKind::Tv,
                source_app: None,
                profile,
                trash_id: None,
                score_set: None,
                managed_by: "user".into(),
                updated_at: Utc::now(),
            }
        };
        for (id, cutoff) in [
            ("low", ArrQuality::Webdl720p),
            ("high", ArrQuality::Bluray1080p),
        ] {
            save_editor_quality_profile(&db, row(id, cutoff), true).await?;
        }
        let item = seed_series(&db, &dir.path().join("tv"), "low", &[(1, 1), (1, 2)]).await?;
        let source = dir.path().join("Night.Ferry.S01E01.720p.WEB-DL-GRP.mkv");
        std::fs::write(&source, b"episode one")?;
        mgr.import_file_for_item(
            &item.id,
            &source,
            "Night.Ferry.S01E01.720p.WEB-DL-GRP",
            None,
        )
        .await?;
        assert!(episode_node(&db, "s01e01").await?.cutoff_met);

        for (profile, met) in [("high", false), ("low", true)] {
            let patch = TvSeriesEditPatch {
                quality_profile: Some(profile.into()),
                ..Default::default()
            };
            mgr.update_tv_series(&item.id, patch).await?;
            let node = episode_node(&db, "s01e01").await?;
            assert_eq!(node.cutoff_met, met);
            let list = mgr.sonarr_compat_wanted_paged(true, 1, 10).await?;
            let records = list["records"].as_array().unwrap();
            assert_eq!(records.len(), usize::from(!met));
            // Rows stored before the local date was kept fall back to the UTC one.
            for record in records {
                let utc = node.air_or_release_at.unwrap().date_naive();
                assert_eq!(record["airDate"], utc.to_string());
            }
        }
        for (cutoff, met) in [
            (ArrQuality::Bluray1080p, false),
            (ArrQuality::Webdl720p, true),
        ] {
            save_editor_quality_profile(&db, row("low", cutoff), false).await?;
            assert_eq!(episode_node(&db, "s01e01").await?.cutoff_met, met);
        }
        // Another profile's edit does not concern this series, and a missing episode has
        // no quality to judge.
        save_editor_quality_profile(&db, row("high", ArrQuality::Webdl1080p), false).await?;
        assert!(episode_node(&db, "s01e01").await?.cutoff_met);
        assert!(!episode_node(&db, "s01e02").await?.cutoff_met);

        run_sql(&db, "UPDATE media_file_details SET quality_json = '{}'").await?;
        save_editor_quality_profile(&db, row("low", ArrQuality::Bluray1080p), false).await?;
        assert!(
            episode_node(&db, "s01e01").await?.cutoff_met,
            "an unreadable quality is no evidence"
        );
        Ok(())
    }

    #[tokio::test]
    async fn import_keeps_edits_made_while_the_file_was_copied() -> Result<()> {
        let dir = tempdir()?;
        let (db, mgr) = build_test_tv_manager(dir.path().join("tv"));
        let item = seed_series(
            &db,
            &dir.path().join("tv"),
            "hd-bluray-web",
            &[(1, 1), (1, 2)],
        )
        .await?;
        // The details row is written after the import read the series and before it
        // finishes, so this trigger stands in for a user acting during the copy.
        run_sql(
            &db,
            "CREATE TRIGGER user_edit AFTER INSERT ON media_file_details BEGIN
                 UPDATE catalog_items SET monitored = 0, quality_profile = 'uhd-remux',
                     metadata_json = json_set(metadata_json, '$.note', 'mine')
                 WHERE id = 'sonarr:7001';
                 UPDATE catalog_nodes SET monitored = 0
                 WHERE id IN ('sonarr:7001:s01e01', 'sonarr:7001:s01e02');
             END;",
        )
        .await?;
        let source = dir.path().join("Night.Ferry.S01E01.1080p.BluRay-GRP.mkv");
        std::fs::write(&source, b"episode one")?;
        mgr.import_file_for_item(
            &item.id,
            &source,
            "Night.Ferry.S01E01.1080p.BluRay-GRP",
            None,
        )
        .await?;

        let stored = db.get_catalog_item(&item.id).await?.unwrap();
        assert!(!stored.monitored);
        assert_eq!(stored.quality_profile, "uhd-remux");
        assert_eq!(stored.metadata_json["note"], "mine");
        let imported = episode_node(&db, "s01e01").await?;
        assert_eq!(imported.status, NodeStatus::Available);
        assert!(!imported.monitored);
        assert!(
            !imported.cutoff_met,
            "judged by the profile chosen meanwhile"
        );
        assert!(!episode_node(&db, "s01e02").await?.monitored);
        Ok(())
    }

    #[tokio::test]
    async fn upgrade_hides_the_old_copy_unless_its_rules_changed_meanwhile() -> Result<()> {
        for (edit, active) in [
            (
                "metadata_json = json_set(metadata_json, '$.overview', 'new')",
                1,
            ),
            (
                "metadata_json = json_set(metadata_json, '$.keep_original', json('true'))",
                2,
            ),
            ("quality_profile = 'uhd-remux'", 2),
        ] {
            let dir = tempdir()?;
            let (db, mgr) = build_test_tv_manager(dir.path().join("tv"));
            let item = seed_series(&db, &dir.path().join("tv"), "hd-bluray-web", &[(1, 1)]).await?;
            for (step, name) in [
                "Night.Ferry.S01E01.720p.WEB-DL-GRP",
                "Night.Ferry.S01E01.1080p.BluRay-GRP",
            ]
            .into_iter()
            .enumerate()
            {
                if step == 1 {
                    let sql = format!(
                        "CREATE TRIGGER meanwhile AFTER INSERT ON media_file_details BEGIN
                             UPDATE catalog_items SET {edit} WHERE id = 'sonarr:7001';
                         END;"
                    );
                    db.with_conn(move |c| {
                        c.execute_batch(&sql)
                            .map_err(|e| MonarrError::Database(e.to_string()))
                    })
                    .await?;
                }
                let source = dir.path().join(format!("{name}.mkv"));
                std::fs::write(&source, name)?;
                mgr.import_file_for_item(&item.id, &source, name, None)
                    .await?;
            }
            assert_eq!(
                db.list_media_files(Some(item.id.clone())).await?.len(),
                active,
                "{edit}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn tvmaze_sync_keeps_the_local_air_date() -> Result<()> {
        let dir = tempdir()?;
        let (db, mgr) = build_test_tv_manager(dir.path().to_owned());
        // s01e01 was stored before the local date was kept.
        let item = seed_series(&db, dir.path(), "Default", &[(1, 1)]).await?;
        let episodes = [1, 2].map(|number| {
            json!({
                "id": 9100 + number, "season": 1, "number": number, "type": "regular",
                "name": format!("Crossing {number}"), "runtime": 60,
                "airdate": "2025-03-13", "airstamp": "2025-03-14T03:00:00+00:00",
            })
        });
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &episodes)
            .await?;
        for suffix in ["s01e01", "s01e02"] {
            let node = episode_node(&db, suffix).await?;
            assert_eq!(node.domain_meta["air_date"], "2025-03-13", "{suffix}");
            assert_eq!(
                node.air_or_release_at,
                Some("2025-03-14T03:00:00Z".parse().unwrap())
            );
        }
        assert_eq!(
            mgr.sync_tv_episodes_from_tvmaze_array(&item, &episodes)
                .await?,
            0,
            "a repeated sync changes nothing"
        );

        let wanted = mgr.sonarr_compat_wanted_paged(false, 1, 10).await?;
        let records = wanted["records"].as_array().unwrap();
        assert_eq!(records.len(), 2);
        for record in records {
            assert_eq!(record["airDate"], "2025-03-13");
            assert_eq!(record["airDateUtc"], "2025-03-14T03:00:00+00:00");
        }
        Ok(())
    }

    #[tokio::test]
    async fn library_bulk_edits_check_selection_and_preserve_concurrent_tags() -> Result<()> {
        let dir = tempdir()?;
        let (db, mgr) = build_test_tv_manager(dir.path().to_owned());
        for (id, kind) in [
            ("alpha", MediaKind::Tv),
            ("beta", MediaKind::Tv),
            ("film", MediaKind::Movie),
        ] {
            let now = Utc::now();
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind,
                title: id.into(),
                year: None,
                external_id: None,
                monitored: false,
                quality_profile: "Default".into(),
                root_path: dir.path().join(id),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        for bad in [
            json!({"ids":["alpha"],"monitored":true}),
            json!({"item_ids":[],"monitored":true}),
            json!({"item_ids":["alpha","alpha"],"monitored":true}),
            json!({"item_ids":["alpha"],"unknown":true}),
            json!({"item_ids":(0..201).map(|v|v.to_string()).collect::<Vec<_>>(),"monitored":true}),
        ] {
            assert!(mgr
                .bulk_edit_tv_series(serde_json::from_value(bad).unwrap())
                .await
                .is_err());
        }
        let result = mgr
            .bulk_edit_tv_series(TvBulkEditRequest {
                item_ids: vec!["alpha".into(), "beta".into(), "film".into(), "gone".into()],
                monitored: Some(true),
                ..Default::default()
            })
            .await?;
        assert_eq!(
            (result.requested, result.updated_count, result.failed_count),
            (4, 2, 2)
        );
        assert!(db.get_catalog_item("alpha").await?.unwrap().monitored);
        assert!(db.get_catalog_item("beta").await?.unwrap().monitored);
        assert!(!db.get_catalog_item("film").await?.unwrap().monitored);
        // Bulk unmonitor + series metadata fields.
        let unmon = mgr
            .bulk_edit_tv_series(TvBulkEditRequest {
                item_ids: vec!["alpha".into(), "beta".into()],
                monitored: Some(false),
                quality_profile: Some("HD-1080p".into()),
                series_type: Some("anime".into()),
                season_folder: Some(false),
                monitor_new_items: Some("none".into()),
                monitor_specials: Some(true),
                use_scene_numbering: Some(true),
                ..Default::default()
            })
            .await?;
        assert_eq!((unmon.updated_count, unmon.failed_count), (2, 0));
        let alpha = db.get_catalog_item("alpha").await?.unwrap();
        assert!(!alpha.monitored);
        assert_eq!(alpha.quality_profile, "HD-1080p");
        assert_eq!(alpha.metadata_json["series_type"], "anime");
        assert_eq!(alpha.metadata_json["season_folder"], false);
        assert_eq!(alpha.metadata_json["monitor_new_items"], "none");
        assert_eq!(alpha.metadata_json["monitor_specials"], true);
        assert_eq!(alpha.metadata_json["use_scene_numbering"], true);
        // Bulk bucket assignment & clearing, plus Season Pass monitor_type.
        db.create_library_bucket(&monarr_db::NewLibraryBucketInput {
            id: "kids".into(),
            name: "Kids".into(),
            color: "sky".into(),
            icon: "tv".into(),
            default_root_path: None,
            default_quality_profile: None,
            sort_order: 0,
        })
        .await?;
        let now = Utc::now();
        db.upsert_catalog_node(&CatalogNode {
            id: "alpha-s1e1".into(),
            catalog_item_id: "alpha".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Pilot".into(),
            air_or_release_at: Some(now - ChronoDuration::days(10)),
            monitored: true,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let sp = mgr
            .bulk_edit_tv_series(TvBulkEditRequest {
                item_ids: vec!["alpha".into()],
                monitor_type: Some("none".into()),
                bucket_id: Some("kids".into()),
                ..Default::default()
            })
            .await?;
        assert_eq!((sp.updated_count, sp.failed_count), (1, 0));
        assert_eq!(
            db.get_catalog_item_bucket("alpha").await?.as_deref(),
            Some("kids")
        );
        assert!(!db.list_catalog_nodes("alpha").await?[0].monitored);
        let clear_b = mgr
            .bulk_edit_tv_series(TvBulkEditRequest {
                item_ids: vec!["alpha".into()],
                bucket_id: Some(String::new()),
                ..Default::default()
            })
            .await?;
        assert_eq!((clear_b.updated_count, clear_b.failed_count), (1, 0));
        assert_eq!(db.get_catalog_item_bucket("alpha").await?, None);
        // Fail-closed rejection for unknown monitor_type, series_type, monitor_new_items, or missing bucket.
        for invalid in [
            TvBulkEditRequest {
                item_ids: vec!["alpha".into()],
                monitor_type: Some("bogus".into()),
                ..Default::default()
            },
            TvBulkEditRequest {
                item_ids: vec!["alpha".into()],
                series_type: Some("soap".into()),
                ..Default::default()
            },
            TvBulkEditRequest {
                item_ids: vec!["alpha".into()],
                monitor_new_items: Some("maybe".into()),
                ..Default::default()
            },
            TvBulkEditRequest {
                item_ids: vec!["alpha".into()],
                bucket_id: Some("does-not-exist".into()),
                ..Default::default()
            },
        ] {
            assert!(mgr.bulk_edit_tv_series(invalid).await.is_err());
        }
        // Bucket/monitor_type reject non-TV items per row.
        let non_tv = mgr
            .bulk_edit_tv_series(TvBulkEditRequest {
                item_ids: vec!["film".into()],
                bucket_id: Some("kids".into()),
                ..Default::default()
            })
            .await?;
        assert_eq!((non_tv.updated_count, non_tv.failed_count), (0, 1));
        db.set_item_tags("alpha", &["First".into()]).await?;
        let add = TvBulkEditRequest {
            item_ids: vec!["alpha".into()],
            add_tags: vec!["Second".into(), "second".into()],
            expected_tags: BTreeMap::from([("alpha".into(), vec!["First".into()])]),
            ..Default::default()
        };
        let report = mgr.bulk_edit_tv_series(add.clone()).await?;
        assert_eq!(report.tag_sets["alpha"], ["First", "Second"]);
        assert_eq!(mgr.bulk_edit_tv_series(add).await?.failed_count, 1);
        let report = mgr
            .bulk_edit_tv_series(TvBulkEditRequest {
                item_ids: vec!["alpha".into()],
                remove_tags: vec!["first".into()],
                ..Default::default()
            })
            .await?;
        assert_eq!(report.tag_sets["alpha"], ["Second"]);
        assert_eq!(
            db.list_item_tags_by_kind(Some(MediaKind::Tv)).await?["alpha"],
            ["Second"]
        );
        #[cfg(feature = "movies")]
        {
            let delta = VideoBulkEditRequest {
                item_ids: vec!["film".into(), "alpha".into()],
                add_tags: vec!["Movie night".into(), "Second".into()],
                expected_tags: BTreeMap::from([("film".into(), vec![])]),
                ..Default::default()
            };
            let report = mgr.bulk_edit_movie_tags(delta.clone()).await?;
            assert_eq!(report.tag_sets["film"], ["Movie night", "Second"]);
            assert!(report.errors.contains_key("alpha"));
            assert_eq!(db.list_item_tags("alpha").await?, ["Second"]);
            assert_eq!(
                mgr.bulk_edit_movie_tags(delta.clone()).await?.failed_count,
                2
            );
            assert!(mgr
                .bulk_edit_movie_tags(VideoBulkEditRequest {
                    monitored: Some(true),
                    ..delta
                })
                .await
                .is_err());
            let removed = mgr
                .bulk_edit_movie_tags(VideoBulkEditRequest {
                    item_ids: vec!["film".into()],
                    remove_tags: vec!["second".into()],
                    expected_tags: report.tag_sets,
                    ..Default::default()
                })
                .await?;
            assert_eq!(removed.tag_sets["film"], ["Movie night"]);
            assert_eq!(
                db.list_item_tags_by_kind(Some(MediaKind::Movie)).await?["film"],
                ["Movie night"]
            );
            let film = db.get_catalog_item("film").await?.unwrap();
            assert_eq!(film.metadata_json["tags"], json!(["Movie night"]));
            assert!(!film.monitored);
        }
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_owner_rejects_untracking_removal_and_superseding() -> Result<()> {
        // Seed before enrollment, then reopen under a process-local scope. Never
        // change the environment of other tests running in this test binary.
        const FIXTURE: &str = "MONARR_TEST_MOVIE_REMOVAL_ROOT";
        let Some(base) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
            let tmp = tempdir()?;
            let base = tmp.path().canonicalize()?;
            let db = Database::open(&base.join("test.db"))?;
            std::fs::create_dir(base.join("queue"))?;
            for id in ["other", "reserved"] {
                let root = base.join("library").join(id);
                std::fs::create_dir_all(&root)?;
                let path = root.join("movie.mkv");
                std::fs::write(&path, id)?;
                let now = Utc::now();
                db.upsert_catalog_item(&CatalogItem {
                    id: id.into(),
                    kind: MediaKind::Movie,
                    title: id.into(),
                    year: None,
                    external_id: None,
                    monitored: true,
                    quality_profile: "HD".into(),
                    root_path: root,
                    status: "available".into(),
                    metadata_json: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
                db.insert_media_file(&MediaFileEntry::discovered(
                    id,
                    path.clone(),
                    &path.metadata()?,
                ))
                .await?;
            }
            drop(db);
            let scope = json!({
                "selection":"cutoff", "item_id":"reserved", "root":base.join("library/reserved"),
                "category":"controlled", "instance_id":"client", "save_path":base.join("queue"),
                "generation":"a".repeat(32)
            });
            let test = std::thread::current().name().unwrap().to_string();
            let child = tokio::process::Command::new(std::env::current_exe()?)
                .args(["--exact", &test, "--nocapture"])
                .env(FIXTURE, &base)
                .env("MONARR_MOVIE_OWNER", scope.to_string())
                .output()
                .await?;
            assert!(child.status.success(), "{child:?}");
            assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
            return Ok(());
        };
        let db = Database::open(&base.join("test.db"))?;
        db.enroll_movie_owner().await?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: base.join("library"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        mgr.set_mutation_policy(Default::default());
        let file = db
            .list_media_files(Some("reserved".into()))
            .await?
            .remove(0);
        let compat = db
            .get_or_assign_compat_id("radarr", "file", &file.id, None)
            .await?;
        let ids = ["other".to_string(), "reserved".to_string()];
        assert!(mgr
            .bulk_delete_catalog_items(&ids, Default::default(), None)
            .await
            .is_err());
        assert!(mgr
            .delete_catalog_item_with_files("reserved", Default::default())
            .await
            .is_err());
        assert!(mgr
            .delete_media_file_and_reset_status(
                "reserved",
                &file.id,
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: true,
                }
            )
            .await
            .is_err());
        assert!(mgr.movie_file_delete_strict(&file.id, true).await.is_err());
        assert!(mgr.radarr_compat_movie_file_delete(compat).await.is_err());
        assert_eq!(db.mark_media_file_superseded(&file.id).await?, 0);
        assert_eq!(
            db.update_media_file_path(&file.id, &base.join("moved.mkv"))
                .await?,
            0
        );
        assert_eq!(db.delete_media_file(&file.id).await?, 0);
        assert_eq!(std::fs::read(&file.path)?, b"reserved");
        assert_eq!(db.list_media_files(Some("reserved".into())).await?.len(), 1);
        // A bulk request must leave the preceding unreserved movie untouched.
        mgr.delete_catalog_item_with_files("other", Default::default())
            .await?;
        db.enroll_movie_owner().await?;
        Ok(())
    }

    #[tokio::test]
    async fn w03_catalog_review_checks_all_targets_before_first_delete() -> Result<()> {
        let dir = tempdir().unwrap();
        let (db, mgr) = build_test_tv_manager(dir.path().to_owned());
        mgr.set_mutation_policy(Default::default());
        let ids = vec![String::from("one"), String::from("two")];
        let now = Utc::now();
        for id in &ids {
            let root = dir.path().join(id);
            std::fs::create_dir(&root)?;
            let path = root.join("episode.mkv");
            std::fs::write(&path, id)?;
            let file = StorageEngine::inspect_file(&path)?;
            db.upsert_catalog_item(&CatalogItem {
                id: id.clone(),
                kind: MediaKind::Tv,
                title: id.clone(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "HD".into(),
                root_path: root,
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            db.insert_media_file(&MediaFileEntry {
                id: format!("file-{id}"),
                catalog_item_id: id.clone(),
                path,
                size_bytes: file.size_bytes,
                dev: file.dev,
                ino: file.ino,
                quality_label: "HD".into(),
                score: 1,
                source_info_hash: None,
                imported_at: now,
            })
            .await?;
        }
        let preview = mgr.bulk_catalog_delete_preview(&ids).await?;
        assert_eq!(preview.disposition, SafetyDisposition::KnownSafe);
        let opts = CatalogDeleteOptions {
            delete_files: true,
            force_delete_protected: true,
            ..Default::default()
        };
        let first = dir.path().join("one/episode.mkv");
        let second = dir.path().join("two/episode.mkv");
        let seed = dir.path().join("seed");
        let mut reversed = ids.clone();
        reversed.reverse();
        assert!(mgr
            .bulk_delete_catalog_items(&reversed, opts.clone(), Some(&preview.review_digest))
            .await
            .is_err());
        std::fs::hard_link(&second, &seed)?;
        let protected = mgr.bulk_catalog_delete_preview(&ids).await?;
        assert_eq!(protected.disposition, SafetyDisposition::Protected);
        assert!(protected.db_only_allowed);
        // A stale single-item review must hold even an otherwise permitted untrack.
        assert!(mgr
            .delete_catalog_item_reviewed(
                "two",
                Default::default(),
                Some(&preview.items[1].review_digest)
            )
            .await
            .is_err());
        assert!(mgr
            .delete_catalog_item_reviewed(
                "two",
                opts.clone(),
                Some(&protected.items[1].review_digest)
            )
            .await
            .is_err());
        assert!(db.get_catalog_item("two").await?.is_some());
        for digest in [&preview.review_digest, &protected.review_digest] {
            assert!(mgr
                .bulk_delete_catalog_items(&ids, opts.clone(), Some(digest))
                .await
                .is_err());
        }
        std::fs::remove_file(&second)?;
        let unknown = mgr.bulk_catalog_delete_preview(&ids).await?;
        assert_eq!(unknown.disposition, SafetyDisposition::Unknown);
        assert!(!unknown.db_only_allowed);
        assert!(mgr
            .bulk_delete_catalog_items(&ids, Default::default(), Some(&unknown.review_digest))
            .await
            .is_err());
        assert_eq!(std::fs::read(&first)?, b"one");
        assert_eq!(std::fs::read(&seed)?, b"two");
        assert!(db.get_catalog_item("one").await?.is_some());
        std::fs::rename(seed, &second)?;
        let current = mgr.bulk_catalog_delete_preview(&ids).await?;
        let report = mgr
            .bulk_delete_catalog_items(&ids, opts, Some(&current.review_digest))
            .await?;
        assert_eq!((report.deleted_count, report.failed_count), (2, 0));
        assert!(!first.exists() && !second.exists());
        Ok(())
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
        let mut files = Vec::with_capacity(total_valid);
        for i in 0..total_valid {
            let path = tv_root.join(format!("ep-{i:04}.mkv"));
            std::fs::write(&path, b"media").unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            files.push(MediaFileEntry {
                id: format!("mi-{i:04}"),
                ..MediaFileEntry::discovered("tv-mi-chunk", path, &meta)
            });
        }
        db.insert_media_files_batch(&files).await.unwrap();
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
                    let summary = MediaInfoSummary {
                        video_codec: Some(if i % 2 == 0 { "x265" } else { "x264" }.into()),
                        video_width: Some(1920 + (i % 100) as u32),
                        video_height: Some(1080),
                        probe_source: "ffprobe".into(),
                        ..Default::default()
                    };
                    let json_s = serde_json::to_string(&summary).unwrap();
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

    fn materialize_probe_fixture(mf: &MediaFileEntry) -> MediaFileEntry {
        std::fs::create_dir_all(mf.path.parent().unwrap()).unwrap();
        let handle = std::fs::File::create(&mf.path).unwrap();
        handle.set_len(mf.size_bytes).unwrap();
        let actual = MediaFileEntry::discovered(
            &mf.catalog_item_id,
            mf.path.clone(),
            &handle.metadata().unwrap(),
        );
        MediaFileEntry {
            dev: actual.dev,
            ino: actual.ino,
            ..mf.clone()
        }
    }

    #[test]
    fn verified_episode_preference_wins_only_while_active_and_linked() {
        let preferred = MediaFileEntry {
            id: "preferred".into(),
            catalog_item_id: "tv".into(),
            path: "/tv/S01E01-720p.mkv".into(),
            size_bytes: 100,
            dev: 1,
            ino: 7,
            quality_label: "WEBDL-720p".into(),
            score: 80,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        let newer = MediaFileEntry {
            id: "newer".into(),
            path: "/tv/S01E01-1080p.mkv".into(),
            ino: 8,
            quality_label: "WEBDL-1080p".into(),
            score: 120,
            imported_at: preferred.imported_at + Duration::hours(1),
            ..preferred.clone()
        };
        let mut files =
            HashMap::from([(preferred.id.clone(), preferred), (newer.id.clone(), newer)]);
        let preferences = HashMap::from([("episode".to_string(), "preferred".to_string())]);
        let nodes = ["episode".to_string()];
        let a = ("preferred", nodes.as_slice());
        let b = ("newer", nodes.as_slice());
        for links in [[a, b], [b, a]] {
            assert_eq!(
                index_node_to_file_ids(links, &files, &HashMap::new())["episode"],
                "newer"
            );
            assert_eq!(
                index_node_to_file_ids(links, &files, &preferences)["episode"],
                "preferred"
            );
        }
        assert_eq!(
            index_node_to_file_ids([b], &files, &preferences)["episode"],
            "newer"
        );
        files.remove("preferred");
        assert_eq!(
            index_node_to_file_ids([a, b], &files, &preferences)["episode"],
            "newer"
        );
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
            db.insert_media_file(&materialize_probe_fixture(mf))
                .await
                .unwrap();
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
                db.insert_media_file(&materialize_probe_fixture(&mf))
                    .await
                    .unwrap();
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
        assert!(dom_files_all
            .iter()
            .all(|f| f["monarrVerified"].is_boolean()));
        #[cfg(unix)]
        assert!(dom_files_all.iter().any(|f| f["monarrVerified"] == true));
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

    #[tokio::test]
    async fn subtitle_sidecar_cleanup_preserves_extended_sibling_and_deletes_only_safe_companion() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
        let show_dir = tv_root.join("Show");
        std::fs::create_dir_all(&show_dir).unwrap();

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
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: false,
            ..Default::default()
        });

        let a_mkv = show_dir.join("A.mkv");
        let a_srt = show_dir.join("A.en.srt");
        let a_ext_mkv = show_dir.join("A.Extended.mkv");
        let a_ext_srt = show_dir.join("A.Extended.en.srt");
        std::fs::write(&a_mkv, b"video-a").unwrap();
        std::fs::write(&a_srt, b"sub-a").unwrap();
        std::fs::write(&a_ext_mkv, b"video-a-ext").unwrap();
        std::fs::write(&a_ext_srt, b"sub-a-ext").unwrap();

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-sc-1".into(),
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let id_a = StorageEngine::inspect_file(&a_mkv).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-a".into(),
            catalog_item_id: "tv-sc-1".into(),
            path: a_mkv.clone(),
            size_bytes: id_a.size_bytes,
            dev: id_a.dev,
            ino: id_a.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let rep = mgr
            .delete_media_file_and_reset_status(
                "tv-sc-1",
                "mf-a",
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: false,
                },
            )
            .await
            .unwrap();
        assert!(rep.deleted_from_disk);
        assert_eq!(rep.sidecars_deleted, 1);
        assert!(!a_mkv.exists());
        assert!(!a_srt.exists());
        assert_eq!(std::fs::read(&a_ext_mkv).unwrap(), b"video-a-ext");
        assert_eq!(std::fs::read(&a_ext_srt).unwrap(), b"sub-a-ext");
    }

    #[tokio::test]
    async fn subtitle_sidecar_cleanup_preserves_hardlinked_companion_even_when_force_enabled() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
        let show_dir = tv_root.join("Show");
        let seed_dir = dir.path().join("seed");
        std::fs::create_dir_all(&show_dir).unwrap();
        std::fs::create_dir_all(&seed_dir).unwrap();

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
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: false,
            ..Default::default()
        });

        let a_mkv = show_dir.join("A.mkv");
        let a_srt = show_dir.join("A.en.srt");
        let seed_mkv = seed_dir.join("A.mkv");
        let seed_srt = seed_dir.join("A.en.srt");
        std::fs::write(&a_mkv, b"video-a").unwrap();
        std::fs::write(&a_srt, b"sub-a").unwrap();
        std::fs::hard_link(&a_mkv, &seed_mkv).unwrap();
        std::fs::hard_link(&a_srt, &seed_srt).unwrap();

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-sc-hl".into(),
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let id_a = StorageEngine::inspect_file(&a_mkv).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-a-hl".into(),
            catalog_item_id: "tv-sc-hl".into(),
            path: a_mkv.clone(),
            size_bytes: id_a.size_bytes,
            dev: id_a.dev,
            ino: id_a.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let rep = mgr
            .delete_media_file_and_reset_status(
                "tv-sc-hl",
                "mf-a-hl",
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: true,
                },
            )
            .await
            .unwrap();
        assert!(!rep.deleted_from_disk);
        assert!(rep.skipped_protected);
        assert_eq!(rep.sidecars_deleted, 0);
        assert_eq!(std::fs::read(&a_mkv).unwrap(), b"video-a");
        assert_eq!(std::fs::read(&seed_mkv).unwrap(), b"video-a");
        assert_eq!(std::fs::read(&a_srt).unwrap(), b"sub-a");
        assert_eq!(std::fs::read(&seed_srt).unwrap(), b"sub-a");
    }

    #[tokio::test]
    async fn subtitle_sidecar_cleanup_preserves_replaced_occupant_and_feed_owned_companion() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
        let show_dir = tv_root.join("Show");
        std::fs::create_dir_all(&show_dir).unwrap();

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
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: false,
            ..Default::default()
        });

        let a_mkv = show_dir.join("A.mkv");
        let a_srt = show_dir.join("A.en.srt");
        let a_es_srt = show_dir.join("A.es.srt");
        std::fs::write(&a_mkv, b"video-a").unwrap();
        std::fs::write(&a_srt, b"sub-en").unwrap();
        std::fs::write(&a_es_srt, b"sub-es").unwrap();

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-sc-rep".into(),
            kind: MediaKind::Tv,
            title: "Show".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let id_a = StorageEngine::inspect_file(&a_mkv).unwrap();
        let mf = MediaFileEntry {
            id: "mf-a-rep".into(),
            catalog_item_id: "tv-sc-rep".into(),
            path: a_mkv.clone(),
            size_bytes: id_a.size_bytes,
            dev: id_a.dev,
            ino: id_a.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        };
        db.insert_media_file(&mf).await.unwrap();

        // Precompute before unlink, then replace A.en.srt occupant and redirect A.es.srt to a symlink.
        let roots = vec![tv_root.clone()];
        let precomputed = mgr.precompute_matching_subtitle_sidecars(&mf, &roots).await;
        assert_eq!(precomputed.len(), 2);

        std::fs::remove_file(&a_srt).unwrap();
        std::fs::write(&a_srt, b"replaced-occupant").unwrap();
        #[cfg(unix)]
        {
            let target = dir.path().join("outside.srt");
            std::fs::write(&target, b"outside").unwrap();
            std::fs::remove_file(&a_es_srt).unwrap();
            std::os::unix::fs::symlink(&target, &a_es_srt).unwrap();
        }

        mgr.remove_catalog_output(&mf, &roots, false).await.unwrap();
        let removed = mgr
            .cleanup_precomputed_subtitle_sidecars(&mf, &roots, precomputed)
            .await;
        assert_eq!(removed, 0);
        assert!(!a_mkv.exists());
        assert_eq!(std::fs::read(&a_srt).unwrap(), b"replaced-occupant");
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(&a_es_srt)
            .unwrap()
            .file_type()
            .is_symlink());

        // Feed-owned sidecar path is preserved and counted truthfully as 0.
        let b_mkv = show_dir.join("B.mkv");
        let b_srt = show_dir.join("B.en.srt");
        std::fs::write(&b_mkv, b"video-b").unwrap();
        std::fs::write(&b_srt, b"feed-sub").unwrap();
        let id_b = StorageEngine::inspect_file(&b_mkv).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-b-feed".into(),
            catalog_item_id: "tv-sc-rep".into(),
            path: b_mkv.clone(),
            size_bytes: id_b.size_bytes,
            dev: id_b.dev,
            ino: id_b.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        let b_srt_str = b_srt.to_string_lossy().to_string();
        let now_s = now.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO youtube_videos (video_id, channel_id, title, webpage_url, file_path, created_at, updated_at)
                 VALUES ('yt-1', NULL, 'Feed', 'https://example.com/v', ?1, ?2, ?2)",
                params![b_srt_str, now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let rep_b = mgr
            .delete_media_file_and_reset_status(
                "tv-sc-rep",
                "mf-b-feed",
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: false,
                },
            )
            .await
            .unwrap();
        assert!(rep_b.deleted_from_disk);
        assert_eq!(rep_b.sidecars_deleted, 0);
        assert!(!b_mkv.exists());
        assert_eq!(std::fs::read(&b_srt).unwrap(), b"feed-sub");
    }

    #[tokio::test]
    async fn delete_empty_item_folder_preserves_unowned_sidecar_and_symlink_and_cleans_legitimate_empty_tree(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
        let show_a = tv_root.join("ShowA");
        let season_a = show_a.join("Season 01");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&season_a).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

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
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: false,
            ..Default::default()
        });

        let ep_a = season_a.join("ShowA.S01E01.mkv");
        let poster_a = show_a.join("poster.jpg");
        let outside_file = outside_dir.join("secret.txt");
        std::fs::write(&ep_a, b"video-a").unwrap();
        std::fs::write(&poster_a, b"keep-poster").unwrap();
        std::fs::write(&outside_file, b"outside-bytes").unwrap();
        #[cfg(unix)]
        let link_dir = {
            let p = show_a.join("Season 02");
            std::os::unix::fs::symlink(&outside_dir, &p).unwrap();
            p
        };

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "tv-empty-a".into(),
            kind: MediaKind::Tv,
            title: "ShowA".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_a.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let id_a = StorageEngine::inspect_file(&ep_a).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-empty-a".into(),
            catalog_item_id: "tv-empty-a".into(),
            path: ep_a.clone(),
            size_bytes: id_a.size_bytes,
            dev: id_a.dev,
            ino: id_a.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let rep_a = mgr
            .delete_catalog_item_with_files(
                "tv-empty-a",
                CatalogDeleteOptions {
                    delete_files: true,
                    delete_empty_folder: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(rep_a.deleted);
        assert_eq!(rep_a.files_deleted, 1);
        assert_eq!(rep_a.sidecars_deleted, 0);
        assert!(!rep_a.folder_deleted);
        assert!(!ep_a.exists());
        assert!(!season_a.exists());
        assert!(show_a.exists());
        assert_eq!(std::fs::read(&poster_a).unwrap(), b"keep-poster");
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"outside-bytes");
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(&link_dir)
            .unwrap()
            .file_type()
            .is_symlink());

        let show_b = tv_root.join("ShowB");
        let season_b = show_b.join("Season 01");
        std::fs::create_dir_all(&season_b).unwrap();
        let ep_b = season_b.join("ShowB.S01E01.mkv");
        std::fs::write(&ep_b, b"video-b").unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "tv-empty-b".into(),
            kind: MediaKind::Tv,
            title: "ShowB".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: show_b.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let id_b = StorageEngine::inspect_file(&ep_b).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-empty-b".into(),
            catalog_item_id: "tv-empty-b".into(),
            path: ep_b.clone(),
            size_bytes: id_b.size_bytes,
            dev: id_b.dev,
            ino: id_b.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let rep_b = mgr
            .delete_catalog_item_with_files(
                "tv-empty-b",
                CatalogDeleteOptions {
                    delete_files: true,
                    delete_empty_folder: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(rep_b.deleted);
        assert_eq!(rep_b.files_deleted, 1);
        assert!(rep_b.folder_deleted);
        assert!(!ep_b.exists());
        assert!(!season_b.exists());
        assert!(!show_b.exists());
    }

    #[tokio::test]
    async fn delete_catalog_and_media_file_fail_closed_on_identity_hold_and_missing_file() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let tv_root = dir.path().join("tv");
        let held_dir = tv_root.join("HeldShow");
        std::fs::create_dir_all(&held_dir).unwrap();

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
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: false,
            ..Default::default()
        });

        let now = Utc::now();
        let held_file = held_dir.join("Held.S01E01.mkv");
        std::fs::write(&held_file, b"held").unwrap();
        let held_id = StorageEngine::inspect_file(&held_file).unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "held-1".into(),
            kind: MediaKind::Tv,
            title: "HeldShow".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: held_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-held-1".into(),
            catalog_item_id: "held-1".into(),
            path: held_file.clone(),
            size_bytes: held_id.size_bytes,
            dev: held_id.dev,
            ino: held_id.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE media_files SET superseded = 2 WHERE id = 'mf-held-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        assert!(matches!(
            mgr.delete_media_file_and_reset_status(
                "held-1",
                "mf-held-1",
                FileDeleteOptions {
                    delete_from_disk: false,
                    force_delete_protected: false,
                },
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            mgr.delete_catalog_item_with_files("held-1", CatalogDeleteOptions::default())
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(held_file.exists());

        let missing_dir = tv_root.join("MissingShow");
        let missing_file = missing_dir.join("Missing.S01E01.mkv");
        db.upsert_catalog_item(&CatalogItem {
            id: "miss-1".into(),
            kind: MediaKind::Tv,
            title: "MissingShow".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: missing_dir,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-miss-1".into(),
            catalog_item_id: "miss-1".into(),
            path: missing_file,
            size_bytes: 42,
            dev: 1,
            ino: 99,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let miss_prev = mgr.catalog_delete_preview("miss-1").await.unwrap();
        assert_eq!(miss_prev.total_bytes, 42);
        assert_eq!(miss_prev.reclaimable_bytes, 0);
        assert_eq!(miss_prev.protected_file_count, 1);
        assert_eq!(miss_prev.sidecar_count, 0);
        assert!(!miss_prev.files[0].safe_to_delete);
        assert_eq!(miss_prev.files[0].nlink, 0);

        assert!(matches!(
            mgr.delete_media_file_and_reset_status(
                "miss-1",
                "mf-miss-1",
                FileDeleteOptions {
                    delete_from_disk: true,
                    force_delete_protected: true,
                },
            )
            .await,
            Err(MonarrError::Storage(_))
        ));
        assert!(matches!(
            mgr.delete_catalog_item_with_files(
                "miss-1",
                CatalogDeleteOptions {
                    delete_files: true,
                    force_delete_protected: true,
                    ..Default::default()
                },
            )
            .await,
            Err(MonarrError::Storage(_))
        ));

        let db_file_rep = mgr
            .delete_media_file_and_reset_status(
                "miss-1",
                "mf-miss-1",
                FileDeleteOptions {
                    delete_from_disk: false,
                    force_delete_protected: false,
                },
            )
            .await
            .unwrap();
        assert!(!db_file_rep.deleted_from_disk);
        assert!(db_file_rep.superseded);

        let db_item_rep = mgr
            .delete_catalog_item_with_files(
                "miss-1",
                CatalogDeleteOptions {
                    delete_files: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(db_item_rep.deleted);
        assert_eq!(db_item_rep.files_deleted, 0);

        // Multi-file preflight fails closed before deleting any valid file when another file changed.
        let batch_dir = tv_root.join("BatchShow");
        std::fs::create_dir_all(&batch_dir).unwrap();
        let valid_ep = batch_dir.join("Batch.S01E01.mkv");
        let changed_ep = batch_dir.join("Batch.S01E02.mkv");
        std::fs::write(&valid_ep, b"valid-ep").unwrap();
        std::fs::write(&changed_ep, b"orig-ep").unwrap();
        let valid_id = StorageEngine::inspect_file(&valid_ep).unwrap();
        let changed_id = StorageEngine::inspect_file(&changed_ep).unwrap();
        db.upsert_catalog_item(&CatalogItem {
            id: "batch-1".into(),
            kind: MediaKind::Tv,
            title: "BatchShow".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: batch_dir,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-batch-1".into(),
            catalog_item_id: "batch-1".into(),
            path: valid_ep.clone(),
            size_bytes: valid_id.size_bytes,
            dev: valid_id.dev,
            ino: valid_id.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-batch-2".into(),
            catalog_item_id: "batch-1".into(),
            path: changed_ep.clone(),
            size_bytes: changed_id.size_bytes,
            dev: changed_id.dev,
            ino: changed_id.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        std::fs::write(&changed_ep, b"changed-ep-longer").unwrap();
        assert!(matches!(
            mgr.delete_catalog_item_with_files(
                "batch-1",
                CatalogDeleteOptions {
                    delete_files: true,
                    force_delete_protected: true,
                    ..Default::default()
                },
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(std::fs::read(&valid_ep).unwrap(), b"valid-ep");
    }

    #[tokio::test]
    async fn tvmaze_refresh_preserves_reviewed_episode_order_and_refreshes_peers() -> Result<()> {
        let dir = tempdir()?;
        let (db, mgr) = build_test_tv_manager(dir.path().to_path_buf());
        let now = Utc::now();
        let item = CatalogItem {
            id: "reviewed".into(),
            kind: MediaKind::Tv,
            title: "Reviewed".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "HD".into(),
            root_path: dir.path().join("Reviewed"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;
        let initial = [
            json!({"season":1,"number":1,"name":"First","id":101}),
            json!({"season":1,"number":2,"name":"Local"}),
            json!({"season":1,"number":3,"name":"Third","id":103}),
            json!({"season":0,"number":1,"name":"Special","id":201}),
        ];
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &initial)
            .await?;
        let mut episodes = db.list_catalog_nodes(&item.id).await?;
        episodes.retain(|n| n.node_kind == CatalogNodeKind::Episode);
        for node in &mut episodes {
            node.domain_meta["reviewed_episode_order"] = json!(node.title != "Third");
            if node.title == "Local" {
                node.domain_meta["tmdb_episode_id"] = json!(777);
            }
        }
        db.upsert_catalog_nodes_batch(&episodes).await?;
        let changed = [
            json!({"season":1,"number":1,"name":"Other order","id":101}),
            json!({"season":1,"number":2,"name":"Local","id":102}),
            json!({"season":1,"number":3,"name":"Updated","id":103}),
            json!({"season":1,"number":4,"name":"New","id":104}),
            json!({"season":0,"number":2,"name":"Special","id":201}),
        ];
        assert_eq!(
            mgr.sync_tv_episodes_from_tvmaze_array(&item, &changed)
                .await?,
            2
        );
        let moved = [json!({"season":1,"number":5,"name":"First","id":101})];
        assert_eq!(
            mgr.sync_tv_episodes_from_tvmaze_array(&item, &moved)
                .await?,
            0
        );
        let conflict = [json!({"season":1,"number":1,"name":"First","id":999})];
        assert!(matches!(
            mgr.sync_tv_episodes_from_tvmaze_array(&item, &conflict)
                .await,
            Err(MonarrError::Policy(_))
        ));
        let nodes = db.list_catalog_nodes(&item.id).await?;
        for before in episodes.iter().filter(|n| n.title != "Third") {
            let after = nodes.iter().find(|n| n.id == before.id).unwrap();
            assert_eq!(after.title, before.title);
            assert_eq!(after.index_number, before.index_number);
            assert_eq!(after.secondary_index, before.secondary_index);
            assert_eq!(after.domain_meta, before.domain_meta);
        }
        assert!(nodes.iter().any(|n| n.title == "Updated"));
        assert!(nodes.iter().any(|n| n.title == "New"));
        Ok(())
    }

    #[tokio::test]
    async fn tvmaze_special_renumber_preserves_node_and_manual_state() {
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
        let item = CatalogItem {
            id: "sonarr:555001".into(),
            kind: MediaKind::Tv,
            title: "SpecialsShow".into(),
            year: Some(2024),
            external_id: Some("tvdb:555001".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.join("SpecialsShow"),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 555001, "tvdb_id": 555001 }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        let initial_eps = vec![
            json!({
                "id": 9001,
                "season": 0,
                "number": 1,
                "name": "Holiday Special",
                "type": "significant_special",
                "airdate": "2024-01-15",
                "runtime": 45,
                "summary": "<p>Original special</p>"
            }),
            json!({
                "id": 9002,
                "season": 0,
                "number": 2,
                "name": "Unrelated Special",
                "type": "significant_special",
                "airdate": "2024-02-01",
                "runtime": 30
            }),
            json!({
                "id": 9010,
                "season": 1,
                "number": 1,
                "name": "Pilot",
                "type": "regular",
                "airdate": "2024-01-01",
                "runtime": 42
            }),
        ];
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &initial_eps)
            .await
            .unwrap();

        let mut nodes = db.list_catalog_nodes(&item.id).await.unwrap();
        let mut orig = nodes
            .iter()
            .find(|n| n.id == "sonarr:555001:s00e01")
            .cloned()
            .expect("initial S00E01 node");
        assert_eq!(orig.index_number, Some(0));
        assert_eq!(orig.secondary_index, Some(1));
        assert_eq!(orig.domain_meta["tvmaze_episode_id"], json!(9001));

        // Attach manual state that a renumber must preserve in place.
        orig.monitored = true;
        orig.status = NodeStatus::Available;
        orig.cutoff_met = true;
        orig.domain_meta["manual_marker"] = json!("pinned");
        orig.domain_meta["episode_file_id"] = json!("mf-special-1");
        db.upsert_catalog_node(&orig).await.unwrap();

        std::fs::create_dir_all(&item.root_path).unwrap();
        let special_file = item
            .root_path
            .join("SpecialsShow - S00E01 - Holiday Special.mkv");
        let special_bytes = b"holiday-special-verified-bytes";
        std::fs::write(&special_file, special_bytes).unwrap();
        let special_id = StorageEngine::inspect_file(&special_file).unwrap();
        db.insert_media_file(&MediaFileEntry {
            id: "mf-special-1".into(),
            catalog_item_id: item.id.clone(),
            path: special_file.clone(),
            size_bytes: special_id.size_bytes,
            dev: special_id.dev,
            ino: special_id.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: "mf-special-1".into(),
            node_ids: vec![orig.id.clone()],
            quality_json: json!({}),
            custom_formats_json: json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: json!([]),
            original_file_path: Some(special_file.to_string_lossy().to_string()),
            updated_at: now,
        })
        .await
        .unwrap();
        mgr.add_import_exclusion(MediaKind::Tv, "tvdb:555001", &item.title, item.year)
            .await
            .unwrap();
        db.upsert_external_id(&ExternalIdRef {
            catalog_item_id: item.id.clone(),
            scheme: ExternalIdScheme::Tvdb,
            value: "555001".into(),
        })
        .await
        .unwrap();

        let monitored_ep_ids_before: std::collections::BTreeSet<String> = db
            .list_catalog_nodes(&item.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.monitored)
            .map(|n| n.id)
            .collect();
        assert!(monitored_ep_ids_before.contains(&orig.id));

        async fn assert_backing_state(
            db: &Database,
            item: &CatalogItem,
            orig_node_id: &str,
            special_file: &Path,
            special_bytes: &[u8],
        ) {
            let verified = db
                .verified_media_file("mf-special-1")
                .await
                .unwrap()
                .expect("verified media file mf-special-1 must remain intact");
            assert_eq!(verified.id, "mf-special-1");
            assert_eq!(verified.catalog_item_id, item.id);
            assert_eq!(verified.path, special_file);
            assert_eq!(std::fs::read(&verified.path).unwrap(), special_bytes);

            let details = db
                .get_media_file_details("mf-special-1")
                .await
                .unwrap()
                .expect("media file details for mf-special-1 must remain intact");
            assert_eq!(details.node_ids, vec![orig_node_id.to_string()]);

            let ext_ids = db.list_external_ids(&item.id).await.unwrap();
            assert!(ext_ids.iter().any(|e| {
                e.catalog_item_id == item.id
                    && e.scheme == ExternalIdScheme::Tvdb
                    && e.value == "555001"
            }));

            assert!(db.is_excluded(MediaKind::Tv, "tvdb:555001").await.unwrap());
            let exclusions = db
                .list_import_exclusions(Some(MediaKind::Tv))
                .await
                .unwrap();
            assert!(exclusions.iter().any(|ex| {
                ex.kind == MediaKind::Tv
                    && ex.external_id == "tvdb:555001"
                    && ex.title == item.title
                    && ex.year == item.year
            }));
        }

        // 1. Truncated refresh renumbers existing provider id 9001 from S00E01 -> S00E03.
        let renumbered_eps = vec![json!({
            "id": 9001,
            "season": 0,
            "number": 3,
            "name": "Holiday Special (Renumbered)",
            "type": "significant_special",
            "airdate": "2024-01-15",
            "runtime": 45
        })];
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &renumbered_eps)
            .await
            .unwrap();

        nodes = db.list_catalog_nodes(&item.id).await.unwrap();
        let ep_nodes: Vec<&CatalogNode> = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode)
            .collect();
        assert_eq!(
            ep_nodes.len(),
            3,
            "renumber must update in place without duplicating node"
        );

        let moved = ep_nodes
            .iter()
            .find(|n| n.id == orig.id)
            .expect("original stable node id must be preserved");
        assert_eq!(moved.index_number, Some(0));
        assert_eq!(moved.secondary_index, Some(3));
        assert_eq!(moved.title, "Holiday Special (Renumbered)");
        assert!(moved.monitored);
        assert_eq!(moved.status, NodeStatus::Available);
        assert!(moved.cutoff_met);
        assert_eq!(moved.domain_meta["tvmaze_episode_id"], json!(9001));
        assert_eq!(moved.domain_meta["manual_marker"], json!("pinned"));
        assert_eq!(moved.domain_meta["episode_file_id"], json!("mf-special-1"));

        let monitored_ep_ids_after: std::collections::BTreeSet<String> = ep_nodes
            .iter()
            .filter(|n| n.monitored)
            .map(|n| n.id.clone())
            .collect();
        assert_eq!(monitored_ep_ids_after, monitored_ep_ids_before);

        // Unrelated unreported peers survive truncated refresh.
        let peer_s00e02 = ep_nodes
            .iter()
            .find(|n| n.id == "sonarr:555001:s00e02")
            .expect("unreported S00E02 peer preserved");
        assert_eq!(peer_s00e02.secondary_index, Some(2));
        assert_eq!(peer_s00e02.title, "Unrelated Special");
        assert_eq!(peer_s00e02.domain_meta["tvmaze_episode_id"], json!(9002));
        let peer_s01e01 = ep_nodes
            .iter()
            .find(|n| n.id == "sonarr:555001:s01e01")
            .expect("unreported S01E01 peer preserved");
        assert_eq!(peer_s01e01.index_number, Some(1));
        assert_eq!(peer_s01e01.secondary_index, Some(1));
        assert_backing_state(&db, &item, &orig.id, &special_file, special_bytes).await;

        // 2. Subsequent reuse of old number 1 by a different provider id must not overwrite original.
        let reuse_eps = vec![
            json!({
                "id": 9001,
                "season": 0,
                "number": 3,
                "name": "Holiday Special (Renumbered)",
                "type": "significant_special",
                "airdate": "2024-01-15"
            }),
            json!({
                "id": 9099,
                "season": 0,
                "number": 1,
                "name": "Replacement Special",
                "type": "significant_special",
                "airdate": "2024-03-01"
            }),
        ];
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &reuse_eps)
            .await
            .unwrap();

        nodes = db.list_catalog_nodes(&item.id).await.unwrap();
        let ep_nodes_after_reuse: Vec<&CatalogNode> = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode)
            .collect();
        assert_eq!(ep_nodes_after_reuse.len(), 4);

        let orig_still = ep_nodes_after_reuse
            .iter()
            .find(|n| n.id == orig.id)
            .expect("original node must not be overwritten by reused number");
        assert_eq!(orig_still.secondary_index, Some(3));
        assert_eq!(orig_still.title, "Holiday Special (Renumbered)");
        assert_eq!(orig_still.domain_meta["tvmaze_episode_id"], json!(9001));
        assert_eq!(orig_still.domain_meta["manual_marker"], json!("pinned"));
        assert_eq!(orig_still.status, NodeStatus::Available);
        assert!(orig_still.cutoff_met);

        let replacement = ep_nodes_after_reuse
            .iter()
            .find(|n| n.index_number == Some(0) && n.secondary_index == Some(1))
            .expect("replacement special at S00E01");
        assert_ne!(replacement.id, orig.id);
        assert_eq!(replacement.title, "Replacement Special");
        assert_eq!(replacement.domain_meta["tvmaze_episode_id"], json!(9099));
        let replacement_id = replacement.id.clone();

        let monitored_ep_ids_after_reuse: std::collections::BTreeSet<String> = ep_nodes_after_reuse
            .iter()
            .filter(|n| n.monitored)
            .map(|n| n.id.clone())
            .collect();
        let mut expected_monitored_after_reuse = monitored_ep_ids_before.clone();
        if replacement.monitored {
            expected_monitored_after_reuse.insert(replacement_id.clone());
        }
        assert_eq!(monitored_ep_ids_after_reuse, expected_monitored_after_reuse);
        assert_backing_state(&db, &item, &orig.id, &special_file, special_bytes).await;

        // Idempotent repeat of the same payload.
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &reuse_eps)
            .await
            .unwrap();
        let nodes_idempotent = db.list_catalog_nodes(&item.id).await.unwrap();
        let ep_nodes_idempotent: Vec<&CatalogNode> = nodes_idempotent
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode)
            .collect();
        assert_eq!(ep_nodes_idempotent.len(), 4);
        assert!(ep_nodes_idempotent
            .iter()
            .any(|n| n.id == orig.id && n.secondary_index == Some(3)));
        assert!(ep_nodes_idempotent
            .iter()
            .any(|n| n.id == replacement_id && n.secondary_index == Some(1)));

        // 3. Conflict with occupied coordinates (S00E02 owned by 9002) must not silently reassign IDs.
        let conflict_eps = vec![json!({
            "id": 9001,
            "season": 0,
            "number": 2,
            "name": "Conflicting Special",
            "type": "significant_special",
            "airdate": "2024-01-15"
        })];
        assert!(
            mgr.sync_tv_episodes_from_tvmaze_array(&item, &conflict_eps)
                .await
                .is_err(),
            "occupied coordinate conflict must be rejected pre-mutation"
        );

        let nodes_after_conflict = db.list_catalog_nodes(&item.id).await.unwrap();
        let occupant = nodes_after_conflict
            .iter()
            .find(|n| n.id == "sonarr:555001:s00e02")
            .expect("occupied S00E02 node must remain");
        assert_eq!(occupant.index_number, Some(0));
        assert_eq!(occupant.secondary_index, Some(2));
        assert_eq!(occupant.title, "Unrelated Special");
        assert_eq!(occupant.domain_meta["tvmaze_episode_id"], json!(9002));

        let orig_after_conflict = nodes_after_conflict
            .iter()
            .find(|n| n.id == orig.id)
            .expect("original node id must remain");
        assert_eq!(orig_after_conflict.secondary_index, Some(3));
        assert_eq!(
            orig_after_conflict.domain_meta["tvmaze_episode_id"],
            json!(9001)
        );
        assert_eq!(
            orig_after_conflict.domain_meta["manual_marker"],
            json!("pinned")
        );

        // 4. Duplicate observed identity or malformed ID must be rejected pre-mutation.
        let dup_id_eps = vec![
            json!({ "id": 9001, "season": 0, "number": 3, "name": "A" }),
            json!({ "id": 9001, "season": 0, "number": 4, "name": "B" }),
        ];
        assert!(mgr
            .sync_tv_episodes_from_tvmaze_array(&item, &dup_id_eps)
            .await
            .is_err());
        let malformed_eps = vec![json!({ "id": 0, "season": 0, "number": 4, "name": "Bad" })];
        assert!(mgr
            .sync_tv_episodes_from_tvmaze_array(&item, &malformed_eps)
            .await
            .is_err());

        // 5. Same-batch renumber + old number reuse (replacement listed before renumbered node).
        let same_batch_eps = vec![
            json!({
                "id": 9101,
                "season": 0,
                "number": 2,
                "name": "Reused S00E02",
                "type": "significant_special",
                "airdate": "2024-04-01"
            }),
            json!({
                "id": 9002,
                "season": 0,
                "number": 4,
                "name": "Unrelated Special (Moved)",
                "type": "significant_special",
                "airdate": "2024-02-01"
            }),
        ];
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &same_batch_eps)
            .await
            .unwrap();
        let nodes_same_batch = db.list_catalog_nodes(&item.id).await.unwrap();
        let moved_9002 = nodes_same_batch
            .iter()
            .find(|n| n.id == "sonarr:555001:s00e02")
            .expect("9002 keeps original node id");
        assert_eq!(moved_9002.secondary_index, Some(4));
        assert_eq!(moved_9002.domain_meta["tvmaze_episode_id"], json!(9002));
        let reused_9101 = nodes_same_batch
            .iter()
            .find(|n| n.index_number == Some(0) && n.secondary_index == Some(2))
            .expect("9101 placed at vacated S00E02");
        assert_ne!(reused_9101.id, "sonarr:555001:s00e02");
        assert_eq!(reused_9101.domain_meta["tvmaze_episode_id"], json!(9101));

        let monitored_ep_ids_final: std::collections::BTreeSet<String> = nodes_same_batch
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.monitored)
            .map(|n| n.id.clone())
            .collect();
        let mut expected_monitored_final = expected_monitored_after_reuse;
        if reused_9101.monitored {
            expected_monitored_final.insert(reused_9101.id.clone());
        }
        assert_eq!(monitored_ep_ids_final, expected_monitored_final);
        assert_backing_state(&db, &item, &orig.id, &special_file, special_bytes).await;
    }

    #[tokio::test]
    async fn tvmaze_special_number_exhaustion_rejects_without_partial_writes() {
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
        let item = CatalogItem {
            id: "sonarr:555002".into(),
            kind: MediaKind::Tv,
            title: "MaxSpecialShow".into(),
            year: Some(2024),
            external_id: Some("tvdb:555002".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.join("MaxSpecialShow"),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 555002, "tvdb_id": 555002 }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await.unwrap();

        // Seed special at i32::MAX - 1.
        let near_max_eps = vec![json!({
            "id": 9200,
            "season": 0,
            "number": i32::MAX - 1,
            "name": "Near Max Special",
            "type": "significant_special",
            "airdate": "2024-01-01"
        })];
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &near_max_eps)
            .await
            .unwrap();

        // Explicit i32::MAX special followed by new unnumbered special exhausts numbers pre-mutation.
        let batch_exhausted = vec![
            json!({
                "id": 9201,
                "season": 0,
                "number": i32::MAX,
                "name": "Max Special",
                "type": "significant_special",
                "airdate": "2024-01-02"
            }),
            json!({
                "id": 9202,
                "season": 1,
                "number": 1,
                "name": "Unnumbered Overflow Special",
                "type": "significant_special",
                "airdate": "2024-01-03"
            }),
        ];
        assert!(matches!(
            mgr.sync_tv_episodes_from_tvmaze_array(&item, &batch_exhausted)
                .await,
            Err(MonarrError::Parse(_))
        ));
        let nodes_after_first_err = db.list_catalog_nodes(&item.id).await.unwrap();
        let eps_after_first_err: Vec<&CatalogNode> = nodes_after_first_err
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode)
            .collect();
        assert_eq!(eps_after_first_err.len(), 1);
        assert_eq!(eps_after_first_err[0].secondary_index, Some(i32::MAX - 1));

        // Explicit i32::MAX special alone succeeds, and stable refresh does not fail.
        let max_only = vec![json!({
            "id": 9201,
            "season": 0,
            "number": i32::MAX,
            "name": "Max Special",
            "type": "significant_special",
            "airdate": "2024-01-02"
        })];
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &max_only)
            .await
            .unwrap();
        mgr.sync_tv_episodes_from_tvmaze_array(&item, &max_only)
            .await
            .unwrap();

        // Adding a regular episode alongside a new unnumbered special fails with no partial writes.
        let partial_check = vec![
            json!({
                "id": 9203,
                "season": 1,
                "number": 1,
                "name": "Pilot",
                "type": "regular",
                "airdate": "2024-01-04"
            }),
            json!({
                "id": 9204,
                "season": 1,
                "number": 2,
                "name": "Unnumbered Special After Max",
                "type": "significant_special",
                "airdate": "2024-01-05"
            }),
        ];
        assert!(matches!(
            mgr.sync_tv_episodes_from_tvmaze_array(&item, &partial_check)
                .await,
            Err(MonarrError::Parse(_))
        ));
        let final_nodes = db.list_catalog_nodes(&item.id).await.unwrap();
        assert!(!final_nodes.iter().any(|n| n.index_number == Some(1)));
        let final_eps: Vec<&CatalogNode> = final_nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode)
            .collect();
        assert_eq!(final_eps.len(), 2);
    }

    #[tokio::test]
    async fn tv_backlog_hunt_pages_upgrades_across_reopen_without_starvation_or_missing_mount_replace(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let tv_root = dir.path().join("tv");
        let missing_root = dir.path().join("missing_mount");
        std::fs::create_dir_all(&tv_root)?;
        let dl_root = dir.path().join("downloads");
        std::fs::create_dir_all(&dl_root)?;

        let seen_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_queries);
        let item_xml = |title: &str, hash: &str, size: u64| -> String {
            format!(
                "<item><title>{title}</title><guid>{hash}</guid>\
                 <link>magnet:?xt=urn:btih:{hash}</link>\
                 <enclosure url=\"magnet:?xt=urn:btih:{hash}\" length=\"{size}\" type=\"application/x-bittorrent\" />\
                 <torznab:attr name=\"seeders\" value=\"15\"/>\
                 <torznab:attr name=\"infohash\" value=\"{hash}\"/></item>"
            )
        };
        let app = Router::new().route(
            "/api",
            get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let log = Arc::clone(&seen_srv);
                    async move {
                        let tvdb = q.get("tvdbid").map(String::as_str).unwrap_or("");
                        let season = q.get("season").map(String::as_str).unwrap_or("");
                        let ep = q.get("ep").map(String::as_str).unwrap_or("");
                        let items = match (tvdb, season, ep) {
                            ("", _, _) => item_xml(
                                "ShowA.S01E01.720p.ATVP.WEB-DL-NEW",
                                "1111111111111111111111111111111111111111",
                                500_000_000,
                            ),
                            ("1000", "1", "1") => item_xml(
                                "MissingShow.S01E01.720p.WEB-DL-GRP",
                                "0000000000000000000000000000000000000000",
                                500_000_000,
                            ),
                            ("1001", "1", "1") => format!(
                                "{}{}{}",
                                item_xml(
                                    "ShowA.S01E01.720p.WEB-DL-OLD",
                                    "2222222222222222222222222222222222222222",
                                    500_000_000,
                                ),
                                item_xml(
                                    "ShowA.S01E01.480p.WEB-DL-LOW",
                                    "3333333333333333333333333333333333333333",
                                    300_000_000,
                                ),
                                item_xml(
                                    "ShowA.S01E01.720p.ATVP.WEB-DL-NEW",
                                    "1111111111111111111111111111111111111111",
                                    500_000_000,
                                ),
                            ),
                            ("1001", "1", "2") => item_xml(
                                "ShowA.S01E02.720p.WEB-DL-GRP",
                                "4444444444444444444444444444444444444444",
                                500_000_000,
                            ),
                            ("1001", "2", "1") => item_xml(
                                "ShowA.S02E01.720p.WEB-DL-GRP",
                                "5555555555555555555555555555555555555555",
                                500_000_000,
                            ),
                            ("1002", "1", "1") => item_xml(
                                "ShowB.S01E01.720p.WEB-DL-GRP",
                                "6666666666666666666666666666666666666666",
                                500_000_000,
                            ),
                            _ => String::new(),
                        };
                        if !tvdb.is_empty() {
                            log.lock().unwrap().push(format!("{tvdb}:s{season}e{ep}"));
                        }
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\
                             <channel>{items}</channel></rss>"
                        )
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/api", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_root.clone(),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let reopen = || -> Result<(Database, MediaManager)> {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let indexers = IndexerHub::from_configs(
                &[IndexerConfig {
                    id: "fixture".into(),
                    name: "Fixture".into(),
                    kind: IndexerKind::Torznab,
                    url: url.clone(),
                    enabled: true,
                    categories: vec![5000],
                    requests_per_minute: 120,
                    burst: 20,
                    ..Default::default()
                }],
                db.clone(),
                events.clone(),
            )?;
            let mgr = MediaManager::new(
                MediaConfig {
                    tv_root: tv_root.clone(),
                    tv_download_category: "tv-sonarr".into(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                indexers,
                router.clone(),
                events,
            );
            mgr.set_storage_media_roots(vec![tv_root.clone(), missing_root.clone()]);
            Ok((db, mgr))
        };

        let now = Utc::now();
        let (db, mgr) = reopen()?;

        // Same-quality upgrade profile: cutoff Webdl720p, CF cutoff 200, min gain 50, ATVP = 100.
        let mut profile = ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        profile.id = "tv:cf-upgrade".into();
        profile.name = "CF-Upgrade".into();
        profile.upgrade_allowed = true;
        profile.cutoff_id = ArrQuality::Webdl720p.sonarr_id();
        profile.cutoff_format_score = 200;
        profile.min_upgrade_format_score = 50;
        profile.format_scores.insert("ATVP".into(), 100);
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind: MediaKind::Tv,
            source_app: None,
            profile_json: json!(profile),
            updated_at: now,
        })
        .await?;
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: "tv:atvp".into(),
            name: "ATVP".into(),
            kind: MediaKind::Tv,
            include_when_renaming: true,
            updated_at: now,
            specs_json: json!([monarr_scoring::CustomFormatSpecification {
                name: "ATVP".into(),
                required: true,
                negate: false,
                spec: monarr_scoring::CustomFormatSpecKind::ReleaseTitle {
                    pattern: "ATVP".into(),
                },
            }]),
        })
        .await?;

        for (id, sid, tvdb, title, root) in [
            (
                "sonarr:1000",
                1000u64,
                1000u64,
                "MissingShow",
                missing_root.join("MissingShow"),
            ),
            (
                "sonarr:1001",
                1001u64,
                1001u64,
                "ShowA",
                tv_root.join("ShowA"),
            ),
            (
                "sonarr:1002",
                1002u64,
                1002u64,
                "ShowB",
                tv_root.join("ShowB"),
            ),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Tv,
                title: title.into(),
                year: Some(2024),
                external_id: Some(format!("tvdb:{tvdb}")),
                monitored: true,
                quality_profile: profile.name.clone(),
                root_path: root,
                status: "wanted".into(),
                metadata_json: json!({ "sonarr_id": sid, "tvdb_id": tvdb }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let make_ep = |item_id: &str, s: i32, e: i32| CatalogNode {
            id: format!("{item_id}:s{s:02}e{e:02}"),
            catalog_item_id: item_id.into(),
            parent_node_id: Some(format!("{item_id}:s{s:02}")),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(s),
            secondary_index: Some(e),
            title: format!("S{s:02}E{e:02}"),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(5)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(&[
            make_ep("sonarr:1000", 1, 1),
            make_ep("sonarr:1001", 1, 1),
            make_ep("sonarr:1001", 1, 2),
            make_ep("sonarr:1001", 2, 1),
            make_ep("sonarr:1002", 1, 1),
        ])
        .await?;

        // Seed existing same-quality WEBDL-720p (CF=0) on ShowA S01E01; quality cutoff is met.
        let src = dl_root.join("ShowA.S01E01.720p.WEB-DL-OLD.mkv");
        std::fs::write(&src, b"old-720p")?;
        mgr.import_file_for_item("sonarr:1001", &src, "ShowA.S01E01.720p.WEB-DL-OLD", None)
            .await?;
        let s1e1 = db
            .list_catalog_nodes("sonarr:1001")
            .await?
            .into_iter()
            .find(|n| n.id == "sonarr:1001:s01e01")
            .unwrap();
        assert_eq!(s1e1.status, NodeStatus::Available);
        assert!(s1e1.cutoff_met);

        // Shared RSS preview and manual interactive search agree on policy_revision and CF=100 upgrade.
        let rss_preview = mgr.run_tv_rss_sync_cycle(Some(true)).await?;
        assert_eq!(rss_preview.would_grab.len(), 1, "{rss_preview:?}");
        assert_eq!(rss_preview.would_grab[0]["custom_format_score"], 100);
        let rss_rev = rss_preview.would_grab[0]["policy_revision"]
            .as_str()
            .expect("RSS policy_revision")
            .to_owned();
        let manual = mgr
            .interactive_search(
                "sonarr:1001",
                InteractiveSearchRequest {
                    node_id: Some("sonarr:1001:s01e01".into()),
                    user_invoked: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        let manual_best = manual.results.iter().find(|r| r.approved).unwrap();
        assert_eq!(manual_best.custom_format_score, 100);
        assert_eq!(
            manual_best.policy_revision.as_deref(),
            Some(rss_rev.as_str())
        );

        // Page 1 (limit=2): missing mount sonarr:1000 is skipped without starving sonarr:1001.
        // Same-quality upgrade on S01E01 wins over CF=0 and 480p downgrade, and S01E02 is searched.
        seen_queries.lock().unwrap().clear();
        let page1 = mgr.run_tv_backlog_hunt(2, Some(false)).await?;
        assert_eq!(page1.searched_count, 2, "{page1:?}");
        assert_eq!(page1.grabbed_count, 2, "{page1:?}");
        assert_eq!(
            *seen_queries.lock().unwrap(),
            vec!["1001:s1e1".to_string(), "1001:s1e2".to_string()]
        );
        let bindings = db.list_transfer_bindings_for_item("sonarr:1001").await?;
        let s1e1_binding = bindings
            .iter()
            .find(|b| b.node_ids == vec!["sonarr:1001:s01e01".to_string()])
            .expect("S01E01 upgrade binding");
        assert_eq!(
            s1e1_binding.info_hash,
            "1111111111111111111111111111111111111111"
        );
        assert_eq!(s1e1_binding.grab_cf_score, 100);
        assert_eq!(
            s1e1_binding.grab_explanation["policy_revision"],
            json!(rss_rev)
        );

        // Reopen across restart and hunt remaining page: must cover S02E01 and ShowB S01E01
        // with zero duplicates of Page 1 and zero attempts on missing mount sonarr:1000.
        drop((db, mgr));
        let (db, mgr) = reopen()?;
        seen_queries.lock().unwrap().clear();
        let page2 = mgr.run_tv_backlog_hunt(10, Some(false)).await?;
        assert_eq!(page2.searched_count, 2, "{page2:?}");
        assert_eq!(page2.grabbed_count, 2, "{page2:?}");
        assert_eq!(
            *seen_queries.lock().unwrap(),
            vec!["1001:s2e1".to_string(), "1002:s1e1".to_string()]
        );
        assert!(db
            .list_transfer_bindings_for_item("sonarr:1000")
            .await?
            .is_empty());

        // Second identical grab on S01E01 is rejected, and missing-mount failure spends no retry.
        let second_manual = mgr
            .sonarr_compat_search_item("sonarr:1001", Some("sonarr:1001:s01e01".into()))
            .await?;
        assert_eq!(second_manual["grabbed"], false);
        let missing_fail = mgr
            .handle_tv_transfer_failed(
                "0000000000000000000000000000000000000000",
                Some("sonarr:1000"),
                &["sonarr:1000:s01e01".into()],
                "MissingShow.S01E01.720p.WEB-DL-GRP",
                "stalled",
                true,
                false,
                true,
            )
            .await?;
        assert_eq!(missing_fail["retried_nodes"], 0);
        assert_eq!(missing_fail["skipped_reason"], "library_root_unavailable");

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn sonarr_rescan_series_command_validates_target_domain_and_preview() -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let series_dir = tv_root.join("Andor (2022)");
        std::fs::create_dir_all(series_dir.join("Season 01"))?;
        let ep_file = series_dir.join("Season 01/Andor - S01E01.mkv");
        std::fs::write(&ep_file, vec![0x1A, 0x45, 0xDF, 0xA3, 0x00])?;

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        mgr.set_storage_media_roots(vec![tv_root.clone()]);

        let now = Utc::now();
        let series = CatalogItem {
            id: "sonarr:42".into(),
            kind: MediaKind::Tv,
            title: "Andor".into(),
            year: Some(2022),
            external_id: Some("tvdb:393186".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: series_dir.clone(),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 42, "tvdb_id": 393186 }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&series).await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:42:s01e01".into(),
            catalog_item_id: series.id.clone(),
            parent_node_id: Some("sonarr:42:s01".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Kassa".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(10)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        // Absent target preserves the unsupported no-id error and outcome.
        let no_id_err = mgr
            .arr_compat_command_execute("sonarr", json!({ "name": "RescanSeries" }))
            .await
            .unwrap_err();
        assert!(matches!(no_id_err, MonarrError::Parse(ref msg) if msg.starts_with("unsupported")));

        // Broad target and path parameter are rejected.
        let broad_err = mgr
            .arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RescanSeries", "seriesIds": [42, 43] }),
            )
            .await
            .unwrap_err();
        assert!(matches!(broad_err, MonarrError::Parse(ref msg) if msg.starts_with("unsupported")));
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RescanSeries", "seriesId": 42, "path": tv_root }),
            )
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Nonexisting seriesId is rejected.
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RescanSeries", "seriesId": 99999 }),
            )
            .await,
            Err(MonarrError::NotFound(_))
        ));

        // Existing compat mapping pointing to a non-TV item must be rejected.
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:777".into(),
            kind: MediaKind::Movie,
            title: "Wrong Domain".into(),
            year: Some(2020),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("movies/Wrong Domain (2020)"),
            status: "wanted".into(),
            metadata_json: json!({ "radarr_id": 777 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let assigned = db
            .get_or_assign_compat_id("sonarr", "item", "radarr:777", Some(777))
            .await?;
        assert_eq!(assigned, 777);
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RescanSeries", "seriesId": 777 }),
            )
            .await,
            Err(MonarrError::NotFound(_))
        ));

        // Ambiguous fallback preferred ID must fail instead of picking an arbitrary first match.
        for cid in ["monarr:tv:dup-a", "monarr:tv:dup-b"] {
            db.upsert_catalog_item(&CatalogItem {
                id: cid.into(),
                kind: MediaKind::Tv,
                title: cid.into(),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: tv_root.join(cid),
                status: "wanted".into(),
                metadata_json: json!({ "sonarr_id": 888 }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        assert!(matches!(
            mgr.arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RescanSeries", "seriesId": 888 }),
            )
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Preview does not mutate the library and reports preview status/counts without paths.
        let preview_res = mgr
            .arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RescanSeries", "seriesId": 42, "dryRun": true }),
            )
            .await?;
        assert_eq!(preview_res["status"], "preview");
        assert_eq!(preview_res["result"], "preview");
        assert_eq!(preview_res["monarrResult"]["outcome"], "preview");
        assert_eq!(preview_res["monarrResult"]["scan"]["preview"], true);
        assert!(preview_res["monarrResult"]["scan"]["scanned"].is_u64());
        assert!(preview_res["monarrResult"]["scan"].get("path").is_none());
        assert!(preview_res["monarrResult"]["scan"].get("paths").is_none());
        assert!(db
            .list_media_files(Some(series.id.clone()))
            .await?
            .is_empty());

        // Live execution via single-element seriesIds succeeds through durable command machinery.
        let live_res = mgr
            .arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RescanSeries", "seriesIds": [42] }),
            )
            .await?;
        assert_eq!(live_res["status"], "completed");
        assert_eq!(live_res["result"], "successful");
        assert_eq!(live_res["monarrResult"]["outcome"], "executed");
        assert_eq!(live_res["monarrResult"]["scan"]["preview"], false);
        assert!(live_res["monarrResult"]["scan"]["scanned"].is_u64());
        assert!(live_res["monarrResult"]["scan"].get("path").is_none());
        assert!(live_res["monarrResult"]["scan"].get("paths").is_none());

        Ok(())
    }

    #[tokio::test]
    async fn tv_automation_in_flight_config_change_holds_even_when_reverted() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let tv_root = dir.path().join("tv");
        let dl_root = dir.path().join("downloads");
        std::fs::create_dir_all(&tv_root)?;
        std::fs::create_dir_all(&dl_root)?;

        let search_started = Arc::new(tokio::sync::Notify::new());
        let allow_search = Arc::new(tokio::sync::Notify::new());
        let started_srv = Arc::clone(&search_started);
        let allow_srv = Arc::clone(&allow_search);
        let app = Router::new().route(
            "/api",
            get(move || {
                let started = Arc::clone(&started_srv);
                let allow = Arc::clone(&allow_srv);
                async move {
                    started.notify_one();
                    allow.notified().await;
                    let hash = "1111111111111111111111111111111111111111";
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                         <rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\
                         <channel><item>\
                         <title>Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP</title>\
                         <guid>{hash}</guid>\
                         <link>magnet:?xt=urn:btih:{hash}</link>\
                         <enclosure url=\"magnet:?xt=urn:btih:{hash}\" length=\"500000000\" type=\"application/x-bittorrent\" />\
                         <torznab:attr name=\"seeders\" value=\"15\"/>\
                         <torznab:attr name=\"infohash\" value=\"{hash}\"/>\
                         </item></channel></rss>"
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/api", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "fixture".into(),
                name: "Fixture".into(),
                kind: IndexerKind::Torznab,
                url,
                enabled: true,
                categories: vec![5000],
                requests_per_minute: 120,
                burst: 20,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )?;
        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_root,
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let base_cfg = MediaConfig {
            tv_root: tv_root.clone(),
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            tv_download_category: "tv-sonarr".into(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            base_cfg.clone(),
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:9001".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.join("Severance"),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 9001, "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:9001:s02e01".into(),
            catalog_item_id: "sonarr:9001".into(),
            parent_node_id: Some("sonarr:9001:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Hello, Ms. Cobel".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let rss_mgr = mgr.clone();
        let rss_task =
            tokio::spawn(async move { rss_mgr.run_tv_rss_sync_cycle(Some(false)).await });

        search_started.notified().await;
        mgr.update_media_config(MediaConfig {
            tv_automation_enabled: false,
            ..base_cfg.clone()
        });
        mgr.update_media_config(base_cfg);
        allow_search.notify_one();

        let rep = rss_task.await.unwrap()?;
        assert!(rep.grabbed.is_empty(), "{rep:?}");
        assert!(!rep.errors.is_empty(), "{rep:?}");
        assert!(backend.transfers.lock().unwrap().is_empty());
        assert!(db
            .list_transfer_bindings_for_item("sonarr:9001")
            .await?
            .is_empty());

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn tv_automation_serializes_and_skips_overlapping_reservation_in_flight() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let tv_root = dir.path().join("tv");
        let dl_root = dir.path().join("downloads");
        std::fs::create_dir_all(&tv_root)?;
        std::fs::create_dir_all(&dl_root)?;

        let search_started = Arc::new(tokio::sync::Notify::new());
        let allow_search = Arc::new(tokio::sync::Notify::new());
        let started_srv = Arc::clone(&search_started);
        let allow_srv = Arc::clone(&allow_search);
        let app = Router::new().route(
            "/api",
            get(move || {
                let started = Arc::clone(&started_srv);
                let allow = Arc::clone(&allow_srv);
                async move {
                    started.notify_one();
                    allow.notified().await;
                    let hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                         <rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\
                         <channel><item>\
                         <title>Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-FALLBACK</title>\
                         <guid>{hash}</guid>\
                         <link>magnet:?xt=urn:btih:{hash}</link>\
                         <enclosure url=\"magnet:?xt=urn:btih:{hash}\" length=\"500000000\" type=\"application/x-bittorrent\" />\
                         <torznab:attr name=\"seeders\" value=\"15\"/>\
                         <torznab:attr name=\"infohash\" value=\"{hash}\"/>\
                         </item></channel></rss>"
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/api", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "fixture".into(),
                name: "Fixture".into(),
                kind: IndexerKind::Torznab,
                url,
                enabled: true,
                categories: vec![5000],
                requests_per_minute: 120,
                burst: 20,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )?;
        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_root,
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                tv_download_category: "tv-sonarr".into(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:9002".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.join("Severance"),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 9002, "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:9002:s02e01".into(),
            catalog_item_id: "sonarr:9002".into(),
            parent_node_id: Some("sonarr:9002:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Hello, Ms. Cobel".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let rss_mgr = mgr.clone();
        let rss_task =
            tokio::spawn(async move { rss_mgr.run_tv_rss_sync_cycle(Some(false)).await });

        search_started.notified().await;
        let irc_grab = mgr
            .handle_irc_announce_tv_with_delays(
                "racer",
                "btn",
                "Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP",
                "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                500_000_000,
                true,
                now,
                &[],
            )
            .await?;
        assert!(irc_grab.is_some());
        allow_search.notify_one();

        let rep = rss_task.await.unwrap()?;
        assert!(rep.grabbed.is_empty(), "{rep:?}");
        assert!(rep.errors.is_empty(), "{rep:?}");
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
        assert_eq!(
            backend.transfers.lock().unwrap()[0].info_hash,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn tv_backlog_hunt_serializes_and_skips_overlapping_reservation_in_flight() -> Result<()>
    {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("monarr.db"))?;
        let tv_root = dir.path().join("tv");
        let dl_root = dir.path().join("downloads");
        std::fs::create_dir_all(&tv_root)?;
        std::fs::create_dir_all(&dl_root)?;

        let search_started = Arc::new(tokio::sync::Notify::new());
        let allow_search = Arc::new(tokio::sync::Notify::new());
        let started_srv = Arc::clone(&search_started);
        let allow_srv = Arc::clone(&allow_search);
        let app = Router::new().route(
            "/api",
            get(move || {
                let started = Arc::clone(&started_srv);
                let allow = Arc::clone(&allow_srv);
                async move {
                    started.notify_one();
                    allow.notified().await;
                    let hash = "cccccccccccccccccccccccccccccccccccccccc";
                    format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                         <rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\
                         <channel><item>\
                         <title>Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-FALLBACK</title>\
                         <guid>{hash}</guid>\
                         <link>magnet:?xt=urn:btih:{hash}</link>\
                         <enclosure url=\"magnet:?xt=urn:btih:{hash}\" length=\"500000000\" type=\"application/x-bittorrent\" />\
                         <torznab:attr name=\"seeders\" value=\"15\"/>\
                         <torznab:attr name=\"infohash\" value=\"{hash}\"/>\
                         </item></channel></rss>"
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/api", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "fixture".into(),
                name: "Fixture".into(),
                kind: IndexerKind::Torznab,
                url,
                enabled: true,
                categories: vec![5000],
                requests_per_minute: 120,
                burst: 20,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )?;
        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_root,
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                tv_download_category: "tv-sonarr".into(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );
        mgr.set_storage_media_roots(vec![tv_root.clone()]);

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:9003".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tv_root.join("Severance"),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 9003, "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "sonarr:9003:s02e01".into(),
            catalog_item_id: "sonarr:9003".into(),
            parent_node_id: Some("sonarr:9003:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Hello, Ms. Cobel".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let hunt_mgr = mgr.clone();
        let hunt_task =
            tokio::spawn(async move { hunt_mgr.run_tv_backlog_hunt(1, Some(false)).await });

        search_started.notified().await;
        let irc_grab = mgr
            .handle_irc_announce_tv_with_delays(
                "racer",
                "btn",
                "Severance.S02E01.720p.ATVP.WEB-DL.DDP5.1.H.264-GRP",
                "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                500_000_000,
                true,
                now,
                &[],
            )
            .await?;
        assert!(irc_grab.is_some());
        allow_search.notify_one();

        let rep = hunt_task.await.unwrap()?;
        assert_eq!(rep.grabbed_count, 0, "{rep:?}");
        assert!(rep.errors.is_empty(), "{rep:?}");
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
        assert_eq!(
            backend.transfers.lock().unwrap()[0].info_hash,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn plex_watchlist_requests_path_validates_config_filters_candidates_and_fails_closed(
    ) -> Result<()> {
        struct DummySubmitter {
            calls: Mutex<Vec<(String, MediaKind, String, String)>>,
            fail_on: Mutex<Option<String>>,
        }

        #[async_trait]
        impl crate::WatchlistSubmitter for DummySubmitter {
            async fn submit(
                &self,
                _list: &ImportListRecord,
                candidate: &ImportListCandidate,
                user_id: &str,
            ) -> Result<()> {
                if let Some(ref target) = *self.fail_on.lock().unwrap() {
                    if candidate.external_id == *target {
                        return Err(MonarrError::Policy("stale user mapping".into()));
                    }
                }
                self.calls.lock().unwrap().push((
                    user_id.to_string(),
                    candidate.kind,
                    candidate.scheme.clone(),
                    candidate.external_id.clone(),
                ));
                Ok(())
            }
        }

        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let user_uuid = "11111111-2222-4333-8444-555555555555";

        // 1. Upsert denies request_user_id with enable_auto_add=true, non-plex_watchlist, or invalid UUID.
        assert!(mgr
            .upsert_import_list(ImportListUpsertRequest {
                id: None,
                name: "bad-auto-add".into(),
                kind: "any".into(),
                provider: "plex_watchlist".into(),
                enabled: true,
                enable_auto_add: true,
                search_on_add: false,
                monitor_mode: "all".into(),
                quality_profile: "HD-1080p".into(),
                root_path: String::new(),
                tags: vec![],
                config_json: json!({ "request_user_id": user_uuid }),
                vault_secret_key: None,
                sync_interval_secs: None,
            })
            .await
            .is_err());

        assert!(mgr
            .upsert_import_list(ImportListUpsertRequest {
                id: None,
                name: "bad-provider".into(),
                kind: "tv".into(),
                provider: "trakt".into(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".into(),
                quality_profile: "HD-1080p".into(),
                root_path: String::new(),
                tags: vec![],
                config_json: json!({ "request_user_id": user_uuid }),
                vault_secret_key: None,
                sync_interval_secs: None,
            })
            .await
            .is_err());

        for bad_val in [json!("not-a-uuid"), json!(""), json!(123), json!(null)] {
            assert!(mgr
                .upsert_import_list(ImportListUpsertRequest {
                    id: None,
                    name: "bad-uuid".into(),
                    kind: "any".into(),
                    provider: "plex_watchlist".into(),
                    enabled: true,
                    enable_auto_add: false,
                    search_on_add: false,
                    monitor_mode: "all".into(),
                    quality_profile: "HD-1080p".into(),
                    root_path: String::new(),
                    tags: vec![],
                    config_json: json!({ "request_user_id": bad_val }),
                    vault_secret_key: None,
                    sync_interval_secs: None,
                })
                .await
                .is_err());
        }

        let list = mgr
            .upsert_import_list(ImportListUpsertRequest {
                id: Some("plex-wl-req".into()),
                name: "Plex Watchlist Requests".into(),
                kind: "any".into(),
                provider: "plex_watchlist".into(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".into(),
                quality_profile: "HD-1080p".into(),
                root_path: String::new(),
                tags: vec![],
                config_json: json!({ "request_user_id": user_uuid }),
                vault_secret_key: None,
                sync_interval_secs: None,
            })
            .await?;

        // Seed existing catalog item, excluded item, and prepare candidates.
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:999".into(),
            kind: MediaKind::Tv,
            title: "Existing Show".into(),
            year: Some(2020),
            external_id: Some("tvdb:999".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("tv/Existing Show"),
            status: "wanted".into(),
            metadata_json: json!({ "tvdb_id": 999 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        mgr.add_import_exclusion(MediaKind::Movie, "888", "Excluded Movie", Some(2021))
            .await?;

        let candidates = vec![
            // Valid TV tvdb
            ImportListCandidate {
                scheme: "tvdb".into(),
                external_id: "12345".into(),
                kind: MediaKind::Tv,
                title: "Valid Show".into(),
                year: Some(2024),
                rank: Some(1),
            },
            // Duplicate TV tvdb (should be deduplicated)
            ImportListCandidate {
                scheme: "tvdb".into(),
                external_id: "12345".into(),
                kind: MediaKind::Tv,
                title: "Valid Show Dup".into(),
                year: Some(2024),
                rank: Some(2),
            },
            // Valid Movie tmdb
            ImportListCandidate {
                scheme: "tmdb".into(),
                external_id: "67890".into(),
                kind: MediaKind::Movie,
                title: "Valid Movie".into(),
                year: Some(2024),
                rank: Some(3),
            },
            // Previously in catalog (tvdb:999)
            ImportListCandidate {
                scheme: "tvdb".into(),
                external_id: "999".into(),
                kind: MediaKind::Tv,
                title: "Existing Show".into(),
                year: Some(2020),
                rank: Some(4),
            },
            // Excluded (tmdb:888)
            ImportListCandidate {
                scheme: "tmdb".into(),
                external_id: "888".into(),
                kind: MediaKind::Movie,
                title: "Excluded Movie".into(),
                year: Some(2021),
                rank: Some(5),
            },
            // Unsupported identifier: TV with tmdb
            ImportListCandidate {
                scheme: "tmdb".into(),
                external_id: "777".into(),
                kind: MediaKind::Tv,
                title: "Unsupported TV Scheme".into(),
                year: Some(2023),
                rank: Some(6),
            },
            // Unsupported identifier: Movie with tvdb
            ImportListCandidate {
                scheme: "tvdb".into(),
                external_id: "666".into(),
                kind: MediaKind::Movie,
                title: "Unsupported Movie Scheme".into(),
                year: Some(2023),
                rank: Some(7),
            },
            // Unsupported identifier: overflow > i64::MAX, zero, leading zero, title-only
            ImportListCandidate {
                scheme: "tmdb".into(),
                external_id: "9223372036854775808".into(),
                kind: MediaKind::Movie,
                title: "Overflow Movie".into(),
                year: None,
                rank: Some(8),
            },
            ImportListCandidate {
                scheme: "tvdb".into(),
                external_id: "0".into(),
                kind: MediaKind::Tv,
                title: "Zero TV".into(),
                year: None,
                rank: Some(9),
            },
            ImportListCandidate {
                scheme: "tmdb".into(),
                external_id: "00123".into(),
                kind: MediaKind::Movie,
                title: "Leading Zero Movie".into(),
                year: None,
                rank: Some(10),
            },
            ImportListCandidate {
                scheme: String::new(),
                external_id: String::new(),
                kind: MediaKind::Movie,
                title: "Title Only".into(),
                year: None,
                rank: Some(11),
            },
        ];

        // 2. Runtime fail-closed on missing handler (enabled + non-dry-run).
        assert!(mgr
            .sync_import_list_with_candidates(&list, candidates.clone(), Some(false))
            .await
            .is_err());

        // 3. Runtime fail-closed on enable_auto_add=true with request_user_id (never falls through to direct-add).
        let mut tampered = list.clone();
        tampered.enable_auto_add = true;
        assert!(mgr
            .sync_import_list_with_candidates(&tampered, candidates.clone(), Some(false))
            .await
            .is_err());
        assert_eq!(db.list_catalog_items(None).await?.len(), 1);

        // 4. Dry-run and disabled list make zero submissions.
        let submitter = Arc::new(DummySubmitter {
            calls: Mutex::new(Vec::new()),
            fail_on: Mutex::new(None),
        });
        mgr.set_watchlist_submitter(
            Arc::downgrade(&submitter) as std::sync::Weak<dyn crate::WatchlistSubmitter>
        );

        let dry_rep = mgr
            .sync_import_list_with_candidates(&list, candidates.clone(), Some(true))
            .await?;
        assert!(dry_rep.dry_run);
        assert_eq!(dry_rep.excluded_count, 1);
        assert_eq!(dry_rep.skipped_existing, 1);
        assert_eq!(dry_rep.added_count, 0);
        assert!(submitter.calls.lock().unwrap().is_empty());

        let mut disabled = list.clone();
        disabled.enabled = false;
        let disabled_rep = mgr
            .sync_import_list_with_candidates(&disabled, candidates.clone(), Some(false))
            .await?;
        assert_eq!(disabled_rep.added_count, 0);
        assert!(submitter.calls.lock().unwrap().is_empty());

        // 5. Enabled non-dry-run submits only valid, non-duplicate, non-excluded, non-existing candidates.
        let rep = mgr
            .sync_import_list_with_candidates(&list, candidates.clone(), Some(false))
            .await?;
        assert_eq!(rep.added_count, 0);
        assert_eq!(rep.excluded_count, 1);
        assert_eq!(rep.skipped_existing, 1);
        assert_eq!(
            *submitter.calls.lock().unwrap(),
            vec![
                (
                    user_uuid.to_string(),
                    MediaKind::Tv,
                    "tvdb".to_string(),
                    "12345".to_string()
                ),
                (
                    user_uuid.to_string(),
                    MediaKind::Movie,
                    "tmdb".to_string(),
                    "67890".to_string()
                ),
            ]
        );
        assert_eq!(db.list_catalog_items(None).await?.len(), 1);

        // 6. Fail closed on submitter error (e.g. stale mapping) and dropped Weak handler.
        *submitter.fail_on.lock().unwrap() = Some("67890".to_string());
        assert!(mgr
            .sync_import_list_with_candidates(&list, candidates.clone(), Some(false))
            .await
            .is_err());

        drop(submitter);
        assert!(mgr
            .sync_import_list_with_candidates(&list, candidates, Some(false))
            .await
            .is_err());

        Ok(())
    }

    #[test]
    fn plex_watchlist_parser_skips_conflicting_duplicate_ids_on_single_scheme() -> Result<()> {
        let payload = serde_json::to_vec(&json!({
            "MediaContainer": {
                "Metadata": [
                    {
                        "type": "show",
                        "title": "Conflicting TVDB",
                        "year": 2024,
                        "Guid": [
                            { "id": "tvdb://111" },
                            { "id": "tvdb://222" },
                            { "id": "tmdb://333" }
                        ]
                    },
                    {
                        "type": "movie",
                        "title": "Conflicting TMDB",
                        "year": 2024,
                        "Guid": [
                            { "id": "tmdb://444" },
                            { "id": "tmdb://555" }
                        ]
                    },
                    {
                        "type": "show",
                        "title": "Consistent Show",
                        "year": 2024,
                        "Guid": [
                            { "id": "tvdb://777" },
                            { "id": "tvdb://777" },
                            { "id": "tmdb://888" }
                        ]
                    }
                ]
            }
        }))
        .expect("serialize plex watchlist fixture");
        let parsed = parse_import_list_payload("plex_watchlist", MediaKind::Tv, &payload)?;
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].kind, MediaKind::Tv);
        assert_eq!(parsed[0].scheme, "tvdb");
        assert_eq!(parsed[0].external_id, "777");
        Ok(())
    }

    #[tokio::test]
    async fn sonarr_compat_queue_honors_explicit_and_fallback_episode_ids_without_foreign_leakage(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open_in_memory()?;
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root)?;

        let explicit_hash = "1111111111111111111111111111111111111111";
        let native_hash = "2222222222222222222222222222222222222222";
        let cross_series_hash = "3333333333333333333333333333333333333333";
        let foreign_item_hash = "4444444444444444444444444444444444444444";

        let now = Utc::now();
        let make_transfer = |hash: &str, name: &str| TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            name: name.into(),
            backend: TransferBackendKind::Qbittorrent,
            state: TransferState::Downloading,
            category: Some("tv-sonarr".into()),
            total_bytes: 500_000_000,
            downloaded_bytes: 100_000_000,
            progress: 0.2,
            added_at: now,
            ..TransferInfo::default()
        };

        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(vec![
                make_transfer(explicit_hash, "Severance.S02E01.1080p.WEB-DL-GRP"),
                make_transfer(native_hash, "Severance.S02E02.1080p.WEB-DL-GRP"),
                make_transfer(cross_series_hash, "Severance.S02E03.1080p.WEB-DL-GRP"),
                make_transfer(foreign_item_hash, "Other.Movie.2024.1080p.WEB-DL-GRP"),
            ]),
            save_root: dir.path().join("downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend).await;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_download_category: "tv-sonarr".into(),
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );

        for (id, kind, title, meta) in [
            (
                "sonarr:371980",
                MediaKind::Tv,
                "Severance",
                json!({ "sonarr_id": 15, "tvdb_id": 371980 }),
            ),
            (
                "sonarr:999999",
                MediaKind::Tv,
                "Foreign Show",
                json!({ "sonarr_id": 99, "tvdb_id": 999999 }),
            ),
            (
                "radarr:550",
                MediaKind::Movie,
                "Fight Club",
                json!({ "tmdb_id": 550 }),
            ),
        ] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind,
                title: title.into(),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: dir.path().join(id),
                status: "wanted".into(),
                metadata_json: meta,
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let explicit_ep = CatalogNode {
            id: "sonarr:371980:s02e01".into(),
            catalog_item_id: "sonarr:371980".into(),
            parent_node_id: Some("sonarr:371980:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(1),
            title: "Explicit Ep".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "sonarr_episode_id": 1001 }),
            created_at: now,
            updated_at: now,
        };
        let native_ep = CatalogNode {
            id: "sonarr:371980:s02e02".into(),
            catalog_item_id: "sonarr:371980".into(),
            parent_node_id: Some("sonarr:371980:s02".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2),
            secondary_index: Some(2),
            title: "Native Ep".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let foreign_ep = CatalogNode {
            id: "sonarr:999999:s01e01".into(),
            catalog_item_id: "sonarr:999999".into(),
            parent_node_id: Some("sonarr:999999:s01".into()),
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Foreign Ep".into(),
            monitored: true,
            air_or_release_at: Some(now - Duration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({ "sonarr_episode_id": 2002 }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(&[explicit_ep.clone(), native_ep.clone(), foreign_ep])
            .await?;

        for (id, hash, item_id, node_id) in [
            (
                "tb-explicit",
                explicit_hash,
                "sonarr:371980",
                "sonarr:371980:s02e01",
            ),
            (
                "tb-native",
                native_hash,
                "sonarr:371980",
                "sonarr:371980:s02e02",
            ),
            (
                "tb-cross-series",
                cross_series_hash,
                "sonarr:371980",
                "sonarr:999999:s01e01",
            ),
            (
                "tb-foreign-item",
                foreign_item_hash,
                "radarr:550",
                "sonarr:999999:s01e01",
            ),
        ] {
            db.upsert_transfer_binding(&TransferBinding {
                id: id.into(),
                info_hash: hash.into(),
                catalog_item_id: item_id.into(),
                node_ids: vec![node_id.into()],
                indexer_id: None,
                release_title: id.into(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let queue = mgr.sonarr_compat_queue().await?;
        let records = queue["records"].as_array().expect("queue records array");
        assert_eq!(records.len(), 4);
        let by_hash: HashMap<&str, &Value> = records
            .iter()
            .map(|r| (r["downloadId"].as_str().unwrap(), r))
            .collect();

        let explicit_key = explicit_hash.to_ascii_uppercase();
        let native_key = native_hash.to_ascii_uppercase();
        let cross_series_key = cross_series_hash.to_ascii_uppercase();
        let foreign_item_key = foreign_item_hash.to_ascii_uppercase();

        assert_eq!(by_hash[explicit_key.as_str()]["seriesId"], json!(15));
        assert_eq!(
            by_hash[explicit_key.as_str()]["episodeId"],
            json!(sonarr_compat_episode_id(&explicit_ep))
        );
        assert_eq!(by_hash[explicit_key.as_str()]["episodeId"], json!(1001));

        assert_eq!(by_hash[native_key.as_str()]["seriesId"], json!(15));
        assert_eq!(
            by_hash[native_key.as_str()]["episodeId"],
            json!(sonarr_compat_episode_id(&native_ep))
        );
        assert_eq!(
            by_hash[native_key.as_str()]["episodeId"],
            json!(deterministic_compat_id("sonarr:371980:s02e02", 100_000_000))
        );

        assert_eq!(by_hash[cross_series_key.as_str()]["seriesId"], json!(15));
        assert_eq!(by_hash[cross_series_key.as_str()]["episodeId"], Value::Null);

        assert_eq!(by_hash[foreign_item_key.as_str()]["seriesId"], Value::Null);
        assert_eq!(by_hash[foreign_item_key.as_str()]["episodeId"], Value::Null);

        Ok(())
    }

    #[test]
    fn tv_remake_year_disambiguates_and_preserves_yearless_and_daily() {
        let now = Utc::now();
        let make_series = |id: &str, title: &str, year: u16, tvdb: u64, stype: &str| CatalogItem {
            id: id.into(),
            kind: MediaKind::Tv,
            title: title.into(),
            year: Some(year),
            external_id: Some(format!("tvdb:{tvdb}")),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from(format!("/tv/{title} ({year})")),
            status: "continuing".into(),
            metadata_json: json!({
                "tvdb_id": tvdb,
                "series_type": stype,
                "runtime": 45
            }),
            created_at: now,
            updated_at: now,
        };
        let bsg_1978 = make_series("bsg-1978", "Battlestar Galactica", 1978, 71173, "standard");
        let bsg_2004 = make_series("bsg-2004", "Battlestar Galactica", 2004, 73545, "standard");
        let night_ferry = make_series("nf-2020", "Night Ferry", 2020, 390001, "standard");
        let daily_show = make_series("tds-1996", "The Daily Show", 1996, 71256, "daily");

        let make_ep = |item: &CatalogItem, s: i32, e: i32, air: DateTime<Utc>| CatalogNode {
            id: format!("{}:s{s:02}e{e:02}", item.id),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(s),
            secondary_index: Some(e),
            title: "Pilot".into(),
            monitored: true,
            air_or_release_at: Some(air),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        let make_cand = |title: &str, tvdb_id: Option<u64>| ReleaseCandidate {
            id: "c1".into(),
            indexer_id: "btn".into(),
            indexer_name: "BTN".into(),
            title: title.into(),
            download_url: "magnet:?xt=urn:btih:1234567890abcdef1234567890abcdef12345678".into(),
            info_hash: Some("1234567890abcdef1234567890abcdef12345678".into()),
            size_bytes: 1_500_000_000,
            seeders: Some(25),
            leechers: Some(1),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: Some(now - Duration::hours(48)),
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };

        let profile = ArrQualityProfile::preset("default", MediaKind::Tv);
        let delay = DelayProfile {
            id: "tv-delay".into(),
            name: "TV Delay".into(),
            kind: MediaKind::Tv,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "torrent".into(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 0,
            order: 1,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        };

        // 1978 release matches 1978 series ONLY and rejects 2004 remake.
        let c1978 = make_cand(
            "Battlestar.Galactica.1978.S01E01.1080p.WEB-DL.x264-NTb",
            None,
        );
        let d_78_on_78 = SonarrDomain::evaluate_sonarr_candidates(
            &bsg_1978,
            &[make_ep(&bsg_1978, 1, 1, now - Duration::days(30))],
            None,
            std::slice::from_ref(&c1978),
            &profile,
            &[],
            &delay,
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            true,
        );
        assert!(d_78_on_78[0].title_matched);
        assert!(d_78_on_78[0].decision.approved);

        let d_78_on_04 = SonarrDomain::evaluate_sonarr_candidates(
            &bsg_2004,
            &[make_ep(&bsg_2004, 1, 1, now - Duration::days(30))],
            None,
            &[c1978],
            &profile,
            &[],
            &delay,
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            true,
        );
        assert!(!d_78_on_04[0].title_matched);
        assert!(!d_78_on_04[0].decision.approved);

        // 2004 release matches 2004 series ONLY and rejects 1978 original.
        let c2004 = make_cand(
            "Battlestar Galactica (2004) S01E01 1080p WEB-DL x265-NTb",
            None,
        );
        let d_04_on_04 = SonarrDomain::evaluate_sonarr_candidates(
            &bsg_2004,
            &[make_ep(&bsg_2004, 1, 1, now - Duration::days(30))],
            None,
            std::slice::from_ref(&c2004),
            &profile,
            &[],
            &delay,
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            true,
        );
        assert!(d_04_on_04[0].title_matched);
        assert!(d_04_on_04[0].decision.approved);

        let d_04_on_78 = SonarrDomain::evaluate_sonarr_candidates(
            &bsg_1978,
            &[make_ep(&bsg_1978, 1, 1, now - Duration::days(30))],
            None,
            &[c2004],
            &profile,
            &[],
            &delay,
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            true,
        );
        assert!(!d_04_on_78[0].title_matched);
        assert!(!d_04_on_78[0].decision.approved);

        // Yearless release still matches normally (never confused by 1080p/x264).
        let c_yearless = make_cand("Night.Ferry.S01E01.1080p.WEB-DL.x264-GRP", None);
        let parsed_yl = parse_episode_title(&c_yearless.title);
        assert!(tv_series_matches_title(
            &parsed_yl,
            None,
            &night_ferry,
            &SonarrSeriesMeta::from_catalog_item(&night_ferry),
            &[],
        ));

        // Daily air-date release is NOT confused with a remake year against series premiere 1996.
        let c_daily = make_cand("The.Daily.Show.2024.10.15.1080p.WEB-DL-GRP", None);
        let parsed_daily = parse_episode_title(&c_daily.title);
        assert!(tv_series_matches_title(
            &parsed_daily,
            None,
            &daily_show,
            &SonarrSeriesMeta::from_catalog_item(&daily_show),
            &[],
        ));

        // Explicit tvdb_id match overrides year mismatch.
        let c_tvdb = make_cand("Battlestar.Galactica.1978.S01E01.1080p.WEB-DL", Some(73545));
        let parsed_tvdb = parse_episode_title(&c_tvdb.title);
        assert!(tv_series_matches_title(
            &parsed_tvdb,
            c_tvdb.tvdb_id,
            &bsg_2004,
            &SonarrSeriesMeta::from_catalog_item(&bsg_2004),
            &[],
        ));
    }

    #[tokio::test]
    async fn sonarr_compat_missing_episode_search_and_guarded_live_rename_series() -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root)?;
        let now = Utc::now();
        let pub_date = (now - Duration::hours(24)).to_rfc2822();
        let rss_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Missing.Show.S01E01.1080p.WEB-DL.DDP5.1.H.264-NTb</title>
      <guid>miss-ep-1</guid>
      <pubDate>{pub_date}</pubDate>
      <link>magnet:?xt=urn:btih:abababababababababababababababababababab</link>
      <enclosure url="magnet:?xt=urn:btih:abababababababababababababababababababab" length="1500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25"/>
      <torznab:attr name="tvdbid" value="444001"/>
    </item>
  </channel>
</rss>"#
        );
        let app = Router::new().route("/api", get(move || async move { rss_xml.clone() }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory()?;
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let mut rx_ev = events.subscribe();
        let idx = IndexerConfig {
            id: "btn".into(),
            name: "BTN".into(),
            kind: IndexerKind::Torznab,
            url: format!("http://{addr}/api"),
            api_key: Some(SecretString::new("btn-key")),
            enabled: true,
            requests_per_minute: 120,
            burst: 30,
            categories: vec![5000],
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_download_category: "tv".into(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
            router,
            events,
        );

        let series_dir = tv_root.join("Missing Show");
        std::fs::create_dir_all(&series_dir)?;
        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:444001".into(),
            kind: MediaKind::Tv,
            title: "Missing Show".into(),
            year: Some(2024),
            external_id: Some("tvdb:444001".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: series_dir.clone(),
            status: "continuing".into(),
            metadata_json: json!({ "tvdb_id": 444001, "sonarr_id": 444001, "season_folder": true }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: "sonarr:444001:s01e01".into(),
                catalog_item_id: "sonarr:444001".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Pilot".into(),
                monitored: true,
                air_or_release_at: Some(now - Duration::days(3)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({ "sonarr_episode_id": 88001 }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "sonarr:444001:s01e02".into(),
                catalog_item_id: "sonarr:444001".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(2),
                title: "Second".into(),
                monitored: true,
                air_or_release_at: Some(now - Duration::days(2)),
                status: NodeStatus::Available,
                cutoff_met: true,
                domain_meta: json!({ "sonarr_episode_id": 88002, "episode_file_id": "mf-ren-1" }),
                created_at: now,
                updated_at: now,
            },
        ])
        .await?;

        // Respects lock_runtime_mutations on MissingEpisodeSearch.
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: false,
            allow_movies_in_shadow: false,
        });
        assert!(matches!(
            mgr.arr_compat_command_execute("sonarr", json!({ "name": "MissingEpisodeSearch" }))
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Sonarr background searches share the official-channel hold with TV repairs.
        mgr.set_mutation_policy(monarr_core::config::MutationPolicy::default());
        let mut linked = db.get_catalog_item("sonarr:444001").await?.unwrap();
        linked.metadata_json["network"] = json!("YouTube");
        db.upsert_catalog_item(&linked).await?;
        let mut cfg = mgr.media_cfg();
        cfg.youtube_tv_auto_download = true;
        mgr.update_media_config(cfg.clone());
        let held = mgr
            .sonarr_compat_search_item_with_intent(
                &linked.id,
                Some("sonarr:444001:s01e01".into()),
                IndexerSearchIntent::BacklogHunt,
            )
            .await?;
        assert_eq!(held["grabbed"], false);
        assert_eq!(held["deferred"], true);
        assert!(backend.list_transfers().await?.is_empty());

        // With official mode off, MissingEpisodeSearch still grabs S01E01.
        cfg.youtube_tv_auto_download = false;
        mgr.update_media_config(cfg);
        let search_cmd = mgr
            .arr_compat_command_execute(
                "sonarr",
                json!({ "name": "MissingEpisodeSearch", "seriesId": 444001 }),
            )
            .await?;
        assert_eq!(search_cmd["status"], "completed");
        assert_eq!(search_cmd["result"], "successful");
        assert_eq!(search_cmd["monarrResult"]["results"][0]["grabbed"], true);
        assert_eq!(backend.list_transfers().await?.len(), 1);

        // Guarded live RenameSeries with explicit dryRun=false renames episode file + sidecar.
        let raw_ep = series_dir.join("raw-ep-s01e02.mkv");
        let raw_sub = series_dir.join("raw-ep-s01e02.en.srt");
        std::fs::write(&raw_ep, b"video-bytes")?;
        std::fs::write(&raw_sub, b"sub-bytes")?;
        let raw_id = StorageEngine::inspect_file(&raw_ep)?;
        db.insert_media_file(&MediaFileEntry {
            id: "mf-ren-1".into(),
            catalog_item_id: "sonarr:444001".into(),
            path: raw_ep.clone(),
            size_bytes: raw_id.size_bytes,
            dev: raw_id.dev,
            ino: raw_id.ino,
            quality_label: "WEBDL-1080p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: "mf-ren-1".into(),
            node_ids: vec!["sonarr:444001:s01e02".into()],
            quality_json: serde_json::to_value(QualityModel {
                quality: ArrQuality::Webdl1080p,
                ..Default::default()
            })
            .unwrap(),
            custom_formats_json: json!([]),
            release_group: Some("NTb".into()),
            scene_name: Some("Missing.Show.S01E02.1080p.WEB-DL-NTb".into()),
            edition: None,
            languages_json: json!(["English"]),
            original_file_path: None,
            updated_at: now,
        })
        .await?;

        let rename_cmd = mgr
            .arr_compat_command_execute(
                "sonarr",
                json!({ "name": "RenameSeries", "seriesId": 444001, "dryRun": false }),
            )
            .await?;
        assert_eq!(rename_cmd["status"], "completed");
        assert_eq!(rename_cmd["result"], "successful");
        let renamed_rows = rename_cmd["monarrResult"]["results"][0]["renamed"]
            .as_array()
            .unwrap();
        assert_eq!(renamed_rows.len(), 1);
        let new_path = PathBuf::from(renamed_rows[0]["to"].as_str().unwrap());
        assert!(!raw_ep.exists());
        assert!(!raw_sub.exists());
        assert!(new_path.exists());
        let expected_sub = new_path.with_file_name(format!(
            "{}.en.srt",
            new_path.file_stem().unwrap().to_str().unwrap()
        ));
        assert!(
            expected_sub.exists(),
            "sidecar subtitle must rename alongside video"
        );

        let mut saw_renamed = false;
        while let Ok(ev) = rx_ev.try_recv() {
            if matches!(ev, MonarrEvent::FileRenamed { .. }) {
                saw_renamed = true;
            }
        }
        assert!(
            saw_renamed,
            "RenameSeries must emit MonarrEvent::FileRenamed"
        );

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn sonarr_compat_episode_file_update_batch_persists_across_reopen_recomputes_cutoff_and_enforces_atomicity(
    ) -> Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join("sonarr_ep_update.db");
        let tv_root = dir.path().join("tv");
        let series_dir = tv_root.join("Signal Harbor");
        let s01_dir = series_dir.join("Season 01");
        std::fs::create_dir_all(&s01_dir)?;
        let f1_path = s01_dir.join("Signal Harbor - S01E01.mkv");
        let f2_path = s01_dir.join("Signal Harbor - S01E02.mkv");
        let b1 = b"episode-one-payload";
        let b2 = b"episode-two-payload-longer";
        std::fs::write(&f1_path, b1)?;
        std::fs::write(&f2_path, b2)?;
        let id1 = StorageEngine::inspect_file(&f1_path)?;
        let id2 = StorageEngine::inspect_file(&f2_path)?;

        let build_mgr = |db: Database| -> Result<MediaManager> {
            let events = EventBus::default();
            Ok(MediaManager::new(
                MediaConfig {
                    tv_root: tv_root.clone(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db, events.clone())?,
                TransferRouter::new(ExternalClientsConfig::default()),
                events,
            ))
        };

        let db = Database::open(&db_path)?;
        let mgr = build_mgr(db.clone())?;
        let now = Utc::now();

        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:555001".into(),
            kind: MediaKind::Tv,
            title: "Signal Harbor".into(),
            year: Some(2025),
            external_id: Some("tvdb:555001".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: series_dir.clone(),
            status: "continuing".into(),
            metadata_json: json!({ "tvdb_id": 555001 }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let ep1 = CatalogNode {
            id: "sonarr:555001:s01e01".into(),
            catalog_item_id: "sonarr:555001".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Pilot".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({ "episode_file_id": "mf-ep-1" }),
            created_at: now,
            updated_at: now,
        };
        let ep2 = CatalogNode {
            id: "sonarr:555001:s01e02".into(),
            catalog_item_id: "sonarr:555001".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Harbor".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: false,
            domain_meta: json!({ "episode_file_id": "mf-ep-2" }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(&[ep1.clone(), ep2.clone()])
            .await?;

        let mf1 = MediaFileEntry {
            id: "mf-ep-1".into(),
            catalog_item_id: "sonarr:555001".into(),
            path: f1_path.clone(),
            size_bytes: id1.size_bytes,
            dev: id1.dev,
            ino: id1.ino,
            quality_label: "WEBDL-720p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        };
        let mf2 = MediaFileEntry {
            id: "mf-ep-2".into(),
            catalog_item_id: "sonarr:555001".into(),
            path: f2_path.clone(),
            size_bytes: id2.size_bytes,
            dev: id2.dev,
            ino: id2.ino,
            quality_label: "WEBDL-720p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        };
        db.insert_media_file(&mf1).await?;
        db.insert_media_file(&mf2).await?;
        for (mf_id, nid) in [("mf-ep-1", &ep1.id), ("mf-ep-2", &ep2.id)] {
            db.upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: mf_id.into(),
                node_ids: vec![nid.clone()],
                quality_json: serde_json::to_value(QualityModel {
                    quality: ArrQuality::Webdl720p,
                    ..Default::default()
                })
                .unwrap(),
                custom_formats_json: json!([]),
                release_group: Some("OLD".into()),
                scene_name: Some("Signal.Harbor.S01.720p-OLD".into()),
                edition: None,
                languages_json: json!([{ "id": 1, "name": "English" }]),
                original_file_path: None,
                updated_at: now,
            })
            .await?;
        }
        let fid1 = sonarr_compat_episode_file_id(&mf1);
        let fid2 = sonarr_compat_episode_file_id(&mf2);

        // Fail-closed validation: reject path/size/seriesId/seasonNumber tampering and bad strings.
        assert!(matches!(
            mgr.sonarr_compat_episode_file_update_batch(vec![(
                fid1,
                json!({ "path": "/tmp/tampered.mkv" })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.sonarr_compat_episode_file_update_batch(vec![(fid1, json!({ "size": 999u64 }))])
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.sonarr_compat_episode_file_update_batch(vec![(fid1, json!({ "seasonNumber": 9 }))])
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            mgr.sonarr_compat_episode_file_update_batch(vec![(
                fid1,
                json!({ "sceneName": "bad\ncontrol" })
            )])
            .await,
            Err(MonarrError::Parse(_))
        ));

        // Atomic batch rollback: valid fid1 + missing id leaves fid1 untouched.
        assert!(matches!(
            mgr.sonarr_compat_episode_file_update_batch(vec![
                (fid1, json!({ "releaseGroup": "ROLLED_BACK" })),
                (999999999, json!({ "releaseGroup": "MISSING" })),
            ])
            .await,
            Err(MonarrError::NotFound(_))
        ));
        let unchanged = mgr
            .sonarr_compat_episode_files(None, Some(vec![fid1]))
            .await?;
        assert_eq!(unchanged[0]["releaseGroup"], "OLD");

        // Single update upgrades quality to Bluray-1080p, recomputing cutoff_met=true on ep1.
        let single = mgr
            .sonarr_compat_episode_file_update_batch(vec![(
                fid1,
                json!({
                    "id": fid1,
                    "path": f1_path.to_string_lossy(),
                    "size": id1.size_bytes,
                    "seasonNumber": 1,
                    "quality": {
                        "quality": { "id": 7, "name": "Bluray-1080p" },
                        "revision": { "version": 2, "real": 0, "isRepack": true }
                    },
                    "languages": [{ "id": 8, "name": "Japanese" }],
                    "releaseGroup": "FLUX",
                    "sceneName": "Signal.Harbor.S01E01.1080p.BluRay-FLUX"
                }),
            )])
            .await?;
        assert_eq!(single.len(), 1);
        assert_eq!(single[0]["quality"]["quality"]["id"], 7);
        assert_eq!(single[0]["releaseGroup"], "FLUX");
        assert_eq!(single[0]["languages"][0]["name"], "Japanese");
        assert_eq!(single[0]["qualityCutoffNotMet"], false);

        // Bulk update across both episode files.
        let bulk = mgr
            .sonarr_compat_episode_file_update_batch(vec![
                (fid1, json!({ "releaseGroup": "NTb" })),
                (
                    fid2,
                    json!({
                        "quality": { "quality": { "id": 3, "name": "WEBDL-1080p" } },
                        "releaseGroup": "NTb",
                        "sceneName": "Signal.Harbor.S01E02.1080p.WEB-DL-NTb"
                    }),
                ),
            ])
            .await?;
        assert_eq!(bulk.len(), 2);

        // Zero physical file moves or content changes.
        assert_eq!(std::fs::read(&f1_path)?, b1.as_slice());
        assert_eq!(std::fs::read(&f2_path)?, b2.as_slice());

        // Close and reopen SQLite Database -> updated metadata & cutoff_met persist cleanly.
        drop(mgr);
        drop(db);
        let db2 = Database::open(&db_path)?;
        let mgr2 = build_mgr(db2.clone())?;
        let readback = mgr2
            .sonarr_compat_episode_files(None, Some(vec![fid1, fid2]))
            .await?;
        assert_eq!(readback.len(), 2);
        let r1 = readback.iter().find(|v| v["id"] == fid1).unwrap();
        let r2 = readback.iter().find(|v| v["id"] == fid2).unwrap();
        assert_eq!(r1["releaseGroup"], "NTb");
        assert_eq!(r1["quality"]["quality"]["id"], 7);
        assert_eq!(r1["languages"][0]["name"], "Japanese");
        assert_eq!(r1["qualityCutoffNotMet"], false);
        assert_eq!(r2["releaseGroup"], "NTb");
        assert_eq!(r2["quality"]["quality"]["id"], 3);
        let nodes_after = db2.list_catalog_nodes("sonarr:555001").await?;
        let ep1_after = nodes_after.iter().find(|n| n.id == ep1.id).unwrap();
        assert!(ep1_after.cutoff_met);
        Ok(())
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn w07_exit_tv_hunt_preserves_deferred_targets_without_cooldown_burn() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/api", listener.local_addr()?);
        let beta_release = Arc::new(Mutex::new(Some(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
            <item><title>Show.Beta.S01E01.1080p.WEB-DL-GRP</title><guid>beta</guid>
            <link>{url}/beta.torrent</link>
            <enclosure url="{url}/beta.torrent" length="1500000000" type="application/x-bittorrent"/>
            <torznab:attr name="seeders" value="15"/></item></channel></rss>"#
        ))));
        let seen_tvdb = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_r = Arc::clone(&seen_tvdb);
        let app = Router::new().route(
            "/api",
            get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let log = Arc::clone(&seen_r);
                    let beta = Arc::clone(&beta_release);
                    async move {
                        if let Some(id) = q.get("tvdbid") {
                            log.lock().unwrap().push(id.clone());
                            if id == "8102" {
                                if let Some(release) = beta.lock().unwrap().take() {
                                    return release;
                                }
                            }
                        }
                        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#.to_owned()
                    }
                },
            ),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir()?;
        let db_path = dir.path().join("tv_w07_defer.db");
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root)?;
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let build_mgr = || -> Result<(Database, MediaManager)> {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let indexers = IndexerHub::from_configs(
                &[IndexerConfig {
                    id: "tv-w07-idx".into(),
                    name: "TV W07".into(),
                    kind: IndexerKind::Torznab,
                    url: url.clone(),
                    enabled: true,
                    categories: vec![5000],
                    requests_per_minute: 600,
                    burst: 20,
                    max_queries_per_hour: Some(3),
                    interactive_reserve: Some(2),
                    hunt_enabled: true,
                    ..Default::default()
                }],
                db.clone(),
                events.clone(),
            )?;
            let mgr = MediaManager::new(
                MediaConfig {
                    tv_root: tv_root.clone(),
                    tv_automation_enabled: true,
                    tv_automation_dry_run: false,
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                indexers,
                router.clone(),
                events,
            );
            Ok((db, mgr))
        };

        let now = Utc::now();
        {
            let (db, mgr) = build_mgr()?;
            for (item_id, sid, tvdb, title) in [
                ("tv-a", 8101u64, 8101u64, "Show Alpha"),
                ("tv-b", 8102u64, 8102u64, "Show Beta"),
            ] {
                let rdir = tv_root.join(title);
                std::fs::create_dir_all(&rdir)?;
                db.upsert_catalog_item(&CatalogItem {
                    id: item_id.into(),
                    kind: MediaKind::Tv,
                    title: title.into(),
                    year: Some(2024),
                    external_id: Some(format!("tvdb:{tvdb}")),
                    monitored: true,
                    quality_profile: "HD-1080p".into(),
                    root_path: rdir,
                    status: "wanted".into(),
                    metadata_json: json!({ "sonarr_id": sid, "tvdb_id": tvdb }),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
                db.upsert_catalog_node(&CatalogNode {
                    id: format!("{item_id}:s01e01"),
                    catalog_item_id: item_id.into(),
                    parent_node_id: Some(format!("{item_id}:s01")),
                    node_kind: CatalogNodeKind::Episode,
                    index_number: Some(1),
                    secondary_index: Some(1),
                    title: "Pilot".into(),
                    monitored: true,
                    air_or_release_at: Some(now - ChronoDuration::days(2)),
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
            }

            // Cycle 1 (cap=3, reserve=2): tv-a searches cleanly & enters 24h cooldown;
            // tv-b yields on reserve -> NO cooldown written for tv-b, persisted in tv.hunt.deferred.v1.
            let rep1 = mgr.run_tv_backlog_hunt(5, Some(false)).await?;
            assert_eq!(rep1.searched_count, 1, "{rep1:?}");
            assert!(
                rep1.errors.contains_key("tv-b:s01e01"),
                "expected tv-b deferred error, got {:?}",
                rep1.errors
            );
            assert!(db.get_kv("tv.hunt.false.tv-a:s01e01").await?.is_some());
            assert!(db.get_kv("tv.hunt.false.tv-b:s01e01").await?.is_none());
            assert!(db.get_kv("tv.hunt.deferred.v1").await?.is_some());
            assert_eq!(*seen_tvdb.lock().unwrap(), vec!["8101".to_string()]);

            reset_quota(&db).await?;
        }

        // The next search succeeds but spends the last background token.
        // The payload cannot be fetched yet, so the same episode must remain due.
        seen_tvdb.lock().unwrap().clear();
        {
            let (db, mgr) = build_mgr()?;
            let throttled = mgr.run_tv_backlog_hunt(5, Some(false)).await?;
            assert_eq!(throttled.searched_count, 1, "{throttled:?}");
            assert_eq!(throttled.grabbed_count, 0);
            assert!(
                throttled
                    .errors
                    .get("tv-b:s01e01")
                    .is_some_and(|e| e.starts_with("rate limited:")),
                "{throttled:?}"
            );
            assert_eq!(*seen_tvdb.lock().unwrap(), vec!["8102".to_string()]);
            assert!(db.get_kv("tv.hunt.false.tv-b:s01e01").await?.is_none());
            assert_eq!(
                db.get_kv("tv.hunt.deferred.v1").await?,
                Some(json!(["tv-b:s01e01"]))
            );
            reset_quota(&db).await?;
        }

        // Clear quota window before reopen to simulate quota recovery.
        async fn reset_quota(db: &Database) -> Result<()> {
            db.with_conn(|conn| {
                conn.execute(
                    "DELETE FROM kv_settings WHERE key LIKE 'quota.hourly.%'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
        }

        // After restart tv-b is searched again. This time there is no match.
        seen_tvdb.lock().unwrap().clear();
        let (db2, mgr2) = build_mgr()?;
        let rep2 = mgr2.run_tv_backlog_hunt(5, Some(false)).await?;
        assert_eq!(rep2.searched_count, 1, "{rep2:?}");
        assert!(rep2.errors.is_empty(), "{:?}", rep2.errors);
        assert_eq!(*seen_tvdb.lock().unwrap(), vec!["8102".to_string()]);
        assert!(db2.get_kv("tv.hunt.false.tv-b:s01e01").await?.is_some());
        assert!(db2.get_kv("tv.hunt.deferred.v1").await?.is_none());

        // Both tv-a and tv-b are skipped cleanly via persisted 24h cooldowns.
        let rep3 = mgr2.run_tv_backlog_hunt(5, Some(false)).await?;
        assert_eq!(rep3.skipped_cooldown, 2, "{rep3:?}");
        assert_eq!(rep3.searched_count, 0, "{rep3:?}");
        Ok(())
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn tv_backlog_hunt_skips_satisfied_720p_with_season_pack_bonus_and_upgrades_1080p(
    ) -> Result<()> {
        let dir = tempdir()?;
        let tv_root = dir.path().join("tv");
        let dl_root = dir.path().join("downloads");
        std::fs::create_dir_all(&tv_root)?;
        std::fs::create_dir_all(&dl_root)?;

        let seen_tvdb: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_tvdb);
        let app = Router::new().route(
            "/api",
            get(
                move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                    let log = Arc::clone(&seen_srv);
                    async move {
                        let tvdb = q.get("tvdbid").map(String::as_str).unwrap_or("");
                        if !tvdb.is_empty() {
                            log.lock().unwrap().push(tvdb.to_string());
                        }
                        let body = if tvdb == "9202" {
                            "<item><title>Show.Beta.S01.720p.AMZN.WEB-DL.DDP5.1.H.264-NTb</title>\
                             <guid>pack-9202</guid>\
                             <link>magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa</link>\
                             <enclosure url=\"magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\" length=\"1500000000\" type=\"application/x-bittorrent\" />\
                             <torznab:attr name=\"seeders\" value=\"15\"/>\
                             <torznab:attr name=\"infohash\" value=\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"/></item>"
                        } else {
                            ""
                        };
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                             <rss version=\"2.0\" xmlns:torznab=\"http://torznab.com/schemas/2015/feed\">\
                             <channel>{body}</channel></rss>"
                        )
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/api", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let backend = Arc::new(MockTvBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dl_root.clone(),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let db_path = dir.path().join("tv_season_pack_cf.db");
        let db = Database::open(&db_path)?;
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "fixture".into(),
                name: "Fixture".into(),
                kind: IndexerKind::Torznab,
                url,
                enabled: true,
                categories: vec![5000],
                requests_per_minute: 120,
                burst: 20,
                hunt_enabled: true,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )?;
        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: tv_root.clone(),
                tv_download_category: "tv-sonarr".into(),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            },
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );
        mgr.set_storage_media_roots(vec![tv_root.clone()]);

        let now = Utc::now();
        let mut profile = ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        profile.id = "tv:720p-first-pack".into();
        profile.name = "720p First Season Pack".into();
        profile.upgrade_allowed = true;
        profile.items = vec![
            monarr_scoring::QualityProfileItem {
                id: 1002,
                name: Some("WEB 1080p".into()),
                quality: None,
                items: vec![ArrQuality::Webrip1080p, ArrQuality::Webdl1080p],
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
            monarr_scoring::QualityProfileItem {
                id: 1001,
                name: Some("WEB 720p".into()),
                quality: None,
                items: vec![ArrQuality::Webrip720p, ArrQuality::Webdl720p],
                allowed: true,
                min_size: None,
                max_size: None,
                preferred_size: None,
            },
        ];
        profile.cutoff_id = 1001;
        profile.cutoff_format_score = 5000;
        profile.min_upgrade_format_score = 2000;
        profile.format_scores.insert("Season Pack".into(), 5000);
        profile.format_scores.insert("WEB Tier 01".into(), 1700);
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: profile.id.clone(),
            name: profile.name.clone(),
            kind: MediaKind::Tv,
            source_app: None,
            profile_json: json!(profile),
            updated_at: now,
        })
        .await?;
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: "tv:sp".into(),
            name: "Season Pack".into(),
            kind: MediaKind::Tv,
            include_when_renaming: false,
            updated_at: now,
            specs_json: json!([monarr_scoring::CustomFormatSpecification {
                name: "Season Pack".into(),
                required: true,
                negate: false,
                spec: monarr_scoring::CustomFormatSpecKind::ReleaseType {
                    release_type: monarr_scoring::ReleaseType::SeasonPack,
                },
            }]),
        })
        .await?;
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: "tv:wt1".into(),
            name: "WEB Tier 01".into(),
            kind: MediaKind::Tv,
            include_when_renaming: false,
            updated_at: now,
            specs_json: json!([monarr_scoring::CustomFormatSpecification {
                name: "NTb".into(),
                required: false,
                negate: false,
                spec: monarr_scoring::CustomFormatSpecKind::ReleaseGroup {
                    pattern: "^NTb$".into(),
                },
            }]),
        })
        .await?;

        for (id, sid, tvdb, title, file_rel) in [
            (
                "sonarr:9201",
                9201u64,
                9201u64,
                "Show Alpha",
                "Show.Alpha.S01E01.720p.WEB-DL-NTb",
            ),
            (
                "sonarr:9202",
                9202u64,
                9202u64,
                "Show Beta",
                "Show.Beta.S01E01.1080p.WEB-DL-NTb",
            ),
        ] {
            let rdir = tv_root.join(title);
            std::fs::create_dir_all(&rdir)?;
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Tv,
                title: title.into(),
                year: Some(2024),
                external_id: Some(format!("tvdb:{tvdb}")),
                monitored: true,
                quality_profile: profile.name.clone(),
                root_path: rdir,
                status: "available".into(),
                metadata_json: json!({ "sonarr_id": sid, "tvdb_id": tvdb }),
                created_at: now,
                updated_at: now,
            })
            .await?;
            db.upsert_catalog_node(&CatalogNode {
                id: format!("{id}:s01e01"),
                catalog_item_id: id.into(),
                parent_node_id: Some(format!("{id}:s01")),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Pilot".into(),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(10)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            let src = dl_root.join(format!("{file_rel}.mkv"));
            std::fs::write(&src, file_rel.as_bytes())?;
            mgr.import_file_for_item(id, &src, file_rel, None).await?;
        }

        let a_ep = db
            .list_catalog_nodes("sonarr:9201")
            .await?
            .into_iter()
            .next()
            .unwrap();
        assert!(a_ep.cutoff_met);
        let b_ep = db
            .list_catalog_nodes("sonarr:9202")
            .await?
            .into_iter()
            .next()
            .unwrap();
        assert!(!b_ep.cutoff_met);

        let rep = mgr.run_tv_backlog_hunt(5, Some(false)).await?;
        assert_eq!(rep.searched_count, 1, "{rep:?}");
        assert_eq!(rep.grabbed_count, 1, "{rep:?}");
        assert_eq!(*seen_tvdb.lock().unwrap(), vec!["9202".to_string()]);
        assert!(db
            .list_transfer_bindings_for_item("sonarr:9201")
            .await?
            .is_empty());
        let b_bindings = db.list_transfer_bindings_for_item("sonarr:9202").await?;
        assert_eq!(b_bindings.len(), 1);
        assert_eq!(b_bindings[0].grab_cf_score, 6700);
        server.abort();
        Ok(())
    }
}
