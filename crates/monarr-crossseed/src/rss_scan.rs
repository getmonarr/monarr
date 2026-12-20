use crate::matcher::{should_fetch_candidate, PreFetchCandidate, TriggerSource};
use crate::store::{self, CrossSeedRssSeenRow, CrossSeedSearchStateRow};
use crate::CrossSeedEngine;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    redact_embedded_urls, ExternalIdRef, ExternalIdScheme, IndexerSearchIntent, MediaKind,
    MonarrError, ReleaseCandidate, Result, SearchQuery, TransferBackend, DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_indexers::FanoutSearchReport;
use monarr_scoring::{normalize_search_title, parse_release};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub const DEFAULT_RSS_DEDUP_CAP: usize = 2048;
pub const MIN_PRODUCTION_SEARCH_CADENCE_SECS: u64 = 15;
pub const DATA_SEARCH_MIN_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub const RSS_SEEN_RETENTION_DAYS: u32 = 14;

/// Decoupled indexer source trait consumed by `CrossSeedEngine` so Stage 3 plugs
/// `IndexerHub` (`search_with_intent`, `download_torrent_bytes`, `recent_rss_items`,
/// `indexer_domains`) directly without cyclic dependencies or duplicate HTTP pools.
#[async_trait]
pub trait CrossSeedIndexerSource: Send + Sync {
    async fn search_with_intent(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
    ) -> Result<FanoutSearchReport>;

    async fn download_torrent_bytes(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>>;

    async fn download_torrent_bytes_with_intent(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
        _intent: IndexerSearchIntent,
    ) -> Result<Vec<u8>> {
        self.download_torrent_bytes(indexer_id, download_url, max_bytes)
            .await
    }

    async fn recent_rss_items(
        &self,
        indexer_id: Option<&str>,
        since: DateTime<Utc>,
    ) -> Result<Vec<ReleaseCandidate>>;

    async fn indexer_domains(&self) -> HashMap<String, String>;
}

/// Bounded in-memory LRU-like FIFO dedup cache capped at `2,048` keys (~0.25 MiB steady state).
#[derive(Debug)]
pub struct BoundedDedupSet {
    cap: usize,
    order: VecDeque<String>,
    set: HashSet<String>,
}

impl BoundedDedupSet {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            order: VecDeque::with_capacity(cap.min(256)),
            set: HashSet::with_capacity(cap.min(256)),
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.set.contains(key)
    }

    pub fn insert(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        while self.order.len() >= self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
        true
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }
}

