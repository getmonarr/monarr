pub mod curator;
pub mod http;
pub mod reconcile;
pub mod sources;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use curator::{
    apply_decision_to_db, build_backend, run_curator_pass, CurateRunReport, CuratorDecision,
};
use http::PoliteHttpClient;
use monarr_core::config::{HorizonConfig, HorizonCuratorConfig};
use monarr_core::{Module, ModuleId, MonarrConfig, MonarrError, Result};
use monarr_db::horizon::{
    normalize_title_key, HorizonAuditRow, HorizonCardView, HorizonConflictRow,
    HorizonMonthlyPremieresView, HorizonNextEventView, HorizonNextQuery, HorizonPremieresQuery,
    HorizonRecentQuery, HorizonSourceStateRow, HorizonTitleRow, HorizonTmdbEnrichment,
};
use monarr_db::Database;
use monarr_indexers::btn_rpc::BtnJsonRpcClient;
use monarr_kernel::TokenBucket;
#[cfg(test)]
use reconcile::reconcile_sightings;
use reconcile::{reconcile_sightings_batch, record_parser_drift_if_needed, ReconcileSummary};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[cfg(test)]
use sources::RawSighting;
use sources::{EpguidesEntry, SourceBatchResult};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonCalendarPage {
    pub items: Vec<Value>,
    pub total: usize,
    pub truncated: bool,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceSyncReport {
    pub source: String,
    pub status: String, // "ok" | "not_modified" | "skipped" | "error"
    pub items: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonSyncReport {
    pub sources: Vec<SourceSyncReport>,
    pub observations_upserted: usize,
    pub titles_touched: usize,
    pub events_upserted: usize,
    pub conflicts_opened: usize,
    pub library_linked: usize,
    pub library_writeback_skipped_reason: Option<String>,
    pub synced_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HorizonStatusView {
    pub module: String,
    pub curator_enabled: bool,
    pub curator_backend: String,
    pub stats: monarr_db::horizon::HorizonStats,
    pub sources: Vec<HorizonSourceStateRow>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResolveConflictInput {
    pub decision: String,
    pub chosen_observation_id: Option<String>,
    pub source_title_id: Option<String>,
    pub target_title_id: Option<String>,
    pub reasoning: Option<String>,
}

pub struct HorizonEngine {
    config: Arc<RwLock<MonarrConfig>>,
    db: Database,
    http: PoliteHttpClient,
    btn_rpc: Arc<RwLock<Option<Arc<BtnJsonRpcClient>>>>,
    sync_lock: tokio::sync::Mutex<()>,
    tmdb_enrich_bucket: TokenBucket,
    #[cfg(test)]
    allow_loopback_tmdb_for_test: bool,
}

impl HorizonEngine {
    pub fn new(config: Arc<RwLock<MonarrConfig>>, db: Database) -> Result<Self> {
        let (ua, max_bytes) = if let Ok(cfg) = config.try_read() {
            (cfg.horizon.user_agent.clone(), cfg.horizon.max_body_bytes)
        } else {
            let d = HorizonConfig::default();
            (d.user_agent, d.max_body_bytes)
        };
        let http = PoliteHttpClient::new(ua, max_bytes)?;
        Ok(Self {
            config,
            db,
            http,
            btn_rpc: Arc::new(RwLock::new(None)),
            sync_lock: tokio::sync::Mutex::new(()),
            tmdb_enrich_bucket: TokenBucket::new(240, 5),
            #[cfg(test)]
            allow_loopback_tmdb_for_test: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_with_loopback_tmdb_for_test(
        config: Arc<RwLock<MonarrConfig>>,
        db: Database,
    ) -> Result<Self> {
        let mut engine = Self::new(config, db)?;
        engine.allow_loopback_tmdb_for_test = true;
        Ok(engine)
    }

    pub async fn cleanup_legacy_overviews(&self) -> Result<(usize, usize)> {
        self.db.horizon_cleanup_synthetic_overviews().await
    }

    pub async fn set_btn_rpc_client(&self, client: Option<Arc<BtnJsonRpcClient>>) {
        *self.btn_rpc.write().await = client;
    }

    pub async fn has_btn_rpc_client(&self) -> bool {
        self.btn_rpc.read().await.is_some()
    }

    pub async fn status(&self) -> Result<HorizonStatusView> {
        let cfg = self.config.read().await;
        let stats = self.db.horizon_stats().await?;
        let sources = self.db.horizon_list_source_states().await?;
        Ok(HorizonStatusView {
            module: "horizon".to_string(),
            curator_enabled: cfg.horizon.curator.enabled,
            curator_backend: cfg.horizon.curator.backend.clone(),
            stats,
            sources,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn list_next(
        &self,
        kind: Option<String>,
        milestone: Option<String>,
        in_library_only: bool,
        days: Option<u16>,
        q: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<(Vec<HorizonNextEventView>, usize)> {
        let now = Utc::now();
        let from_utc = Some(now - Duration::hours(6));
        let to_utc = days.map(|d| now + Duration::days(i64::from(d.clamp(1, 365))));
        self.db
            .horizon_list_next_events(HorizonNextQuery {
                kind,
                milestone,
                in_library_only,
                premieres_only: false,
                from_utc,
                to_utc,
                q,
                limit,
                offset,
            })
            .await
    }

    pub async fn list_recent_additions(
        &self,
        q: HorizonRecentQuery,
    ) -> Result<(Vec<HorizonCardView>, usize, Vec<String>, Vec<String>)> {
        self.db.horizon_list_recent_additions(q).await
    }

    pub async fn list_monthly_premieres(
        &self,
        q: HorizonPremieresQuery,
    ) -> Result<HorizonMonthlyPremieresView> {
        self.db.horizon_list_monthly_premieres(q).await
    }

    pub async fn get_title(&self, title_id: &str) -> Result<Option<HorizonTitleRow>> {
        self.db.horizon_get_title(title_id).await
    }

    pub async fn link_title_to_catalog(&self, title_id: &str, catalog_item_id: &str) -> Result<()> {
        self.db
            .horizon_link_single_title_to_catalog(title_id, catalog_item_id)
            .await
    }

    pub async fn set_title_curation_state(&self, title_id: &str, state: &str) -> Result<()> {
        if state != "active" && state != "ignored" {
            return Err(MonarrError::Parse(format!(
                "invalid curation_state '{state}' (expected active|ignored)"
            )));
        }
        self.db
            .horizon_set_title_curation_state(title_id, state)
            .await
    }

    pub async fn list_conflicts(&self, status: Option<&str>, limit: usize) -> Result<Vec<Value>> {
        let rows = self.db.horizon_list_conflicts(status, limit).await?;
        let mut enriched = Vec::with_capacity(rows.len());
        for row in rows {
            let observations = self
                .db
                .horizon_get_observations_by_ids(&row.observation_ids)
                .await?;
            let mut candidates = Vec::new();
            for tid in &row.candidate_title_ids {
                if let Some(t) = self.db.horizon_get_title(tid).await? {
                    candidates.push(t);
                }
            }
            enriched.push(json!({
                "id": row.id,
                "conflict_kind": row.conflict_kind,
                "status": row.status,
                "title_id": row.title_id,
                "event_id": row.event_id,
                "summary": row.summary,
                "observation_ids": row.observation_ids,
                "candidate_title_ids": row.candidate_title_ids,
                "observations": observations,
                "candidates": candidates,
                "resolution_json": row.resolution_json,
                "created_at": row.created_at,
                "updated_at": row.updated_at,
            }));
        }
        Ok(enriched)
    }

    pub async fn audit_log(&self, limit: usize) -> Result<Vec<HorizonAuditRow>> {
        self.db.horizon_list_audit(limit).await
    }

    pub async fn sync_all(&self, filter_sources: Option<Vec<String>>) -> Result<HorizonSyncReport> {
        let _guard = self.sync_lock.lock().await;
        if let Err(e) = self.cleanup_legacy_overviews().await {
            warn!(error = %e, "horizon legacy overview cleanup failed");
        }
        let (dcfg, tmdb_key, tmdb_base, tvdb_key, lock_mutations) = {
            let cfg = self.config.read().await;
            let tmdb = cfg
                .media
                .tmdb_api_key
                .as_ref()
                .map(|s| s.expose_secret().to_string())
                .or_else(|| std::env::var("TMDB_API_KEY").ok())
                .filter(|s| !s.trim().is_empty());
            let tmdb_base = cfg
                .media
                .tmdb_base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("https://api.themoviedb.org/3")
                .trim_end_matches('/')
                .to_string();
            let tvdb = cfg
                .media
                .tvdb_api_key
                .as_ref()
                .map(|s| s.expose_secret().to_string())
                .or_else(|| std::env::var("TVDB_API_KEY").ok())
                .filter(|s| !s.trim().is_empty());
            (
                cfg.horizon.clone(),
                tmdb,
                tmdb_base,
                tvdb,
                cfg.general.lock_runtime_mutations,
            )
        };

        let wants = |name: &str, enabled: bool| -> bool {
            if !enabled {
                return false;
            }
            match &filter_sources {
                Some(list) if !list.is_empty() => list.iter().any(|s| s.eq_ignore_ascii_case(name)),
                _ => true,
            }
        };

        let mut source_reports = Vec::new();
        let mut epguides_entries: Vec<EpguidesEntry> = Vec::new();
        let mut drift_conflicts = 0usize;
        let mut summary = ReconcileSummary::default();
        let write_catalog_meta = dcfg.enrich_library && !lock_mutations;
        let threshold_hours = dcfg.conflict_threshold_hours;

        // Collect & reconcile enabled sources one at a time so peak heap stays well under 256 MB.
        if wants("epguides", dcfg.sources.epguides) {
            let res = sources::epguides::collect(&self.http, &self.db).await;
            self.handle_source_outcome(
                "epguides",
                res,
                &mut source_reports,
                &mut epguides_entries,
                &mut drift_conflicts,
                &mut summary,
                threshold_hours,
                write_catalog_meta,
            )
            .await;
        }
        if wants("tvmaze", dcfg.sources.tvmaze) {
            let res = sources::tvmaze::collect(
                &self.http,
                &self.db,
                &dcfg.tv_countries,
                dcfg.lookahead_days,
            )
            .await;
            self.handle_source_outcome(
                "tvmaze",
                res,
                &mut source_reports,
                &mut epguides_entries,
                &mut drift_conflicts,
                &mut summary,
                threshold_hours,
                write_catalog_meta,
            )
            .await;
        }
        if wants("pogdesign", dcfg.sources.pogdesign) {
            let res = sources::pogdesign::collect(&self.http, &self.db).await;
            self.handle_source_outcome(
                "pogdesign",
                res,
                &mut source_reports,
                &mut epguides_entries,
                &mut drift_conflicts,
                &mut summary,
                threshold_hours,
                write_catalog_meta,
            )
            .await;
        }

        // Release epguides lookup table before fetching movie/Wikipedia sources.
        epguides_entries.clear();
        epguides_entries.shrink_to_fit();

        if wants("dvdsreleasedates", dcfg.sources.dvdsreleasedates) {
            let res = sources::dvdsreleasedates::collect(&self.http, &self.db).await;
            self.handle_source_outcome(
                "dvdsreleasedates",
                res,
                &mut source_reports,
                &mut epguides_entries,
                &mut drift_conflicts,
                &mut summary,
                threshold_hours,
                write_catalog_meta,
            )
            .await;
        }
        if wants("bluray_rss", dcfg.sources.bluray_rss) {
            let res = sources::bluray_rss::collect(&self.http, &self.db).await;
            self.handle_source_outcome(
                "bluray_rss",
                res,
                &mut source_reports,
                &mut epguides_entries,
                &mut drift_conflicts,
                &mut summary,
                threshold_hours,
                write_catalog_meta,
            )
            .await;
        }
        if wants("the_numbers", dcfg.sources.the_numbers) {
            let res = sources::the_numbers::collect(&self.http, &self.db).await;
            self.handle_source_outcome(
                "the_numbers",
                res,
                &mut source_reports,
                &mut epguides_entries,
                &mut drift_conflicts,
                &mut summary,
                threshold_hours,
                write_catalog_meta,
            )
            .await;
        }
        if wants("wikipedia", dcfg.sources.wikipedia) {
            let res = sources::wikipedia::collect(&self.http, &self.db).await;
            self.handle_source_outcome(
                "wikipedia",
                res,
                &mut source_reports,
                &mut epguides_entries,
                &mut drift_conflicts,
                &mut summary,
                threshold_hours,
                write_catalog_meta,
            )
            .await;
        }
        if wants("tmdb", dcfg.sources.tmdb) {
            if let Some(ref key) = tmdb_key {
                let res = sources::tmdb_tvdb::collect_tmdb(&self.http, &self.db, key).await;
                self.handle_source_outcome(
                    "tmdb",
                    res,
                    &mut source_reports,
                    &mut epguides_entries,
                    &mut drift_conflicts,
                    &mut summary,
                    threshold_hours,
                    write_catalog_meta,
                )
                .await;
            } else {
                source_reports.push(SourceSyncReport {
                    source: "tmdb".to_string(),
                    status: "skipped".to_string(),
                    items: 0,
                    error: Some("no TMDB API key configured".to_string()),
                });
            }
        }
        if wants("tvdb", dcfg.sources.tvdb) {
            if let Some(ref key) = tvdb_key {
                let res = sources::tmdb_tvdb::collect_tvdb(&self.http, &self.db, key).await;
                self.handle_source_outcome(
                    "tvdb",
                    res,
                    &mut source_reports,
                    &mut epguides_entries,
                    &mut drift_conflicts,
                    &mut summary,
                    threshold_hours,
                    write_catalog_meta,
                )
                .await;
            } else {
                source_reports.push(SourceSyncReport {
                    source: "tvdb".to_string(),
                    status: "skipped".to_string(),
                    items: 0,
                    error: Some("no TVDB API key configured".to_string()),
                });
            }
        }

        if wants("reddit_buzz", dcfg.sources.reddit_buzz) {
            let posts = sources::buzz_reddit::collect_hot_posts(&self.http, &self.db).await;
            if !posts.is_empty() {
                if let Ok(active_titles) = self.db.horizon_list_active_title_keys().await {
                    let lookup: Vec<(String, String, String)> = active_titles
                        .iter()
                        .map(|(id, kind, norm, _, _, _)| (id.clone(), kind.clone(), norm.clone()))
                        .collect();
                    let mentions = sources::buzz_reddit::match_reddit_mentions(&posts, &lookup);
                    let matched_count = mentions.len();
                    for (tid, _kind, _norm, mut signals, rating, src_count) in active_titles {
                        if let Some(&count) = mentions.get(&tid) {
                            if let Some(obj) = signals.as_object_mut() {
                                obj.insert("reddit_mentions".into(), json!(count));
                            }
                            let score = reconcile::compute_heat_score(&signals, rating, src_count);
                            let _ = self
                                .db
                                .horizon_update_title_heat(&tid, score, &signals)
                                .await;
                        }
                    }
                    source_reports.push(SourceSyncReport {
                        source: "reddit_buzz".to_string(),
                        status: "ok".to_string(),
                        items: matched_count,
                        error: None,
                    });
                }
            } else {
                source_reports.push(SourceSyncReport {
                    source: "reddit_buzz".to_string(),
                    status: "skipped".to_string(),
                    items: 0,
                    error: None,
                });
            }
        }

        let explicit_btn = filter_sources
            .as_ref()
            .is_some_and(|list| list.iter().any(|s| s.eq_ignore_ascii_case("btn")));
        let btn_client_opt = self.btn_rpc.read().await.clone();
        if wants("btn", btn_client_opt.is_some() || explicit_btn) {
            if let Some(ref client) = btn_client_opt {
                let res = sources::btn::collect(client, &self.db).await;
                self.handle_source_outcome(
                    "btn",
                    res,
                    &mut source_reports,
                    &mut epguides_entries,
                    &mut drift_conflicts,
                    &mut summary,
                    threshold_hours,
                    write_catalog_meta,
                )
                .await;
            } else {
                source_reports.push(SourceSyncReport {
                    source: "btn".to_string(),
                    status: "skipped".to_string(),
                    items: 0,
                    error: Some(
                        "BTN JSON-RPC client not configured (set secret btn.api_key)".into(),
                    ),
                });
            }
        }

        summary.library_linked = self
            .db
            .horizon_link_catalog_items(write_catalog_meta)
            .await?;

        if let Some(ref key) = tmdb_key {
            self.enrich_missing_with_tmdb(key, &tmdb_base).await;
        }

        let writeback_skipped = if lock_mutations && dcfg.enrich_library {
            Some("runtime mutations locked; skipped catalog_items.metadata_json writeback".into())
        } else {
            None
        };

        Ok(HorizonSyncReport {
            sources: source_reports,
            observations_upserted: summary.observations_upserted,
            titles_touched: summary.titles_touched,
            events_upserted: summary.events_upserted,
            conflicts_opened: summary.conflicts_opened + drift_conflicts,
            library_linked: summary.library_linked,
            library_writeback_skipped_reason: writeback_skipped,
            synced_at: Utc::now(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_source_outcome(
        &self,
        source: &str,
        res: Result<SourceBatchResult>,
        reports: &mut Vec<SourceSyncReport>,
        epguides_entries: &mut Vec<EpguidesEntry>,
        drift_conflicts: &mut usize,
        summary: &mut ReconcileSummary,
        conflict_threshold_hours: i64,
        write_catalog_metadata: bool,
    ) {
        let prev_count = self
            .db
            .horizon_get_source_state(source)
            .await
            .ok()
            .flatten()
            .map(|s| s.last_item_count)
            .unwrap_or(0);

        match res {
            Ok(batch) if batch.not_modified => {
                self.http
                    .record_source_result(&self.db, source, None, None, None, None)
                    .await;
                reports.push(SourceSyncReport {
                    source: source.to_string(),
                    status: "not_modified".to_string(),
                    items: 0,
                    error: None,
                });
            }
            Ok(batch) => {
                let count = batch.sightings.len() + batch.epguides_entries.len();
                if batch.http_fetched {
                    if let Ok(true) =
                        record_parser_drift_if_needed(&self.db, source, prev_count, count as u32)
                            .await
                    {
                        *drift_conflicts += 1;
                    }
                }
                if !batch.epguides_entries.is_empty() {
                    epguides_entries.extend(batch.epguides_entries);
                }
                if !batch.sightings.is_empty() {
                    match reconcile_sightings_batch(
                        &self.db,
                        batch.sightings,
                        epguides_entries,
                        conflict_threshold_hours,
                        write_catalog_metadata,
                        false,
                    )
                    .await
                    {
                        Ok(batch_sum) => {
                            summary.observations_upserted += batch_sum.observations_upserted;
                            summary.titles_touched += batch_sum.titles_touched;
                            summary.events_upserted += batch_sum.events_upserted;
                            summary.conflicts_opened += batch_sum.conflicts_opened;
                        }
                        Err(e) => {
                            let msg = format!("reconcile error: {e}");
                            warn!(source, error = %msg, "horizon batch reconcile failed");
                            // Without the new etag, the next sync fetches this content again.
                            self.http
                                .record_source_result(
                                    &self.db,
                                    source,
                                    None,
                                    None,
                                    None,
                                    Some(&msg),
                                )
                                .await;
                            reports.push(SourceSyncReport {
                                source: source.to_string(),
                                status: "error".to_string(),
                                items: count,
                                error: Some(msg),
                            });
                            return;
                        }
                    }
                }
                self.http
                    .record_source_result(
                        &self.db,
                        source,
                        batch.etag,
                        batch.last_modified,
                        Some(count as u32),
                        None,
                    )
                    .await;
                reports.push(SourceSyncReport {
                    source: source.to_string(),
                    status: "ok".to_string(),
                    items: count,
                    error: None,
                });
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(source, error = %msg, "horizon source collection failed");
                self.http
                    .record_source_result(&self.db, source, None, None, None, Some(&msg))
                    .await;
                reports.push(SourceSyncReport {
                    source: source.to_string(),
                    status: "error".to_string(),
                    items: 0,
                    error: Some(msg),
                });
            }
        }
    }

    pub async fn curate_open_conflicts(
        &self,
        dry_run: bool,
        limit: Option<usize>,
        backend_override: Option<String>,
    ) -> Result<CurateRunReport> {
        let mut curator_cfg: HorizonCuratorConfig = {
            let cfg = self.config.read().await;
            cfg.horizon.curator.clone()
        };
        if let Some(b) = backend_override {
            curator_cfg.backend = b;
            curator_cfg.enabled = true;
        } else if !curator_cfg.enabled {
            return Err(MonarrError::Policy(
                "horizon curator is disabled in config (set [horizon.curator] enabled = true or pass --backend)".into(),
            ));
        }

        let backend = build_backend(&curator_cfg)?;
        let max_c = limit.unwrap_or(curator_cfg.max_conflicts_per_run);
        run_curator_pass(
            &self.db,
            backend.as_ref(),
            curator_cfg.min_confidence_to_apply,
            max_c,
            dry_run,
        )
        .await
    }

    pub async fn resolve_conflict_human(
        &self,
        conflict_id: &str,
        req: ResolveConflictInput,
    ) -> Result<HorizonConflictRow> {
        let conflict = self
            .db
            .horizon_get_conflict(conflict_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("conflict '{conflict_id}' not found")))?;

        let decision = CuratorDecision {
            decision: req.decision.clone(),
            chosen_observation_id: req.chosen_observation_id.clone(),
            source_title_id: req.source_title_id.clone(),
            target_title_id: req.target_title_id.clone(),
            confidence: 1.0,
            reasoning: req
                .reasoning
                .unwrap_or_else(|| "Manual resolution".to_string()),
        };

        let status = if decision.decision == "dismiss" {
            self.db
                .horizon_resolve_conflict(
                    &conflict.id,
                    "dismissed",
                    &json!({ "decision": "dismiss", "reasoning": decision.reasoning }),
                )
                .await?;
            self.db
                .horizon_append_audit(
                    Some(&conflict.id),
                    "human",
                    "dismiss",
                    "dismissed",
                    Some(1.0),
                    Some(&decision.reasoning),
                    &json!({}),
                )
                .await?;
            return self
                .db
                .horizon_get_conflict(conflict_id)
                .await?
                .ok_or_else(|| MonarrError::NotFound("conflict disappeared".into()));
        } else {
            "resolved_human"
        };

        // Strict validation even for human pick/merge
        if decision.decision == "pick_observation" {
            let obs_id = decision
                .chosen_observation_id
                .as_ref()
                .ok_or_else(|| MonarrError::Parse("chosen_observation_id required".into()))?;
            if !conflict.observation_ids.is_empty()
                && !conflict.observation_ids.iter().any(|id| id == obs_id)
            {
                return Err(MonarrError::Parse(format!(
                    "observation '{obs_id}' does not belong to conflict '{}'",
                    conflict.id
                )));
            }
        } else if decision.decision == "merge_entities" {
            let target = decision
                .target_title_id
                .as_deref()
                .ok_or_else(|| MonarrError::Parse("target_title_id required".into()))?;
            let source = decision
                .source_title_id
                .as_deref()
                .or(conflict.title_id.as_deref())
                .ok_or_else(|| MonarrError::Parse("source_title_id required".into()))?;
            curator::validate_merge_entities_for_conflict(&self.db, &conflict, source, target)
                .await?;
        }

        apply_decision_to_db(&self.db, &conflict, &decision, "human", status).await?;
        self.db
            .horizon_get_conflict(conflict_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound("conflict disappeared".into()))
    }

    pub async fn calendar_entries_for_window(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        in_library_only: bool,
        premieres_only: bool,
    ) -> Result<Vec<Value>> {
        let page = self
            .calendar_entries_for_window_paged(start, end, in_library_only, premieres_only, 500, 0)
            .await?;
        if page.truncated {
            warn!(
                total = page.total,
                returned = page.items.len(),
                "horizon calendar_entries_for_window truncated at limit 500; use calendar_entries_for_window_paged"
            );
        }
        Ok(page.items)
    }

    pub async fn calendar_entries_for_window_paged(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        in_library_only: bool,
        premieres_only: bool,
        limit: usize,
        offset: usize,
    ) -> Result<HorizonCalendarPage> {
        let limit = limit.clamp(1, 2000);
        let (items, total) = self
            .db
            .horizon_list_next_events(HorizonNextQuery {
                kind: None,
                milestone: None,
                in_library_only,
                premieres_only,
                from_utc: Some(start),
                to_utc: Some(end),
                q: None,
                limit,
                offset,
            })
            .await?;

        let now = Utc::now();
        let cat_ids: Vec<String> = items
            .iter()
            .filter_map(|it| it.catalog_item_id.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let movie_items_with_files: std::collections::HashSet<String> = self
            .db
            .list_media_files_for_items(&cat_ids)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.catalog_item_id)
            .collect();
        let available_tv_episodes: std::collections::HashSet<(String, i32, i32)> =
            if cat_ids.is_empty() {
                std::collections::HashSet::new()
            } else {
                let query_ids = cat_ids.clone();
                self.db
                    .with_conn(move |conn| {
                        let mut out = std::collections::HashSet::new();
                        for chunk in query_ids.chunks(100) {
                            let placeholders = (1..=chunk.len())
                                .map(|i| format!("?{i}"))
                                .collect::<Vec<_>>()
                                .join(",");
                            let sql = format!(
                                "SELECT n.catalog_item_id, s.index_number, n.index_number
                             FROM catalog_nodes n
                             LEFT JOIN catalog_nodes s ON s.id = n.parent_node_id
                             WHERE n.catalog_item_id IN ({placeholders})
                               AND n.node_kind = 'episode'
                               AND lower(n.status) = 'available'
                               AND s.index_number IS NOT NULL
                               AND n.index_number IS NOT NULL"
                            );
                            let mut stmt = conn
                                .prepare(&sql)
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            let params_refs: Vec<&dyn monarr_db::rusqlite::ToSql> = chunk
                                .iter()
                                .map(|id| id as &dyn monarr_db::rusqlite::ToSql)
                                .collect();
                            let rows = stmt
                                .query_map(params_refs.as_slice(), |r| {
                                    Ok((
                                        r.get::<_, String>(0)?,
                                        r.get::<_, i32>(1)?,
                                        r.get::<_, i32>(2)?,
                                    ))
                                })
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            for row in rows.flatten() {
                                out.insert(row);
                            }
                        }
                        Ok(out)
                    })
                    .await
                    .unwrap_or_default()
            };

        let truncated = offset.saturating_add(items.len()) < total;
        let entries = items
            .into_iter()
            .map(|it| {
                let mut flags = it.episode_flags.clone();
                if it.kind == "tv" {
                    let is_new = it.premiere_kind.as_deref() == Some("new_series")
                        || (it.season == Some(1) && it.episode == Some(1))
                        || (it.is_new_series && it.season.is_none() && it.episode == Some(1));
                    let is_returning = !is_new
                        && (it.premiere_kind.as_deref() == Some("returning_season")
                            || (it.season.unwrap_or(0) > 1 && it.episode == Some(1)));
                    if is_new && !flags.iter().any(|f| f == "new_series") {
                        flags.push("new_series".to_string());
                    } else if is_returning && !flags.iter().any(|f| f == "returning_season") {
                        flags.push("returning_season".to_string());
                    }
                    if it
                        .show_type
                        .as_deref()
                        .is_some_and(|st| st.eq_ignore_ascii_case("Mini-Series"))
                        && !flags.iter().any(|f| f == "limited")
                    {
                        flags.push("limited".to_string());
                    }
                    if it.is_streaming && !flags.iter().any(|f| f == "streaming") {
                        flags.push("streaming".to_string());
                    }
                }

                let has_file = match it.catalog_item_id.as_deref() {
                    Some(cid) if it.kind == "movie" => movie_items_with_files.contains(cid),
                    Some(cid) if it.kind == "tv" => match (it.season, it.episode) {
                        (Some(s), Some(e)) => {
                            available_tv_episodes.contains(&(cid.to_string(), s, e))
                        }
                        _ => false,
                    },
                    _ => false,
                };
                let status = if has_file {
                    "available"
                } else if it.release_time_utc <= now {
                    if it.in_library {
                        "missing"
                    } else {
                        "aired"
                    }
                } else {
                    "upcoming"
                };

                json!({
                    "id": it.event_id,
                    "title_id": it.title_id,
                    "catalog_item_id": it.catalog_item_id,
                    "kind": it.kind,
                    "event_type": it.milestone,
                    "milestone": it.milestone,
                    "premiere_kind": it.premiere_kind,
                    "is_new_series": it.is_new_series,
                    "series_title": if it.kind == "tv" { Some(it.title.clone()) } else { None },
                    "title": if it.kind == "tv" {
                        it.episode_title.clone().unwrap_or_else(|| it.title.clone())
                    } else {
                        it.title.clone()
                    },
                    "year": it.year,
                    "season": it.season,
                    "episode": it.episode,
                    "release_date": it.release_time_utc.format("%Y-%m-%d").to_string(),
                    "release_time_utc": it.release_time_utc,
                    "has_exact_time": it.has_exact_time,
                    "network": it.network,
                    "genre": it.genre,
                    "overview": it.overview,
                    "poster_url": it.poster_url,
                    "backdrop_url": it.backdrop_url,
                    "imdb_id": it.imdb_id,
                    "tmdb_id": it.tmdb_id,
                    "tvdb_id": it.tvdb_id,
                    "tvmaze_id": it.tvmaze_id,
                    "popularity_users": it.popularity_users,
                    "heat_score": it.heat_score,
                    "heat_signals": it.heat_signals,
                    "show_type": it.show_type,
                    "language": it.language,
                    "rating": it.rating,
                    "series_status": it.series_status,
                    "is_streaming": it.is_streaming,
                    "flags": flags,
                    "primary_source": it.primary_source,
                    "source_count": it.source_count,
                    "confidence": it.confidence,
                    "in_library": it.in_library,
                    "source": "horizon",
                    "has_file": has_file,
                    "status": status,
                })
            })
            .collect();

        Ok(HorizonCalendarPage {
            items: entries,
            total,
            truncated,
            limit,
            offset,
        })
    }

    pub async fn enrich_missing_with_tmdb(&self, api_key: &str, base_url: &str) -> usize {
        const MAX_TITLES: usize = 40;
        const CANDIDATE_FETCH: usize = 120;
        const MAX_HTTP_CALLS: usize = 64;
        const MISS_KV_KEY: &str = "horizon:tmdb_miss_cache";
        const MISS_TTL_HOURS: i64 = 72;
        const MISS_MAX_ENTRIES: usize = 4000;

        let now = Utc::now();
        let mut miss_cache: HashMap<String, String> = self
            .db
            .get_kv(MISS_KV_KEY)
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let prev_len = miss_cache.len();
        miss_cache.retain(|_, ts| {
            DateTime::parse_from_rfc3339(ts)
                .ok()
                .is_some_and(|dt| now - dt.with_timezone(&Utc) < Duration::hours(MISS_TTL_HOURS))
        });
        let mut cache_dirty = miss_cache.len() != prev_len;

        // Look past the titles asked recently, or they would keep the others from their turn.
        let candidates = match self
            .db
            .horizon_list_titles_for_tmdb_enrichment(CANDIDATE_FETCH + miss_cache.len())
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                warn!(error = %e, "horizon tmdb enrichment candidate query failed");
                return 0;
            }
        };

        let mut enriched = 0usize;
        let mut processed = 0usize;
        let mut calls = 0usize;

        for row in candidates {
            if processed >= MAX_TITLES || calls >= MAX_HTTP_CALLS {
                break;
            }
            if miss_cache.contains_key(&row.id) {
                continue;
            }
            processed += 1;
            let media_kind = if row.kind == "movie" { "movie" } else { "tv" };

            let lookup_res = if let Some(tid) = row.tmdb_id {
                self.tmdb_get_json(
                    base_url,
                    &format!("{media_kind}/{tid}"),
                    &[("append_to_response", "external_ids".to_string())],
                    api_key,
                    &mut calls,
                )
                .await
                .map(|det| Some((tid, det, None)))
            } else if let Some(imdb) = row.imdb_id.as_deref().filter(|s| s.starts_with("tt")) {
                match self
                    .tmdb_get_json(
                        base_url,
                        &format!("find/{imdb}"),
                        &[("external_source", "imdb_id".to_string())],
                        api_key,
                        &mut calls,
                    )
                    .await
                {
                    Ok(found) => {
                        let arr_key = if media_kind == "movie" {
                            "movie_results"
                        } else {
                            "tv_results"
                        };
                        if let Some(hit) = found
                            .get(arr_key)
                            .and_then(Value::as_array)
                            .and_then(|a| a.first())
                            .cloned()
                        {
                            if let Some(tid) = hit.get("id").and_then(Value::as_u64) {
                                if calls < MAX_HTTP_CALLS {
                                    if let Ok(det) = self
                                        .tmdb_get_json(
                                            base_url,
                                            &format!("{media_kind}/{tid}"),
                                            &[("append_to_response", "external_ids".to_string())],
                                            api_key,
                                            &mut calls,
                                        )
                                        .await
                                    {
                                        Ok(Some((tid, det, Some(hit))))
                                    } else {
                                        Ok(Some((tid, hit, None)))
                                    }
                                } else {
                                    Ok(Some((tid, hit, None)))
                                }
                            } else {
                                Ok(None)
                            }
                        } else {
                            Ok(None)
                        }
                    }
                    Err(e) => Err(e),
                }
            } else {
                match self
                    .tmdb_get_json(
                        base_url,
                        &format!("search/{media_kind}"),
                        &[
                            ("query", row.title.clone()),
                            ("include_adult", "false".to_string()),
                            ("language", "en-US".to_string()),
                        ],
                        api_key,
                        &mut calls,
                    )
                    .await
                {
                    Ok(search_val) => {
                        if let Some(hit) = pick_tmdb_search_hit(&search_val, &row) {
                            if let Some(tid) = hit.get("id").and_then(Value::as_u64) {
                                if calls < MAX_HTTP_CALLS {
                                    if let Ok(det) = self
                                        .tmdb_get_json(
                                            base_url,
                                            &format!("{media_kind}/{tid}"),
                                            &[("append_to_response", "external_ids".to_string())],
                                            api_key,
                                            &mut calls,
                                        )
                                        .await
                                    {
                                        Ok(Some((tid, det, Some(hit))))
                                    } else {
                                        Ok(Some((tid, hit, None)))
                                    }
                                } else {
                                    Ok(Some((tid, hit, None)))
                                }
                            } else {
                                Ok(None)
                            }
                        } else {
                            Ok(None)
                        }
                    }
                    Err(e) => Err(e),
                }
            };

            // TMDB may know a title without having a poster or a description for it.
            if matches!(lookup_res, Ok(_) | Err(TmdbEnrichErr::NotFound)) {
                miss_cache.insert(row.id.clone(), now.to_rfc3339());
                cache_dirty = true;
            }
            match lookup_res {
                Ok(Some((tid, primary, fallback))) => {
                    let patch = extract_tmdb_patch(&row.id, tid, &primary, fallback.as_ref());
                    if let Err(e) = self.db.horizon_apply_tmdb_enrichment(patch).await {
                        warn!(title_id = %row.id, error = %e, "failed applying horizon tmdb enrichment");
                    } else {
                        enriched += 1;
                    }
                }
                Ok(None) | Err(TmdbEnrichErr::NotFound | TmdbEnrichErr::Transient) => {}
                Err(TmdbEnrichErr::Abort) => break,
            }
        }

        if cache_dirty {
            if miss_cache.len() > MISS_MAX_ENTRIES {
                let mut entries: Vec<(String, String)> = miss_cache
                    .iter()
                    .map(|(k, v)| (v.clone(), k.clone()))
                    .collect();
                entries.sort();
                let excess = miss_cache.len().saturating_sub(MISS_MAX_ENTRIES);
                for (_, k) in entries.into_iter().take(excess) {
                    miss_cache.remove(&k);
                }
            }
            if let Ok(val) = serde_json::to_value(&miss_cache) {
                let _ = self.db.set_kv(MISS_KV_KEY, &val).await;
            }
        }

        enriched
    }

    async fn tmdb_get_json(
        &self,
        base_url: &str,
        path: &str,
        query: &[(&str, String)],
        api_key: &str,
        calls: &mut usize,
    ) -> std::result::Result<Value, TmdbEnrichErr> {
        let breaker = self.http.breaker_for("tmdb");
        if breaker.check_ready().is_err() {
            return Err(TmdbEnrichErr::Abort);
        }
        self.tmdb_enrich_bucket.acquire().await;
        *calls += 1;

        let raw_url = format!(
            "{}/{}",
            base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        #[cfg(test)]
        let allow_loopback = self.allow_loopback_tmdb_for_test;
        #[cfg(not(test))]
        let allow_loopback = false;
        let policy = if allow_loopback {
            monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            monarr_kernel::http::IpScopePolicy::PublicOnly
        };
        let mut url = monarr_kernel::http::validate_http_url_with_policy(&raw_url, policy)
            .map_err(|e| {
                warn!(error = %e, "horizon tmdb url rejected by SSRF policy");
                TmdbEnrichErr::Abort
            })?;
        if !allow_loopback {
            let host = url.host_str().unwrap_or_default();
            if url.scheme() != "https" || !host.eq_ignore_ascii_case("api.themoviedb.org") {
                warn!(
                    host,
                    scheme = url.scheme(),
                    "refusing to send TMDB credentials to non-TMDB origin"
                );
                return Err(TmdbEnrichErr::Abort);
            }
        }
        let secret = api_key.trim();
        let is_bearer = secret.len() > 40 && secret.contains('.');
        {
            let mut pairs = url.query_pairs_mut();
            if !is_bearer {
                pairs.append_pair("api_key", secret);
            }
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }

        let mut req = self
            .http
            .reqwest_client()
            .get(url)
            .timeout(std::time::Duration::from_secs(10));
        if is_bearer {
            req = req.bearer_auth(secret);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                breaker.record_failure(monarr_kernel::http::redact_error(&e));
                return Err(TmdbEnrichErr::Transient);
            }
        };

        let status = resp.status();
        if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED
                | reqwest::StatusCode::FORBIDDEN
                | reqwest::StatusCode::TOO_MANY_REQUESTS
        ) {
            warn!(status = %status, path, "halting horizon tmdb enrichment pass");
            return Err(TmdbEnrichErr::Abort);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            breaker.record_success();
            return Err(TmdbEnrichErr::NotFound);
        }
        if !status.is_success() {
            breaker.record_failure(format!("tmdb HTTP {status}"));
            return Err(TmdbEnrichErr::Transient);
        }

        breaker.record_success();
        monarr_kernel::http::read_bounded_json::<Value>(resp, 2 * 1024 * 1024)
            .await
            .map_err(|_| TmdbEnrichErr::Transient)
    }
}

enum TmdbEnrichErr {
    NotFound,
    Transient,
    Abort,
}

fn tmdb_year_from_val(v: &Value) -> Option<u16> {
    v.get("release_date")
        .or_else(|| v.get("first_air_date"))
        .and_then(Value::as_str)
        .and_then(|s| s.get(0..4))
        .and_then(|y| y.parse::<u16>().ok())
}

fn pick_tmdb_search_hit(search_val: &Value, row: &HorizonTitleRow) -> Option<Value> {
    let results = search_val.get("results").and_then(Value::as_array)?;
    let mut best: Option<(i32, Value)> = None;
    for item in results.iter().take(12) {
        let cand_titles: Vec<String> = ["title", "name", "original_title", "original_name"]
            .iter()
            .filter_map(|k| item.get(*k).and_then(Value::as_str))
            .map(normalize_title_key)
            .filter(|s| !s.is_empty())
            .collect();
        if cand_titles.is_empty() {
            continue;
        }
        let exact = cand_titles.iter().any(|t| t == &row.normalized_title);
        let partial = cand_titles
            .iter()
            .any(|t| t.starts_with(&row.normalized_title) || row.normalized_title.starts_with(t));
        if !exact && !partial {
            continue;
        }

        let cand_year = tmdb_year_from_val(item);
        let year_bonus = match (row.year, cand_year) {
            (Some(ry), Some(cy)) => {
                let diff = (i32::from(ry) - i32::from(cy)).abs();
                if diff > 2 {
                    continue;
                }
                if diff == 0 {
                    40
                } else {
                    20
                }
            }
            _ => 0,
        };
        let poster_bonus = if item
            .get("poster_path")
            .and_then(Value::as_str)
            .is_some_and(|p| p.starts_with('/'))
        {
            15
        } else {
            0
        };
        let pop_bonus = item
            .get("popularity")
            .and_then(Value::as_f64)
            .map(|p| (p.min(100.0) / 10.0) as i32)
            .unwrap_or(0);
        let score = if exact { 100 } else { 40 } + year_bonus + poster_bonus + pop_bonus;
        if best.as_ref().is_none_or(|(bs, _)| score > *bs) {
            best = Some((score, item.clone()));
        }
    }
    best.map(|(_, v)| v)
}

fn extract_tmdb_patch(
    title_id: &str,
    tmdb_id: u64,
    primary: &Value,
    fallback: Option<&Value>,
) -> HorizonTmdbEnrichment {
    let pick_str = |key: &str| -> Option<String> {
        primary
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                fallback
                    .and_then(|f| f.get(key))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_string)
    };
    let poster_url = pick_str("poster_path")
        .filter(|p| p.starts_with('/'))
        .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"));
    let backdrop_url = pick_str("backdrop_path")
        .filter(|p| p.starts_with('/'))
        .map(|p| format!("https://image.tmdb.org/t/p/w780{p}"));
    let overview = pick_str("overview")
        .filter(|s| !reconcile::is_synthetic_overview(s))
        .map(|s| s.chars().take(500).collect());
    let imdb_id = primary
        .pointer("/external_ids/imdb_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("tt"))
        .map(str::to_string);
    let genre = primary
        .get("genres")
        .and_then(Value::as_array)
        .map(|gs| {
            gs.iter()
                .filter_map(|g| g.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty());
    let rating = primary
        .get("vote_average")
        .and_then(Value::as_f64)
        .filter(|&r| r > 0.0)
        .or_else(|| {
            fallback
                .and_then(|f| f.get("vote_average"))
                .and_then(Value::as_f64)
                .filter(|&r| r > 0.0)
        });
    let year = tmdb_year_from_val(primary).or_else(|| fallback.and_then(tmdb_year_from_val));
    let language = pick_str("original_language");

    HorizonTmdbEnrichment {
        title_id: title_id.to_string(),
        tmdb_id: Some(tmdb_id),
        imdb_id,
        poster_url,
        backdrop_url,
        overview,
        rating,
        genre,
        year,
        language,
    }
}

#[async_trait]
impl Module for HorizonEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Horizon
    }

    fn display_name(&self) -> &'static str {
        "Horizon Release Radar"
    }

    fn description(&self) -> &'static str {
        "Multi-source TV & Movie schedule scraper, deterministic reconciler, and bounded LLM curator"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        if let Err(e) = self.cleanup_legacy_overviews().await {
            warn!(error = %e, "horizon startup overview cleanup failed");
        }
        let (sync_secs, curate_secs) = {
            let cfg = self.config.read().await;
            (
                cfg.horizon.sync_interval_secs.max(300),
                cfg.horizon.curator.auto_curate_interval_secs,
            )
        };

        let mut sync_tick = tokio::time::interval(std::time::Duration::from_secs(sync_secs));
        sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume initial immediate tick so daemon startup doesn't stampede external sites synchronously
        sync_tick.tick().await;

        let mut curate_tick = if curate_secs > 0 {
            let mut t = tokio::time::interval(std::time::Duration::from_secs(curate_secs.max(300)));
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            t.tick().await;
            Some(t)
        } else {
            None
        };

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("horizon module stopping");
                    break;
                }
                _ = sync_tick.tick() => {
                    match self.sync_all(None).await {
                        Ok(rep) => info!(
                            obs = rep.observations_upserted,
                            events = rep.events_upserted,
                            conflicts = rep.conflicts_opened,
                            "horizon periodic sync complete"
                        ),
                        Err(e) => warn!(error = %e, "horizon periodic sync failed"),
                    }
                }
                _ = async {
                    match curate_tick.as_mut() {
                        Some(t) => t.tick().await,
                        None => std::future::pending::<tokio::time::Instant>().await,
                    }
                } => {
                    let enabled = self.config.read().await.horizon.curator.enabled;
                    let locked = self.config.read().await.general.lock_runtime_mutations;
                    if enabled && !locked {
                        match self.curate_open_conflicts(false, None, None).await {
                            Ok(rep) => info!(applied = rep.applied, deferred = rep.deferred, rejected = rep.rejected, "horizon periodic curate complete"),
                            Err(e) => warn!(error = %e, "horizon periodic curate failed"),
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curator::{
        parse_and_validate_decision, CliCuratorBackend, CuratorBackend, OllamaHttpBackend,
    };
    use crate::sources::{
        bluray_rss::parse_bluray_rss, dvdsreleasedates::parse_dvdsreleasedates_page,
        epguides::parse_epguides_csv, pogdesign::parse_pogdesign_next_airing,
        the_numbers::parse_the_numbers_schedule, tmdb_tvdb::parse_tmdb_movie_detail,
        tvmaze::parse_tvmaze_schedule, wikipedia::parse_wikipedia_films_wikitext,
    };
    use chrono::TimeZone;

    #[test]
    fn offline_tvmaze_parser_extracts_exact_airstamp_and_ids() {
        let json = r#"[
          {
            "id": 999,
            "name": "One Hundred",
            "season": 6,
            "number": 7,
            "airdate": "2026-12-03",
            "airstamp": "2026-12-03T01:31:00+00:00",
            "summary": "<p>The Abbott crew head to Disneyland.</p>",
            "url": "https://www.tvmaze.com/episodes/999",
            "show": {
              "id": 50001,
              "name": "Abbott Elementary",
              "type": "Scripted",
              "premiered": "2021-12-07",
              "externals": { "imdb": "tt14218830", "thetvdb": 402389 },
              "network": { "name": "ABC" }
            }
          }
        ]"#;
        let res = parse_tvmaze_schedule(json, false).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].title, "Abbott Elementary");
        assert_eq!(res[0].imdb_id.as_deref(), Some("tt14218830"));
        assert_eq!(res[0].tvdb_id, Some(402389));
        assert_eq!(res[0].tvmaze_id, Some(50001));
        assert!(res[0].has_exact_time);
        assert_eq!(res[0].season, Some(6));
        assert_eq!(res[0].episode, Some(7));
        assert_eq!(
            res[0].excerpt.as_deref(),
            Some("The Abbott crew head to Disneyland.")
        );
    }

    #[test]
    fn offline_pogdesign_parser_computes_countdown_utc() {
        let html = r#"
        <div class="showlist altrow">
           <div class="shwdeets">
              <div class="theshowname"><strong><a href="Survivor-summary">Survivor</a></strong></div>
              <div><em>s51e11</em> <a href="Survivor/Season-51/Episode-11" class="theshowlink22">My Fangs Feel a Little Sharp Today</a></div>
           </div>
           <div class="datdeets ">
              <div>3<sup>rd</sup> Dec '26</div>
              <div class="unt">11 hours 30 minutes </div>
           </div>
        </div>"#;
        let now = Utc.with_ymd_and_hms(2026, 12, 2, 13, 30, 0).unwrap();
        let res = parse_pogdesign_next_airing(html, now).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].title, "Survivor");
        assert_eq!(res[0].season, Some(51));
        assert_eq!(res[0].episode, Some(11));
        assert!(res[0].has_exact_time);
        assert_eq!(
            res[0].observed_time_utc,
            Some(Utc.with_ymd_and_hms(2026, 12, 3, 1, 0, 0).unwrap())
        );

        // An absurd countdown falls back to the printed date instead of overflowing.
        for junk in ["99999999 days", "9223372036854775807 hours"] {
            let res = parse_pogdesign_next_airing(&html.replace("11 hours 30 minutes", junk), now)
                .unwrap();
            assert_eq!(res.len(), 1, "{junk}");
            assert!(!res[0].has_exact_time, "{junk}");
        }
    }

    #[test]
    fn offline_pogdesign_recent_and_starting_month_parsers() {
        use crate::sources::pogdesign::{
            parse_pogdesign_recent_additions, parse_pogdesign_starting_month,
        };

        let recent_html = r#"
        <div class="contbox prembox removed" id="1">
          <a href="/cat/Harry-Potter-summary" style="background-image: url(https://pogd.es/assets/sibox/Harry-Potter.jpg);"><h2>Harry Potter</h2> <span style="display: block;">HBO // Fantasy</span> <strong><em>NEW!</em></strong></a>
          <span class="shwtxt">There is nothing special about Harry Potter.</span>
          <span class="hil selby"><!--New Series |-->Monday, 11:59 pm </span>
        </div>
        <div class="contbox prembox removed" id="2">
          <a href="/cat/Trinity-summary" style="background-image: url(https://pogd.es/assets/sibox/Trinity.jpg);"><h2>Trinity</h2> <span style="display: block;">Netflix // Thriller</span> <strong><em>NEW!</em></strong></a>
          <span class="shwtxt">Geopolitical tensions escalate.</span>
          <span class="hil selby"><!--New Series |-->Tuesday, 11:59 pm </span>
        </div>"#;
        let now = Utc.with_ymd_and_hms(2026, 12, 2, 14, 0, 0).unwrap();
        let rec = parse_pogdesign_recent_additions(recent_html, now);
        assert_eq!(rec.len(), 2);
        assert_eq!(rec[0].title, "Harry Potter");
        assert_eq!(rec[0].network.as_deref(), Some("HBO"));
        assert_eq!(rec[0].genre.as_deref(), Some("Fantasy"));
        assert!(rec[0].is_new_series);
        assert_eq!(
            rec[0].backdrop_url.as_deref(),
            Some("https://pogd.es/assets/sibox/Harry-Potter.jpg")
        );
        assert_eq!(rec[0].air_schedule.as_deref(), Some("Monday, 11:59 pm"));
        assert!(rec[0].source_added_at > rec[1].source_added_at);

        let starting_html = r#"
        <h2 class="midtitle">New TV Shows Starting December 2026</h2>
        <div class="contbox prembox removed">
          <a href="/cat/Trinity-summary" data-original="https://pogd.es/assets/new/sibox/Trinity.avif"><h2>Trinity</h2> <span class="startz">Starts 1st Dec <span>11:59pm On Netflix</span></span> <strong><em>NEW!</em></strong></a>
          <span class="shwtxt">Geopolitical thriller.</span>
          <span class="hil selby">Selected by <strong>2033 Users</strong></span>
        </div>
        <h2 class="midtitle">Returning TV Shows in December 2026</h2>
        <div class="contbox prembox removed">
          <a href="/cat/Bad-Monkey-summary" data-original="https://pogd.es/assets/new/sibox/Bad-Monkey.avif"><h2>Bad Monkey</h2> <span class="startz">Returns 2nd Dec <span>11:59pm On Apple TV+</span> </a>
          <span class="shwtxt">Andrew Yancy returns.</span>
          <span class="hil selby">Selected by <strong>4233 Users</strong></span>
        </div>"#;
        let st = parse_pogdesign_starting_month(starting_html, 2026, 12);
        assert_eq!(st.len(), 2);
        assert_eq!(st[0].premiere_kind.as_deref(), Some("new_series"));
        assert_eq!(st[0].popularity_users, 2033);
        assert_eq!(st[0].network.as_deref(), Some("Netflix"));
        assert_eq!(st[1].premiere_kind.as_deref(), Some("returning_season"));
        assert_eq!(st[1].popularity_users, 4233);
        assert_eq!(st[1].network.as_deref(), Some("Apple TV+"));
        assert_eq!(
            st[1].observed_time_utc,
            Some(Utc.with_ymd_and_hms(2026, 12, 2, 23, 59, 0).unwrap())
        );
    }

    #[test]
    fn offline_epguides_csv_parser_reads_tvmaze_bridge() {
        let csv = "title,directory,tvrage,TVmaze,start date,end date,number of episodes,run time,network,country,onhiatus,onhiatusdesc\n\"Severance\",Severance,,44933,2022-02-18,,19,50,Apple TV+,US,n,\n";
        let rows = parse_epguides_csv(csv);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tvmaze_id, Some(44933));
        assert_eq!(rows[0].normalized_title, "severance");
        assert_eq!(rows[0].network.as_deref(), Some("Apple TV+"));
    }

    #[test]
    fn offline_dvdsreleasedates_parser_extracts_imdb_and_dates() {
        let html = r#"
        <table class='fieldtable-inner'><tr><td colspan='5' class='reldate '><a id='week50'></a>Tuesday December 8, 2026<div class='distance'>(next week)</div></td></tr>
        <tr><td class='dvdcell'><a href='/movies/12534/clayface'><img class='movieimg' src='/posters/110/C/Clayface.jpg'/></a><br/><a style='color:#000;' href='/movies/12534/clayface'>Clayface</a><br/><table class='celldiscs'><tr><td class='imdblink left'>imdb: <a href='http://www.imdb.com/title/tt31456607/'>6.7</a></td><td class='imdblink right'>R&nbsp;&nbsp;</td></tr></table></td></tr></table></td>
        "#;
        let res = parse_dvdsreleasedates_page(
            html,
            "digital",
            "https://www.dvdsreleasedates.com/digital-releases/",
        );
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].title, "Clayface");
        assert_eq!(res[0].imdb_id.as_deref(), Some("tt31456607"));
        assert_eq!(res[0].milestone, "digital");
        assert_eq!(
            res[0].observed_time_utc,
            Some(Utc.with_ymd_and_hms(2026, 12, 8, 0, 0, 0).unwrap())
        );
    }

    #[test]
    fn offline_bluray_rss_distinguishes_4k_and_standard_bluray() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0"><channel>
          <item>
            <title>Coyote vs. Acme (Blu-ray)</title>
            <link>https://www.blu-ray.com/movies/Coyote-vs-Acme-Blu-ray/420784/</link>
            <guid>https://www.blu-ray.com/movies/Coyote-vs-Acme-Blu-ray/420784/</guid>
            <description>&lt;b&gt;Ketchup | 2026 | 103 mins&lt;/b&gt; Summary here.</description>
            <pubDate>Tue, 01 Dec 2026 00:00:00 -0500</pubDate>
          </item>
          <item>
            <title>Coyote vs. Acme 4K (Blu-ray)</title>
            <link>https://www.blu-ray.com/movies/Coyote-vs-Acme-4K-Blu-ray/420785/</link>
            <guid>https://www.blu-ray.com/movies/Coyote-vs-Acme-4K-Blu-ray/420785/</guid>
            <description>Ketchup | 2026 | 103 mins</description>
            <pubDate>Tue, 01 Dec 2026 00:00:00 -0500</pubDate>
          </item>
        </channel></rss>"#;
        let res = parse_bluray_rss(xml).unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].title, "Coyote vs. Acme");
        assert_eq!(res[0].milestone, "physical_bluray");
        assert_eq!(res[1].title, "Coyote vs. Acme");
        assert_eq!(res[1].milestone, "physical_4k");
    }

    #[test]
    fn offline_the_numbers_and_wikipedia_and_tmdb_parsers() {
        let tn_html = r#"
        <table>
        <tr class="highlight" id="2026-12-04">
          <td>December 4</td>
          <td><b><a href="/movie/Flavia-(2026)">Flavia</a></b> (Wide)</td>
          <td>Netflix</td>
        </tr>
        <tr class="highlight">
          <td></td>
          <td><b><a href="/movie/Gallerist-The-(2026)">The Gallerist</a></b> (Wide)</td>
          <td>Roadside Attractions</td>
        </tr>
        </table>"#;
        let tn = parse_the_numbers_schedule(tn_html);
        assert_eq!(tn.len(), 2);
        assert_eq!(tn[0].milestone, "streaming");
        assert_eq!(tn[1].milestone, "theatrical");

        let wt = r#"
        ! rowspan="5" data-sort-value="12" | December
        | '''4'''
        | ''[[Dune: Part Three]]'' || [[Warner Bros. Pictures]] || Denis Villeneuve
        | '''11'''
        | ''[[Glass Onion 3|Wake Up Dead Man]]'' || [[Netflix]] || Rian Johnson
        "#;
        let wk = parse_wikipedia_films_wikitext(wt, 2026);
        assert_eq!(wk.len(), 2);
        assert_eq!(wk[0].milestone, "theatrical");
        assert_eq!(wk[1].title, "Wake Up Dead Man");
        assert_eq!(wk[1].milestone, "streaming");

        let tmdb_det = json!({
            "release_date": "2026-12-18",
            "external_ids": { "imdb_id": "tt9999999" },
            "release_dates": {
                "results": [{
                    "iso_3166_1": "US",
                    "release_dates": [
                        { "type": 3, "release_date": "2026-12-18T00:00:00.000Z" },
                        { "type": 4, "release_date": "2027-01-19T00:00:00.000Z" }
                    ]
                }]
            }
        });
        let tm = parse_tmdb_movie_detail(&tmdb_det, 777, "Sample Film", None, None);
        assert_eq!(tm.len(), 2);
        assert_eq!(tm[0].milestone, "theatrical");
        assert_eq!(tm[1].milestone, "digital");
    }

    #[tokio::test]
    async fn reconciler_consensus_conflict_ambiguity_and_drift() {
        let db = Database::open_in_memory().unwrap();
        let t_dec3 = Utc.with_ymd_and_hms(2026, 12, 3, 1, 0, 0).unwrap();
        let t_feb9 = Utc.with_ymd_and_hms(2027, 2, 9, 3, 0, 0).unwrap();

        // Two sources agree on Survivor -> high confidence, 0 conflicts
        let s1 = RawSighting {
            source: "tvmaze".into(),
            source_key: "tvmaze:114".into(),
            kind: "tv".into(),
            title: "Survivor".into(),
            year: Some(2000),
            imdb_id: Some("tt0239195".into()),
            tmdb_id: None,
            tvdb_id: Some(71474),
            tvmaze_id: Some(114),
            milestone: "episode_air".into(),
            premiere_kind: Some("episode".into()),
            season: Some(51),
            episode: Some(11),
            episode_title: Some("My Fangs".into()),
            observed_time_utc: Some(t_dec3),
            has_exact_time: true,
            network: Some("CBS".into()),
            genre: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: "https://tvmaze.com".into(),
            excerpt: None,
            ..Default::default()
        };
        let s2 = RawSighting {
            source: "pogdesign".into(),
            source_key: "pogdesign:Survivor".into(),
            kind: "tv".into(),
            title: "Survivor".into(),
            year: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "episode_air".into(),
            premiere_kind: Some("episode".into()),
            season: Some(51),
            episode: Some(11),
            episode_title: None,
            observed_time_utc: Some(t_dec3),
            has_exact_time: true,
            network: None,
            genre: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: "https://pogdesign.co.uk".into(),
            excerpt: None,
            ..Default::default()
        };

        // Two sources disagree by > 12h on Shark Tank -> date_discrepancy conflict
        let st1 = RawSighting {
            source: "tvmaze".into(),
            source_key: "tvmaze:500".into(),
            kind: "tv".into(),
            title: "Shark Tank".into(),
            year: Some(2009),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: Some(500),
            milestone: "episode_air".into(),
            premiere_kind: Some("episode".into()),
            season: Some(18),
            episode: Some(8),
            episode_title: None,
            observed_time_utc: Some(t_feb9),
            has_exact_time: true,
            network: Some("ABC".into()),
            genre: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: "https://tvmaze.com".into(),
            excerpt: None,
            ..Default::default()
        };
        let st2 = RawSighting {
            source: "pogdesign".into(),
            source_key: "pogdesign:Shark-Tank".into(),
            kind: "tv".into(),
            title: "Shark Tank".into(),
            year: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "episode_air".into(),
            premiere_kind: Some("episode".into()),
            season: Some(18),
            episode: Some(8),
            episode_title: None,
            observed_time_utc: Some(t_dec3),
            has_exact_time: true,
            network: None,
            genre: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: "https://pogdesign.co.uk".into(),
            excerpt: None,
            ..Default::default()
        };

        let rep = reconcile_sightings(&db, vec![s1, s2, st1, st2], &[], 12, false, false)
            .await
            .unwrap();
        assert_eq!(rep.conflicts_opened, 1);

        // Entity ambiguity: same normalized title, distinct years > 1, no shared external ID
        let amb = RawSighting {
            source: "pogdesign".into(),
            source_key: "pogdesign:Scrubs-2026".into(),
            kind: "tv".into(),
            title: "Survivor (2026)".into(),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "episode_air".into(),
            premiere_kind: Some("new_series".into()),
            season: Some(1),
            episode: Some(1),
            episode_title: None,
            observed_time_utc: Some(t_dec3),
            has_exact_time: true,
            network: None,
            genre: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: true,
            source_added_at: None,
            source_url: "https://pogdesign.co.uk".into(),
            excerpt: None,
            ..Default::default()
        };
        let rep2 = reconcile_sightings(&db, vec![amb], &[], 12, false, false)
            .await
            .unwrap();
        assert_eq!(rep2.conflicts_opened, 1);

        // Parser drift: previous > 0 -> new 0
        assert!(record_parser_drift_if_needed(&db, "pogdesign", 130, 0)
            .await
            .unwrap());
        let conflicts = db.horizon_list_conflicts(Some("open"), 20).await.unwrap();
        assert_eq!(conflicts.len(), 3);
    }

    #[tokio::test]
    async fn a_merged_title_stays_merged_on_the_next_sync() {
        let db = Database::open_in_memory().unwrap();
        let sighting = |source: &str, year: u16, tvmaze_id: Option<u64>| RawSighting {
            source: source.into(),
            source_key: format!("{source}:film"),
            kind: "tv".into(),
            title: "The Return".into(),
            year: Some(year),
            tvmaze_id,
            milestone: "episode_air".into(),
            season: Some(1),
            episode: Some(1),
            observed_time_utc: Some(Utc::now() + Duration::days(5)),
            source_url: "https://example.test".into(),
            ..Default::default()
        };
        // First without any id, then with one that only the merged title had.
        for (wrong_year, id) in [(2020, None), (2020, Some(77))] {
            let batch = || {
                vec![
                    sighting("wikipedia", 2026, None),
                    sighting("tvmaze", wrong_year, id),
                ]
            };
            let first = reconcile_sightings(&db, batch(), &[], 12, false, false)
                .await
                .unwrap();
            let open = db.horizon_list_conflicts(Some("open"), 20).await.unwrap();
            if let Some(conflict) = open.first() {
                assert_eq!(first.conflicts_opened, 1);
                let target = conflict
                    .candidate_title_ids
                    .iter()
                    .find(|t| Some(*t) != conflict.title_id.as_ref())
                    .cloned();
                HorizonEngine::new(Arc::new(RwLock::new(MonarrConfig::default())), db.clone())
                    .unwrap()
                    .resolve_conflict_human(
                        &conflict.id,
                        ResolveConflictInput {
                            decision: "merge_entities".into(),
                            chosen_observation_id: None,
                            source_title_id: None,
                            target_title_id: target,
                            reasoning: None,
                        },
                    )
                    .await
                    .unwrap();
            }
            for _ in 0..2 {
                let again = reconcile_sightings(&db, batch(), &[], 12, false, false)
                    .await
                    .unwrap();
                assert_eq!(again.conflicts_opened, 0);
                let stats = db.horizon_stats().await.unwrap();
                assert_eq!((stats.titles_total, stats.upcoming_events), (1, 1));
            }
        }
    }

    struct MockCurator {
        reply: String,
    }
    #[async_trait]
    impl CuratorBackend for MockCurator {
        fn backend_label(&self) -> String {
            "llm:mock".into()
        }
        async fn adjudicate(&self, _prompt: &str) -> Result<String> {
            Ok(self.reply.clone())
        }
    }

    #[tokio::test]
    async fn the_curator_gives_every_open_conflict_a_turn() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        for (id, age) in [("conf:old", 2), ("conf:new", 1)] {
            db.horizon_upsert_conflict(&HorizonConflictRow {
                id: id.into(),
                conflict_kind: "parser_drift".into(),
                status: "open".into(),
                title_id: None,
                event_id: None,
                summary: id.into(),
                observation_ids: vec![],
                candidate_title_ids: vec![],
                resolution_json: None,
                created_at: now - Duration::hours(age),
                updated_at: now,
            })
            .await
            .unwrap();
        }
        let unsure = MockCurator {
            reply: r#"{"decision":"defer_human","confidence":0.5,"reasoning":"unsure"}"#.into(),
        };
        let mut asked = Vec::new();
        for dry_run in [true, false, false, false] {
            let report = run_curator_pass(&db, &unsure, 0.8, 1, dry_run)
                .await
                .unwrap();
            asked.push(report.items[0].conflict_id.clone());
        }
        assert_eq!(asked, ["conf:new", "conf:new", "conf:old", "conf:new"]);
    }

    #[test]
    fn cli_presets_and_ollama_payload_match_verified_flags() {
        let cfg = HorizonCuratorConfig {
            model: Some("sonnet".into()),
            ..Default::default()
        };

        let agy = CliCuratorBackend::for_preset("agy", &cfg).unwrap();
        assert_eq!(agy.program, "agy-guard");
        assert!(CliCuratorBackend::for_preset(
            "agy",
            &HorizonCuratorConfig {
                cli_program: Some("/usr/local/bin/agy".into()),
                ..cfg.clone()
            }
        )
        .is_err());
        assert_eq!(
            agy.args,
            vec![
                "-p",
                "--disable-slash-commands",
                "--output-format",
                "text",
                "--model",
                "sonnet"
            ]
        );

        let claude = CliCuratorBackend::for_preset("claude", &cfg).unwrap();
        assert_eq!(claude.program, "claude");
        assert_eq!(
            claude.args,
            vec![
                "-p",
                "--output-format",
                "text",
                "--no-session-persistence",
                "--model",
                "sonnet"
            ]
        );

        let codex = CliCuratorBackend::for_preset("codex", &cfg).unwrap();
        assert_eq!(codex.program, "codex");
        assert_eq!(codex.args, vec!["exec", "-c", "model=\"sonnet\"", "-"]);

        let ollama = OllamaHttpBackend::new("ollama", &HorizonCuratorConfig::default()).unwrap();
        assert_eq!(ollama.url, "http://127.0.0.1:11434/api/chat");
        let payload = ollama.build_request_body("test prompt");
        assert_eq!(payload["model"], "qwen2.5:7b");
        assert_eq!(payload["stream"], false);
        assert_eq!(payload["format"], "json");
    }

    #[tokio::test]
    async fn curator_rejects_hallucinated_ids_and_applies_valid_decision() {
        let db = Database::open_in_memory().unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 12, 3, 1, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2027, 2, 9, 3, 0, 0).unwrap();

        let o1 = RawSighting {
            source: "tvmaze".into(),
            source_key: "tvmaze:500".into(),
            kind: "tv".into(),
            title: "Shark Tank".into(),
            year: Some(2009),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: Some(500),
            milestone: "episode_air".into(),
            premiere_kind: Some("episode".into()),
            season: Some(18),
            episode: Some(8),
            episode_title: None,
            observed_time_utc: Some(t2),
            has_exact_time: true,
            network: Some("ABC".into()),
            genre: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: "https://tvmaze.com".into(),
            excerpt: None,
            ..Default::default()
        };
        let o2 = RawSighting {
            source: "pogdesign".into(),
            source_key: "pogdesign:Shark-Tank".into(),
            kind: "tv".into(),
            title: "Shark Tank".into(),
            year: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "episode_air".into(),
            premiere_kind: Some("episode".into()),
            season: Some(18),
            episode: Some(8),
            episode_title: None,
            observed_time_utc: Some(t1),
            has_exact_time: true,
            network: None,
            genre: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: "https://pogdesign.co.uk".into(),
            excerpt: None,
            ..Default::default()
        };
        let o2_id = o2.observation_id();

        reconcile_sightings(&db, vec![o1, o2], &[], 12, false, false)
            .await
            .unwrap();

        // 1) Hallucinated ID must be rejected & conflict stays open
        let bad_mock = MockCurator {
            reply: r#"{"decision":"pick_observation","chosen_observation_id":"obs:hallucinated","confidence":0.95,"reasoning":"made up"}"#.into(),
        };
        let bad_rep = run_curator_pass(&db, &bad_mock, 0.8, 10, false)
            .await
            .unwrap();
        assert_eq!(bad_rep.rejected, 1);
        assert_eq!(bad_rep.applied, 0);
        assert_eq!(
            db.horizon_list_conflicts(Some("open"), 10)
                .await
                .unwrap()
                .len(),
            1
        );

        // 2) Valid ID resolves conflict and pins chosen observation timestamp
        let good_mock = MockCurator {
            reply: format!(
                r#"```json
                {{"decision":"pick_observation","chosen_observation_id":"{o2_id}","confidence":0.92,"reasoning":"PoGDesign matches ABC schedule"}}
                ```"#
            ),
        };
        let good_rep = run_curator_pass(&db, &good_mock, 0.8, 10, false)
            .await
            .unwrap();
        assert_eq!(good_rep.applied, 1);
        assert_eq!(
            db.horizon_list_conflicts(Some("open"), 10)
                .await
                .unwrap()
                .len(),
            0
        );
        let ev = db
            .horizon_get_event("tv:tvmaze:500:s18e08")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.pinned_observation_id.as_deref(), Some(o2_id.as_str()));
        assert_eq!(ev.release_time_utc, t1);
        assert!(db.horizon_list_audit(10).await.unwrap().len() >= 2);
    }

    #[tokio::test]
    async fn cli_backend_spawns_subprocess_and_enforces_timeout() {
        // Test real subprocess execution via `cat` (echoes stdin prompt back)
        let backend = CliCuratorBackend {
            label: "llm:test".into(),
            program: "cat".into(),
            args: vec![],
            timeout: std::time::Duration::from_secs(5),
        };
        // Public adjudicate() rejects unallowlisted binaries fail-closed.
        assert!(matches!(
            backend.adjudicate("hello-curator").await.unwrap_err(),
            monarr_core::MonarrError::Policy(_)
        ));
        let out = backend
            .adjudicate_raw_for_test("hello-curator")
            .await
            .unwrap();
        assert_eq!(out, "hello-curator");

        // Verify malformed output rejection
        let dummy_conflict = HorizonConflictRow {
            id: "c1".into(),
            conflict_kind: "date_discrepancy".into(),
            status: "open".into(),
            title_id: None,
            event_id: None,
            summary: "test".into(),
            observation_ids: vec!["obs:1".into()],
            candidate_title_ids: vec![],
            resolution_json: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        assert!(parse_and_validate_decision(&out, &dummy_conflict).is_err());

        // Test timeout enforcement including large stdin write (> pipe buffer) using `sleep`
        let slow = CliCuratorBackend {
            label: "llm:slow".into(),
            program: "sleep".into(),
            args: vec!["5".into()],
            timeout: std::time::Duration::from_millis(150),
        };
        let huge_prompt = "P".repeat(512 * 1024);
        let started = std::time::Instant::now();
        let err = slow
            .adjudicate_raw_for_test(&huge_prompt)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "got {err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "stdin write must be bounded by timeout"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "monarr_horizon_curator_test_{}_{nonce}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let gpid_file = dir.join("curator_grandchild.pid");
            let env_script = dir.join("curator_env.sh");
            assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
            std::fs::write(
                &env_script,
                "#!/bin/sh\ncat >/dev/null\nprintf '%s' \"${CARGO_PKG_NAME:-}\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&env_script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let env_backend = CliCuratorBackend {
                label: "llm:env".into(),
                program: env_script.to_string_lossy().into_owned(),
                args: vec![],
                timeout: std::time::Duration::from_secs(3),
            };
            let env_out = env_backend.adjudicate_raw_for_test("ping").await.unwrap();
            assert_eq!(
                env_out, "",
                "CliCuratorBackend must scrub parent environment via env_clear()"
            );

            let tree_script = dir.join("curator_tree.sh");
            std::fs::write(
                &tree_script,
                format!(
                    "#!/bin/sh\nsleep 300 &\necho $! > '{}'\nsleep 300\n",
                    gpid_file.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&tree_script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let tree_backend = CliCuratorBackend {
                label: "llm:tree".into(),
                program: tree_script.to_string_lossy().into_owned(),
                args: vec![],
                timeout: std::time::Duration::from_millis(250),
            };
            assert!(tree_backend.adjudicate_raw_for_test("ping").await.is_err());
            let gpid = std::fs::read_to_string(&gpid_file)
                .unwrap()
                .trim()
                .to_string();
            assert!(!gpid.is_empty());
            let mut alive = true;
            for _ in 0..30 {
                alive = tokio::process::Command::new("/bin/kill")
                    .args(["-0", &gpid])
                    .status()
                    .await
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !alive {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                !alive,
                "timed-out curator CLI must kill process group including grandchild {gpid}"
            );
        }

        // Allowlist rejects arbitrary shells, traversal, metacharacters, and injected codex models.
        for bad_prog in [
            "sh",
            "/bin/bash",
            "python3",
            "curl",
            "../claude",
            "/usr/local/bin/claude;id",
        ] {
            let cfg = HorizonCuratorConfig {
                cli_program: Some(bad_prog.into()),
                ..Default::default()
            };
            assert!(
                CliCuratorBackend::for_preset("cli", &cfg).is_err(),
                "expected cli_program={bad_prog:?} to be rejected"
            );
        }
        // Use `/usr/bin/claude` (non-world-writable 0755 on Linux/macOS); some CI runners make `/usr/local/bin` world-writable.
        let ok_cli = CliCuratorBackend::for_preset(
            "cli",
            &HorizonCuratorConfig {
                cli_program: Some("/usr/bin/claude".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ok_cli.program, "/usr/bin/claude");

        for bad_model in ["sonnet\"; evil=true", "gpt-4\ninjected", "--flag", "a b"] {
            let cfg = HorizonCuratorConfig {
                model: Some(bad_model.into()),
                ..Default::default()
            };
            assert!(
                CliCuratorBackend::for_preset("codex", &cfg).is_err(),
                "expected model={bad_model:?} to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn reconciler_merges_returning_season_without_duplicate_cards() {
        let db = Database::open_in_memory().unwrap();
        let t_ret = Utc.with_ymd_and_hms(2026, 12, 2, 23, 59, 0).unwrap();

        let tvm = RawSighting {
            source: "tvmaze".into(),
            source_key: "tvmaze:666".into(),
            kind: "tv".into(),
            title: "Bad Monkey".into(),
            year: Some(2024),
            imdb_id: Some("tt15203646".into()),
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: Some(666),
            milestone: "episode_air".into(),
            premiere_kind: Some("returning_season".into()),
            season: Some(2),
            episode: Some(1),
            episode_title: Some("Season 2 Premiere".into()),
            observed_time_utc: Some(t_ret),
            has_exact_time: true,
            network: Some("Apple TV+".into()),
            genre: Some("Crime, Comedy".into()),
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            tvmaze_weight: Some(75),
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: "https://tvmaze.com".into(),
            excerpt: None,
            ..Default::default()
        };
        let pog = RawSighting {
            source: "pogdesign".into(),
            source_key: "pogdesign:premiere:2026-12:Bad-Monkey".into(),
            kind: "tv".into(),
            title: "Bad Monkey".into(),
            year: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "episode_air".into(),
            premiere_kind: Some("returning_season".into()),
            season: None,
            episode: Some(1),
            episode_title: None,
            observed_time_utc: Some(t_ret),
            has_exact_time: true,
            network: Some("Apple TV+".into()),
            genre: None,
            poster_url: None,
            backdrop_url: Some("https://pogd.es/assets/new/sibox/Bad-Monkey.avif".into()),
            popularity_users: 4233,
            air_schedule: Some("11:59pm On Apple TV+".into()),
            is_new_series: false,
            source_added_at: None,
            source_url: "https://pogdesign.co.uk".into(),
            excerpt: Some("Andrew Yancy returns.".into()),
            ..Default::default()
        };

        reconcile_sightings(&db, vec![tvm, pog], &[], 12, false, false)
            .await
            .unwrap();

        let premieres = db
            .horizon_list_monthly_premieres(HorizonPremieresQuery {
                year: 2026,
                month: 12,
                kind: None,
                milestone: None,
                network: None,
                genre: None,
                language: None,
                hide_in_library: false,
                sort: None,
                q: None,
            })
            .await
            .unwrap();
        assert_eq!(premieres.returning_tv.len(), 1);
        assert_eq!(premieres.returning_tv[0].season, Some(2));
        assert_eq!(premieres.returning_tv[0].popularity_users, 4233);
        assert_eq!(premieres.returning_tv[0].source_count, 2);
        assert_eq!(
            premieres.returning_tv[0].backdrop_url.as_deref(),
            Some("https://pogd.es/assets/new/sibox/Bad-Monkey.avif")
        );
    }

    #[tokio::test]
    async fn sync_btn_new_series_discovers_metadata_and_caches_series_details() {
        use axum::{routing::post, Json, Router};
        use monarr_core::config::{IndexerConfig, IndexerKind};
        use monarr_core::SecretString;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let new_series_calls = Arc::new(AtomicUsize::new(0));
        let detail_calls = Arc::new(AtomicUsize::new(0));
        let ns_c = Arc::clone(&new_series_calls);
        let dt_c = Arc::clone(&detail_calls);

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<Value>| {
                let ns = Arc::clone(&ns_c);
                let dt = Arc::clone(&dt_c);
                async move {
                    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    match method {
                        "getNewSeries" => {
                            ns.fetch_add(1, Ordering::Relaxed);
                            Json(json!({
                                "id": body["id"],
                                "result": {
                                    "series": {
                                        "2001": {
                                            "Name": "Severance",
                                            "Banner": "https://cdn.example/severance.jpg",
                                            "ID": 2001
                                        },
                                        "2002": {
                                            "Name": "Orphan BTN Show",
                                            "Banner": "http://insecure.example/ignored.jpg",
                                            "ID": 2002
                                        }
                                    }
                                },
                                "error": null
                            }))
                        }
                        "getSeriesById" => {
                            dt.fetch_add(1, Ordering::Relaxed);
                            let sid = body
                                .pointer("/params/1")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            if sid == 2002 {
                                return Json(json!({
                                    "id": body["id"],
                                    "result": null,
                                    "error": { "code": 1002, "message": "Series not found" }
                                }));
                            }
                            Json(json!({
                                "id": body["id"],
                                "result": {
                                    "id": "2001",
                                    "name": "Severance",
                                    "group_count": "2",
                                    "torrent_count": "25",
                                    "seeders": "450",
                                    "tvdb_id": "371980",
                                    "status": "Continuing",
                                    "imdb_id": "11280740"
                                },
                                "error": null
                            }))
                        }
                        _ => Json(json!({
                            "id": body["id"],
                            "result": null,
                            "error": { "code": -32601, "message": "Method not found" }
                        })),
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Database::open_in_memory().unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.horizon.enrich_library = false;
        let engine =
            HorizonEngine::new_with_loopback_tmdb_for_test(Arc::new(RwLock::new(cfg)), db.clone())
                .unwrap();

        let btn_cfg = IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::BtnJsonRpc,
            url: format!("http://{addr}/"),
            api_key: Some(SecretString::new("btn_secret_0123456789abcdef")),
            cookie: None,
            enabled: true,
            requests_per_minute: 2,
            burst: 2,
            priority: 5,
            categories: vec![5000],
            rss_interval_secs: None,
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            hunt_enabled: true,
            proxy_url: None,
            ignore_env_proxy: Some(true),
            egress_group: None,
            ..Default::default()
        };
        let client = Arc::new(BtnJsonRpcClient::from_config(&btn_cfg).unwrap());
        engine.set_btn_rpc_client(Some(client)).await;

        let rep1 = engine.sync_all(Some(vec!["btn".into()])).await.unwrap();
        assert_eq!(rep1.sources.len(), 1);
        assert_eq!(rep1.sources[0].status, "ok");
        assert_eq!(rep1.sources[0].items, 2);
        assert_eq!(new_series_calls.load(Ordering::Relaxed), 1);
        assert_eq!(detail_calls.load(Ordering::Relaxed), 2);

        let (recent, _, _, _) = engine
            .list_recent_additions(HorizonRecentQuery {
                kind: Some("tv".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        let sev = recent
            .iter()
            .find(|c| c.title == "Severance")
            .expect("Severance discovered from BTN");
        assert_eq!(sev.tvdb_id, Some(371980));
        assert_eq!(sev.imdb_id.as_deref(), Some("tt11280740"));
        assert!(sev.heat_score > 0);
        assert_eq!(
            sev.backdrop_url.as_deref(),
            Some("https://cdn.example/severance.jpg")
        );

        let orphan = recent
            .iter()
            .find(|c| c.title == "Orphan BTN Show")
            .expect("Orphan BTN Show discovered even after 1002 detail miss");
        assert!(orphan.backdrop_url.is_none());

        // Second sync uses DB KV cache for series 2001 (only series 2002 missing cache triggers lookup).
        let before_details = detail_calls.load(Ordering::Relaxed);
        let _rep2 = engine.sync_all(Some(vec!["btn".into()])).await.unwrap();
        assert_eq!(detail_calls.load(Ordering::Relaxed), before_details + 1);
    }

    #[tokio::test]
    async fn bug3_and_bug6_strip_attribution_decode_bluray_xml_and_enrich_tmdb() {
        use axum::{routing::get, Json, Router};
        use monarr_core::SecretString;
        use monarr_db::horizon::{HorizonEventRow, HorizonTitleRow};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        // 1) PoGDesign next-airing, dvdsreleasedates, and BTN must not emit synthetic attribution excerpts.
        let pog_html = r#"
        <div class="showlist altrow">
           <div class="shwdeets">
              <div class="theshowname"><strong><a href="Test-Show-summary">Test Show</a></strong></div>
              <div><em>s01e01</em> <a href="Test-Show/Season-1/Episode-1">Pilot</a></div>
           </div>
           <div class="datdeets ">
              <div>10<sup>th</sup> Dec '26</div>
              <div class="unt">5 days </div>
           </div>
        </div>"#;
        let pog = parse_pogdesign_next_airing(pog_html, Utc::now()).unwrap();
        assert_eq!(pog.len(), 1);
        assert_eq!(pog[0].excerpt, None);

        let dvd_html = r#"
        <table class='fieldtable-inner'><tr><td colspan='5' class='reldate '>Tuesday December 8, 2026</td></tr>
        <tr><td class='dvdcell'><a href='/movies/12534/clayface'><img class='movieimg' src='/posters/C.jpg'/></a><a href='/movies/12534/clayface'>Clayface</a><table class='celldiscs'><tr><td class='imdblink right'>R&nbsp;</td></tr></table></td></tr></table></td>"#;
        let dvd = parse_dvdsreleasedates_page(
            dvd_html,
            "digital",
            "https://www.dvdsreleasedates.com/digital-releases/",
        );
        assert_eq!(dvd.len(), 1);
        assert_eq!(dvd[0].excerpt, None);

        // 2) Blu-ray RSS decodes GeneralRef cleanly (no font/bbrbr or bfont leak) and extracts poster.
        let rss = r##"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/"><channel>
          <item>
            <title>Sample Disc (Blu-ray)</title>
            <link>https://www.blu-ray.com/movies/Sample-Disc/1/</link>
            <guid>https://www.blu-ray.com/movies/Sample-Disc/1/</guid>
            <media:thumbnail url="https://images.blu-ray.com/covers/sample.jpg" />
            <description>&lt;b&gt;&lt;font color="#666666"&gt;Criterion | 2026 | 110 mins&lt;/font&gt;&lt;/b&gt;&lt;br&gt;&lt;br&gt;Restored edition.</description>
            <pubDate>Tue, 08 Dec 2026 00:00:00 -0500</pubDate>
          </item>
        </channel></rss>"##;
        let br = parse_bluray_rss(rss).unwrap();
        assert_eq!(br.len(), 1);
        assert_eq!(br[0].network.as_deref(), Some("Criterion"));
        assert_eq!(
            br[0].poster_url.as_deref(),
            Some("https://images.blu-ray.com/covers/sample.jpg")
        );
        let ex = br[0].excerpt.as_deref().unwrap();
        assert!(!ex.contains("font/bbrbr"), "excerpt={ex}");
        assert!(!ex.contains("bfont"), "excerpt={ex}");

        // 3) Reconcile rejects synthetic overviews, prefers non-pogd.es posters, and DB cleanup purges legacy rows.
        assert!(reconcile::is_synthetic_overview(
            "PoGDesign countdown: 3 days"
        ));
        assert!(reconcile::is_synthetic_overview(
            "Rated R (via https://www.dvdsreleasedates.com/)"
        ));
        assert!(reconcile::is_synthetic_overview(
            "BTN series (Continuing) — 10 torrents, 40 seeders"
        ));
        assert!(reconcile::is_synthetic_overview("font/bbrbr"));
        assert!(!reconcile::is_synthetic_overview(
            "A gripping sci-fi thriller."
        ));

        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        db.horizon_upsert_title(&HorizonTitleRow {
            id: "tv:slug:legacy".into(),
            kind: "tv".into(),
            title: "Legacy Show".into(),
            normalized_title: "legacy show".into(),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: None,
            genre: None,
            overview: Some("PoGDesign countdown: 2 days".into()),
            poster_url: Some("https://pogd.es/assets/new/thumb/Legacy.avif".into()),
            backdrop_url: None,
            popularity_users: 10,
            heat_score: 50,
            heat_signals: json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: true,
            first_seen_at: now,
            source_added_at: Some(now),
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        })
        .await
        .unwrap();
        db.horizon_upsert_event(&HorizonEventRow {
            id: "tv:slug:legacy:s01e01".into(),
            title_id: "tv:slug:legacy".into(),
            kind: "tv".into(),
            milestone: "episode_air".into(),
            premiere_kind: Some("new_series".into()),
            season: Some(1),
            episode: Some(1),
            episode_title: None,
            release_time_utc: now + Duration::days(2),
            has_exact_time: false,
            overview: Some("font/bbrbr".into()),
            episode_flags: vec![],
            primary_source: "pogdesign".into(),
            source_count: 1,
            confidence: 0.85,
            pinned_observation_id: None,
            updated_at: now,
        })
        .await
        .unwrap();

        let (t_clr, e_clr) = db.horizon_cleanup_synthetic_overviews().await.unwrap();
        assert_eq!(t_clr, 1);
        assert_eq!(e_clr, 1);
        let cleaned_title = db
            .horizon_get_title("tv:slug:legacy")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cleaned_title.overview, None);

        // Reconciling a TVMaze sighting replaces pogd.es poster and fills real overview.
        reconcile_sightings(
            &db,
            vec![RawSighting {
                source: "tvmaze".into(),
                source_key: "tvmaze:9999".into(),
                kind: "tv".into(),
                title: "Legacy Show".into(),
                year: Some(2026),
                milestone: "episode_air".into(),
                premiere_kind: Some("new_series".into()),
                season: Some(1),
                episode: Some(1),
                observed_time_utc: Some(now + Duration::days(2)),
                poster_url: Some("https://static.tvmaze.com/uploads/legacy.jpg".into()),
                source_url: "https://tvmaze.com".into(),
                excerpt: Some("Real synopsis arrives.".into()),
                ..Default::default()
            }],
            &[],
            12,
            false,
            false,
        )
        .await
        .unwrap();
        let updated = db
            .horizon_get_title("tv:slug:legacy")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.overview.as_deref(), Some("Real synopsis arrives."));
        assert_eq!(
            updated.poster_url.as_deref(),
            Some("https://static.tvmaze.com/uploads/legacy.jpg")
        );

        // 4) Post-reconcile TMDB enrichment hydrates movie posters/IDs and caches misses.
        db.horizon_upsert_title(&HorizonTitleRow {
            id: "movie:slug:clayface".into(),
            kind: "movie".into(),
            title: "Clayface".into(),
            normalized_title: "clayface".into(),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: None,
            genre: None,
            overview: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            heat_score: 70,
            heat_signals: json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: false,
            first_seen_at: now,
            source_added_at: Some(now),
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        })
        .await
        .unwrap();
        db.horizon_upsert_title(&HorizonTitleRow {
            id: "movie:slug:nomatch".into(),
            kind: "movie".into(),
            title: "Completely Missing Film XYZ".into(),
            normalized_title: "completely missing film xyz".into(),
            year: Some(2026),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: None,
            genre: None,
            overview: None,
            poster_url: None,
            backdrop_url: None,
            popularity_users: 0,
            heat_score: 10,
            heat_signals: json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: false,
            first_seen_at: now,
            source_added_at: Some(now),
            status: "upcoming".into(),
            curation_state: "active".into(),
            catalog_item_id: None,
            updated_at: now,
        })
        .await
        .unwrap();

        // TMDB knows this film, but has no poster and no description yet.
        let mut bare = db
            .horizon_get_title("movie:slug:nomatch")
            .await
            .unwrap()
            .unwrap();
        bare.id = "movie:tmdb:555".into();
        bare.title = "Bare Film".into();
        bare.normalized_title = "bare film".into();
        bare.tmdb_id = Some(555);
        db.horizon_upsert_title(&bare).await.unwrap();

        let search_calls = Arc::new(AtomicUsize::new(0));
        let sc = Arc::clone(&search_calls);
        let bare_calls = Arc::clone(&search_calls);
        let tmdb_app = Router::new()
            .route(
                "/movie/555",
                get(move || async move {
                    bare_calls.fetch_add(1, Ordering::Relaxed);
                    Json(json!({ "id": 555, "title": "Bare Film" }))
                }),
            )
            .route(
                "/search/movie",
                get(
                    move |axum::extract::Query(p): axum::extract::Query<
                        HashMap<String, String>,
                    >| {
                        let sc = Arc::clone(&sc);
                        async move {
                            sc.fetch_add(1, Ordering::Relaxed);
                            if p.get("query").map(String::as_str) == Some("Clayface") {
                                Json(json!({
                                    "results": [{
                                        "id": 98765,
                                        "title": "Clayface",
                                        "release_date": "2026-09-11",
                                        "poster_path": "/clayface.jpg",
                                        "backdrop_path": "/clayface_bg.jpg",
                                        "overview": "A body-horror thriller.",
                                        "vote_average": 7.6,
                                        "popularity": 85.0
                                    }]
                                }))
                            } else {
                                Json(json!({ "results": [] }))
                            }
                        }
                    },
                ),
            )
            .route(
                "/movie/98765",
                get(|| async {
                    Json(json!({
                        "id": 98765,
                        "title": "Clayface",
                        "release_date": "2026-09-11",
                        "poster_path": "/clayface.jpg",
                        "backdrop_path": "/clayface_bg.jpg",
                        "overview": "A body-horror thriller.",
                        "vote_average": 7.6,
                        "genres": [{"name": "Horror"}, {"name": "Thriller"}],
                        "external_ids": {"imdb_id": "tt31456607"}
                    }))
                }),
            )
            .route(
                "/search/tv",
                get(|| async { Json(json!({ "results": [] })) }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, tmdb_app).await.unwrap();
        });

        let mut cfg = MonarrConfig::default();
        cfg.media.tmdb_api_key = Some(SecretString::new("tmdb_test_key"));
        cfg.media.tmdb_base_url = Some(format!("http://{addr}"));
        let engine =
            HorizonEngine::new_with_loopback_tmdb_for_test(Arc::new(RwLock::new(cfg)), db.clone())
                .unwrap();

        let count1 = engine
            .enrich_missing_with_tmdb("tmdb_test_key", &format!("http://{addr}"))
            .await;
        assert_eq!(count1, 2);

        let enriched = db
            .horizon_get_title("movie:slug:clayface")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(enriched.tmdb_id, Some(98765));
        assert_eq!(enriched.imdb_id.as_deref(), Some("tt31456607"));
        assert_eq!(
            enriched.poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w342/clayface.jpg")
        );
        assert_eq!(enriched.genre.as_deref(), Some("Horror, Thriller"));
        assert_eq!(
            enriched.overview.as_deref(),
            Some("A body-horror thriller.")
        );

        // Second pass skips every title that was just checked.
        let calls_before = search_calls.load(Ordering::Relaxed);
        let count2 = engine
            .enrich_missing_with_tmdb("tmdb_test_key", &format!("http://{addr}"))
            .await;
        assert_eq!(count2, 0);
        assert_eq!(search_calls.load(Ordering::Relaxed), calls_before);
    }

    #[test]
    fn as07_curator_rejects_symlink_to_non_allowlisted_binary_and_unsafe_cli_args() {
        use crate::curator::{validate_curator_cli_args, validate_curator_cli_program};
        let dir = std::env::temp_dir().join(format!("monarr-as07-curator-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("claude");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/usr/bin/python3", &link).unwrap();
            assert!(validate_curator_cli_program(link.to_str().unwrap()).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(validate_curator_cli_program("/tmp/claude").is_err());

        for bad in [
            vec!["--dangerously-skip-permissions".to_string()],
            vec!["--mcp-config".to_string(), "/tmp/evil.json".to_string()],
            vec![
                "-c".to_string(),
                "sandbox_mode=danger-full-access".to_string(),
            ],
            vec!["--allowedTools".to_string(), "Bash".to_string()],
            vec!["--sandbox".to_string(), "danger-full-access".to_string()],
            vec!["--max-turns".to_string(), "999".to_string()],
        ] {
            assert!(
                validate_curator_cli_args(&bad).is_err(),
                "expected cli_args={bad:?} to be rejected"
            );
        }
        assert!(validate_curator_cli_args(&[
            "--output-format".into(),
            "json".into(),
            "--model".into(),
            "sonnet".into(),
            "--max-turns".into(),
            "1".into(),
            "--sandbox=read-only".into(),
        ])
        .is_ok());
    }

    #[tokio::test]
    async fn as08_horizon_tmdb_blocks_metadata_ip_and_non_tmdb_hosts_in_production() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = hits.clone();
        let app = axum::Router::new().route(
            "/movie/1",
            axum::routing::get(move || {
                let h = h2.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let engine =
            HorizonEngine::new(Arc::new(RwLock::new(MonarrConfig::default())), db).unwrap();
        let mut calls = 0usize;
        assert!(engine
            .tmdb_get_json(
                "http://169.254.169.254",
                "/latest/meta-data",
                &[],
                "secret",
                &mut calls
            )
            .await
            .is_err());
        assert!(engine
            .tmdb_get_json(
                &format!("http://{addr}"),
                "/movie/1",
                &[],
                "secret",
                &mut calls
            )
            .await
            .is_err());
        assert!(engine
            .tmdb_get_json(
                "https://attacker.example",
                "/movie/1",
                &[],
                "secret",
                &mut calls
            )
            .await
            .is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn as49_as50_as51_as100_scraper_regressions() {
        // AS-49: February selects Q1/Q2 sections (not only last 2 quarters).
        let sections = vec![
            (1, "1".to_string()),
            (4, "2".to_string()),
            (7, "3".to_string()),
            (10, "4".to_string()),
        ];
        assert_eq!(
            sources::wikipedia::select_wikipedia_quarter_sections(&sections, 1),
            vec!["1".to_string(), "2".to_string()]
        );
        assert_eq!(
            sources::wikipedia::select_wikipedia_quarter_sections(&sections, 2),
            vec!["1".to_string(), "2".to_string(), "3".to_string()]
        );
        // AS-49: Changing month resets cur_day so TBA row under June does not inherit May 31.
        let wt = r#"
| data-sort-value="05" | May
| '''31'''
| ''[[May Film]]'' || Warner Bros.
| data-sort-value="06" | June
| ''[[June TBA]]'' || Warner Bros.
"#;
        let wiki_rows = sources::wikipedia::parse_wikipedia_films_wikitext(wt, 2026);
        assert_eq!(wiki_rows.len(), 1);
        assert_eq!(wiki_rows[0].title, "May Film");

        // AS-50: Standalone "max" matches streaming, while IMAX/Miramax/Maximum Effort/Cinemax stay theatrical.
        assert_eq!(
            sources::wikipedia::classify_wikipedia_distributor("Warner Bros. (IMAX)"),
            "theatrical"
        );
        assert_eq!(
            sources::wikipedia::classify_wikipedia_distributor("Miramax"),
            "theatrical"
        );
        assert_eq!(
            sources::wikipedia::classify_wikipedia_distributor("Maximum Effort"),
            "theatrical"
        );
        assert_eq!(
            sources::wikipedia::classify_wikipedia_distributor("Cinemax"),
            "theatrical"
        );
        assert_eq!(
            sources::wikipedia::classify_wikipedia_distributor("Max"),
            "streaming"
        );
        assert_eq!(
            sources::the_numbers::classify_the_numbers_distributor("Miramax", ""),
            "theatrical"
        );
        assert_eq!(
            sources::the_numbers::classify_the_numbers_distributor(
                "Warner Bros.",
                "Mad Max tie-in"
            ),
            "theatrical"
        );
        assert_eq!(
            sources::the_numbers::classify_the_numbers_distributor("HBO Max", ""),
            "streaming"
        );

        // AS-51: Dec page referencing "Starts 1st Jan" wraps to year+1; cross-origin next-month link dropped; disc year not treated as movie year.
        let dec_html = r#"<div class="contbox prembox"><a href="/cat/winter-show-summary"><h2>Winter Show</h2><span class="startz">Starts 1st Jan <span>9:00pm on HBO</span></span></a></div>"#;
        let pog = sources::pogdesign::parse_pogdesign_starting_month(dec_html, 2026, 12);
        assert_eq!(pog.len(), 1);
        assert_eq!(
            pog[0]
                .observed_time_utc
                .unwrap()
                .format("%Y-%m-%d")
                .to_string(),
            "2027-01-01"
        );
        assert!(sources::dvdsreleasedates::extract_next_month_link(
            r#"<a class='monthlink' href='https://evil.test/next'>Jan 2027 &gt;</a>"#
        )
        .is_none());
        assert_eq!(
            sources::dvdsreleasedates::extract_next_month_link(
                r#"<a class='monthlink' href='/digital-releases/2027/1/jan'>Jan 2027 &gt;</a>"#
            )
            .as_deref(),
            Some("https://www.dvdsreleasedates.com/digital-releases/2027/1/jan")
        );
        let dvd_html = r#"<table><tr><td class='reldate'>January 15, 2027</td><td class='dvdcell'><a href='/movies/123/classic'>Classic Film</a></td></tr></table></td>"#;
        let dvd_rows =
            sources::dvdsreleasedates::parse_dvdsreleasedates_page(dvd_html, "physical_4k", "");
        assert_eq!(dvd_rows.len(), 1);
        assert_eq!(dvd_rows[0].year, None);

        // AS-100: TVMaze non-UTC airstamp preserves UTC instant and records local schedule across date boundary.
        let tvm_json = r#"[{"name":"Late Ep","season":1,"number":1,"airstamp":"2026-05-01T22:00:00-04:00","show":{"id":42,"name":"Night Show"}}]"#;
        let tvm = sources::tvmaze::parse_tvmaze_schedule(tvm_json, false).unwrap();
        assert_eq!(tvm.len(), 1);
        assert_eq!(
            tvm[0].observed_time_utc.unwrap().to_rfc3339(),
            "2026-05-02T02:00:00+00:00"
        );
        assert!(tvm[0]
            .air_schedule
            .as_deref()
            .is_some_and(|s| s.contains("2026-05-01")));

        // AS-100: Blu-ray RSS right-anchored/parenthesized year avoids sequel number collision.
        let br_xml = r#"<rss><channel><item><title>Blade Runner 2049 (Blu-ray)</title><guid>br-1</guid><description>Warner Bros. (2017) | Nov 20, 2026</description><pubDate>Fri, 20 Nov 2026 00:00:00 +0000</pubDate></item></channel></rss>"#;
        let br = sources::bluray_rss::parse_bluray_rss(br_xml).unwrap();
        assert_eq!(br.len(), 1);
        assert_eq!(br[0].year, Some(2017));
    }

    #[tokio::test]
    async fn unsaved_calendar_data_is_fetched_again() {
        let db = Database::open_in_memory().unwrap();
        let engine =
            HorizonEngine::new(Arc::new(RwLock::new(MonarrConfig::default())), db.clone()).unwrap();
        let sync = || async {
            let batch = SourceBatchResult {
                sightings: vec![RawSighting {
                    kind: "movie".into(),
                    title: "Example".into(),
                    ..Default::default()
                }],
                etag: Some("v1".into()),
                ..Default::default()
            };
            let mut reports = Vec::new();
            engine
                .handle_source_outcome(
                    "bluray_rss",
                    Ok(batch),
                    &mut reports,
                    &mut Vec::new(),
                    &mut 0,
                    &mut ReconcileSummary::default(),
                    24,
                    false,
                )
                .await;
            let state = db.horizon_get_source_state("bluray_rss").await.unwrap();
            (reports.remove(0).status, state.unwrap().etag)
        };
        let rename = |from: &'static str, to: &'static str| {
            db.with_conn(move |c| {
                c.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
        };
        rename("horizon_observations", "away").await.unwrap();
        assert_eq!(sync().await, ("error".to_string(), None));
        rename("away", "horizon_observations").await.unwrap();
        assert_eq!(sync().await, ("ok".to_string(), Some("v1".to_string())));
    }

    #[tokio::test]
    async fn as52_tmdb_v4_bearer_and_tvdb_pagination_use_polite_http() {
        use axum::http::HeaderMap;
        use axum::routing::{get, post};
        use axum::Router;
        use std::sync::{Arc, Mutex};

        let seen_auth: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let auth_c = seen_auth.clone();
        let query_c = seen_queries.clone();
        let app = Router::new()
            .route(
                "/3/movie/upcoming",
                get(move |headers: HeaderMap, uri: axum::http::Uri| {
                    let auth_c = auth_c.clone();
                    let query_c = query_c.clone();
                    async move {
                        if let Some(a) = headers.get("authorization").and_then(|v| v.to_str().ok())
                        {
                            auth_c.lock().unwrap().push(a.to_string());
                        }
                        query_c
                            .lock()
                            .unwrap()
                            .push(uri.query().unwrap_or("").to_string());
                        r#"{"results":[]}"#
                    }
                }),
            )
            .route(
                "/3/trending/tv/week",
                get(|| async { r#"{"results":[]}"# }),
            )
            .route(
                "/v4/login",
                post(|| async { r#"{"data":{"token":"tvdb-tok"}}"# }),
            )
            .route(
                "/v4/series/999/episodes/default",
                get(|axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                    let page = q.get("page").map(String::as_str).unwrap_or("0");
                    if page == "0" {
                        r#"{"data":{"episodes":[{"seasonNumber":1,"number":1,"aired":"2020-01-01","name":"Old"}]},"links":{"next":"page=1"}}"#.to_string()
                    } else {
                        let future = (Utc::now() + Duration::days(30)).format("%Y-%m-%d");
                        format!(r#"{{"data":{{"episodes":[{{"seasonNumber":2,"number":1,"aired":"{future}","name":"Upcoming"}}]}},"links":{{"next":null}}}}"#)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let http = PoliteHttpClient::new("Test/1".into(), 2 * 1024 * 1024).unwrap();
        let jwt = format!(
            "{}.{}.{}",
            "fake_hdr_0123456789", "fake_payload_0123456789", "fake_sig_0123456789"
        );
        sources::tmdb_tvdb::collect_tmdb_with_base(
            &http,
            &db,
            &jwt,
            &format!("http://{addr}/3"),
            monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata,
        )
        .await
        .unwrap();
        assert_eq!(seen_auth.lock().unwrap()[0], format!("Bearer {jwt}"));
        assert!(!seen_queries.lock().unwrap()[0].contains("api_key="));

        // Seed TV item with tvdb_id = 999 and verify page 1 upcoming episode is collected.
        let now = Utc::now();
        db.upsert_catalog_item(&monarr_core::CatalogItem {
            id: "tv-999".into(),
            kind: monarr_core::MediaKind::Tv,
            title: "Long Show".into(),
            year: Some(2020),
            external_id: Some("tvdb:999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: std::path::PathBuf::from("/tmp"),
            status: "wanted".into(),
            metadata_json: json!({"tvdb_id": 999}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let batch = sources::tmdb_tvdb::collect_tvdb_with_base(
            &http,
            &db,
            "tvdb-key",
            &format!("http://{addr}/v4"),
            monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata,
        )
        .await
        .unwrap();
        assert_eq!(batch.sightings.len(), 1);
        assert_eq!(
            batch.sightings[0].episode_title.as_deref(),
            Some("Upcoming")
        );
        assert_eq!(batch.sightings[0].season, Some(2));
        srv.abort();
    }

    #[tokio::test]
    async fn as53_as54_tba_keys_auto_resolve_conflicts_merge_validation_and_dry_run_curator() {
        let db = Database::open_in_memory().unwrap();
        let d1 = Utc.with_ymd_and_hms(2027, 3, 1, 0, 0, 0).unwrap();
        let d2 = Utc.with_ymd_and_hms(2027, 3, 10, 0, 0, 0).unwrap();
        let make = |source: &str, ep_title: Option<&str>, obs: DateTime<Utc>| RawSighting {
            source: source.into(),
            source_key: format!("{source}:tba:{}", ep_title.unwrap_or("none")),
            kind: "tv".into(),
            title: "Mystery Show".into(),
            year: Some(2027),
            tvdb_id: Some(777),
            milestone: "episode_air".into(),
            season: None,
            episode: None,
            episode_title: ep_title.map(str::to_string),
            observed_time_utc: Some(obs),
            ..Default::default()
        };
        reconcile_sightings(
            &db,
            vec![
                make("src_a", Some("TBA Special A"), d1),
                make("src_b", Some("TBA Special B"), d1),
            ],
            &[],
            24,
            false,
            false,
        )
        .await
        .unwrap();
        let (evs, _) = db
            .horizon_list_next_events(HorizonNextQuery {
                kind: Some("tv".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            evs.len(),
            2,
            "distinct TBA events must not collide on s00e00"
        );

        // Conflict opens on >24h disagreement and auto-resolves when sources converge.
        let ep_s = |source: &str, obs: DateTime<Utc>| RawSighting {
            source: source.into(),
            source_key: "tv:900".into(),
            kind: "tv".into(),
            title: "Date Shift".into(),
            year: Some(2027),
            tvdb_id: Some(900),
            milestone: "episode_air".into(),
            season: Some(1),
            episode: Some(2),
            observed_time_utc: Some(obs),
            ..Default::default()
        };
        reconcile_sightings(
            &db,
            vec![ep_s("tvmaze", d1), ep_s("tvdb", d2)],
            &[],
            24,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            db.horizon_list_conflicts(Some("open"), 10)
                .await
                .unwrap()
                .len(),
            1
        );
        reconcile_sightings(
            &db,
            vec![ep_s("tvmaze", d1), ep_s("tvdb", d1)],
            &[],
            24,
            false,
            false,
        )
        .await
        .unwrap();
        assert!(db
            .horizon_list_conflicts(Some("open"), 10)
            .await
            .unwrap()
            .is_empty());

        // AS-54: resolve_conflict_human rejects cross-kind or non-member merge_entities.
        let now = Utc::now();
        let mk_title = |id: &str, kind: &str| HorizonTitleRow {
            id: id.into(),
            kind: kind.into(),
            title: id.into(),
            normalized_title: id.into(),
            year: Some(2027),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            network: None,
            genre: None,
            poster_url: None,
            backdrop_url: None,
            overview: None,
            popularity_users: 0,
            heat_score: 0,
            heat_signals: json!({}),
            show_type: None,
            language: None,
            rating: None,
            series_status: None,
            is_streaming: false,
            air_schedule: None,
            is_new_series: false,
            first_seen_at: now,
            source_added_at: None,
            status: "upcoming".into(),
            catalog_item_id: None,
            curation_state: "active".into(),
            updated_at: now,
        };
        db.horizon_upsert_title(&mk_title("movie:a", "movie"))
            .await
            .unwrap();
        db.horizon_upsert_title(&mk_title("tv:b", "tv"))
            .await
            .unwrap();
        db.horizon_upsert_conflict(&HorizonConflictRow {
            id: "conf:merge:test".into(),
            conflict_kind: "entity_ambiguity".into(),
            status: "open".into(),
            title_id: Some("movie:a".into()),
            event_id: None,
            summary: "test".into(),
            observation_ids: vec![],
            candidate_title_ids: vec!["movie:a".into(), "tv:b".into()],
            resolution_json: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let cfg = Arc::new(RwLock::new(MonarrConfig::default()));
        let engine = HorizonEngine::new(cfg, db.clone()).unwrap();
        let err_kind = engine
            .resolve_conflict_human(
                "conf:merge:test",
                ResolveConflictInput {
                    decision: "merge_entities".into(),
                    chosen_observation_id: None,
                    source_title_id: Some("movie:a".into()),
                    target_title_id: Some("tv:b".into()),
                    reasoning: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err_kind, MonarrError::Policy(_)));

        struct AlwaysMergeBackend;
        #[async_trait]
        impl curator::CuratorBackend for AlwaysMergeBackend {
            fn backend_label(&self) -> String {
                "stub".into()
            }
            async fn adjudicate(&self, _prompt: &str) -> Result<String> {
                Ok(r#"{"decision":"keep_separate","confidence":0.99,"reasoning":"ok"}"#.into())
            }
        }
        let dry_report = run_curator_pass(&db, &AlwaysMergeBackend, 0.5, 10, true)
            .await
            .unwrap();
        assert_eq!(dry_report.applied, 0);
        assert_eq!(dry_report.would_apply, 1);
    }

    #[test]
    fn extract_tmdb_patch_captures_original_language() {
        let primary = json!({
            "original_language": "ja",
            "vote_average": 7.8,
            "first_air_date": "2026-12-04"
        });
        let patch = extract_tmdb_patch("tv:123", 123, &primary, None);
        assert_eq!(patch.language.as_deref(), Some("ja"));

        let fallback = json!({ "original_language": "en" });
        let patch_fb = extract_tmdb_patch("tv:456", 456, &json!({}), Some(&fallback));
        assert_eq!(patch_fb.language.as_deref(), Some("en"));
    }
}
