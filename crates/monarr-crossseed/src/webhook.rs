use crate::matcher::{should_fetch_candidate, PreFetchCandidate, TriggerSource};
use crate::rss_scan::{
    build_crossseed_queries, run_proactive_search, CrossSeedSearchMode, CrossSeedSearchReport,
    CrossSeedSearchRequest,
};
use crate::{canonical_tracker_domain, CrossSeedEngine, CrossSeedMatchReport};
use monarr_core::config::CrossSeedConfig;
use monarr_core::{
    redact_embedded_urls, IndexerSearchIntent, MonarrError, Result, SecretString,
    DEFAULT_MAX_TORRENT_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// Confine a caller-supplied webhook filesystem path strictly within configured `cfg.data_dirs`.
/// Fails closed (including on dry-run, empty allowlist, non-existent paths, or symlink escapes).
fn confine_webhook_path(raw: &Path, cfg: &CrossSeedConfig) -> Result<PathBuf> {
    if !raw.is_absolute()
        || raw
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(MonarrError::Policy(
            "webhook path rejected: must be an absolute path without parent traversal".into(),
        ));
    }
    if cfg.data_dirs.is_empty() {
        return Err(MonarrError::Policy(
            "webhook path rejected: crossseed.data_dirs is empty (no allowed roots configured)"
                .into(),
        ));
    }
    let canon_target = std::fs::canonicalize(raw).map_err(|_| {
        MonarrError::Policy(
            "webhook path rejected: target path does not exist or is unreadable".into(),
        )
    })?;
    for root in &cfg.data_dirs {
        let Ok(canon_root) = std::fs::canonicalize(root) else {
            continue;
        };
        if canon_target.starts_with(&canon_root) {
            return Ok(canon_target);
        }
    }
    Err(MonarrError::Policy(
        "webhook path rejected: path lies outside configured crossseed.data_dirs".into(),
    ))
}

/// Constant-time byte-slice comparison (fixed work over `max(a.len(), b.len())` with zero early return).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for idx in 0..max_len {
        let ba = a.get(idx).copied().unwrap_or(0);
        let bb = b.get(idx).copied().unwrap_or(0);
        diff |= ba ^ bb;
    }
    diff == 0
}

/// Validate a request's `X-Api-Key` / Bearer header or `?apikey=` query parameter against
/// `crossseed.webhook_secret` in constant time. Returns `false` if no secret is configured.
pub fn validate_webhook_secret(
    expected: Option<&SecretString>,
    header_token: Option<&str>,
    query_token: Option<&str>,
) -> bool {
    let Some(secret) = expected else {
        return false;
    };
    let expected_bytes = secret.expose_secret().as_bytes();
    if expected_bytes.is_empty() {
        return false;
    }
    let candidate = header_token
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
                .unwrap_or(s)
                .trim()
        })
        .or_else(|| query_token.map(str::trim).filter(|s| !s.is_empty()));
    let Some(provided) = candidate else {
        return false;
    };
    constant_time_eq(expected_bytes, provided.as_bytes())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArrWebhookFileRef {
    pub path: Option<String>,
    pub relative_path: Option<String>,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArrWebhookReleaseRef {
    #[serde(alias = "releaseTitle")]
    pub release_title: Option<String>,
    pub size: Option<u64>,
    pub indexer: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArrWebhookTitleRef {
    pub title: Option<String>,
    pub path: Option<String>,
}

/// Unified `/api/webhook` payload supporting qBittorrent `on_complete`, Sonarr/Radarr `Download`/`Grab`,
/// autobrr/Racer `cross_seed` actions, and legacy `cross-seed` webhook scripts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CrossSeedWebhookPayload {
    #[serde(alias = "infoHash", alias = "hash")]
    pub info_hash: Option<String>,
    pub name: Option<String>,
    #[serde(
        alias = "save_path",
        alias = "savePath",
        alias = "content_path",
        alias = "contentPath"
    )]
    pub path: Option<String>,
    pub category: Option<String>,
    pub tracker: Option<String>,
    #[serde(alias = "size")]
    pub size_bytes: Option<u64>,
    #[serde(alias = "downloadUrl")]
    pub download_url: Option<String>,
    #[serde(alias = "announceId")]
    pub announce_id: Option<String>,
    #[serde(alias = "includeSingleEpisodes")]
    pub include_single_episodes: Option<bool>,
    #[serde(alias = "dryRun")]
    pub dry_run: Option<bool>,
    // Sonarr / Radarr fields
    #[serde(alias = "eventType")]
    pub event_type: Option<String>,
    pub series: Option<ArrWebhookTitleRef>,
    pub movie: Option<ArrWebhookTitleRef>,
    #[serde(alias = "episodeFile")]
    pub episode_file: Option<ArrWebhookFileRef>,
    #[serde(alias = "movieFile")]
    pub movie_file: Option<ArrWebhookFileRef>,
    pub release: Option<ArrWebhookReleaseRef>,
}