impl Default for BoundedDedupSet {
    fn default() -> Self {
        Self::new(DEFAULT_RSS_DEDUP_CAP)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CrossSeedSearchMode {
    AllDue,
    Transfer { info_hash: String },
    DataDir { path: PathBuf },
}

impl Default for CrossSeedSearchMode {
    fn default() -> Self {
        Self::AllDue
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CrossSeedSearchRequest {
    pub mode: CrossSeedSearchMode,
    pub dry_run: Option<bool>,
    pub force_ignore_recent: bool,
    pub limit: Option<usize>,
    /// Internal test hook to bypass the 15s minimum sleep in deterministic unit tests.
    #[serde(skip)]
    pub skip_cadence_sleep: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CrossSeedSearchReport {
    pub run_id: String,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub targets_selected: usize,
    pub targets_skipped: usize,
    pub waiting_until: Option<DateTime<Utc>>,
    pub cancelled: bool,
    pub dry_run: bool,
    pub targets_discovered: usize,
    pub targets_searched: usize,
    pub quota_deferred: usize,
    pub candidates_evaluated: usize,
    pub pre_fetch_skipped: usize,
    pub matched_count: usize,
    pub injected_count: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CrossSeedRssSweepReport {
    pub dry_run: bool,
    pub items_seen: usize,
    pub dedup_skipped: usize,
    pub pre_fetch_skipped: usize,
    pub fetched_count: usize,
    pub matched_count: usize,
    pub injected_count: usize,
    pub errors: Vec<String>,
}

/// Never serialize private tracker URLs or torrent bytes. The server retains only
/// a bounded, short-lived copy for an explicit one-candidate confirmation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewedCandidate {
    pub id: String,
    pub name: String,
    pub tracker: String,
    pub partial: bool,
    pub expires_at: DateTime<Utc>,
}

pub(crate) struct Preview {
    summary: ReviewedCandidate,
    bytes: Vec<u8>,
    config: serde_json::Value,
    indexer: String,
    source_tracker: Option<String>,
}

fn policy_fingerprint(cfg: &CrossSeedConfig) -> Option<serde_json::Value> {
    let mut value = serde_json::to_value(cfg).ok()?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("dry_run");
    }
    Some(value)
}

impl CrossSeedEngine {
    pub(crate) async fn remember_preview(
        &self,
        bytes: Vec<u8>,
        report: &crate::CrossSeedMatchReport,
        cfg: &CrossSeedConfig,
        indexer: &str,
        target: &CrossSeedSearchStateRow,
    ) {
        const MEMORY_CAP: usize = 8 * 1024 * 1024;
        let Some(config) = policy_fingerprint(cfg) else {
            return;
        };
        if bytes.len() > MEMORY_CAP {
            return;
        }
        let mut previews = self.previews.lock().await;
        while previews.len() >= 32
            || previews.iter().map(|p| p.bytes.len()).sum::<usize>() + bytes.len() > MEMORY_CAP
        {
            previews.pop_front();
        }
        previews.push_back(Preview {
            summary: ReviewedCandidate {
                id: store::next_record_id(),
                name: report.candidate_name.clone(),
                tracker: report.tracker_domain.clone(),
                partial: report.partial_match,
                expires_at: Utc::now() + ChronoDuration::hours(1),
            },
            bytes,
            config,
            indexer: indexer.into(),
            source_tracker: target.source_tracker.clone(),
        });
    }

    pub(crate) async fn reviewed_candidates(&self) -> Vec<ReviewedCandidate> {
        let mut previews = self.previews.lock().await;
        previews.retain(|p| p.summary.expires_at > Utc::now());
        previews.iter().map(|p| p.summary.clone()).collect()
    }

    pub async fn apply_reviewed_candidate(&self, id: &str) -> Result<crate::CrossSeedMatchReport> {
        let _guard = self
            .batch_lock
            .try_lock()
            .map_err(|_| MonarrError::Policy("A cross-seed operation is already running".into()))?;
        let cfg = self.config_snapshot().await;
        if cfg.dry_run {
            return Err(MonarrError::Policy("Preview-only policy is active".into()));
        }
        let (preview_config, preview_indexer, preview_source_tracker) = {
            let previews = self.previews.lock().await;
            let p = previews
                .iter()
                .find(|p| p.summary.id == id && p.summary.expires_at > Utc::now())
                .ok_or_else(|| {
                    MonarrError::NotFound("Preview expired, evicted or already used".into())
                })?;
            (
                p.config.clone(),
                p.indexer.clone(),
                p.source_tracker.clone(),
            )
        };
        let source = self
            .indexer_source()
            .await
            .ok_or_else(|| MonarrError::Config("Indexer source unavailable".into()))?;
        let domains = source.indexer_domains().await;
        if policy_fingerprint(&cfg).as_ref() != Some(&preview_config)
            || !filter_indexer_ids_for_target(&cfg, preview_source_tracker.as_deref(), &domains)
                .contains(&preview_indexer)
        {
            return Err(MonarrError::Policy(
                "Search policy changed or source unavailable. Preview again.".into(),
            ));
        }
        let preview = {
            let mut previews = self.previews.lock().await;
            let pos = previews
                .iter()
                .position(|p| p.summary.id == id && p.summary.expires_at > Utc::now())
                .ok_or_else(|| {
                    MonarrError::NotFound("Preview expired, evicted or already used".into())
                })?;
            previews
                .remove(pos)
                .ok_or_else(|| MonarrError::NotFound("Preview is no longer available".into()))?
        };
        // Full verification, duplicate, ownership, write and client safeguards run again.
        let result = self
            .try_match_and_inject_with_source(&preview.bytes, false, TriggerSource::Search)
            .await?;
        if !result.injected {
            return Err(MonarrError::Policy(result.reason));
        }
        Ok(result)
    }
}

fn strip_media_extension(raw: &str) -> &str {
    for ext in [
        ".mkv", ".mp4", ".m4v", ".avi", ".ts", ".m2ts", ".iso", ".flac", ".mp3",
    ] {
        if raw.len() > ext.len() && raw[raw.len() - ext.len()..].eq_ignore_ascii_case(ext) {
            return &raw[..raw.len() - ext.len()];
        }
    }
    raw
}

fn is_single_episode_release(name: &str, file_count: usize) -> bool {
    if file_count > 1 {
        return false;
    }
    let parsed = parse_release(name);
    parsed.episode.is_some() && !parsed.is_season_pack
}

/// Synthesize precision-ordered `SearchQuery` variants (External IDs first, normalized release text second).
pub fn build_crossseed_queries(
    display_name: &str,
    external_ids: &[ExternalIdRef],
    is_season_pack: bool,
) -> Vec<SearchQuery> {
    let base_name = strip_media_extension(display_name.trim());
    let parsed = parse_release(base_name);
    let kind = if parsed.season.is_some() || parsed.episode.is_some() || parsed.is_season_pack {
        Some(MediaKind::Tv)
    } else if parsed.year.is_some() {
        Some(MediaKind::Movie)
    } else {
        None
    };

    let mut imdb_id: Option<String> = parsed.imdb_id.clone();
    let mut tmdb_id: Option<u64> = parsed.tmdb_id;
    let mut tvdb_id: Option<u64> = None;

    for ext in external_ids {
        match ext.scheme {
            ExternalIdScheme::Imdb if imdb_id.is_none() => {
                let v = ext.value.trim();
                if !v.is_empty() {
                    imdb_id = Some(if v.starts_with("tt") {
                        v.to_string()
                    } else {
                        format!("tt{v}")
                    });
                }
            }
            ExternalIdScheme::Tmdb if tmdb_id.is_none() => {
                tmdb_id = ext.value.trim().parse::<u64>().ok();
            }
            ExternalIdScheme::Tvdb if tvdb_id.is_none() => {
                tvdb_id = ext.value.trim().parse::<u64>().ok();
            }
            _ => {}
        }
    }

    let mut queries = Vec::with_capacity(2);
    if imdb_id.is_some() || tmdb_id.is_some() || tvdb_id.is_some() {
        queries.push(SearchQuery {
            text: None,
            kind,
            imdb_id,
            tmdb_id,
            tvdb_id,
            season: parsed.season,
            episode: if is_season_pack || parsed.is_season_pack {
                None
            } else {
                parsed.episode
            },
            year: parsed.year,
            season_pack: if is_season_pack || parsed.is_season_pack {
                Some(true)
            } else {
                None
            },
            limit: Some(25),
            ..Default::default()
        });
    }

    let mut text = normalize_search_title(base_name);
    if text.is_empty() {
        text = base_name.replace('.', " ");
    }
    if !text.is_empty() {
        queries.push(SearchQuery {
            text: Some(text),
            kind,
            season: parsed.season,
            episode: if is_season_pack || parsed.is_season_pack {
                None
            } else {
                parsed.episode
            },
            year: parsed.year,
            limit: Some(25),
            ..Default::default()
        });
    }

    queries
}

fn canonical_domain(raw: &str) -> String {
    crate::canonical_tracker_domain(raw)
}

pub fn filter_indexer_ids_for_target(
    cfg: &CrossSeedConfig,
    target_tracker: Option<&str>,
    domains_by_id: &HashMap<String, String>,
) -> Vec<String> {
    let source_dom = target_tracker
        .map(canonical_domain)
        .filter(|s| !s.is_empty());
    let base_ids: Vec<String> = if !cfg.indexer_ids.is_empty() {
        cfg.indexer_ids.clone()
    } else {
        domains_by_id.keys().cloned().collect()
    };

    if !cfg.exclude_same_tracker {
        return base_ids;
    }
    let Some(ref src) = source_dom else {
        return base_ids;
    };
    base_ids
        .into_iter()
        .filter(|id| {
            let Some(dom) = domains_by_id.get(id).map(|d| canonical_domain(d)) else {
                return true;
            };
            dom != *src && !dom.ends_with(&format!(".{src}")) && !src.ends_with(&format!(".{dom}"))
        })
        .collect()
}

pub fn is_quota_deferred_report(report: &FanoutSearchReport) -> bool {
    if !report.results.is_empty() || report.errors.is_empty() {
        return false;
    }
    report.errors.values().any(|msg| {
        let low = msg.to_ascii_lowercase();
        low.contains("interactive_reserve")
            || low.contains("hourly quota")
            || low.contains("quota exhausted")
            || low.contains("yielded")
    })
}

pub fn rss_dedup_key(cand: &ReleaseCandidate) -> String {
    if let Some(ref ih) = cand.info_hash {
        let clean = ih.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            return format!("{}:{clean}", cand.indexer_id);
        }
    }
    let seed = if !cand.id.trim().is_empty() {
        cand.id.trim()
    } else {
        cand.title.trim()
    };
    let hash = store::sha1_hex(seed.as_bytes());
    format!("{}:{hash}", cand.indexer_id)
}

/// Sync completed transfers + bounded `inode_index` data targets into `crossseed_search_state`.
pub async fn discover_search_targets(
    engine: &CrossSeedEngine,
    cfg: &CrossSeedConfig,
    data_roots: &[PathBuf],
) -> Result<usize> {
    let transfers = engine.transfers.list_transfers().await.unwrap_or_default();
    let mut rows: Vec<CrossSeedSearchStateRow> = Vec::new();
    let mut covered_paths: Vec<PathBuf> = Vec::new();
    let now = Utc::now();

    let roots = if cfg.data_dirs.is_empty() {
        data_roots.to_vec()
    } else {
        cfg.data_dirs.clone()
    };

    for t in &transfers {
        let local_save_path = if !t.instance_id.trim().is_empty() {
            engine
                .transfers
                .translate_remote_to_local_for_instance(Some(&t.instance_id), &t.save_path)
                .await
                .ok()
        } else {
            engine
                .transfers
                .translate_remote_to_local_for_instance(None, &t.save_path)
                .await
                .ok()
        };
        if let Some(local_save) = local_save_path {
            let trimmed_name = t.name.trim();
            let is_shared_root = roots.iter().any(|r| r == &local_save);
            if !trimmed_name.is_empty()
                && !trimmed_name.contains(['/', '\\'])
                && trimmed_name != "."
                && trimmed_name != ".."
            {
                let content_path =
                    if local_save.file_name().and_then(|n| n.to_str()) == Some(trimmed_name) {
                        local_save.clone()
                    } else {
                        local_save.join(trimmed_name)
                    };
                covered_paths.push(content_path);
            } else if !is_shared_root {
                covered_paths.push(local_save);
            }
        }
        if t.progress < 0.999 {
            continue;
        }
        let is_xseed = t
            .tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case("cross-seed"));
        if is_xseed && !cfg.duplicate_categories {
            continue;
        }
        if !cfg.include_single_episodes && is_single_episode_release(&t.name, t.files.len()) {
            continue;
        }
        let ih = t.info_hash.trim().to_ascii_lowercase();
        if ih.is_empty() {
            continue;
        }
        rows.push(CrossSeedSearchStateRow {
            subject_key: format!("tx:{ih}"),
            subject_kind: "transfer".to_string(),
            display_name: t.name.clone(),
            source_path: t.save_path.to_string_lossy().to_string(),
            source_tracker: t.tracker_domain.clone(),
            size_bytes: t.total_bytes,
            first_seen_at: t.completed_at.unwrap_or(t.added_at),
            last_searched_at: None,
            last_match_at: None,
            search_count: 0,
            match_count: 0,
            last_status: "pending".to_string(),
            last_error: None,
        });
    }

    if cfg.data_based_search {
        let data_limit = cfg.max_searches_per_cycle.clamp(25, 200);
        let data_targets = store::list_data_dirs_from_inodes(
            &engine.db,
            &roots,
            DATA_SEARCH_MIN_FILE_BYTES,
            data_limit,
            0,
        )
        .await?;
        for dt in data_targets {
            if covered_paths
                .iter()
                .any(|p| dt.source_path == *p || dt.source_path.starts_with(p))
            {
                continue;
            }
            if !cfg.include_single_episodes
                && is_single_episode_release(
                    &dt.display_name,
                    usize::from(dt.subject_kind == "data_file"),
                )
            {
                continue;
            }
            rows.push(CrossSeedSearchStateRow {
                subject_key: dt.subject_key,
                subject_kind: dt.subject_kind,
                display_name: dt.display_name,
                source_path: dt.source_path.to_string_lossy().to_string(),
                source_tracker: None,
                size_bytes: dt.size_bytes,
                first_seen_at: dt.modified_at.min(now),
                last_searched_at: None,
                last_match_at: None,
                search_count: 0,
                match_count: 0,
                last_status: "pending".to_string(),
                last_error: None,
            });
        }
    }

    let discovered = rows.len();
    store::upsert_crossseed_search_states_batch(&engine.db, &rows).await?;
    Ok(discovered)
}

async fn resolve_specific_targets(
    engine: &CrossSeedEngine,
    cfg: &CrossSeedConfig,
    req: &CrossSeedSearchRequest,
) -> Result<(usize, Vec<CrossSeedSearchStateRow>)> {
    let now = Utc::now();
    match &req.mode {
        CrossSeedSearchMode::AllDue => {
            let discovered = discover_search_targets(engine, cfg, &cfg.data_dirs).await?;
            let exclude_older_cutoff = cfg
                .exclude_older_secs
                .map(|secs| now - ChronoDuration::seconds(secs as i64));
            let recent_search_cutoff = if req.force_ignore_recent {
                now + ChronoDuration::seconds(60)
            } else {
                now - ChronoDuration::seconds(cfg.exclude_recent_search_secs as i64)
            };
            let limit = req
                .limit
                .unwrap_or(cfg.max_searches_per_cycle)
                .clamp(1, 250);
            let due = store::list_due_targets(
                &engine.db,
                exclude_older_cutoff,
                recent_search_cutoff,
                limit,
                cfg.dry_run || req.dry_run.unwrap_or(false),
            )
            .await?;
            Ok((discovered, due))
        }
        CrossSeedSearchMode::Transfer { info_hash } => {
            let ih = info_hash.trim().to_ascii_lowercase();
            let key = format!("tx:{ih}");
            let t = engine
                .transfers
                .get_transfer(&ih)
                .await?
                .ok_or_else(|| MonarrError::NotFound(format!("transfer '{ih}' not found")))?;
            let row = CrossSeedSearchStateRow {
                subject_key: key.clone(),
                subject_kind: "transfer".to_string(),
                display_name: t.name,
                source_path: t.save_path.to_string_lossy().to_string(),
                source_tracker: t.tracker_domain,
                size_bytes: t.total_bytes,
                first_seen_at: t.completed_at.unwrap_or(t.added_at),
                last_searched_at: None,
                last_match_at: None,
                search_count: 0,
                match_count: 0,
                last_status: "pending".to_string(),
                last_error: None,
            };
            store::upsert_crossseed_search_state(&engine.db, &row).await?;
            let stored = store::get_crossseed_search_state(&engine.db, &key)
                .await?
                .unwrap_or(row);
            Ok((1, vec![stored]))
        }
        CrossSeedSearchMode::DataDir { path } => {
            let _ = engine.storage.scan_root(path, false).await;
            let hash = store::sha1_hex(path.to_string_lossy().as_bytes());
            let key = format!("dir:{hash}");
            let display_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("data")
                .to_string();
            let row = CrossSeedSearchStateRow {
                subject_key: key.clone(),
                subject_kind: if path.is_dir() {
                    "data_dir".into()
                } else {
                    "data_file".into()
                },
                display_name,
                source_path: path.to_string_lossy().to_string(),
                source_tracker: None,
                size_bytes: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
                first_seen_at: now,
                last_searched_at: None,
                last_match_at: None,
                search_count: 0,
                match_count: 0,
                last_status: "pending".to_string(),
                last_error: None,
            };
            store::upsert_crossseed_search_state(&engine.db, &row).await?;
            let stored = store::get_crossseed_search_state(&engine.db, &key)
                .await?
                .unwrap_or(row);
            Ok((1, vec![stored]))
        }
    }
}

/// Run a proactive rate-limited cross-seed search cycle over due transfers and data dirs.
pub async fn run_proactive_search(
    engine: &CrossSeedEngine,
    req: CrossSeedSearchRequest,
    cancel: CancellationToken,
) -> Result<CrossSeedSearchReport> {
    let _guard = engine
        .batch_lock
        .try_lock()
        .map_err(|_| MonarrError::Policy("A cross-seed operation is already running".into()))?;
    let cfg = engine.config_snapshot().await;
    let mut report = CrossSeedSearchReport {
        dry_run: cfg.dry_run || req.dry_run.unwrap_or(false),
        run_id: store::next_record_id(),
        started_at: Some(Utc::now()),
        ..Default::default()
    };
    engine.status.write().await.latest_batch = Some(report.clone());
    let result = run_batch(engine, &req, &cfg, &mut report, &cancel).await;
    report.waiting_until = None;
    report.finished_at = Some(Utc::now());
    report.cancelled = cancel.is_cancelled();
    if let Err(e) = &result {
        report.errors.push(redact_embedded_urls(&e.to_string()));
    }
    engine.record_search_cycle(&report).await;
    result.map(|_| report)
}

async fn run_batch(
    engine: &CrossSeedEngine,
    req: &CrossSeedSearchRequest,
    cfg: &CrossSeedConfig,
    report: &mut CrossSeedSearchReport,
    cancel: &CancellationToken,
) -> Result<()> {
    let dry_run = report.dry_run;
    let Some(indexer_source) = engine.indexer_source().await else {
        return Err(MonarrError::Config(
            "CrossSeedIndexerSource is not configured on CrossSeedEngine".into(),
        ));
    };

    let (targets_discovered, targets) = resolve_specific_targets(engine, cfg, req).await?;
    let domains = indexer_source.indexer_domains().await;
    let cadence_secs = cfg
        .search_cadence_secs
        .max(MIN_PRODUCTION_SEARCH_CADENCE_SECS);

    report.targets_discovered = targets_discovered;
    report.targets_selected = targets.len();
    engine.status.write().await.latest_batch = Some(report.clone());

    for (idx, target) in targets.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        if idx > 0 && !req.skip_cadence_sleep {
            report.waiting_until = Some(Utc::now() + ChronoDuration::seconds(cadence_secs as i64));
            engine.status.write().await.latest_batch = Some(report.clone());
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(cadence_secs)) => {}
            }
        }

