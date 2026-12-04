use crate::sonarr_radarr::{
    parse_quality_definition_v3, quality_def_row_to_scoring, InteractiveSearchRequest,
};
use crate::tv_automation::{deterministic_compat_id, title_slug};
use crate::{build_safety_verdict, collect_importable_media_files, extract_arr_artwork_urls, MediaManager};
use chrono::{DateTime, Utc};
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::{RadarrDomain, RadarrMovieMeta};
#[cfg(feature = "tv")]
use monarr_arr::domains::sonarr::{SonarrDomain, SonarrSeriesMeta};
use monarr_core::{
    classify_movie_availability_state, CatalogItem, ExternalIdRef, ExternalIdScheme, MediaKind,
    MonarrError, ReleaseCandidate, Result, SearchQuery, TransferBackend, TransferBinding,
    TransferBindingState,
};
use monarr_db::{
    ArrCommandRow, ImportExclusionRow, MediaFileDetailsRow, MediaFileEntry, QualityDefinitionRow,
};
use monarr_scoring::{
    canonical_title_matches, normalize_search_title, parse_episode_title, parse_movie_title,
    ArrQuality, ArrQualityProfile, DelayProfile, ExistingMediaSnapshot, QualityDefinition,
    QualityModel, UpgradableSpecification,
};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MovieRssSyncReport {
    pub dry_run: bool,
    pub rss_candidates: usize,
    pub monitored_movies: usize,
    pub matched_movies: usize,
    pub would_grab: Vec<Value>,
    pub grabbed: Vec<Value>,
    pub skipped: Vec<Value>,
    pub errors: BTreeMap<String, String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualImportExecuteItem {
    pub path: String,
    pub catalog_item_id: String,
    #[serde(default)]
    pub node_ids: Vec<String>,
    #[serde(default)]
    pub release_title: Option<String>,
    #[serde(default)]
    pub info_hash: Option<String>,
}

pub fn radarr_compat_movie_id_preferred(item: &CatalogItem) -> u64 {
    if let Some(id) = item
        .metadata_json
        .get("radarr_id")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
    {
        return id;
    }
    if let Some(rest) = item.id.strip_prefix("radarr:") {
        if let Ok(parsed) = rest.parse::<u64>() {
            if parsed > 0 && parsed <= 1_000_000_000 {
                return parsed;
            }
        }
    }
    deterministic_compat_id(&item.id, 100_000_000)
}

pub fn compat_quality_profile_id(row_id: &str, prefix: &str, fallback_idx: usize) -> u64 {
    if let Some(rest) = row_id.strip_prefix(prefix) {
        if let Ok(parsed) = rest.parse::<u64>() {
            if parsed > 0 {
                return parsed;
            }
        }
    }
    100 + fallback_idx as u64
}

fn quality_json_for_compat(kind: MediaKind, qm: &QualityModel) -> Value {
    let qid = match kind {
        MediaKind::Movie => qm.quality.radarr_id(),
        _ => qm.quality.sonarr_id(),
    };
    json!({
        "quality": {
            "id": qid,
            "name": qm.quality.title(),
            "source": qm.quality.source(),
            "resolution": qm.quality.resolution_px(),
        },
        "revision": qm.revision,
    })
}

fn command_row_to_arr_json(row: &ArrCommandRow) -> Value {
    let mut out = json!({
        "id": row.id,
        "name": row.name,
        "commandName": row.name,
        "message": row.message.clone().unwrap_or_else(|| "Completed".to_string()),
        "body": row.body_json,
        "priority": "normal",
        "status": row.status,
        "result": row.result.clone().unwrap_or_else(|| "successful".to_string()),
        "queued": row.queued_at.to_rfc3339(),
        "trigger": "manual",
    });
    if let Some(st) = row.started_at {
        out["started"] = json!(st.to_rfc3339());
    }
    if let Some(en) = row.ended_at {
        out["ended"] = json!(en.to_rfc3339());
    }
    if let Some(ref res) = row.result_json {
        out["monarrResult"] = res.clone();
    }
    out
}

impl MediaManager {
    // -------------------------------------------------------------------------
    // Shared Unbound Completion & Movie Domain Automation
    // -------------------------------------------------------------------------

    /// Try binding a completed external transfer to TV first, then Movies.
    pub(crate) async fn try_bind_unbound_completion(
        &self,
        info_hash: &str,
    ) -> Result<Option<TransferBinding>> {
        if let Some(tv_binding) = self.try_bind_unbound_tv_completion(info_hash).await? {
            return Ok(Some(tv_binding));
        }
        self.try_bind_unbound_movie_completion(info_hash).await
    }

    #[cfg(feature = "movies")]
    pub(crate) async fn try_bind_unbound_movie_completion(
        &self,
        info_hash: &str,
    ) -> Result<Option<TransferBinding>> {
        let cfg = self.media_cfg();
        if cfg.movie_download_category.trim().is_empty() {
            return Ok(None);
        }
        let Some(transfer) = self.transfers.get_transfer(info_hash).await? else {
            return Ok(None);
        };
        let cat_matches = transfer
            .category
            .as_deref()
            .is_some_and(|c| c.eq_ignore_ascii_case(&cfg.movie_download_category));
        if !cat_matches {
            return Ok(None);
        }

        self.ensure_domain_mutation_allowed(
            MediaKind::Movie,
            "try_bind_unbound_movie_completion",
        )?;

        let parsed = parse_movie_title(&transfer.name);
        if parsed.movie_titles.is_empty() {
            return Ok(None);
        }

        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let canary_active = !cfg.movie_canary_item_ids.is_empty();
        let matched_item = items.into_iter().find(|item| {
            if !item.monitored {
                return false;
            }
            if canary_active && !cfg.movie_canary_item_ids.contains(&item.id) {
                return false;
            }
            let meta = RadarrMovieMeta::from_catalog_item(item);
            RadarrDomain::title_matches_movie(&parsed, None, None, item, &meta)
        });
        let Some(item) = matched_item else {
            return Ok(None);
        };

        let now = Utc::now();
        let binding = TransferBinding {
            id: Uuid::new_v4().to_string(),
            info_hash: transfer.info_hash.to_ascii_lowercase(),
            catalog_item_id: item.id.clone(),
            node_ids: Vec::new(),
            indexer_id: transfer.tracker_domain.clone(),
            release_title: transfer.name.clone(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({
                "source": "external_category_match",
                "category": cfg.movie_download_category,
            }),
            state: TransferBindingState::Snatched,
            hnr_protected: transfer.is_private,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_transfer_binding(&binding).await?;
        tracing::info!(
            info_hash = %binding.info_hash,
            movie = %item.title,
            category = %cfg.movie_download_category,
            "bound unbound completed Movie transfer for auto-import"
        );
        Ok(Some(binding))
    }

    #[cfg(not(feature = "movies"))]
    pub(crate) async fn try_bind_unbound_movie_completion(
        &self,
        _info_hash: &str,
    ) -> Result<Option<TransferBinding>> {
        Ok(None)
    }

    #[cfg(feature = "movies")]
    pub async fn run_movie_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<MovieRssSyncReport> {
        let started = Instant::now();
        let domain_cfg = self.media_cfg().domain_automation(MediaKind::Movie);
        let dry_run = dry_run_override.unwrap_or(domain_cfg.dry_run);
        if !dry_run {
            self.ensure_domain_mutation_allowed(MediaKind::Movie, "movie_rss_sync")?;
        }

        let query = SearchQuery {
            kind: Some(MediaKind::Movie),
            categories: vec![2000],
            limit: Some(150),
            ..Default::default()
        };
        let search_rep = self.indexers.search(&query).await;
        let rss_candidates = search_rep.results.len();
        let errors = search_rep.errors;

        let all_movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let canary_only = !domain_cfg.canary_item_ids.is_empty();
        let monitored: Vec<CatalogItem> = all_movies
            .into_iter()
            .filter(|m| {
                m.monitored
                    && (!canary_only || domain_cfg.canary_item_ids.contains(&m.id))
            })
            .collect();
        let monitored_movies = monitored.len();

        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
        let blocklist_rows = self.db.list_all_blocklist_entries().await.unwrap_or_default();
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

        let now = Utc::now();
        let mut matched_movies = 0usize;
        let mut would_grab = Vec::new();
        let mut grabbed = Vec::new();
        let mut skipped = Vec::new();

        let (
            mut files_by_item,
            mut details_by_item,
            mut tags_by_item,
            movie_profiles,
            movie_qdefs,
        ) = if monitored.is_empty() {
            (
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                Vec::new(),
                Vec::new(),
            )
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
            let t_map = self.db.list_all_item_tags().await.unwrap_or_default();
            let profs = self
                .db
                .list_quality_profiles(Some(MediaKind::Movie))
                .await
                .unwrap_or_default();
            let qdefs = self
                .db
                .list_quality_definitions(MediaKind::Movie)
                .await
                .unwrap_or_default();
            (f_map, d_map, t_map, profs, qdefs)
        };

        for item in &monitored {
            let meta = RadarrMovieMeta::from_catalog_item(item);
            let files = files_by_item.remove(&item.id).unwrap_or_default();
            if files.is_empty() && !RadarrDomain::is_movie_available(&meta, 0, now) {
                skipped.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "reason": "not_yet_available",
                }));
                continue;
            }

            let matching_cands: Vec<ReleaseCandidate> = search_rep
                .results
                .iter()
                .filter(|c| {
                    let parsed = parse_movie_title(&c.title);
                    RadarrDomain::title_matches_movie(
                        &parsed,
                        c.imdb_id.as_deref(),
                        c.tmdb_id,
                        item,
                        &meta,
                    )
                })
                .cloned()
                .collect();
            if matching_cands.is_empty() {
                continue;
            }
            matched_movies += 1;

            let file_details = details_by_item.remove(&item.id).unwrap_or_default();
            let item_tags = tags_by_item.remove(&item.id).unwrap_or_default();
            let profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Movie,
                &item.quality_profile,
                &movie_profiles,
                &movie_qdefs,
            );
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();

            let existing_disk = files.first().map(|f| {
                let det = file_details.iter().find(|d| d.media_file_id == f.id);
                let parsed = parse_movie_title(&f.path.to_string_lossy());
                let qm = det
                    .and_then(|d| {
                        serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok()
                    })
                    .unwrap_or(parsed.quality);
                ExistingMediaSnapshot {
                    quality: qm,
                    custom_format_score: f.score,
                    release_group: det
                        .and_then(|d| d.release_group.clone())
                        .or(parsed.release_group),
                }
            });

            let existing_queue: Vec<ExistingMediaSnapshot> = all_bindings
                .iter()
                .filter(|tb| {
                    tb.catalog_item_id == item.id
                        && matches!(
                            tb.state,
                            TransferBindingState::Snatched
                                | TransferBindingState::Downloading
                                | TransferBindingState::PendingUnpack
                                | TransferBindingState::ReadyToImport
                        )
                        && !tb.blocklisted
                })
                .map(|tb| {
                    let p = parse_movie_title(&tb.release_title);
                    ExistingMediaSnapshot {
                        quality: p.quality,
                        custom_format_score: tb.grab_cf_score,
                        release_group: p.release_group,
                    }
                })
                .collect();

            let decisions = RadarrDomain::evaluate_radarr_candidates(
                item,
                &matching_cands,
                &profile,
                &custom_formats,
                &delay_profile,
                &release_profiles,
                &item_tags,
                &bl_hashes,
                &bl_titles,
                existing_disk,
                existing_queue,
                0,
                false,
                &[],
                false,
            );

            let Some(best) = decisions
                .into_iter()
                .find(|d| d.decision.approved && !d.decision.temporarily_rejected)
            else {
                skipped.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "reason": "no_approved_candidate",
                }));
                continue;
            };

            if dry_run {
                would_grab.push(json!({
                    "catalog_item_id": item.id,
                    "title": item.title,
                    "release_title": best.candidate.title,
                    "indexer_id": best.candidate.indexer_id,
                    "quality": best.decision.quality.quality.title(),
                    "custom_format_score": best.decision.custom_format_score,
                }));
                continue;
            }

            let legacy_profile = self.resolve_profile(&item.quality_profile).await;
            let mut eval = monarr_scoring::evaluate_release(&best.candidate.title, &legacy_profile);
            eval.custom_format_score = best.decision.custom_format_score;
            match self
                .grab_candidate_for_item(
                    &item.id,
                    Vec::new(),
                    &best.candidate,
                    &eval,
                    Some(domain_cfg.download_category.clone()),
                )
                .await
            {
                Ok(binding) => {
                    grabbed.push(json!({
                        "catalog_item_id": item.id,
                        "title": item.title,
                        "release_title": binding.release_title,
                        "info_hash": binding.info_hash,
                        "category": domain_cfg.download_category,
                    }));
                }
                Err(e) => {
                    skipped.push(json!({
                        "catalog_item_id": item.id,
                        "title": item.title,
                        "release_title": best.candidate.title,
                        "reason": e.to_string(),
                    }));
                }
            }
        }

        Ok(MovieRssSyncReport {
            dry_run,
            rss_candidates,
            monitored_movies,
            matched_movies,
            would_grab,
            grabbed,
            skipped,
            errors,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    #[cfg(not(feature = "movies"))]
    pub async fn run_movie_rss_sync_cycle(
        &self,
        dry_run_override: Option<bool>,
    ) -> Result<MovieRssSyncReport> {
        Ok(MovieRssSyncReport {
            dry_run: dry_run_override.unwrap_or(true),
            rss_candidates: 0,
            monitored_movies: 0,
            matched_movies: 0,
            would_grab: Vec::new(),
            grabbed: Vec::new(),
            skipped: Vec::new(),
            errors: BTreeMap::new(),
            duration_ms: 0,
        })
    }

    #[cfg(feature = "movies")]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_movie(
        &self,
        source: &str,
        tracker: &str,
        title: &str,
        download_url: &str,
        size_bytes: u64,
        is_freeleech: bool,
        at: DateTime<Utc>,
    ) -> Result<Option<TransferBinding>> {
        let parsed = parse_movie_title(title);
        if parsed.movie_titles.is_empty() {
            return Ok(None);
        }

        let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let domain_cfg = self.media_cfg().domain_automation(MediaKind::Movie);
        let canary_only = !domain_cfg.canary_item_ids.is_empty();
        let matched = movies.into_iter().find(|it| {
            if !it.monitored || (canary_only && !domain_cfg.canary_item_ids.contains(&it.id)) {
                return false;
            }
            let meta = RadarrMovieMeta::from_catalog_item(it);
            RadarrDomain::title_matches_movie(&parsed, None, None, it, &meta)
        });
        let Some(item) = matched else {
            return Ok(None);
        };

        if source == "racer:listen_only" {
            tracing::info!(
                tracker = %tracker,
                movie = %item.title,
                release = %title,
                "IRC announce matched Movie catalog (listen_only observation)"
            );
            return Ok(None);
        }
        if !domain_cfg.enabled || domain_cfg.dry_run {
            tracing::debug!(
                movie = %item.title,
                release = %title,
                "skipping live IRC announce grab (Movie automation disabled or dry-run)"
            );
            return Ok(None);
        }
        self.ensure_domain_mutation_allowed(MediaKind::Movie, "handle_irc_announce_movie")?;

        // Deduplicate rapid repeat announces (15-minute sliding window).
        {
            let dedup_key = format!(
                "movie|{}|{}",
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

        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let meta = RadarrMovieMeta::from_catalog_item(&item);
        if files.is_empty() && !RadarrDomain::is_movie_available(&meta, 0, Utc::now()) {
            return Ok(None);
        }

        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let profile = self
            .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await;
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();

        let file_details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        let blocklist_rows = self.db.list_all_blocklist_entries().await.unwrap_or_default();
        let all_bindings = self
            .db
            .list_transfer_bindings_for_item(&item.id)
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

        let existing_disk = files.first().map(|f| {
            let det = file_details.iter().find(|d| d.media_file_id == f.id);
            let fp = parse_movie_title(&f.path.to_string_lossy());
            let qm = det
                .and_then(|d| serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok())
                .unwrap_or(fp.quality);
            ExistingMediaSnapshot {
                quality: qm,
                custom_format_score: f.score,
                release_group: det
                    .and_then(|d| d.release_group.clone())
                    .or(fp.release_group),
            }
        });
        let existing_queue: Vec<ExistingMediaSnapshot> = all_bindings
            .iter()
            .filter(|tb| {
                matches!(
                    tb.state,
                    TransferBindingState::Snatched
                        | TransferBindingState::Downloading
                        | TransferBindingState::PendingUnpack
                        | TransferBindingState::ReadyToImport
                ) && !tb.blocklisted
            })
            .map(|tb| {
                let p = parse_movie_title(&tb.release_title);
                ExistingMediaSnapshot {
                    quality: p.quality,
                    custom_format_score: tb.grab_cf_score,
                    release_group: p.release_group,
                }
            })
            .collect();

        let mut extra = BTreeMap::new();
        extra.insert("origin".to_string(), "irc_announce".to_string());
        let cand = ReleaseCandidate {
            id: Uuid::new_v4().to_string(),
            indexer_id: format!("irc:{}", tracker.to_ascii_lowercase()),
            indexer_name: tracker.to_string(),
            title: title.to_string(),
            download_url: download_url.to_string(),
            info_hash: None,
            size_bytes,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech,
            download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
            upload_volume_factor: 1.0,
            published_at: Some(at),
            categories: vec![2000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".to_string(),
            extra,
        };

        let decisions = RadarrDomain::evaluate_radarr_candidates(
            &item,
            &[cand.clone()],
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &item_tags,
            &bl_hashes,
            &bl_titles,
            existing_disk,
            existing_queue,
            0,
            false,
            &[],
            false,
        );
        let Some(best) = decisions
            .into_iter()
            .find(|d| d.decision.approved && !d.decision.temporarily_rejected)
        else {
            return Ok(None);
        };

        let legacy_profile = self.resolve_profile(&item.quality_profile).await;
        let mut eval = monarr_scoring::evaluate_release(&best.candidate.title, &legacy_profile);
        eval.custom_format_score = best.decision.custom_format_score;
        let binding = self
            .grab_candidate_for_item(
                &item.id,
                Vec::new(),
                &best.candidate,
                &eval,
                Some(domain_cfg.download_category),
            )
            .await?;
        Ok(Some(binding))
    }

    #[cfg(not(feature = "movies"))]
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_irc_announce_movie(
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

    #[cfg(feature = "movies")]
    pub async fn refresh_movie_metadata(&self, item_id: Option<&str>) -> Result<Value> {
        let targets: Vec<CatalogItem> = match item_id {
            Some(id) => {
                let it = self
                    .db
                    .get_catalog_item(id)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound(format!("movie '{id}' not found")))?;
                if it.kind != MediaKind::Movie {
                    return Err(MonarrError::Config(format!(
                        "catalog item '{id}' is {}, not movie",
                        it.kind.as_str()
                    )));
                }
                vec![it]
            }
            None => self.db.list_catalog_items(Some(MediaKind::Movie)).await?,
        };

        let has_tmdb = self.tmdb_client().is_some();
        let started = Instant::now();
        let mut refreshed = 0usize;
        let mut skipped = 0usize;
        let mut errors = BTreeMap::new();
        let mut iter = targets.into_iter();
        let mut background_remaining = 0usize;

        while let Some(it) = iter.next() {
            if item_id.is_none()
                && (refreshed + skipped) > 0
                && started.elapsed() >= std::time::Duration::from_secs(4)
            {
                let remaining: Vec<CatalogItem> = std::iter::once(it).chain(iter).collect();
                background_remaining = remaining.len();
                let mgr = self.clone();
                tokio::spawn(async move {
                    for rem in remaining {
                        let _ = mgr.refresh_single_movie_and_availability(rem, has_tmdb).await;
                    }
                });
                break;
            }
            match self
                .refresh_single_movie_and_availability(it, has_tmdb)
                .await
            {
                Ok(true) => refreshed += 1,
                Ok(false) => skipped += 1,
                Err((id, msg)) => {
                    errors.insert(id, msg);
                }
            }
        }

        Ok(json!({
            "refreshed": refreshed,
            "skipped": skipped,
            "errors": errors,
            "background_remaining": background_remaining,
            "status": if background_remaining > 0 { "in_progress" } else { "completed" },
        }))
    }

    #[cfg(feature = "movies")]
    async fn refresh_single_movie_and_availability(
        &self,
        mut it: CatalogItem,
        has_tmdb: bool,
    ) -> std::result::Result<bool, (String, String)> {
        let now = Utc::now();
        let mut did_refresh = false;
        let mut err_out: Option<(String, String)> = None;
        if has_tmdb {
            let item_res = match tokio::time::timeout(
                std::time::Duration::from_secs(4),
                self.refresh_item_metadata(&it.id, true),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err(MonarrError::Network(format!(
                    "metadata refresh timed out for '{}'",
                    it.title
                ))),
            };
            match item_res {
                Ok(rep) => {
                    if rep.updated {
                        did_refresh = true;
                        if let Ok(Some(fresh)) = self.db.get_catalog_item(&it.id).await {
                            it = fresh;
                        }
                    }
                }
                Err(e) => {
                    err_out = Some((it.id.clone(), e.to_string()));
                }
            }
        }

        let meta = RadarrMovieMeta::from_catalog_item(&it);
        let (avail_state, _) = classify_movie_availability_state(&it, now);
        let is_avail = RadarrDomain::is_movie_available(&meta, 0, now);
        let files = self
            .db
            .list_media_files(Some(it.id.clone()))
            .await
            .unwrap_or_default();
        let desired_status = if !files.is_empty() {
            "available"
        } else if !it.monitored {
            "unmonitored"
        } else if is_avail {
            "wanted"
        } else {
            avail_state
        };
        if it.status != desired_status {
            it.status = desired_status.to_string();
            it.updated_at = now;
            let _ = self.db.upsert_catalog_item(&it).await;
        }
        if let Some(err) = err_out {
            Err(err)
        } else {
            Ok(did_refresh)
        }
    }

    #[cfg(not(feature = "movies"))]
    pub async fn refresh_movie_metadata(&self, _item_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "refreshed": 0, "skipped": 0, "errors": {} }))
    }

    // -------------------------------------------------------------------------
    // Native Movie Collection & Exclusion CRUD + Shared Manual Import
    // -------------------------------------------------------------------------

    pub async fn update_movie_collection(&self, id: &str, monitored: bool) -> Result<Value> {
        let updated = self.db.set_movie_collection_monitored(id, monitored).await?;
        if updated == 0 {
            return Err(MonarrError::NotFound(format!(
                "movie collection '{id}' not found"
            )));
        }
        Ok(json!({ "id": id, "monitored": monitored, "updated": true }))
    }

    pub async fn delete_movie_collection(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_movie_collection(id).await?;
        if deleted == 0 {
            return Err(MonarrError::NotFound(format!(
                "movie collection '{id}' not found"
            )));
        }
        let _ = self
            .db
            .delete_compat_id_for_internal("radarr", "collection", id)
            .await;
        Ok(json!({ "id": id, "deleted": true }))
    }

    pub async fn list_movie_exclusions(&self) -> Result<Vec<ImportExclusionRow>> {
        self.db.list_import_exclusions(Some(MediaKind::Movie)).await
    }

    pub async fn add_movie_exclusion(
        &self,
        tmdb_id: u64,
        title: String,
        year: Option<u16>,
    ) -> Result<ImportExclusionRow> {
        if tmdb_id == 0 {
            return Err(MonarrError::Parse("exclusion tmdb_id must be > 0".into()));
        }
        let row = ImportExclusionRow {
            id: format!("monarr:ex:movie:{tmdb_id}"),
            kind: MediaKind::Movie,
            external_id: tmdb_id.to_string(),
            title: title.trim().to_string(),
            year,
            created_at: Utc::now(),
        };
        self.db.upsert_import_exclusion(&row).await?;
        Ok(row)
    }

    pub async fn delete_movie_exclusion(&self, id: &str) -> Result<usize> {
        let deleted = self.db.delete_import_exclusion(id).await?;
        if deleted == 0 {
            return Err(MonarrError::NotFound(format!(
                "movie import exclusion '{id}' not found"
            )));
        }
        let _ = self
            .db
            .delete_compat_id_for_internal("radarr", "exclusion", id)
            .await;
        Ok(deleted)
    }

    pub async fn manual_import_preview(
        &self,
        folder: &Path,
        kind_hint: Option<MediaKind>,
    ) -> Result<Value> {
        let folder_owned = folder.to_path_buf();
        let files_with_sizes: Vec<(PathBuf, u64)> = tokio::task::spawn_blocking(move || {
            collect_importable_media_files(&folder_owned)
                .into_iter()
                .map(|p| {
                    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    (p, size)
                })
                .collect()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("manual_import_preview fs task failed: {e}")))?;
        if files_with_sizes.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let tv_items = if kind_hint.is_none() || kind_hint == Some(MediaKind::Tv) {
            self.db.list_catalog_items(Some(MediaKind::Tv)).await?
        } else {
            Vec::new()
        };
        let movie_items = if kind_hint.is_none() || kind_hint == Some(MediaKind::Movie) {
            self.db
                .list_catalog_items(Some(MediaKind::Movie))
                .await?
        } else {
            Vec::new()
        };
        let all_scene_mappings = if tv_items.is_empty() {
            Vec::new()
        } else {
            self.db.list_scene_mappings(None).await.unwrap_or_default()
        };

        let mut records = Vec::with_capacity(files_with_sizes.len());
        for (idx, (path, size)) in files_with_sizes.iter().enumerate() {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let size = *size;

            let parsed_ep = parse_episode_title(&name);
            let parsed_mv = parse_movie_title(&name);
            let looks_tv = !parsed_ep.episode_numbers.is_empty()
                || parsed_ep.full_season
                || !parsed_ep.absolute_episode_numbers.is_empty();

            let mut matched_item: Option<&CatalogItem> = None;
            let mut matched_node_ids: Vec<String> = Vec::new();
            let mut quality = QualityModel::default();
            let mut rejections: Vec<String> = Vec::new();

            if kind_hint != Some(MediaKind::Movie) && (kind_hint == Some(MediaKind::Tv) || looks_tv) {
                matched_item = tv_items.iter().find(|it| {
                    canonical_title_matches(&parsed_ep.clean_series_title, &it.title, &[])
                });
                quality = parsed_ep.quality.clone();
                #[cfg(feature = "tv")]
                if let Some(it) = matched_item {
                    let meta = SonarrSeriesMeta::from_catalog_item(it);
                    let nodes = self.db.list_catalog_nodes(&it.id).await.unwrap_or_default();
                    let sm: Vec<_> = meta
                        .tvdb_id
                        .map(|tid| {
                            all_scene_mappings
                                .iter()
                                .filter(|m| m.tvdb_id == tid)
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    matched_node_ids = SonarrDomain::resolve_file_to_episodes(
                        &parsed_ep,
                        &nodes,
                        &sm,
                        meta.use_scene_numbering,
                    );
                }
            }

            if matched_item.is_none() && kind_hint != Some(MediaKind::Tv) {
                matched_item = movie_items.iter().find(|it| {
                    #[cfg(feature = "movies")]
                    {
                        let meta = RadarrMovieMeta::from_catalog_item(it);
                        RadarrDomain::title_matches_movie(&parsed_mv, None, None, it, &meta)
                    }
                    #[cfg(not(feature = "movies"))]
                    {
                        parsed_mv
                            .movie_titles
                            .iter()
                            .any(|pt| canonical_title_matches(pt, &it.title, &[]))
                    }
                });
                if matched_item.is_some() || kind_hint == Some(MediaKind::Movie) {
                    quality = parsed_mv.quality.clone();
                }
            }

            if matched_item.is_none() {
                rejections.push("no_matching_catalog_item".to_string());
            }

            let eff_kind = matched_item
                .map(|i| i.kind)
                .or(kind_hint)
                .unwrap_or(MediaKind::Movie);

            records.push(json!({
                "id": idx + 1,
                "path": path.to_string_lossy(),
                "relativePath": name,
                "name": path.file_stem().and_then(|s| s.to_str()).unwrap_or_default(),
                "size": size,
                "kind": matched_item.map(|i| i.kind.as_str()),
                "catalogItemId": matched_item.map(|i| i.id.clone()),
                "title": matched_item.map(|i| i.title.clone()),
                "nodeIds": matched_node_ids,
                "quality": quality_json_for_compat(eff_kind, &quality),
                "rejections": rejections,
            }));
        }

        Ok(Value::Array(records))
    }

    pub async fn manual_import_execute(
        &self,
        items: Vec<ManualImportExecuteItem>,
    ) -> Result<Value> {
        let mut imported = Vec::new();
        let mut failed = Vec::new();
        for entry in items {
            let item = match self.db.get_catalog_item(&entry.catalog_item_id).await? {
                Some(it) => it,
                None => {
                    failed.push(json!({
                        "path": entry.path,
                        "catalog_item_id": entry.catalog_item_id,
                        "error": "catalog item not found",
                    }));
                    continue;
                }
            };
            self.ensure_domain_mutation_allowed(item.kind, "manual_import_execute")?;
            let src_path = PathBuf::from(&entry.path);
            let rel_hint = entry
                .release_title
                .as_deref()
                .or_else(|| src_path.file_stem().and_then(|s| s.to_str()))
                .unwrap_or(&item.title);
            match self
                .import_file_with_nodes_and_safety(
                    &item.id,
                    &src_path,
                    rel_hint,
                    entry.info_hash.clone(),
                    &entry.node_ids,
                )
                .await
            {
                Ok(res) => imported.push(json!(res)),
                Err(e) => failed.push(json!({
                    "path": entry.path,
                    "catalog_item_id": item.id,
                    "error": e.to_string(),
                })),
            }
        }
        Ok(json!({
            "imported": imported,
            "failed": failed,
        }))
    }

    // -------------------------------------------------------------------------
    // Consolidated Shared *arr v3 Compat Backend Methods
    // -------------------------------------------------------------------------

    pub async fn arr_compat_root_folders(&self, kind: MediaKind) -> Result<Value> {
        let default_root = match kind {
            MediaKind::Tv => self.media_cfg().tv_root,
            _ => self.media_cfg().movie_root,
        };
        let items = self.db.list_catalog_items(Some(kind)).await?;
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
                .or_else(|| it.root_path.parent().map(|p| p.to_string_lossy().to_string()));
            if let Some(root_s) = r {
                *roots.entry(root_s).or_insert(0) += 1;
            }
        }
        let root_paths: Vec<String> = roots.into_keys().collect();
        let accessible_flags = tokio::task::spawn_blocking(move || {
            root_paths
                .into_iter()
                .map(|p| {
                    let ok = Path::new(&p).exists();
                    (p, ok)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("root_folders fs check failed: {e}")))?;
        let arr: Vec<Value> = accessible_flags
            .into_iter()
            .enumerate()
            .map(|(idx, (p, accessible))| {
                json!({
                    "id": idx + 1,
                    "path": p,
                    "accessible": accessible,
                    "freeSpace": 1_000_000_000_000_u64,
                    "unmappedFolders": [],
                })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_quality_profiles(&self, kind: MediaKind) -> Result<Value> {
        let prefix = if kind == MediaKind::Tv {
            "sonarr:"
        } else {
            "radarr:"
        };
        let rows = self.db.list_quality_profiles(Some(kind)).await?;
        let mut out = Vec::new();
        for (idx, row) in rows.iter().enumerate() {
            let pid = compat_quality_profile_id(&row.id, prefix, idx);
            let qp: ArrQualityProfile =
                serde_json::from_value(row.profile_json.clone())
                    .unwrap_or_else(|_| ArrQualityProfile::preset(&row.name, kind));
            let qid_for = |q: ArrQuality| match kind {
                MediaKind::Movie => q.radarr_id(),
                _ => q.sonarr_id(),
            };
            let items: Vec<Value> = qp
                .items
                .iter()
                .map(|it| {
                    if let Some(ref name) = it.name {
                        let sub: Vec<Value> = it
                            .items
                            .iter()
                            .map(|q| {
                                json!({
                                    "quality": { "id": qid_for(*q), "name": q.title() },
                                    "items": [],
                                    "allowed": it.allowed
                                })
                            })
                            .collect();
                        json!({
                            "id": it.id,
                            "name": name,
                            "items": sub,
                            "allowed": it.allowed,
                        })
                    } else {
                        let q = it.quality.unwrap_or(ArrQuality::Unknown);
                        json!({
                            "quality": { "id": qid_for(q), "name": q.title() },
                            "items": [],
                            "allowed": it.allowed,
                        })
                    }
                })
                .collect();
            out.push(json!({
                "id": pid,
                "name": row.name,
                "upgradeAllowed": qp.upgrade_allowed,
                "cutoff": qp.cutoff_id,
                "items": items,
                "minFormatScore": qp.min_format_score,
                "cutoffFormatScore": qp.cutoff_format_score,
                "minUpgradeFormatScore": qp.min_upgrade_format_score,
                "formatItems": [],
            }));
        }
        Ok(Value::Array(out))
    }

    pub async fn arr_compat_quality_definitions(&self, kind: MediaKind) -> Result<Value> {
        let rows = self.db.list_quality_definitions(kind).await?;
        let defaults = match kind {
            MediaKind::Movie => QualityDefinition::default_radarr_definitions(),
            _ => QualityDefinition::default_sonarr_definitions(),
        };
        let overrides: Vec<QualityDefinition> = rows
            .into_iter()
            .map(|r| quality_def_row_to_scoring(r, kind))
            .collect();
        let merged = QualityDefinition::merge_overrides(defaults, &overrides);
        let qid_for = |q: ArrQuality| match kind {
            MediaKind::Movie => q.radarr_id(),
            _ => q.sonarr_id(),
        };
        let arr: Vec<Value> = merged
            .into_iter()
            .map(|d| {
                let id = qid_for(d.quality);
                json!({
                    "id": id,
                    "quality": {
                        "id": id,
                        "name": d.quality.title(),
                        "source": d.quality.source(),
                        "resolution": d.quality.resolution_px(),
                    },
                    "title": d.title,
                    "weight": d.weight,
                    "minSize": d.min_size.unwrap_or(0.0),
                    "maxSize": d.max_size.unwrap_or(0.0),
                    "preferredSize": d.preferred_size.unwrap_or(95.0),
                })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_quality_definition_upsert(
        &self,
        kind: MediaKind,
        body: Value,
    ) -> Result<QualityDefinitionRow> {
        let row = parse_quality_definition_v3(&body, kind, Utc::now()).ok_or_else(|| {
            MonarrError::Parse("quality definition missing 'id' or 'quality.id'".into())
        })?;
        self.db.upsert_quality_definition(&row).await?;
        Ok(row)
    }

    pub async fn arr_compat_custom_formats(&self, kind: MediaKind) -> Result<Value> {
        let rows = self.db.list_custom_formats(Some(kind)).await?;
        let arr: Vec<Value> = rows
            .into_iter()
            .enumerate()
            .map(|(idx, r)| {
                json!({
                    "id": r.id.rsplit(':').next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(idx as u64 + 1),
                    "name": r.name,
                    "includeCustomFormatWhenRenaming": r.include_when_renaming,
                    "specifications": r.specs_json,
                })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_history(&self, kind: MediaKind, page_size: usize) -> Result<Value> {
        self.arr_compat_history_paged(kind, 1, page_size).await
    }

    pub async fn radarr_compat_history_paged(
        &self,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
        self.arr_compat_history_paged(MediaKind::Movie, page, page_size)
            .await
    }

    pub async fn arr_compat_history_paged(
        &self,
        kind: MediaKind,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
        let eff_page = page.max(1);
        let eff_size = page_size.clamp(1, 500);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let total = self.db.count_grab_history_for_kind(kind).await?;
        let rows = self
            .db
            .list_grab_history_for_kind(kind, eff_size, offset)
            .await?;
        let items = self.db.list_catalog_items(Some(kind)).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();
        let domain = if kind == MediaKind::Tv {
            "sonarr"
        } else {
            "radarr"
        };
        let mut compat_map = self
            .db
            .list_compat_id_map(domain, "item")
            .await
            .unwrap_or_default();
        let missing_entries: Vec<(String, Option<u64>)> = rows
            .iter()
            .filter_map(|r| {
                let it = item_map.get(&r.catalog_item_id)?;
                if compat_map.contains_key(&it.id) {
                    return None;
                }
                let pref = if kind == MediaKind::Tv {
                    crate::tv_automation::sonarr_compat_series_id(it)
                } else {
                    radarr_compat_movie_id_preferred(it)
                };
                Some((it.id.clone(), Some(pref)))
            })
            .collect();
        if !missing_entries.is_empty() {
            if let Ok(assigned) = self
                .db
                .get_or_assign_compat_ids_batch(domain, "item", &missing_entries)
                .await
            {
                compat_map.extend(assigned);
            }
        }

        let all_files = self.db.list_media_files(None).await.unwrap_or_default();
        let mut files_by_item: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
        for f in all_files {
            files_by_item
                .entry(f.catalog_item_id.clone())
                .or_default()
                .push(f);
        }
        let all_details = self
            .db
            .list_all_media_file_details()
            .await
            .unwrap_or_default();

        let mut records = Vec::new();
        for r in rows {
            let Some(it) = item_map.get(&r.catalog_item_id) else {
                continue;
            };
            let pref = if kind == MediaKind::Tv {
                crate::tv_automation::sonarr_compat_series_id(it)
            } else {
                radarr_compat_movie_id_preferred(it)
            };
            let item_cid = compat_map.get(&it.id).copied().unwrap_or(pref);

            let mut qm = if kind == MediaKind::Tv {
                parse_episode_title(&r.release_title).quality
            } else {
                parse_movie_title(&r.release_title).quality
            };
            if qm.quality == ArrQuality::Unknown {
                if let Some(det) = all_details.get(&it.id).and_then(|v| v.first()) {
                    if let Ok(parsed_qm) = serde_json::from_value::<QualityModel>(det.quality_json.clone()) {
                        if parsed_qm.quality != ArrQuality::Unknown {
                            qm = parsed_qm;
                        }
                    }
                }
            }
            if qm.quality == ArrQuality::Unknown {
                if let Some(mf) = files_by_item.get(&it.id).and_then(|v| v.first()) {
                    let aq = ArrQuality::from_name(&mf.quality_label);
                    if aq != ArrQuality::Unknown {
                        qm.quality = aq;
                    }
                }
            }

            let mut entry = json!({
                "id": deterministic_compat_id(&r.id, 1),
                "sourceTitle": r.release_title,
                "quality": quality_json_for_compat(kind, &qm),
                "date": r.created_at.to_rfc3339(),
                "eventType": if r.outcome == "imported" { "downloadFolderImported" } else { "grabbed" },
                "downloadId": r.info_hash.unwrap_or_default().to_ascii_uppercase(),
            });
            if kind == MediaKind::Tv {
                entry["seriesId"] = json!(item_cid);
                entry["episodeId"] = json!(r
                    .node_id
                    .as_ref()
                    .map(|n| deterministic_compat_id(n, 100_000_000))
                    .unwrap_or(0));
            } else {
                entry["movieId"] = json!(item_cid);
            }
            records.push(entry);
        }
        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "sortKey": "date",
            "sortDirection": "descending",
            "totalRecords": total,
            "records": records,
        }))
    }

    pub async fn arr_compat_commands_list(&self, domain: &str) -> Result<Value> {
        let rows = self.db.list_arr_commands(domain, 100).await?;
        Ok(Value::Array(
            rows.iter().map(command_row_to_arr_json).collect(),
        ))
    }

    pub async fn arr_compat_command_get(&self, domain: &str, id: u64) -> Result<Value> {
        let row = self
            .db
            .get_arr_command(domain, id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} command {id} not found")))?;
        Ok(command_row_to_arr_json(&row))
    }

    fn arr_tag_prefixes(domain: &str) -> (&'static str, &'static str) {
        if domain.eq_ignore_ascii_case("radarr") {
            ("radarr:", "sonarr:")
        } else {
            ("sonarr:", "radarr:")
        }
    }

    fn tag_compat_id(tag_id: &str, prefix: &str) -> u64 {
        tag_id
            .strip_prefix(prefix)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(|| deterministic_compat_id(tag_id, 100))
    }

    pub async fn arr_compat_tags(&self, domain: &str) -> Result<Value> {
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let tags = self.db.list_tags().await?;
        let arr: Vec<Value> = tags
            .into_iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .map(|t| {
                let tid = Self::tag_compat_id(&t.id, prefix);
                json!({ "id": tid, "label": t.label })
            })
            .collect();
        Ok(Value::Array(arr))
    }

    pub async fn arr_compat_tag_create(&self, domain: &str, label: &str) -> Result<Value> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("empty tag label".into()));
        }
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let existing = self.db.list_tags().await?;
        if let Some(found) = existing
            .iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .find(|t| t.label.eq_ignore_ascii_case(trimmed))
        {
            let tid = Self::tag_compat_id(&found.id, prefix);
            return Ok(json!({ "id": tid, "label": found.label }));
        }
        let next_num = existing
            .iter()
            .filter_map(|t| t.id.strip_prefix(prefix)?.parse::<u64>().ok())
            .max()
            .unwrap_or(10)
            + 1;
        let id = format!("{prefix}{next_num}");
        self.db.upsert_tag(&id, trimmed).await?;
        Ok(json!({ "id": next_num, "label": trimmed }))
    }

    pub async fn arr_compat_tag_update(&self, domain: &str, id: u64, label: &str) -> Result<Value> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(MonarrError::Parse("empty tag label".into()));
        }
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let existing = self.db.list_tags().await?;
        let found = existing
            .iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .find(|t| {
                Self::tag_compat_id(&t.id, prefix) == id
                    || t.id == id.to_string()
                    || t.id == format!("{prefix}{id}")
            })
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} tag {id} not found")))?;
        let updated = self
            .db
            .rename_tag(&found.id, trimmed)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} tag {id} not found")))?;
        Ok(json!({
            "id": Self::tag_compat_id(&updated.id, prefix),
            "label": updated.label,
        }))
    }

    pub async fn arr_compat_tag_delete(&self, domain: &str, id: u64) -> Result<Value> {
        let (prefix, other_prefix) = Self::arr_tag_prefixes(domain);
        let existing = self.db.list_tags().await?;
        let found = existing
            .iter()
            .filter(|t| t.id.starts_with(prefix) || !t.id.starts_with(other_prefix))
            .find(|t| {
                Self::tag_compat_id(&t.id, prefix) == id
                    || t.id == id.to_string()
                    || t.id == format!("{prefix}{id}")
            })
            .ok_or_else(|| MonarrError::NotFound(format!("{domain} tag {id} not found")))?;
        let deleted = self.db.delete_tag(&found.id).await?;
        if deleted == 0 {
            return Err(MonarrError::NotFound(format!("{domain} tag {id} not found")));
        }
        Ok(json!({ "deleted": true, "id": id, "tag_id": found.id }))
    }

    pub async fn arr_compat_command_execute(&self, domain: &str, body: Value) -> Result<Value> {
        let cmd_name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing command 'name'".into()))?
            .to_string();
        let row = self
            .db
            .insert_arr_command(domain, &cmd_name, &body)
            .await?;

        let exec_res = match domain {
            #[cfg(feature = "tv")]
            "sonarr" => self.sonarr_compat_execute_command(&body).await,
            #[cfg(feature = "movies")]
            "radarr" => self.radarr_compat_execute_command(&body).await,
            _ => Err(MonarrError::ModuleUnavailable(domain.to_string())),
        };

        match exec_res {
            Ok(res) => {
                let updated = self
                    .db
                    .finish_arr_command(row.id, "completed", "successful", Some("Completed"), &res)
                    .await?
                    .unwrap_or(row);
                Ok(command_row_to_arr_json(&updated))
            }
            Err(e) => {
                let err_msg = e.to_string();
                let _ = self
                    .db
                    .finish_arr_command(
                        row.id,
                        "failed",
                        "unsuccessful",
                        Some(&err_msg),
                        &json!({ "error": err_msg }),
                    )
                    .await;
                Err(e)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Radarr v3 Compatibility Backend
    // -------------------------------------------------------------------------

    #[cfg(feature = "movies")]
    async fn radarr_movie_compat_id(&self, item: &CatalogItem) -> u64 {
        let pref = radarr_compat_movie_id_preferred(item);
        self.db
            .get_or_assign_compat_id("radarr", "item", &item.id, Some(pref))
            .await
            .unwrap_or(pref)
    }

    #[cfg(feature = "movies")]
    async fn resolve_radarr_movie_item(&self, compat_id: u64) -> Result<CatalogItem> {
        if let Some(internal_id) = self
            .db
            .resolve_compat_id("radarr", "item", compat_id)
            .await?
        {
            if let Some(item) = self.db.get_catalog_item(&internal_id).await? {
                return Ok(item);
            }
        }
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        for it in items {
            if radarr_compat_movie_id_preferred(&it) == compat_id {
                let _ = self
                    .db
                    .get_or_assign_compat_id("radarr", "item", &it.id, Some(compat_id))
                    .await;
                return Ok(it);
            }
        }
        Err(MonarrError::NotFound(format!(
            "radarr compat movie {compat_id} not found"
        )))
    }

    #[cfg(feature = "movies")]
    fn radarr_movie_file_preferred_id(mf: &MediaFileEntry) -> u64 {
        mf.id
            .strip_prefix("radarr:mf:")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| deterministic_compat_id(&mf.id, 100_000_000))
    }

    #[cfg(feature = "movies")]
    fn radarr_movie_file_to_json_with_id(
        fid: u64,
        movie_cid: u64,
        mf: &MediaFileEntry,
        det: Option<&MediaFileDetailsRow>,
        profile: &ArrQualityProfile,
    ) -> Value {
        let parsed = parse_movie_title(&mf.path.to_string_lossy());
        let qm: QualityModel = det
            .and_then(|d| serde_json::from_value(d.quality_json.clone()).ok())
            .unwrap_or(parsed.quality);
        let cutoff_not_met = UpgradableSpecification::quality_cutoff_not_met(profile, &qm, None);
        let langs = det
            .map(|d| d.languages_json.clone())
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            .unwrap_or_else(|| json!([{ "id": 1, "name": "English" }]));
        let rel_path = mf
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        json!({
            "id": fid,
            "movieId": movie_cid,
            "relativePath": rel_path,
            "path": mf.path.to_string_lossy(),
            "size": mf.size_bytes,
            "dateAdded": mf.imported_at.to_rfc3339(),
            "sceneName": det.and_then(|d| d.scene_name.clone()),
            "releaseGroup": det.and_then(|d| d.release_group.clone()),
            "edition": det.and_then(|d| d.edition.clone()),
            "languages": langs,
            "quality": quality_json_for_compat(MediaKind::Movie, &qm),
            "customFormats": det.map(|d| d.custom_formats_json.clone()).unwrap_or_else(|| json!([])),
            "customFormatScore": mf.score,
            "qualityCutoffNotMet": cutoff_not_met,
        })
    }

    #[cfg(feature = "movies")]
    #[allow(clippy::too_many_arguments)]
    fn catalog_item_to_radarr_json_with_data(
        &self,
        cid: u64,
        item: &CatalogItem,
        profiles: &[monarr_db::QualityProfileRow],
        qdefs: &[QualityDefinitionRow],
        default_root: &str,
        files: &[MediaFileEntry],
        details: &[MediaFileDetailsRow],
        file_compat_ids: Option<&HashMap<String, u64>>,
    ) -> Value {
        let meta = RadarrMovieMeta::from_catalog_item(item);
        let qp_id = profiles
            .iter()
            .enumerate()
            .find(|(_, p)| p.name.eq_ignore_ascii_case(&item.quality_profile))
            .map(|(idx, p)| compat_quality_profile_id(&p.id, "radarr:", idx))
            .unwrap_or(100);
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
                    .unwrap_or_else(|| default_root.to_string())
            });

        let mut images = Vec::new();
        let (poster, fanart) = extract_arr_artwork_urls(&item.metadata_json);
        if let Some(p) = poster {
            images.push(json!({ "coverType": "poster", "remoteUrl": p, "url": p }));
        }
        if let Some(f) = fanart {
            images.push(json!({ "coverType": "fanart", "remoteUrl": f, "url": f }));
        }

        let active_file = files.first();
        let size_on_disk: u64 = files.iter().map(|f| f.size_bytes).sum();
        let resolved_qp = Self::resolve_arr_quality_profile_from_rows(
            MediaKind::Movie,
            &item.quality_profile,
            profiles,
            qdefs,
        );
        let movie_file_json = active_file.map(|mf| {
            let det = details.iter().find(|d| d.media_file_id == mf.id);
            let fid = file_compat_ids
                .and_then(|m| m.get(&mf.id).copied())
                .unwrap_or_else(|| Self::radarr_movie_file_preferred_id(mf));
            Self::radarr_movie_file_to_json_with_id(fid, cid, mf, det, &resolved_qp)
        });
        let folder_name = item
            .root_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&item.title)
            .to_string();
        let is_avail = RadarrDomain::is_movie_available(&meta, 0, Utc::now());
        let status_s = item
            .metadata_json
            .get("movie_status")
            .and_then(Value::as_str)
            .unwrap_or("released");
        let slug = meta
            .tmdb_id
            .map(|id| format!("{}-{id}", title_slug(&item.title)))
            .unwrap_or_else(|| title_slug(&item.title));

        let mut out = json!({
            "id": cid,
            "title": item.title,
            "originalTitle": meta.original_title,
            "sortTitle": normalize_search_title(&item.title),
            "sizeOnDisk": size_on_disk,
            "status": status_s,
            "overview": item.metadata_json.get("overview").and_then(Value::as_str).unwrap_or(""),
            "inCinemas": meta.in_cinemas.map(|d| d.to_rfc3339()),
            "digitalRelease": meta.digital_release.map(|d| d.to_rfc3339()),
            "physicalRelease": meta.physical_release.map(|d| d.to_rfc3339()),
            "images": images,
            "year": item.year.unwrap_or(0),
            "hasFile": active_file.is_some(),
            "path": item.root_path.to_string_lossy(),
            "folderName": folder_name,
            "rootFolderPath": root_folder_path,
            "qualityProfileId": qp_id,
            "monitored": item.monitored,
            "minimumAvailability": meta.minimum_availability.as_str(),
            "isAvailable": is_avail,
            "runtime": meta.runtime,
            "cleanTitle": normalize_search_title(&item.title),
            "imdbId": meta.imdb_id,
            "tmdbId": meta.tmdb_id.unwrap_or(0),
            "titleSlug": slug,
            "certification": item.metadata_json.get("certification").and_then(Value::as_str),
            "studio": item.metadata_json.get("studio").and_then(Value::as_str),
            "genres": item.metadata_json.get("genres").cloned().unwrap_or_else(|| json!([])),
            "tags": [],
            "added": item.created_at.to_rfc3339(),
        });
        if let Some(mfj) = movie_file_json {
            out["movieFile"] = mfj;
        }
        if let Some(ctid) = item
            .metadata_json
            .pointer("/collection/tmdbId")
            .and_then(Value::as_u64)
            .or_else(|| {
                item.metadata_json
                    .get("collection_tmdb_id")
                    .and_then(Value::as_u64)
            })
        {
            out["collection"] = json!({
                "tmdbId": ctid,
                "title": item.metadata_json.get("collection_title").and_then(Value::as_str).unwrap_or(""),
            });
        }
        out
    }

    #[cfg(feature = "movies")]
    async fn catalog_item_to_radarr_json(
        &self,
        item: &CatalogItem,
        profiles: &[monarr_db::QualityProfileRow],
        files: &[MediaFileEntry],
        details: &[MediaFileDetailsRow],
    ) -> Value {
        let cid = self.radarr_movie_compat_id(item).await;
        let qdefs = self
            .db
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap_or_default();
        let default_root = self.media_cfg().movie_root.to_string_lossy().to_string();
        let mut file_compat_ids = HashMap::new();
        if let Some(mf) = files.first() {
            let pref = Self::radarr_movie_file_preferred_id(mf);
            let fid = self
                .db
                .get_or_assign_compat_id("radarr", "file", &mf.id, Some(pref))
                .await
                .unwrap_or(pref);
            file_compat_ids.insert(mf.id.clone(), fid);
        }
        self.catalog_item_to_radarr_json_with_data(
            cid,
            item,
            profiles,
            &qdefs,
            &default_root,
            files,
            details,
            Some(&file_compat_ids),
        )
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_lookup(
        &self,
        term: &str,
        tmdb_id: Option<u64>,
        imdb_id: Option<&str>,
    ) -> Result<Value> {
        let q = term.trim();
        let mut results = Vec::new();
        let mut seen_tmdb = HashSet::new();

        // Check TMDB external/id lookup first if requested
        if let Some(tmdb) = self.tmdb_client() {
            if let Some(tid) = tmdb_id.filter(|&v| v > 0) {
                if let Ok(det) = tmdb.movie_detail(tid).await {
                    seen_tmdb.insert(det.tmdb_id);
                    let mut imgs = Vec::new();
                    if let Some(p) = det.poster_url {
                        imgs.push(json!({ "coverType": "poster", "remoteUrl": p }));
                    }
                    if let Some(f) = det.fanart_url {
                        imgs.push(json!({ "coverType": "fanart", "remoteUrl": f }));
                    }
                    results.push(json!({
                        "title": det.title,
                        "originalTitle": det.original_title,
                        "sortTitle": normalize_search_title(&det.title),
                        "status": det.status,
                        "overview": det.overview.unwrap_or_default(),
                        "inCinemas": det.in_cinemas.map(|d| d.to_rfc3339()),
                        "digitalRelease": det.digital_release.map(|d| d.to_rfc3339()),
                        "physicalRelease": det.physical_release.map(|d| d.to_rfc3339()),
                        "images": imgs,
                        "year": det.year.unwrap_or(0),
                        "runtime": det.runtime,
                        "imdbId": det.imdb_id,
                        "tmdbId": det.tmdb_id,
                        "titleSlug": format!("{}-{}", title_slug(&det.title), det.tmdb_id),
                        "genres": det.genres,
                        "minimumAvailability": "released",
                        "monitored": true,
                    }));
                }
            } else if let Some(iid) = imdb_id.map(str::trim).filter(|s| !s.is_empty()) {
                if let Ok(found) = tmdb.find_by_external_id(iid, "imdb_id").await {
                    if let Some(tid) = found.movie_id {
                        return Box::pin(self.radarr_compat_lookup(q, Some(tid), None)).await;
                    }
                }
            } else if !q.is_empty() {
                if let Ok(cands) = tmdb.search_movie(q, None).await {
                    for c in cands.into_iter().take(15) {
                        if let Some(tid) = c.tmdb_id {
                            if !seen_tmdb.insert(tid) {
                                continue;
                            }
                        }
                        let mut imgs = Vec::new();
                        if let Some(p) = c.poster_url {
                            imgs.push(json!({ "coverType": "poster", "remoteUrl": p }));
                        }
                        results.push(json!({
                            "title": c.title,
                            "sortTitle": normalize_search_title(&c.title),
                            "overview": c.overview.unwrap_or_default(),
                            "images": imgs,
                            "year": c.year.unwrap_or(0),
                            "imdbId": c.imdb_id,
                            "tmdbId": c.tmdb_id.unwrap_or(0),
                            "titleSlug": title_slug(&c.title),
                            "minimumAvailability": "released",
                            "monitored": true,
                        }));
                    }
                }
            }
        }

        // Catalog fallback when offline / no TMDB key / supplement matching items
        let existing = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        for it in existing {
            let meta = RadarrMovieMeta::from_catalog_item(&it);
            let tid_match = tmdb_id.is_some_and(|tid| meta.tmdb_id == Some(tid));
            let iid_match = imdb_id.is_some_and(|iid| {
                meta.imdb_id
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(iid))
            });
            let term_match = !q.is_empty()
                && (it.title.to_ascii_lowercase().contains(&q.to_ascii_lowercase())
                    || q.strip_prefix("tmdb:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .is_some_and(|tid| meta.tmdb_id == Some(tid))
                    || meta
                        .imdb_id
                        .as_deref()
                        .is_some_and(|i| i.eq_ignore_ascii_case(q)));
            if !(tid_match || iid_match || term_match) {
                continue;
            }
            if meta.tmdb_id.is_some_and(|tid| seen_tmdb.contains(&tid)) {
                continue;
            }
            let files = self
                .db
                .list_media_files(Some(it.id.clone()))
                .await
                .unwrap_or_default();
            let details = self
                .db
                .list_media_file_details_for_item(&it.id)
                .await
                .unwrap_or_default();
            results.push(
                self.catalog_item_to_radarr_json(&it, &profiles, &files, &details)
                    .await,
            );
        }

        Ok(Value::Array(results))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_list(&self, tmdb_id: Option<u64>) -> Result<Value> {
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let filtered: Vec<CatalogItem> = items
            .into_iter()
            .filter(|it| match tmdb_id {
                Some(tid) => RadarrMovieMeta::from_catalog_item(it).tmdb_id == Some(tid),
                None => true,
            })
            .collect();
        if filtered.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        let qdefs = self
            .db
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap_or_default();
        let all_files = self.db.list_media_files(None).await.unwrap_or_default();
        let mut files_by_item: HashMap<String, Vec<MediaFileEntry>> = HashMap::new();
        for f in all_files {
            files_by_item
                .entry(f.catalog_item_id.clone())
                .or_default()
                .push(f);
        }
        let details_by_item = self
            .db
            .list_all_media_file_details()
            .await
            .unwrap_or_default();

        let item_compat_entries: Vec<(String, Option<u64>)> = filtered
            .iter()
            .map(|it| (it.id.clone(), Some(radarr_compat_movie_id_preferred(it))))
            .collect();
        let item_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "item", &item_compat_entries)
            .await
            .unwrap_or_default();

        let file_compat_entries: Vec<(String, Option<u64>)> = filtered
            .iter()
            .filter_map(|it| files_by_item.get(&it.id).and_then(|fs| fs.first()))
            .map(|mf| {
                (
                    mf.id.clone(),
                    Some(Self::radarr_movie_file_preferred_id(mf)),
                )
            })
            .collect();
        let file_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "file", &file_compat_entries)
            .await
            .unwrap_or_default();

        let default_root = self.media_cfg().movie_root.to_string_lossy().to_string();
        let mut out = Vec::with_capacity(filtered.len());
        for it in &filtered {
            let cid = item_compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| radarr_compat_movie_id_preferred(it));
            let item_files = files_by_item.get(&it.id).map(Vec::as_slice).unwrap_or(&[]);
            let details = details_by_item
                .get(&it.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            out.push(self.catalog_item_to_radarr_json_with_data(
                cid,
                it,
                &profiles,
                &qdefs,
                &default_root,
                item_files,
                details,
                Some(&file_compat_ids),
            ));
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_get(&self, id: u64) -> Result<Value> {
        let item = self.resolve_radarr_movie_item(id).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        Ok(self
            .catalog_item_to_radarr_json(&item, &profiles, &files, &details)
            .await)
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_add(&self, body: Value) -> Result<Value> {
        let title = body
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing movie 'title'".into()))?
            .to_string();
        let tmdb_id = body
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0);
        let force_save = body
            .get("forceSave")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(tid) = tmdb_id {
            if !force_save
                && self
                    .db
                    .is_excluded(MediaKind::Movie, &tid.to_string())
                    .await
                    .unwrap_or(false)
            {
                return Err(MonarrError::Policy(format!(
                    "movie tmdbId={tid} is on import exclusion list"
                )));
            }
        }

        let existing = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        if let Some(tid) = tmdb_id {
            if let Some(found) = existing
                .iter()
                .find(|i| i.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tid))
            {
                let files = self
                    .db
                    .list_media_files(Some(found.id.clone()))
                    .await
                    .unwrap_or_default();
                let details = self
                    .db
                    .list_media_file_details_for_item(&found.id)
                    .await
                    .unwrap_or_default();
                return Ok(self
                    .catalog_item_to_radarr_json(found, &profiles, &files, &details)
                    .await);
            }
        }

        let imdb_id = body
            .get("imdbId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let year = body
            .get("year")
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok());
        let req_qp_id = body.get("qualityProfileId").and_then(Value::as_u64);
        let quality_profile = req_qp_id
            .and_then(|pid| {
                profiles
                    .iter()
                    .enumerate()
                    .find(|(idx, p)| compat_quality_profile_id(&p.id, "radarr:", *idx) == pid)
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
            .unwrap_or_else(|| self.media_cfg().movie_root);
        let folder_name = match year {
            Some(y) if y > 0 => format!("{title} ({y})"),
            _ => title.clone(),
        };
        let movie_path = body
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root_folder_path.join(&folder_name));
        self.validate_compat_media_paths(MediaKind::Movie, &root_folder_path, &movie_path)
            .await?;
        let monitored = body
            .get("monitored")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let min_avail = body
            .get("minimumAvailability")
            .and_then(Value::as_str)
            .unwrap_or("released")
            .to_string();
        let (poster_url, fanart_url) = extract_arr_artwork_urls(&body);

        let now = Utc::now();
        let item_id = if let Some(tid) = tmdb_id {
            format!("radarr:{tid}")
        } else {
            format!("radarr:{}", Uuid::new_v4())
        };
        let item = CatalogItem {
            id: item_id.clone(),
            kind: MediaKind::Movie,
            title,
            year,
            external_id: imdb_id
                .clone()
                .or_else(|| tmdb_id.map(|t| format!("tmdb:{t}"))),
            monitored,
            quality_profile,
            root_path: movie_path,
            status: if monitored { "wanted" } else { "unmonitored" }.to_string(),
            metadata_json: json!({
                "source_app": "monarr-radarr-compat",
                "tmdb_id": tmdb_id,
                "imdb_id": imdb_id,
                "minimum_availability": min_avail,
                "in_cinemas": body.get("inCinemas").cloned(),
                "digital_release": body.get("digitalRelease").cloned(),
                "physical_release": body.get("physicalRelease").cloned(),
                "runtime": body.get("runtime").and_then(Value::as_u64).unwrap_or(0),
                "overview": body.get("overview").and_then(Value::as_str),
                "poster_url": poster_url,
                "fanart_url": fanart_url,
                "root_folder_path": root_folder_path.to_string_lossy(),
            }),
            created_at: now,
            updated_at: now,
        };
        self.db.upsert_catalog_item(&item).await?;
        let mut ext_refs = Vec::new();
        if let Some(tid) = tmdb_id {
            ext_refs.push(ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Tmdb,
                value: tid.to_string(),
            });
        }
        if let Some(ref iid) = imdb_id {
            ext_refs.push(ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::Imdb,
                value: iid.clone(),
            });
        }
        if !ext_refs.is_empty() {
            let _ = self.db.upsert_external_ids_batch(&ext_refs).await;
        }
        let _ = self.radarr_movie_compat_id(&item).await;

        let search_now = body
            .pointer("/addOptions/searchForMovie")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if search_now {
            let mgr = self.clone();
            let id_clone = item.id.clone();
            tokio::spawn(async move {
                let _ = mgr.radarr_compat_search_movie(&id_clone).await;
            });
        }

        Ok(self
            .catalog_item_to_radarr_json(&item, &profiles, &[], &[])
            .await)
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_update(&self, id: u64, body: Value) -> Result<Value> {
        let mut item = self.resolve_radarr_movie_item(id).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        if let Some(mon) = body.get("monitored").and_then(Value::as_bool) {
            item.monitored = mon;
        }
        if let Some(pid) = body.get("qualityProfileId").and_then(Value::as_u64) {
            if let Some((_, row)) = profiles
                .iter()
                .enumerate()
                .find(|(idx, p)| compat_quality_profile_id(&p.id, "radarr:", *idx) == pid)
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
        if let Some(ma) = body.get("minimumAvailability").and_then(Value::as_str) {
            item.metadata_json["minimum_availability"] = json!(ma);
        }
        item.updated_at = Utc::now();
        self.db.upsert_catalog_item(&item).await?;
        let files = self
            .db
            .list_media_files(Some(item.id.clone()))
            .await
            .unwrap_or_default();
        let details = self
            .db
            .list_media_file_details_for_item(&item.id)
            .await
            .unwrap_or_default();
        Ok(self
            .catalog_item_to_radarr_json(&item, &profiles, &files, &details)
            .await)
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_delete(
        &self,
        id: u64,
        delete_files: bool,
        add_import_exclusion: bool,
    ) -> Result<Value> {
        let item = self.resolve_radarr_movie_item(id).await?;
        let meta = RadarrMovieMeta::from_catalog_item(&item);

        if add_import_exclusion {
            if let Some(tid) = meta.tmdb_id {
                let _ = self
                    .add_movie_exclusion(tid, item.title.clone(), item.year)
                    .await;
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
            "exclusion_added": add_import_exclusion && meta.tmdb_id.is_some(),
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_files(
        &self,
        movie_id: Option<u64>,
        file_ids: Option<Vec<u64>>,
    ) -> Result<Value> {
        let items = match movie_id {
            Some(mid) => vec![self.resolve_radarr_movie_item(mid).await?],
            None => self.db.list_catalog_items(Some(MediaKind::Movie)).await?,
        };
        if items.is_empty() {
            return Ok(Value::Array(Vec::new()));
        }

        let item_compat_entries: Vec<(String, Option<u64>)> = items
            .iter()
            .map(|it| (it.id.clone(), Some(radarr_compat_movie_id_preferred(it))))
            .collect();
        let item_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "item", &item_compat_entries)
            .await
            .unwrap_or_default();

        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        let qdefs = self
            .db
            .list_quality_definitions(MediaKind::Movie)
            .await
            .unwrap_or_default();

        let (mut files_by_item, mut details_by_item) = if movie_id.is_some() {
            (HashMap::new(), HashMap::new())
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
            (f_map, d_map)
        };

        let mut per_item_data: Vec<(CatalogItem, u64, Vec<MediaFileEntry>, Vec<MediaFileDetailsRow>)> =
            Vec::with_capacity(items.len());
        let mut file_compat_entries: Vec<(String, Option<u64>)> = Vec::new();
        for it in items {
            let mcid = item_compat_ids
                .get(&it.id)
                .copied()
                .unwrap_or_else(|| radarr_compat_movie_id_preferred(&it));
            let files = if movie_id.is_some() {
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
            let details = if movie_id.is_some() {
                self.db
                    .list_media_file_details_for_item(&it.id)
                    .await
                    .unwrap_or_default()
            } else {
                details_by_item.remove(&it.id).unwrap_or_default()
            };
            for mf in &files {
                file_compat_entries.push((
                    mf.id.clone(),
                    Some(Self::radarr_movie_file_preferred_id(mf)),
                ));
            }
            per_item_data.push((it, mcid, files, details));
        }

        let file_compat_ids = self
            .db
            .get_or_assign_compat_ids_batch("radarr", "file", &file_compat_entries)
            .await
            .unwrap_or_default();

        let mut out = Vec::new();
        for (it, mcid, files, details) in per_item_data {
            let profile = Self::resolve_arr_quality_profile_from_rows(
                MediaKind::Movie,
                &it.quality_profile,
                &profiles,
                &qdefs,
            );
            for mf in files {
                let fid = file_compat_ids
                    .get(&mf.id)
                    .copied()
                    .unwrap_or_else(|| Self::radarr_movie_file_preferred_id(&mf));
                let det = details.iter().find(|d| d.media_file_id == mf.id);
                if let Some(ref wanted) = file_ids {
                    if !wanted.contains(&fid) {
                        continue;
                    }
                }
                out.push(Self::radarr_movie_file_to_json_with_id(
                    fid, mcid, &mf, det, &profile,
                ));
            }
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_movie_file_delete(&self, file_id: u64) -> Result<Value> {
        let mf_id = if let Some(internal) = self
            .db
            .resolve_compat_id("radarr", "file", file_id)
            .await?
        {
            internal
        } else {
            return Err(MonarrError::NotFound(format!(
                "radarr moviefile {file_id} not found"
            )));
        };
        let files = self.db.list_media_files(None).await?;
        let mf = files
            .into_iter()
            .find(|f| f.id == mf_id)
            .ok_or_else(|| MonarrError::NotFound(format!("radarr moviefile {file_id} not found")))?;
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
        } else {
            self.db.mark_media_file_superseded(&mf.id).await?;
        }
        Ok(json!({
            "deleted": verdict.safe_to_delete_file,
            "superseded": !verdict.safe_to_delete_file,
            "id": file_id,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_collections(&self) -> Result<Value> {
        let rows = self.db.list_movie_collections().await?;
        let mut out = Vec::with_capacity(rows.len());
        for c in rows {
            let cid = self
                .db
                .get_or_assign_compat_id("radarr", "collection", &c.id, Some(c.tmdb_id))
                .await
                .unwrap_or(c.tmdb_id);
            out.push(json!({
                "id": cid,
                "tmdbId": c.tmdb_id,
                "title": c.title,
                "monitored": c.monitored,
                "rootFolderPath": c.root_path,
                "overview": c.overview,
                "minimumAvailability": "released",
            }));
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_collection_update(&self, id: u64, body: Value) -> Result<Value> {
        let monitored = body
            .get("monitored")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let rows = self.db.list_movie_collections().await?;
        let internal_id = if let Some(iid) = self
            .db
            .resolve_compat_id("radarr", "collection", id)
            .await?
        {
            iid
        } else if let Some(found) = rows.iter().find(|r| r.tmdb_id == id) {
            found.id.clone()
        } else {
            return Err(MonarrError::NotFound(format!(
                "radarr collection {id} not found"
            )));
        };
        self.db
            .set_movie_collection_monitored(&internal_id, monitored)
            .await?;
        let updated_rows = self.db.list_movie_collections().await?;
        let col = updated_rows
            .into_iter()
            .find(|r| r.id == internal_id)
            .ok_or_else(|| MonarrError::NotFound(format!("radarr collection {id} not found")))?;
        Ok(json!({
            "id": id,
            "tmdbId": col.tmdb_id,
            "title": col.title,
            "monitored": col.monitored,
            "rootFolderPath": col.root_path,
            "overview": col.overview,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_exclusions_list(&self) -> Result<Value> {
        let rows = self.list_movie_exclusions().await?;
        let mut out = Vec::with_capacity(rows.len());
        for ex in rows {
            let tmdb_u64 = ex.external_id.parse::<u64>().unwrap_or(0);
            let cid = self
                .db
                .get_or_assign_compat_id(
                    "radarr",
                    "exclusion",
                    &ex.id,
                    (tmdb_u64 > 0).then_some(tmdb_u64),
                )
                .await
                .unwrap_or_else(|_| deterministic_compat_id(&ex.id, 1));
            out.push(json!({
                "id": cid,
                "tmdbId": tmdb_u64,
                "movieTitle": ex.title,
                "movieYear": ex.year.unwrap_or(0),
            }));
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_exclusion_add(&self, body: Value) -> Result<Value> {
        let tmdb_id = body
            .get("tmdbId")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
            .ok_or_else(|| MonarrError::Parse("exclusion missing 'tmdbId'".into()))?;
        let title = body
            .get("movieTitle")
            .or_else(|| body.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("Excluded Movie")
            .to_string();
        let year = body
            .get("movieYear")
            .or_else(|| body.get("year"))
            .and_then(Value::as_u64)
            .and_then(|y| u16::try_from(y).ok())
            .filter(|&y| y > 0);
        let row = self.add_movie_exclusion(tmdb_id, title, year).await?;
        let cid = self
            .db
            .get_or_assign_compat_id("radarr", "exclusion", &row.id, Some(tmdb_id))
            .await
            .unwrap_or(tmdb_id);
        Ok(json!({
            "id": cid,
            "tmdbId": tmdb_id,
            "movieTitle": row.title,
            "movieYear": row.year.unwrap_or(0),
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_exclusion_delete(&self, id: u64) -> Result<Value> {
        let internal_id = if let Some(iid) = self
            .db
            .resolve_compat_id("radarr", "exclusion", id)
            .await?
        {
            iid
        } else {
            let rows = self.list_movie_exclusions().await?;
            rows.into_iter()
                .find(|r| r.external_id == id.to_string() || deterministic_compat_id(&r.id, 1) == id)
                .map(|r| r.id)
                .ok_or_else(|| MonarrError::NotFound(format!("radarr exclusion {id} not found")))?
        };
        self.delete_movie_exclusion(&internal_id).await?;
        Ok(json!({ "deleted": true, "id": id }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_queue(&self) -> Result<Value> {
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
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let item_map: HashMap<String, CatalogItem> =
            items.into_iter().map(|i| (i.id.clone(), i)).collect();
        let mut compat_map = self
            .db
            .list_compat_id_map("radarr", "item")
            .await
            .unwrap_or_default();
        let movie_cat = self.media_cfg().movie_download_category;

        let mut matched_rows = Vec::with_capacity(transfers.len());
        let mut missing_compat: Vec<(String, Option<u64>)> = Vec::new();
        for t in transfers {
            let is_mv_cat = t
                .category
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&movie_cat));
            let hash_key = t.info_hash.to_ascii_lowercase();
            let binding = binding_map.get(&hash_key).and_then(|list| {
                list.iter()
                    .copied()
                    .find(|b| item_map.contains_key(&b.catalog_item_id))
                    .or_else(|| list.first().copied())
            });
            let matched_item = binding.and_then(|b| item_map.get(&b.catalog_item_id));
            if matched_item.is_none() && (!is_mv_cat || t.progress >= 1.0) {
                continue;
            }
            if t.progress >= 1.0
                && binding.is_some_and(|b| b.state == TransferBindingState::Seeding)
            {
                continue;
            }
            if let Some(it) = matched_item {
                if !compat_map.contains_key(&it.id) {
                    missing_compat.push((it.id.clone(), Some(radarr_compat_movie_id_preferred(it))));
                }
            }
            matched_rows.push((t, matched_item.map(|it| it.id.clone())));
        }

        if !missing_compat.is_empty() {
            if let Ok(assigned) = self
                .db
                .get_or_assign_compat_ids_batch("radarr", "item", &missing_compat)
                .await
            {
                compat_map.extend(assigned);
            }
        }

        let mut records = Vec::with_capacity(matched_rows.len());
        for (t, matched_item_id) in matched_rows {
            let movie_cid = matched_item_id.as_deref().map(|iid| {
                compat_map.get(iid).copied().unwrap_or_else(|| {
                    item_map
                        .get(iid)
                        .map(radarr_compat_movie_id_preferred)
                        .unwrap_or(0)
                })
            });
            let size_left = ((t.total_bytes as f64) * (1.0_f64 - t.progress).max(0.0)) as u64;
            let parsed = parse_movie_title(&t.name);
            records.push(json!({
                "id": deterministic_compat_id(&t.info_hash, 1),
                "movieId": movie_cid,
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
                "quality": quality_json_for_compat(MediaKind::Movie, &parsed.quality),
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

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_wanted(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        self.radarr_compat_wanted_paged(cutoff, 1, page_size).await
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_wanted_paged(
        &self,
        cutoff: bool,
        page: usize,
        page_size: usize,
    ) -> Result<Value> {
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        let mut records = Vec::new();
        if cutoff {
            let rows = self.db.list_wanted_cutoff_movies().await?;
            for row in rows {
                let qp = self
                    .resolve_arr_quality_profile(MediaKind::Movie, &row.item.quality_profile)
                    .await;
                let parsed = parse_movie_title(&row.media_file.path.to_string_lossy());
                let qm: QualityModel = row
                    .details
                    .as_ref()
                    .and_then(|d| serde_json::from_value(d.quality_json.clone()).ok())
                    .unwrap_or(parsed.quality);
                if !UpgradableSpecification::quality_cutoff_not_met(&qp, &qm, None) {
                    continue;
                }
                let details = row.details.into_iter().collect::<Vec<_>>();
                records.push(
                    self.catalog_item_to_radarr_json(
                        &row.item,
                        &profiles,
                        &[row.media_file],
                        &details,
                    )
                    .await,
                );
            }
        } else {
            let now = Utc::now();
            let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
            let items_with_files: HashSet<String> = self
                .db
                .list_media_files(None)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|f| f.catalog_item_id)
                .collect();
            for it in movies {
                if !it.monitored {
                    continue;
                }
                let meta = RadarrMovieMeta::from_catalog_item(&it);
                if !RadarrDomain::is_movie_available(&meta, 0, now) {
                    continue;
                }
                if items_with_files.contains(&it.id) {
                    continue;
                }
                records.push(
                    self.catalog_item_to_radarr_json(&it, &profiles, &[], &[])
                        .await,
                );
            }
        }
        let eff_page = page.max(1);
        let eff_size = page_size.max(1);
        let offset = (eff_page - 1).saturating_mul(eff_size);
        let total = records.len();
        let paged: Vec<Value> = records.into_iter().skip(offset).take(eff_size).collect();
        Ok(json!({
            "page": eff_page,
            "pageSize": eff_size,
            "sortKey": "digitalRelease",
            "sortDirection": "descending",
            "totalRecords": total,
            "records": paged,
        }))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_calendar(
        &self,
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
    ) -> Result<Value> {
        let items = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let profiles = self.db.list_quality_profiles(Some(MediaKind::Movie)).await?;
        let mut out = Vec::new();
        for it in items {
            let meta = RadarrMovieMeta::from_catalog_item(&it);
            let rel = RadarrDomain::effective_release_date(&meta);
            let in_window = match (rel, start, end) {
                (Some(dt), Some(s), Some(e)) => dt >= s && dt <= e,
                (Some(dt), Some(s), None) => dt >= s,
                (Some(dt), None, Some(e)) => dt <= e,
                (Some(_), None, None) => true,
                (None, _, _) => false,
            };
            if !in_window {
                continue;
            }
            let files = self
                .db
                .list_media_files(Some(it.id.clone()))
                .await
                .unwrap_or_default();
            let details = if files.is_empty() {
                Vec::new()
            } else {
                self.db
                    .list_media_file_details_for_item(&it.id)
                    .await
                    .unwrap_or_default()
            };
            out.push(
                self.catalog_item_to_radarr_json(&it, &profiles, &files, &details)
                    .await,
            );
        }
        Ok(Value::Array(out))
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_search_movie(&self, item_id: &str) -> Result<Value> {
        let rep = self
            .interactive_search(
                item_id,
                InteractiveSearchRequest {
                    node_id: None,
                    season: None,
                    profile: None,
                    user_invoked: Some(true),
                },
            )
            .await?;
        if let Some(best) = rep.results.into_iter().find(|r| r.approved) {
            let legacy_profile = self.resolve_profile(&rep.item.quality_profile).await;
            let mut eval = monarr_scoring::evaluate_release(&best.candidate.title, &legacy_profile);
            eval.custom_format_score = best.custom_format_score;
            let binding = self
                .grab_candidate_for_item(
                    &rep.item.id,
                    Vec::new(),
                    &best.candidate,
                    &eval,
                    Some(self.media_cfg().movie_download_category),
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

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_release_push(&self, body: Value) -> Result<Value> {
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
        let cand_imdb = body
            .get("imdbId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let cand_tmdb = body.get("tmdbId").and_then(Value::as_u64).filter(|&v| v > 0);
        let parsed = parse_movie_title(&title);
        let movies = self.db.list_catalog_items(Some(MediaKind::Movie)).await?;
        let canary_ids = self.media_cfg().movie_canary_item_ids;
        let canary_only = !canary_ids.is_empty();
        let matched = movies.into_iter().find(|it| {
            if !it.monitored || (canary_only && !canary_ids.contains(&it.id)) {
                return false;
            }
            let meta = RadarrMovieMeta::from_catalog_item(it);
            RadarrDomain::title_matches_movie(&parsed, cand_imdb.as_deref(), cand_tmdb, it, &meta)
        });
        let Some(item) = matched else {
            return Ok(json!([{ "approved": false, "rejections": ["Unknown Movie"] }]));
        };

        let profile = self
            .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
            .await;
        let custom_formats = self.load_custom_formats_for(MediaKind::Movie).await;
        let delay_profiles = self.load_delay_profiles_for(MediaKind::Movie).await;
        let item_tags = self.db.list_item_tags(&item.id).await.unwrap_or_default();
        let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
        let release_profiles = self.load_release_profiles_for(MediaKind::Movie).await;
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
        let existing_disk = files.first().map(|f| {
            let det = file_details.iter().find(|d| d.media_file_id == f.id);
            let fp = parse_movie_title(&f.path.to_string_lossy());
            let qm = det
                .and_then(|d| serde_json::from_value::<QualityModel>(d.quality_json.clone()).ok())
                .unwrap_or(fp.quality);
            ExistingMediaSnapshot {
                quality: qm,
                custom_format_score: f.score,
                release_group: det
                    .and_then(|d| d.release_group.clone())
                    .or(fp.release_group),
            }
        });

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
            categories: vec![2000],
            imdb_id: cand_imdb,
            tmdb_id: cand_tmdb,
            tvdb_id: None,
            protocol: body
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("torrent")
                .to_ascii_lowercase(),
            extra: BTreeMap::new(),
        };

        let decisions = RadarrDomain::evaluate_radarr_candidates(
            &item,
            &[cand.clone()],
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
            &item_tags,
            &HashSet::new(),
            &HashSet::new(),
            existing_disk,
            Vec::new(),
            0,
            false,
            &[],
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
        let legacy_profile = self.resolve_profile(&item.quality_profile).await;
        let mut eval = monarr_scoring::evaluate_release(&cand.title, &legacy_profile);
        eval.custom_format_score = dec.decision.custom_format_score;
        let binding = self
            .grab_candidate_for_item(
                &item.id,
                Vec::new(),
                &cand,
                &eval,
                Some(self.media_cfg().movie_download_category),
            )
            .await?;
        Ok(json!([{
            "approved": true,
            "rejections": [],
            "infoHash": binding.info_hash,
        }]))
    }

    pub(crate) async fn execute_shared_arr_periodic_command(
        &self,
        name: &str,
    ) -> Option<Result<Value>> {
        match name.trim().to_ascii_lowercase().as_str() {
            "refreshmonitoreddownloads" => {
                let (transfers_checked, reachable) = match tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    self.transfers.list_transfers(),
                )
                .await
                {
                    Ok(Ok(list)) => (list.len(), true),
                    _ => (0, false),
                };
                Some(Ok(json!({
                    "status": "completed",
                    "command": name,
                    "transfers_checked": transfers_checked,
                    "reachable": reachable,
                })))
            }
            "checkhealth" => Some(Ok(json!({ "health": "ok" }))),
            "messagingcleanup"
            | "housekeeping"
            | "backup"
            | "cleanuprecyclebin"
            | "applicationupdatecheck" => Some(Ok(json!({
                "status": "completed",
                "command": name,
            }))),
            _ => None,
        }
    }

    #[cfg(feature = "movies")]
    pub async fn radarr_compat_execute_command(&self, body: &Value) -> Result<Value> {
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("missing command 'name'".into()))?;
        let cmd_norm = name.trim().to_ascii_lowercase();
        match cmd_norm.as_str() {
            "rsssync" => {
                let rep = self.run_movie_rss_sync_cycle(None).await?;
                Ok(json!({ "rss_sync": rep }))
            }
            "refreshmovie" | "rescanmovie" => {
                let ids: Vec<u64> = body
                    .get("movieIds")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .or_else(|| {
                        body.get("movieId")
                            .and_then(Value::as_u64)
                            .map(|id| vec![id])
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    return self.refresh_movie_metadata(None).await;
                }
                let mut out = Vec::new();
                for id in ids {
                    let it = self.resolve_radarr_movie_item(id).await?;
                    out.push(self.refresh_movie_metadata(Some(&it.id)).await?);
                }
                Ok(json!({ "refreshed": out }))
            }
            "moviessearch" => {
                let ids: Vec<u64> = body
                    .get("movieIds")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .or_else(|| {
                        body.get("movieId")
                            .and_then(Value::as_u64)
                            .map(|id| vec![id])
                    })
                    .unwrap_or_default();
                let mut results = Vec::new();
                for id in ids {
                    let it = self.resolve_radarr_movie_item(id).await?;
                    results.push(self.radarr_compat_search_movie(&it.id).await?);
                }
                Ok(json!({ "results": results }))
            }
            "missingmoviessearch" | "cutoffunmetmoviessearch" => {
                let cutoff = cmd_norm == "cutoffunmetmoviessearch";
                let wanted = self.arr_compat_wanted_movies(cutoff, 25).await?;
                let mut results = Vec::new();
                if let Some(recs) = wanted.get("records").and_then(Value::as_array) {
                    for rec in recs {
                        if let Some(id) = rec.get("id").and_then(Value::as_u64) {
                            if let Ok(it) = self.resolve_radarr_movie_item(id).await {
                                results.push(self.radarr_compat_search_movie(&it.id).await?);
                            }
                        }
                    }
                }
                Ok(json!({ "results": results }))
            }
            "downloadedmoviesscan" => {
                let path = body
                    .get("path")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .ok_or_else(|| MonarrError::Parse("DownloadedMoviesScan missing 'path'".into()))?;
                let preview = self
                    .manual_import_preview(&path, Some(MediaKind::Movie))
                    .await?;
                Ok(json!({ "scan": preview }))
            }
            "renamemovie" | "renamefiles" => {
                let ids: Vec<u64> = body
                    .get("movieIds")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .or_else(|| {
                        body.get("movieId")
                            .and_then(Value::as_u64)
                            .map(|id| vec![id])
                    })
                    .unwrap_or_default();
                let mut renamed = Vec::new();
                for id in ids {
                    let it = self.resolve_radarr_movie_item(id).await?;
                    renamed.push(self.apply_rename(&it.id, false).await?);
                }
                Ok(json!({ "renamed": renamed }))
            }
            _ => {
                if let Some(res) = self.execute_shared_arr_periodic_command(name).await {
                    return res;
                }
                tracing::warn!(command = %name, "unsupported *arr compat command");
                Err(MonarrError::Parse(format!(
                    "unsupported radarr command '{name}'"
                )))
            }
        }
    }

    pub async fn arr_compat_wanted_movies(&self, cutoff: bool, page_size: usize) -> Result<Value> {
        #[cfg(feature = "movies")]
        {
            self.radarr_compat_wanted(cutoff, page_size).await
        }
        #[cfg(not(feature = "movies"))]
        {
            let _ = (cutoff, page_size);
            Ok(json!({ "page": 1, "pageSize": 20, "totalRecords": 0, "records": [] }))
        }
    }
}

#[cfg(all(test, feature = "movies"))]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::{routing::get, Router};
    use chrono::Duration;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{
        ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig, MutationPolicy,
    };
    use monarr_core::{
        AddTransferRequest, DeletePolicy, EventBus, ImportMode, SecretString, TransferAction,
        TransferBackendKind, TransferInfo, TransferState,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    struct MockMovieBackend {
        transfers: Mutex<Vec<TransferInfo>>,
        save_root: PathBuf,
    }

    #[async_trait]
    impl TransferBackend for MockMovieBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "mock-qbit-movies"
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
            let idx = self.transfers.lock().unwrap().len() + 1;
            let ih = format!("feedbeef0000{idx:04}");
            let info = TransferInfo {
                id: format!("mv-{idx}"),
                info_hash: ih,
                name: format!("Arrival.2016.1080p.WEB-DL-GRP.{idx}"),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("passthepopcorn.me".into()),
                tracker_status: Some("working".into()),
                category: req.category,
                tags: req.tags,
                save_path: self.save_root.clone(),
                total_bytes: 2_000_000_000,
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

    async fn spawn_movie_torznab(rss_xml: &'static str) -> String {
        let app = Router::new().route("/api", get(move || async move { rss_xml }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/api")
    }

    fn build_torznab_indexer(url: String) -> IndexerConfig {
        IndexerConfig {
            id: "ptp".into(),
            name: "PTP".into(),
            kind: IndexerKind::Torznab,
            url,
            api_key: Some(SecretString::new("ptp-test-key")),
            cookie: None,
            enabled: true,
            requests_per_minute: 60,
            burst: 10,
            priority: 1,
            categories: vec![2000],
            rss_interval_secs: None,
            max_queries_per_hour: None,
            interactive_reserve: None,
            hunt_enabled: true,
            proxy_url: None,
            ignore_env_proxy: None,
            egress_group: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn movie_rss_sync_dry_run_live_canary_availability_and_mutation_policy() {
        let dir = tempdir().unwrap();
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP</title>
      <guid>m1</guid>
      <link>magnet:?xt=urn:btih:1111222233334444</link>
      <enclosure url="magnet:?xt=urn:btih:1111222233334444" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="imdb" value="2543164" />
      <torznab:attr name="tmdbid" value="329865" />
    </item>
    <item>
      <title>Future.Film.2028.1080p.WEB-DL-GRP</title>
      <guid>m2</guid>
      <link>magnet:?xt=urn:btih:5555666677778888</link>
      <enclosure url="magnet:?xt=urn:btih:5555666677778888" length="4500000000" type="application/x-bittorrent" />
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#;
        let url = spawn_movie_torznab(rss_xml).await;

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[build_torznab_indexer(url)],
            db.clone(),
            events.clone(),
        )
        .unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: true,
                movie_canary_item_ids: vec!["radarr:329865".into(), "radarr:999999".into()],
                movie_download_category: "movies".into(),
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
        // Released available movie
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116,
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Future unreleased movie (excluded until digital_release)
        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:999999".into(),
            kind: MediaKind::Movie,
            title: "Future Film".into(),
            year: Some(2028),
            external_id: None,
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Future Film (2028)"),
            status: "unreleased".into(),
            metadata_json: json!({
                "tmdb_id": 999999,
                "minimum_availability": "released",
                "digital_release": (now + Duration::days(120)).to_rfc3339(),
                "runtime": 100,
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // 1. Default dry-run: simulates grab for Arrival, skips Future Film as not_yet_available
        let dry = mgr.run_movie_rss_sync_cycle(None).await.unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.would_grab.len(), 1);
        assert_eq!(dry.would_grab[0]["catalog_item_id"], "radarr:329865");
        assert!(dry.grabbed.is_empty());
        assert!(dry
            .skipped
            .iter()
            .any(|s| s["catalog_item_id"] == "radarr:999999" && s["reason"] == "not_yet_available"));
        assert_eq!(backend.transfers.lock().unwrap().len(), 0);

        // 2. MutationPolicy locked with allow_movies_in_shadow = false must fail closed on live RSS sync
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_tv_in_shadow: true,
            allow_movies_in_shadow: false,
        });
        let blocked = mgr.run_movie_rss_sync_cycle(Some(false)).await;
        assert!(matches!(blocked, Err(MonarrError::Policy(_))));

        // 3. Unlock and run live sync -> grabs Arrival into "movies" category
        mgr.set_mutation_policy(MutationPolicy::default());
        let live = mgr.run_movie_rss_sync_cycle(Some(false)).await.unwrap();
        assert!(!live.dry_run);
        assert_eq!(live.grabbed.len(), 1);
        assert_eq!(live.grabbed[0]["category"], "movies");
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
        assert_eq!(
            backend.transfers.lock().unwrap()[0].category.as_deref(),
            Some("movies")
        );
    }

    #[tokio::test]
    async fn movie_irc_announce_auto_grabs_monitored_available_movie() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                movie_download_category: "movies".into(),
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
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116,
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let binding = mgr
            .handle_irc_announce_movie(
                "racer:catalog",
                "ptp",
                "Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP",
                "magnet:?xt=urn:btih:aaaa2222bbbb3333",
                4_000_000_000,
                true,
                now,
            )
            .await
            .unwrap()
            .expect("IRC announce should grab monitored movie");
        assert_eq!(binding.catalog_item_id, "radarr:329865");
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
        assert_eq!(
            backend.transfers.lock().unwrap()[0].category.as_deref(),
            Some("movies")
        );

        // Repeat within 15m deduplication window is skipped.
        let dup = mgr
            .handle_irc_announce_movie(
                "racer:catalog",
                "ptp",
                "Arrival.2016.1080p.WEB-DL.DDP5.1.H.264-GRP",
                "magnet:?xt=urn:btih:aaaa2222bbbb3333",
                4_000_000_000,
                true,
                now,
            )
            .await
            .unwrap();
        assert!(dup.is_none());
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unbound_movie_completion_imports_hardlink_and_upgrade_marks_locked_old_file_superseded()
    {
        let dir = tempdir().unwrap();
        let dl_v1 = dir.path().join("Downloads/Arrival.720p");
        let dl_v2 = dir.path().join("Downloads/Arrival.2160p");
        std::fs::create_dir_all(&dl_v1).unwrap();
        std::fs::create_dir_all(&dl_v2).unwrap();
        let src_v1 = dl_v1.join("Arrival.2016.720p.WEB-DL-OLD.mkv");
        let src_v2 = dl_v2.join("Arrival.2016.2160p.UHD.BluRay.REMUX-NEW.mkv");
        std::fs::write(&src_v1, b"v1-720p-movie-payload").unwrap();
        std::fs::write(&src_v2, b"v2-2160p-remux-payload").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(vec![TransferInfo {
                id: "ext-mv-1".into(),
                info_hash: "cafe000011112222".into(),
                name: "Arrival.2016.720p.WEB-DL-OLD".into(),
                backend: TransferBackendKind::Qbittorrent,
                state: TransferState::Seeding,
                is_private: true,
                tracker_domain: Some("passthepopcorn.me".into()),
                tracker_status: Some("working".into()),
                category: Some("movies".into()),
                tags: Vec::new(),
                save_path: dl_v1.clone(),
                total_bytes: 21,
                downloaded_bytes: 21,
                uploaded_bytes: 0,
                download_rate_bps: 0,
                upload_rate_bps: 0,
                progress: 1.0,
                ratio: 1.0,
                seed_time_secs: 60,
                added_at: Utc::now(),
                completed_at: Some(Utc::now()),
                files: Vec::new(),
                last_activity_at: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                client_state: None,
            }]),
            save_root: dl_v1.clone(),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_download_category: "movies".into(),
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
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({ "tmdb_id": 329865, "imdb_id": "tt2543164" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Unbound completion binds via `movie_download_category = "movies"` and imports v1 hardlink.
        let imported1 = mgr
            .process_completed_transfer("cafe000011112222", &dl_v1)
            .await
            .unwrap();
        assert_eq!(imported1.len(), 1);
        assert!(imported1[0].hardlinked);
        assert!(imported1[0].dest_path.exists());

        // Import upgraded v2 while v1 has nlink > 1 + HnR lock -> v1 disk file preserved,
        // v1 DB row marked superseded = 1, and list_media_files returns only v2.
        let imported2 = mgr
            .import_file_with_nodes_and_safety(
                "radarr:329865",
                &src_v2,
                "Arrival.2016.2160p.UHD.BluRay.REMUX-NEW",
                Some("dead333344445555".into()),
                &[],
            )
            .await
            .unwrap();
        assert!(imported1[0].dest_path.exists(), "hardlinked v1 must not be unlinked");
        assert!(imported2.dest_path.exists());

        let active = db
            .list_media_files(Some("radarr:329865".into()))
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, imported2.media_file_id);

        let all = db
            .list_media_files_including_superseded(Some("radarr:329865".into()))
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn quality_definitions_override_applied_to_resolved_profile() {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        mgr.arr_compat_quality_definition_upsert(
            MediaKind::Movie,
            json!({
                "id": 3,
                "quality": { "id": 3, "name": "WEBDL-1080p" },
                "title": "WEBDL-1080p",
                "minSize": 12.5,
                "maxSize": 88.0,
                "preferredSize": 70.0
            }),
        )
        .await
        .unwrap();

        let qp = mgr
            .resolve_arr_quality_profile(MediaKind::Movie, "hd-1080p")
            .await;
        let (min_sz, max_sz, pref_sz) = qp.size_bounds_for(ArrQuality::Webdl1080p);
        assert_eq!(min_sz, Some(12.5));
        assert_eq!(max_sz, Some(88.0));
        assert_eq!(pref_sz, Some(70.0));
    }

    #[tokio::test]
    async fn manual_import_preview_and_execute_imports_movie() {
        let dir = tempdir().unwrap();
        let inbox = dir.path().join("Inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let mkv = inbox.join("Arrival.2016.1080p.WEB-DL-GRP.mkv");
        std::fs::write(&mkv, b"manual-import-bytes").unwrap();

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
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
            id: "radarr:329865".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "hd-1080p".into(),
            root_path: movie_root.join("Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({ "tmdb_id": 329865, "imdb_id": "tt2543164" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let preview = mgr
            .manual_import_preview(&inbox, Some(MediaKind::Movie))
            .await
            .unwrap();
        let arr = preview.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["catalogItemId"], "radarr:329865");
        assert!(arr[0]["rejections"].as_array().unwrap().is_empty());

        let exec = mgr
            .manual_import_execute(vec![ManualImportExecuteItem {
                path: mkv.to_string_lossy().to_string(),
                catalog_item_id: "radarr:329865".into(),
                node_ids: Vec::new(),
                release_title: Some("Arrival.2016.1080p.WEB-DL-GRP".into()),
                info_hash: None,
            }])
            .await
            .unwrap();
        assert_eq!(exec["imported"].as_array().unwrap().len(), 1);
        assert!(exec["failed"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn radarr_compat_movie_crud_collections_exclusions_commands_and_release_push() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let backend = Arc::new(MockMovieBackend {
            transfers: Mutex::new(Vec::new()),
            save_root: dir.path().join("Downloads"),
        });
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let movie_root = dir.path().join("Library/movies");
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: movie_root.clone(),
                movie_download_category: "movies".into(),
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
        // Add movie via Radarr compat
        let added = mgr
            .radarr_compat_movie_add(json!({
                "title": "Arrival",
                "year": 2016,
                "tmdbId": 329865,
                "imdbId": "tt2543164",
                "monitored": true,
                "minimumAvailability": "released",
                "digitalRelease": (now - Duration::days(30)).to_rfc3339(),
                "runtime": 116,
            }))
            .await
            .unwrap();
        let cid = added["id"].as_u64().unwrap();
        assert_eq!(cid, 329865);
        assert_eq!(
            mgr.radarr_compat_movie_get(cid).await.unwrap()["title"],
            "Arrival"
        );

        // Release push evaluates & grabs
        let push = mgr
            .radarr_compat_release_push(json!({
                "title": "Arrival.2016.1080p.WEB-DL-GRP",
                "downloadUrl": "magnet:?xt=urn:btih:bbbb111122223333",
                "imdbId": "tt2543164",
                "tmdbId": 329865,
                "size": 4_000_000_000_u64,
                "seeders": 12,
                "protocol": "torrent"
            }))
            .await
            .unwrap();
        assert_eq!(push[0]["approved"], true);
        assert_eq!(backend.transfers.lock().unwrap().len(), 1);

        // DB-backed command lifecycle
        let cmd = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "RssSync" }))
            .await
            .unwrap();
        let cmd_id = cmd["id"].as_u64().unwrap();
        assert_eq!(cmd["status"], "completed");
        assert_eq!(
            mgr.arr_compat_command_get("radarr", cmd_id).await.unwrap()["name"],
            "RssSync"
        );
        assert_eq!(
            mgr.arr_compat_commands_list("radarr")
                .await
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Collection update + exclusion add/enforcement on re-add
        db.upsert_movie_collection(&monarr_db::MovieCollectionRow {
            id: "radarr-main:col:422837".into(),
            tmdb_id: 422837,
            title: "Dune Collection".into(),
            monitored: false,
            quality_profile: "default".into(),
            root_path: movie_root.to_string_lossy().to_string(),
            overview: None,
            updated_at: now,
        })
        .await
        .unwrap();
        let col_upd = mgr
            .radarr_compat_collection_update(422837, json!({ "monitored": true }))
            .await
            .unwrap();
        assert_eq!(col_upd["monitored"], true);

        let del = mgr.radarr_compat_movie_delete(cid, false, true).await.unwrap();
        assert_eq!(del["deleted"], true);
        assert_eq!(del["exclusion_added"], true);

        let readd_err = mgr
            .radarr_compat_movie_add(json!({ "title": "Arrival", "tmdbId": 329865 }))
            .await
            .unwrap_err();
        assert!(matches!(readd_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn movie_update_and_domain_tags_crud_work() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("Library/movies"),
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
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            id: "radarr:4".into(),
            name: "Ultra-HD".into(),
            kind: MediaKind::Movie,
            source_app: Some("radarr".into()),
            profile_json: json!({ "id": 4, "name": "Ultra-HD" }),
            updated_at: now,
        })
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "radarr:100".into(),
            kind: MediaKind::Movie,
            title: "Blade Runner".into(),
            year: Some(1982),
            external_id: Some("tmdb:78".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("Library/movies/Blade Runner (1982)"),
            status: "wanted".into(),
            metadata_json: json!({ "tmdb_id": 78 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:200".into(),
            kind: MediaKind::Tv,
            title: "Some Show".into(),
            year: Some(2020),
            external_id: Some("tvdb:200".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("Library/tv/Some Show"),
            status: "wanted".into(),
            metadata_json: json!({ "tvdb_id": 200 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // movie_update updates monitored + quality_profile_id
        let updated = mgr
            .movie_update("radarr:100", Some(false), Some(4))
            .await
            .unwrap();
        assert_eq!(updated["item"]["monitored"], false);
        assert_eq!(updated["item"]["status"], "unmonitored");
        assert_eq!(updated["item"]["quality_profile"], "Ultra-HD");

        // movie_update returns 404 NotFound for missing or non-movie items
        assert!(matches!(
            mgr.movie_update("radarr:missing", Some(true), None).await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            mgr.movie_update("sonarr:200", Some(true), None).await,
            Err(MonarrError::NotFound(_))
        ));

        // Domain-aware tags CRUD
        let rad_tag = mgr.arr_compat_tag_create("radarr", "hdr").await.unwrap();
        let rad_id = rad_tag["id"].as_u64().unwrap();
        let son_tag = mgr.arr_compat_tag_create("sonarr", "anime").await.unwrap();
        let son_id = son_tag["id"].as_u64().unwrap();

        let rad_tags = mgr.arr_compat_tags("radarr").await.unwrap();
        assert_eq!(rad_tags.as_array().unwrap().len(), 1);
        assert_eq!(rad_tags[0]["label"], "hdr");

        let son_tags = mgr.arr_compat_tags("sonarr").await.unwrap();
        assert_eq!(son_tags.as_array().unwrap().len(), 1);
        assert_eq!(son_tags[0]["label"], "anime");

        // Rename preserves ID and isolates domain
        let renamed = mgr
            .arr_compat_tag_update("radarr", rad_id, "dolby-vision")
            .await
            .unwrap();
        assert_eq!(renamed["id"], rad_id);
        assert_eq!(renamed["label"], "dolby-vision");

        // Updating/deleting wrong domain or missing ID returns 404
        assert!(matches!(
            mgr.arr_compat_tag_update("sonarr", 9999, "x").await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            mgr.arr_compat_tag_delete("radarr", 9999).await,
            Err(MonarrError::NotFound(_))
        ));

        let del = mgr.arr_compat_tag_delete("radarr", rad_id).await.unwrap();
        assert_eq!(del["deleted"], true);
        assert!(mgr.arr_compat_tags("radarr").await.unwrap().as_array().unwrap().is_empty());
        assert_eq!(
            mgr.arr_compat_tags("sonarr").await.unwrap()[0]["id"],
            son_id
        );
    }

    #[tokio::test]
    async fn compat_history_pagination_quality_queue_and_path_containment_work() {
        let dir = tempdir().unwrap();
        let mv_root = dir.path().join("movies");
        std::fs::create_dir_all(&mv_root).unwrap();
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: mv_root.clone(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );

        // Path traversal / outside-root add must fail closed.
        let bad_root = mgr
            .radarr_compat_movie_add(json!({
                "title": "Escape",
                "tmdbId": 1001,
                "rootFolderPath": "/etc"
            }))
            .await;
        assert!(matches!(bad_root, Err(MonarrError::Policy(_))));

        let bad_trav = mgr
            .radarr_compat_movie_add(json!({
                "title": "Escape2",
                "tmdbId": 1002,
                "rootFolderPath": mv_root.to_string_lossy(),
                "path": format!("{}/../outside", mv_root.display())
            }))
            .await;
        assert!(matches!(bad_trav, Err(MonarrError::Policy(_))));

        // Valid add succeeds.
        let added = mgr
            .radarr_compat_movie_add(json!({
                "title": "Dune",
                "year": 2021,
                "tmdbId": 438631,
                "rootFolderPath": mv_root.to_string_lossy()
            }))
            .await
            .unwrap();
        assert_eq!(added["title"], "Dune");

        // Standard periodic commands succeed cleanly; unsupported command returns explicit error.
        let rmd = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "RefreshMonitoredDownloads" }))
            .await
            .unwrap();
        assert_eq!(rmd["status"], "completed");
        let health = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "CheckHealth" }))
            .await
            .unwrap();
        assert_eq!(health["status"], "completed");
        for cmd in [
            "MessagingCleanup",
            "Housekeeping",
            "Backup",
            "CleanUpRecycleBin",
            "ApplicationUpdateCheck",
            "RenameMovie",
        ] {
            let res = mgr
                .radarr_compat_execute_command(&json!({ "name": cmd }))
                .await
                .unwrap();
            assert!(res.is_object());
        }
        let cmd_err = mgr
            .arr_compat_command_execute("radarr", json!({ "name": "BogusCommand" }))
            .await;
        assert!(matches!(cmd_err, Err(MonarrError::Parse(_))));

        // Paged history returns real totalRecords, (page-1)*pageSize slicing, and parsed quality.
        let now = Utc::now();
        for idx in 0..3 {
            db.insert_grab_history(&monarr_core::GrabHistoryRecord {
                id: format!("g-{idx}"),
                indexer_id: "btn".into(),
                catalog_item_id: "radarr:438631".into(),
                node_id: None,
                info_hash: Some(format!("hash{idx}")),
                release_title: format!("Dune.2021.2160p.WEB-DL.DDP5.1-GRP{idx}"),
                score: 100,
                outcome: "grabbed".into(),
                reason: Some("ok".into()),
                created_at: now - Duration::seconds(idx as i64 * 10),
            })
            .await
            .unwrap();
        }
        let page2 = mgr.radarr_compat_history_paged(2, 2).await.unwrap();
        assert_eq!(page2["page"], 2);
        assert_eq!(page2["pageSize"], 2);
        assert_eq!(page2["totalRecords"], 3);
        let recs = page2["records"].as_array().unwrap();
        assert_eq!(recs.len(), 1);
        assert_ne!(recs[0]["quality"]["quality"]["name"], "Unknown");
        assert_eq!(recs[0]["quality"]["quality"]["name"], "WEBDL-2160p");
    }
}