/// Legacy `cross-seed` `/api/announce` payload.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CrossSeedAnnouncePayload {
    pub name: String,
    pub guid: Option<String>,
    #[serde(alias = "download_url", alias = "downloadUrl")]
    pub link: Option<String>,
    pub tracker: Option<String>,
    #[serde(alias = "size")]
    pub size_bytes: Option<u64>,
    #[serde(alias = "infoHash")]
    pub info_hash: Option<String>,
    #[serde(alias = "dryRun")]
    pub dry_run: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSeedWebhookResponse {
    pub accepted: bool,
    pub action: String,
    pub dry_run: bool,
    pub matched: usize,
    pub injected: usize,
    pub reports: Vec<CrossSeedMatchReport>,
    pub search_report: Option<CrossSeedSearchReport>,
    pub message: String,
}

/// Dispatch a `/api/webhook` payload in-process against `CrossSeedEngine`.
pub async fn dispatch_webhook(
    engine: &CrossSeedEngine,
    payload: CrossSeedWebhookPayload,
) -> Result<CrossSeedWebhookResponse> {
    let cfg = engine.config_snapshot().await;
    let dry_run = cfg.dry_run || payload.dry_run.unwrap_or(cfg.dry_run);

    let effective_url = payload
        .download_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            payload
                .announce_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|id| format!("irc://staged/{id}"))
        });

    let effective_name = payload
        .name
        .clone()
        .or_else(|| {
            payload
                .release
                .as_ref()
                .and_then(|r| r.release_title.clone())
        })
        .or_else(|| payload.movie.as_ref().and_then(|m| m.title.clone()))
        .or_else(|| payload.series.as_ref().and_then(|s| s.title.clone()))
        .unwrap_or_default();

    let effective_size = payload
        .size_bytes
        .or_else(|| payload.movie_file.as_ref().and_then(|f| f.size))
        .or_else(|| payload.episode_file.as_ref().and_then(|f| f.size))
        .or_else(|| payload.release.as_ref().and_then(|r| r.size))
        .unwrap_or(0);

    // 1. Direct announce / download URL trigger (autobrr / Racer / announce script)
    if let Some(url) = effective_url {
        let pre = should_fetch_candidate(
            &engine.db,
            &engine.transfers,
            &cfg,
            &PreFetchCandidate {
                info_hash: payload.info_hash.as_deref(),
                title: &effective_name,
                tracker_domain: payload.tracker.as_deref(),
                size_bytes: effective_size,
            },
        )
        .await?;
        if !pre.should_fetch {
            return Ok(CrossSeedWebhookResponse {
                accepted: true,
                action: "pre_fetch_skipped".into(),
                dry_run,
                matched: 0,
                injected: 0,
                reports: Vec::new(),
                search_report: None,
                message: pre.reason,
            });
        }

        let report = engine
            .handle_announce_url_with_source(&url, dry_run, TriggerSource::Webhook)
            .await?;
        let matched = usize::from(report.piece_verified || report.injected);
        let injected = usize::from(report.injected);
        let msg = report.reason.clone();
        return Ok(CrossSeedWebhookResponse {
            accepted: true,
            action: "announce_evaluated".into(),
            dry_run,
            matched,
            injected,
            reports: vec![report],
            search_report: None,
            message: msg,
        });
    }

    // 2. Transfer infoHash completion trigger (qBittorrent on_complete / legacy cross-seed webhook)
    if let Some(ih) = payload
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(ref p) = payload.path {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                let confined = confine_webhook_path(Path::new(trimmed), &cfg)?;
                let _ = engine.storage.scan_root(&confined, true).await;
            }
        }
        let search_rep = run_proactive_search(
            engine,
            CrossSeedSearchRequest {
                mode: CrossSeedSearchMode::Transfer {
                    info_hash: ih.to_string(),
                },
                dry_run: Some(dry_run),
                force_ignore_recent: true,
                limit: Some(1),
                skip_cadence_sleep: true,
            },
            CancellationToken::new(),
        )
        .await?;
        return Ok(CrossSeedWebhookResponse {
            accepted: true,
            action: "transfer_searched".into(),
            dry_run,
            matched: search_rep.matched_count,
            injected: search_rep.injected_count,
            reports: Vec::new(),
            message: format!(
                "searched transfer '{ih}': {} matched, {} injected",
                search_rep.matched_count, search_rep.injected_count
            ),
            search_report: Some(search_rep),
        });
    }

    // 3. Filesystem path trigger (Sonarr/Radarr Download webhook or data path webhook)
    let effective_path = payload
        .path
        .as_deref()
        .or_else(|| payload.movie_file.as_ref().and_then(|f| f.path.as_deref()))
        .or_else(|| {
            payload
                .episode_file
                .as_ref()
                .and_then(|f| f.path.as_deref())
        })
        .or_else(|| payload.movie.as_ref().and_then(|m| m.path.as_deref()))
        .or_else(|| payload.series.as_ref().and_then(|s| s.path.as_deref()))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(raw_path) = effective_path {
        let p = confine_webhook_path(Path::new(raw_path), &cfg)?;
        let search_rep = run_proactive_search(
            engine,
            CrossSeedSearchRequest {
                mode: CrossSeedSearchMode::DataDir { path: p },
                dry_run: Some(dry_run),
                force_ignore_recent: true,
                limit: Some(1),
                skip_cadence_sleep: true,
            },
            CancellationToken::new(),
        )
        .await?;
        return Ok(CrossSeedWebhookResponse {
            accepted: true,
            action: "data_dir_searched".into(),
            dry_run,
            matched: search_rep.matched_count,
            injected: search_rep.injected_count,
            reports: Vec::new(),
            message: format!(
                "searched path '{}': {} matched, {} injected",
                raw_path, search_rep.matched_count, search_rep.injected_count
            ),
            search_report: Some(search_rep),
        });
    }

    // 4. Name-only search fallback (e.g. legacy cross-seed `{ name }` webhook)
    if !effective_name.is_empty() {
        let Some(indexer_source) = engine.indexer_source().await else {
            return Err(MonarrError::Config(
                "CrossSeedIndexerSource is not configured for name-based webhook search".into(),
            ));
        };
        let queries = build_crossseed_queries(&effective_name, &[], false);
        let domains = indexer_source.indexer_domains().await;
        let mut reports = Vec::new();
        let mut matched = 0usize;
        let mut injected = 0usize;
        let mut seen_urls = HashSet::new();

        for q in queries {
            let fanout = indexer_source
                .search_with_intent(&q, IndexerSearchIntent::CrossSeed)
                .await?;
            for cand in fanout.results {
                if !seen_urls.insert(cand.download_url.clone()) {
                    continue;
                }
                let cand_tracker = domains
                    .get(&cand.indexer_id)
                    .map(|d| canonical_tracker_domain(d));
                let pre = should_fetch_candidate(
                    &engine.db,
                    &engine.transfers,
                    &cfg,
                    &PreFetchCandidate {
                        info_hash: cand.info_hash.as_deref(),
                        title: &cand.title,
                        tracker_domain: cand_tracker.as_deref(),
                        size_bytes: cand.size_bytes,
                    },
                )
                .await?;
                if !pre.should_fetch {
                    continue;
                }
                if let Ok(bytes) = indexer_source
                    .download_torrent_bytes_with_intent(
                        Some(&cand.indexer_id),
                        &cand.download_url,
                        DEFAULT_MAX_TORRENT_BYTES,
                        IndexerSearchIntent::CrossSeed,
                    )
                    .await
                {
                    if let Ok(rep) = engine
                        .try_match_and_inject_with_source(&bytes, dry_run, TriggerSource::Webhook)
                        .await
                    {
                        if rep.piece_verified || rep.injected {
                            matched += 1;
                        }
                        if rep.injected {
                            injected += 1;
                        }
                        reports.push(rep);
                    }
                }
            }
        }
        return Ok(CrossSeedWebhookResponse {
            accepted: true,
            action: "name_searched".into(),
            dry_run,
            matched,
            injected,
            reports,
            search_report: None,
            message: format!(
                "searched release '{effective_name}': {matched} matched, {injected} injected"
            ),
        });
    }

    Err(MonarrError::Parse(
        "cross-seed webhook payload missing download_url, announce_id, info_hash, path, or name"
            .into(),
    ))
}