        report.waiting_until = None;
        engine.status.write().await.latest_batch = Some(report.clone());
        report.targets_searched += 1;
        let allowed_indexers =
            filter_indexer_ids_for_target(cfg, target.source_tracker.as_deref(), &domains);
        if (!cfg.indexer_ids.is_empty() || !domains.is_empty()) && allowed_indexers.is_empty() {
            report.targets_skipped += 1;
            if dry_run {
                store::mark_preview(&engine.db, &target.subject_key, "excluded", false).await?;
            } else {
                store::mark_crossseed_search_result(
                    &engine.db,
                    &target.subject_key,
                    "excluded",
                    0,
                    false,
                    None,
                )
                .await?;
            }
            continue;
        }

        let ext_ids = if let Some(tx_hash) = target.subject_key.strip_prefix("tx:") {
            store::list_external_ids_for_transfer(&engine.db, tx_hash)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let is_pack =
            target.subject_kind == "data_dir" || parse_release(&target.display_name).is_season_pack;
        let queries = build_crossseed_queries(&target.display_name, &ext_ids, is_pack);
        if queries.is_empty() {
            report.targets_skipped += 1;
            if dry_run {
                store::mark_preview(&engine.db, &target.subject_key, "excluded", false).await?;
            } else {
                store::mark_crossseed_search_result(
                    &engine.db,
                    &target.subject_key,
                    "excluded",
                    0,
                    false,
                    None,
                )
                .await?;
            }
            continue;
        }

        let mut target_matched = 0usize;
        let mut target_deferred = false;
        let mut target_err: Option<String> = None;
        let mut seen_cand_urls: HashSet<String> = HashSet::new();

        for mut query in queries {
            if !allowed_indexers.is_empty() {
                query.indexer_ids = allowed_indexers.clone();
            }
            let fanout = match indexer_source
                .search_with_intent(&query, IndexerSearchIntent::CrossSeed)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    let msg = redact_embedded_urls(&e.to_string());
                    target_err = Some(msg.clone());
                    report.errors.push(msg);
                    continue;
                }
            };