/// Dispatch a legacy `cross-seed` `/api/announce` payload.
pub async fn dispatch_announce(
    engine: &CrossSeedEngine,
    payload: CrossSeedAnnouncePayload,
) -> Result<CrossSeedMatchReport> {
    let cfg = engine.config_snapshot().await;
    let dry_run = cfg.dry_run || payload.dry_run.unwrap_or(cfg.dry_run);
    let url = payload
        .link
        .as_deref()
        .or(payload.guid.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            MonarrError::Parse("announce payload missing 'link' / 'download_url' / 'guid'".into())
        })?;

    let pre = should_fetch_candidate(
        &engine.db,
        &engine.transfers,
        &cfg,
        &PreFetchCandidate {
            info_hash: payload.info_hash.as_deref(),
            title: &payload.name,
            tracker_domain: payload.tracker.as_deref(),
            size_bytes: payload.size_bytes.unwrap_or(0),
        },
    )
    .await?;

    if !pre.should_fetch {
        return Ok(CrossSeedMatchReport {
            candidate_info_hash: payload.info_hash.unwrap_or_default(),
            candidate_name: payload.name,
            tracker_domain: payload.tracker.unwrap_or_else(|| "unknown-tracker".into()),
            matched_files: 0,
            total_files: 0,
            partial_match: false,
            missing_bytes: 0,
            matched_bytes: 0,
            skipped_files: 0,
            match_mode: cfg.match_mode,
            link_type: cfg.link_type,
            piece_verified: false,
            injected: false,
            link_root: None,
            reason: redact_embedded_urls(&pre.reason),
        });
    }

    engine
        .handle_announce_url_with_source(url, dry_run, TriggerSource::Announce)
        .await
}