            if is_quota_deferred_report(&fanout) {
                target_deferred = true;
                report.quota_deferred += 1;
                break;
            }

            for error in fanout.errors.values() {
                let msg = redact_embedded_urls(error);
                target_err = Some(msg.clone());
                report.errors.push(msg);
            }
            let mut results = fanout.results;
            results.sort_by_key(|c| {
                c.info_hash
                    .as_deref()
                    .map_or(1u8, |h| if h.trim().len() == 64 { 2 } else { 0 })
            });

            for cand in results {
                if !seen_cand_urls.insert(cand.download_url.clone()) {
                    continue;
                }
                report.candidates_evaluated += 1;

                let cand_tracker = domains.get(&cand.indexer_id).map(String::as_str);
                let pre = should_fetch_candidate(
                    &engine.db,
                    &engine.transfers,
                    cfg,
                    &PreFetchCandidate {
                        info_hash: cand.info_hash.as_deref(),
                        title: &cand.title,
                        tracker_domain: cand_tracker,
                        size_bytes: cand.size_bytes,
                    },
                )
                .await?;
                if !pre.should_fetch {
                    report.pre_fetch_skipped += 1;
                    continue;
                }

                let bytes = match indexer_source
                    .download_torrent_bytes_with_intent(
                        Some(&cand.indexer_id),
                        &cand.download_url,
                        DEFAULT_MAX_TORRENT_BYTES,
                        IndexerSearchIntent::CrossSeed,
                    )
                    .await
                {
                    Ok(b) => b,
                    Err(e) => {
                        let msg = redact_embedded_urls(&e.to_string());
                        warn!(title = %cand.title, error = %msg, "cross-seed search torrent download failed");
                        target_err = Some(msg.clone());
                        report.errors.push(msg);
                        continue;
                    }
                };

                match engine
                    .try_match_and_inject_with_source(&bytes, dry_run, TriggerSource::Search)
                    .await
                {
                    Ok(match_rep) => {
                        if match_rep.piece_verified || match_rep.injected {
                            target_matched += 1;
                            report.matched_count += 1;
                            if dry_run && match_rep.piece_verified {
                                engine
                                    .remember_preview(
                                        bytes,
                                        &match_rep,
                                        cfg,
                                        &cand.indexer_id,
                                        target,
                                    )
                                    .await;
                            }
                            if match_rep.injected {
                                report.injected_count += 1;
                            }
                        }
                    }
                    Err(e) => {
                        let msg = redact_embedded_urls(&e.to_string());
                        target_err = Some(msg.clone());
                        report.errors.push(msg);
                    }
                }
            }

            if target_matched > 0 {
                break;
            }
        }

        let (status, advance) = if target_deferred {
            ("quota_deferred", false)
        } else if target_matched > 0 {
            ("matched", true)
        } else if target_err.is_some() {
            ("error", false)
        } else {
            ("no_match", true)
        };

        if dry_run {
            store::mark_preview(&engine.db, &target.subject_key, status, advance).await?;
        } else {
            store::mark_crossseed_search_result(
                &engine.db,
                &target.subject_key,
                status,
                target_matched,
                advance,
                target_err.as_deref(),
            )
            .await?;
        }
    }
    Ok(())
}

fn is_retryable_crossseed_error(err: &MonarrError) -> bool {
    match err {
        MonarrError::Network(_) | MonarrError::RateLimited { .. } => true,
        MonarrError::Policy(msg) => {
            let low = msg.to_ascii_lowercase();
            low.contains("already in-flight") || low.contains("timeout")
        }
        _ => false,
    }
}

/// Passive RSS matcher reading cached items from `CrossSeedIndexerSource::recent_rss_items`
/// (zero-double-poll against `RssRingCache`), deduplicating via bounded LRU + `crossseed_rss_seen`.
pub async fn run_rss_sweep(
    engine: &CrossSeedEngine,
    indexer_id: Option<&str>,
    since: DateTime<Utc>,
    dry_run_override: Option<bool>,
) -> Result<CrossSeedRssSweepReport> {
    let cfg = engine.config_snapshot().await;
    let dry_run = cfg.dry_run || dry_run_override.unwrap_or(false);
    let Some(indexer_source) = engine.indexer_source().await else {
        return Ok(CrossSeedRssSweepReport {
            dry_run,
            ..Default::default()
        });
    };

    let items = indexer_source.recent_rss_items(indexer_id, since).await?;
    let domains = indexer_source.indexer_domains().await;
    let mut report = CrossSeedRssSweepReport {
        dry_run,
        items_seen: items.len(),
        ..Default::default()
    };
    let mut seen_batch: Vec<CrossSeedRssSeenRow> = Vec::new();
    let now = Utc::now();

    for cand in items {
        let dedup_key = rss_dedup_key(&cand);
        {
            let lru = engine.rss_seen_lru.lock().await;
            if lru.contains(&dedup_key) {
                report.dedup_skipped += 1;
                continue;
            }
        }
        if store::has_crossseed_rss_seen(&engine.db, &dedup_key)
            .await
            .unwrap_or(false)
        {
            let mut lru = engine.rss_seen_lru.lock().await;
            lru.insert(dedup_key);
            report.dedup_skipped += 1;
            continue;
        }

        let cand_tracker = domains.get(&cand.indexer_id).map(String::as_str);
        let pre = should_fetch_candidate(
            &engine.db,
            &engine.transfers,
            &cfg,
            &PreFetchCandidate {
                info_hash: cand.info_hash.as_deref(),
                title: &cand.title,
                tracker_domain: cand_tracker,
                size_bytes: cand.size_bytes,
            },
        )
        .await?;

        if !pre.should_fetch {
            report.pre_fetch_skipped += 1;
            let outcome = if pre.reason.contains("already") {
                "duplicate"
            } else {
                "no_size_match"
            };
            if !dry_run {
                {
                    let mut lru = engine.rss_seen_lru.lock().await;
                    lru.insert(dedup_key.clone());
                }
                seen_batch.push(CrossSeedRssSeenRow {
                    dedup_key,
                    indexer_id: cand.indexer_id,
                    title: cand.title,
                    outcome: outcome.to_string(),
                    seen_at: now,
                });
            }
            continue;
        }

        report.fetched_count += 1;
        let bytes = match indexer_source
            .download_torrent_bytes_with_intent(
                Some(&cand.indexer_id),
                &cand.download_url,
                DEFAULT_MAX_TORRENT_BYTES,
                IndexerSearchIntent::CrossSeed,
            )
            .await
        {
            Ok(b) => b,
            Err(e) => {
                let retryable = is_retryable_crossseed_error(&e);
                let msg = redact_embedded_urls(&e.to_string());
                debug!(title = %cand.title, error = %msg, retryable, "rss cross-seed fetch failed");
                report.errors.push(msg);
                if !dry_run && !retryable {
                    seen_batch.push(CrossSeedRssSeenRow {
                        dedup_key: dedup_key.clone(),
                        indexer_id: cand.indexer_id,
                        title: cand.title,
                        outcome: "error".to_string(),
                        seen_at: now,
                    });
                    let mut lru = engine.rss_seen_lru.lock().await;
                    lru.insert(dedup_key);
                }
                continue;
            }
        };

        let mut retryable_err = false;
        let outcome = match engine
            .try_match_and_inject_with_source(&bytes, dry_run, TriggerSource::Rss)
            .await
        {
            Ok(match_rep) => {
                if match_rep.injected {
                    report.matched_count += 1;
                    report.injected_count += 1;
                    "injected"
                } else if match_rep.piece_verified {
                    report.matched_count += 1;
                    "dry_run_match"
                } else if match_rep.reason.contains("piece verification failed") {
                    "piece_mismatch"
                } else if match_rep.reason.contains("already") {
                    "duplicate"
                } else {
                    "no_size_match"
                }
            }
            Err(e) => {
                retryable_err = is_retryable_crossseed_error(&e);
                report.errors.push(redact_embedded_urls(&e.to_string()));
                "error"
            }
        };

        if !dry_run && !retryable_err {
            {
                let mut lru = engine.rss_seen_lru.lock().await;
                lru.insert(dedup_key.clone());
            }
            seen_batch.push(CrossSeedRssSeenRow {
                dedup_key,
                indexer_id: cand.indexer_id,
                title: cand.title,
                outcome: outcome.to_string(),
                seen_at: now,
            });
        }
    }

    if !dry_run && !seen_batch.is_empty() {
        let _ = store::record_crossseed_rss_seen_batch(
            &engine.db,
            &seen_batch,
            RSS_SEEN_RETENTION_DAYS,
        )
        .await;
    }

    engine.record_rss_sweep(&report).await;
    Ok(report)
}
