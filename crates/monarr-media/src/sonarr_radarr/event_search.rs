//! Interactive search preview and manual grab review for explicit TV sports event replays.

use super::{
    catalog_candidate_dedup_key, InteractiveSearchReport, InteractiveSearchRequest,
    InteractiveSearchResultItem,
};
use crate::sports_replay::{evaluate_replay, replay_target, ReplayGate};
use crate::MediaManager;
use monarr_core::{
    CatalogItem, CatalogNode, IndexerSearchIntent, MediaKind, MonarrError, ReleaseCandidate,
    Result, SearchQuery, TransferBindingState,
};
use monarr_scoring::{
    DownloadDecision, DownloadRejection, DownloadRejectionReason, QualityModel, ScoreExplanation,
};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

fn build_event_search_query(
    item: &CatalogItem,
    event_node: &CatalogNode,
    custom_query: Option<&str>,
) -> SearchQuery {
    let text = if let Some(cq) = custom_query.map(str::trim).filter(|s| !s.is_empty()) {
        cq.to_string()
    } else {
        let base = item.title.trim();
        let node_title = event_node.title.trim();
        if !node_title.is_empty() && !node_title.eq_ignore_ascii_case(base) {
            if base.is_empty()
                || node_title
                    .to_ascii_lowercase()
                    .contains(&base.to_ascii_lowercase())
            {
                node_title.to_string()
            } else {
                format!("{base} {node_title}")
            }
        } else {
            base.to_string()
        }
    };

    SearchQuery {
        text: (!text.is_empty()).then_some(text),
        kind: Some(MediaKind::Tv),
        ..Default::default()
    }
}

fn with_profile_override(item: &CatalogItem, profile: Option<&str>) -> CatalogItem {
    let mut eval_item = item.clone();
    if let Some(profile_name) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        eval_item.quality_profile = profile_name.to_string();
    }
    eval_item
}

fn push_rejection_once(
    decision: &mut DownloadDecision,
    explanation: &mut ScoreExplanation,
    rejection: DownloadRejection,
) {
    if !decision
        .rejections
        .iter()
        .any(|r| r.reason == rejection.reason)
    {
        if !explanation.reject_reasons.contains(&rejection.message) {
            explanation.reject_reasons.push(rejection.message.clone());
        }
        decision.rejections.push(rejection);
    }
    decision.approved = false;
    explanation.accepted = false;
}

impl MediaManager {
    async fn apply_tv_queue_and_blocklist(
        &self,
        item_id: &str,
        gate: &ReplayGate,
        candidate: &ReleaseCandidate,
        decision: &mut DownloadDecision,
        explanation: &mut ScoreExplanation,
    ) -> Result<()> {
        let blocklist_rows = self.db.list_blocklist_entries(None).await?;
        let bindings = self.db.list_transfer_bindings_for_item(item_id).await?;

        let mut bl_hashes = HashSet::new();
        let mut bl_titles = HashSet::new();
        for b in &blocklist_rows {
            if let Some(ref ih) = b.info_hash {
                if !ih.is_empty() {
                    bl_hashes.insert(ih.to_ascii_lowercase());
                }
            }
            bl_titles.insert(b.source_title.clone());
        }
        for tb in &bindings {
            if tb.blocklisted {
                if !tb.info_hash.is_empty() {
                    bl_hashes.insert(tb.info_hash.to_ascii_lowercase());
                }
                bl_titles.insert(tb.release_title.clone());
            }
        }

        let candidate_hash = candidate
            .info_hash
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(str::to_ascii_lowercase);
        let is_blocklisted = candidate_hash
            .as_ref()
            .is_some_and(|h| bl_hashes.contains(h))
            || bl_titles.contains(&candidate.title);
        if is_blocklisted {
            push_rejection_once(
                decision,
                explanation,
                DownloadRejection::permanent(
                    DownloadRejectionReason::Blocklisted,
                    "release is blocklisted",
                ),
            );
        }

        let in_queue = bindings.iter().any(|tb| {
            !tb.blocklisted
                && matches!(
                    tb.state,
                    TransferBindingState::Snatched
                        | TransferBindingState::Downloading
                        | TransferBindingState::PendingUnpack
                        | TransferBindingState::ReadyToImport
                )
                && (tb.node_ids.contains(&gate.node_id)
                    || candidate_hash
                        .as_ref()
                        .is_some_and(|h| tb.info_hash.eq_ignore_ascii_case(h)))
        });
        if in_queue {
            if !decision
                .rejections
                .iter()
                .any(|r| r.rejection_type == monarr_scoring::RejectionType::Permanent)
            {
                decision.temporarily_rejected = true;
            }
            push_rejection_once(
                decision,
                explanation,
                DownloadRejection::temporary(
                    DownloadRejectionReason::AlreadyInQueue,
                    "sports event replay is already in transfer queue",
                ),
            );
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn interactive_search_event(
        &self,
        item: CatalogItem,
        nodes: &[CatalogNode],
        event_node: &CatalogNode,
        req: InteractiveSearchRequest,
        supplied: Option<&ReleaseCandidate>,
        active_indexer_count: usize,
        started: Instant,
        intent: IndexerSearchIntent,
    ) -> Result<InteractiveSearchReport> {
        if req.season.is_some() {
            return Err(MonarrError::Policy(
                "cannot specify season when targeting a sports event node".into(),
            ));
        }

        let eval_item = with_profile_override(&item, req.profile.as_deref());
        let gate = replay_target(
            &self.db,
            &eval_item,
            nodes,
            std::slice::from_ref(&event_node.id),
        )
        .await?
        .ok_or_else(|| {
            MonarrError::Policy("selected catalog node is not an eligible sports event".into())
        })?;

        let mut queries = Vec::new();
        let mut all_candidates = Vec::new();
        let mut errors = BTreeMap::new();
        let mut queried_indexers = Vec::new();

        if let Some(candidate) = supplied {
            all_candidates.push(candidate.clone());
        } else {
            let query = build_event_search_query(&item, event_node, req.query.as_deref());
            let report = self.indexers.search_with_intent(&query, intent).await;
            queries.push(query);
            errors.extend(report.errors);
            let mut seen_indexers = HashSet::new();
            for idx_id in report.queried_indexers {
                if seen_indexers.insert(idx_id.clone()) {
                    queried_indexers.push(idx_id);
                }
            }
            let mut seen_keys = HashSet::new();
            for candidate in report.results {
                if seen_keys.insert(catalog_candidate_dedup_key(&candidate)) {
                    all_candidates.push(candidate);
                }
            }
        }

        let mut results = Vec::with_capacity(all_candidates.len());
        for candidate in all_candidates {
            match evaluate_replay(
                &self.db,
                &eval_item,
                nodes,
                std::slice::from_ref(&gate.node_id),
                &candidate,
            )
            .await
            {
                Ok((cand_gate, mut decision, mut explanation)) => {
                    self.apply_tv_queue_and_blocklist(
                        &item.id,
                        &cand_gate,
                        &candidate,
                        &mut decision,
                        &mut explanation,
                    )
                    .await?;

                    let title_matched = !decision
                        .rejections
                        .iter()
                        .any(|r| r.reason == DownloadRejectionReason::TitleMismatch);
                    let quality_label = if !explanation.parsed.quality_label.trim().is_empty() {
                        explanation.parsed.quality_label.clone()
                    } else {
                        decision.quality.quality.title().to_string()
                    };
                    let policy_revision = decision
                        .policy_revision
                        .clone()
                        .or_else(|| explanation.policy_revision.clone());

                    results.push(InteractiveSearchResultItem {
                        policy_revision,
                        explanation: Some(explanation),
                        candidate,
                        approved: decision.approved,
                        temporarily_rejected: decision.temporarily_rejected,
                        title_matched,
                        target_node_ids: vec![cand_gate.node_id],
                        quality: decision.quality,
                        quality_label,
                        custom_format_score: decision.custom_format_score,
                        matched_custom_formats: decision.matched_custom_formats,
                        rejections: decision.rejections,
                    });
                }
                Err(MonarrError::Policy(msg)) if supplied.is_none() => {
                    let quality = QualityModel::default();
                    results.push(InteractiveSearchResultItem {
                        policy_revision: None,
                        explanation: None,
                        candidate,
                        approved: false,
                        temporarily_rejected: false,
                        title_matched: false,
                        target_node_ids: vec![gate.node_id.clone()],
                        quality: quality.clone(),
                        quality_label: quality.quality.title().to_string(),
                        custom_format_score: 0,
                        matched_custom_formats: Vec::new(),
                        rejections: vec![DownloadRejection::permanent(
                            DownloadRejectionReason::TitleMismatch,
                            msg,
                        )],
                    });
                }
                Err(err) => return Err(err),
            }
        }

        results.sort_by(|a, b| {
            let a_total = a
                .explanation
                .as_ref()
                .map_or(a.custom_format_score, |e| e.total_score);
            let b_total = b
                .explanation
                .as_ref()
                .map_or(b.custom_format_score, |e| e.total_score);
            b.approved
                .cmp(&a.approved)
                .then_with(|| b_total.cmp(&a_total))
                .then_with(|| b.custom_format_score.cmp(&a.custom_format_score))
                .then_with(|| b.candidate.seeders.cmp(&a.candidate.seeders))
        });

        let approved_count = results.iter().filter(|r| r.approved).count();
        Ok(InteractiveSearchReport {
            item,
            queries,
            total_results: results.len(),
            approved_count,
            results,
            errors,
            duration_ms: started.elapsed().as_millis() as u64,
            queried_indexers,
            active_indexer_count,
            youtube_candidates: Vec::new(),
        })
    }

    pub(super) async fn review_event_manual_grab(
        &self,
        item: &CatalogItem,
        nodes: &[CatalogNode],
        candidate: &ReleaseCandidate,
        profile: Option<String>,
        requested_nodes: &[String],
    ) -> Result<(Vec<String>, ScoreExplanation)> {
        let eval_item = with_profile_override(item, profile.as_deref());
        let gate = replay_target(&self.db, &eval_item, nodes, requested_nodes)
            .await?
            .ok_or_else(|| {
                MonarrError::Policy(
                    "sports event review requires an explicit CatalogNodeKind::Event target".into(),
                )
            })?;

        let (cand_gate, mut decision, mut explanation) =
            evaluate_replay(&self.db, &eval_item, nodes, requested_nodes, candidate).await?;
        if cand_gate.node_id != gate.node_id {
            return Err(MonarrError::Policy(
                "release does not match the requested sports event node".into(),
            ));
        }

        self.apply_tv_queue_and_blocklist(
            &item.id,
            &cand_gate,
            candidate,
            &mut decision,
            &mut explanation,
        )
        .await?;

        let title_matched = !decision
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::TitleMismatch);
        if !title_matched || !decision.approved {
            let reasons = if decision.rejections.is_empty() {
                "release not approved for sports event replay".to_string()
            } else {
                decision
                    .rejections
                    .iter()
                    .map(|r| r.message.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(MonarrError::Policy(format!("release rejected: {reasons}")));
        }

        if explanation.policy_revision.is_none() {
            explanation.policy_revision = decision.policy_revision;
        }
        Ok((vec![cand_gate.node_id], explanation))
    }
}

#[cfg(test)]
mod tests {
    use super::super::InteractiveSearchRequest;
    use crate::MediaManager;
    use axum::{http::Uri, routing::get, Router};
    use chrono::{TimeZone, Utc};
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
    use monarr_core::sports::{
        EventScheduleWindow, IncomingSportsEvent, ProviderId, SportsCalendar, SportsEventRevision,
        SportsEventStatus,
    };
    use monarr_core::{
        CatalogItem, CatalogNode, CatalogNodeKind, EventBus, ImportMode, MediaKind, MonarrError,
        NodeStatus, ReleaseCandidate,
    };
    use monarr_db::rusqlite::TransactionBehavior;
    use monarr_db::sports::save_calendar_tx;
    use monarr_db::{BlocklistEntryRow, Database};
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    fn make_tv_item(id: &str, title: &str, monitored: bool, root_path: PathBuf) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind: MediaKind::Tv,
            title: title.to_string(),
            year: Some(2026),
            external_id: None,
            monitored,
            quality_profile: "HD-1080p".to_string(),
            root_path,
            status: "continuing".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_event_node(
        id: &str,
        item_id: &str,
        title: &str,
        monitored: bool,
        status: NodeStatus,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Event,
            index_number: None,
            secondary_index: None,
            title: title.to_string(),
            monitored,
            air_or_release_at: Some(now),
            status,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_candidate(title: &str, info_hash: &str) -> ReleaseCandidate {
        ReleaseCandidate {
            id: format!("cand-{info_hash}"),
            indexer_id: "loopback".to_string(),
            indexer_name: "loopback".to_string(),
            title: title.to_string(),
            download_url: format!("magnet:?xt=urn:btih:{info_hash}"),
            info_hash: Some(info_hash.to_string()),
            size_bytes: 2_147_483_648,
            seeders: Some(15),
            leechers: Some(2),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(Utc::now()),
            categories: Vec::new(),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".to_string(),
            extra: BTreeMap::new(),
        }
    }

    async fn persist_event(db: &Database, item_id: &str, node_id: &str, title: &str) {
        let start = Utc.with_ymd_and_hms(2026, 5, 1, 19, 0, 0).unwrap();
        let ev_id = ProviderId::new("sportradar", node_id).unwrap();
        let mut cal = SportsCalendar::new();
        let plan = cal
            .plan_apply(
                &IncomingSportsEvent {
                    canonical_id: ev_id,
                    catalog_item_id: item_id.to_string(),
                    catalog_node_id: node_id.to_string(),
                    revision: SportsEventRevision {
                        revision: 1,
                        title: title.to_string(),
                        competition: "Premier League".to_string(),
                        home_competitor: Some("City".to_string()),
                        away_competitor: Some("United".to_string()),
                        doubleheader_game: None,
                        schedule: EventScheduleWindow::new(
                            start,
                            0,
                            Some("UTC".to_string()),
                            Some(120),
                        )
                        .unwrap(),
                        status: SportsEventStatus::Completed,
                        postponed_to_utc: None,
                        aliases: BTreeSet::new(),
                        source_updated_at: start,
                    },
                    recording_refs: Vec::new(),
                },
                Utc::now(),
            )
            .unwrap();
        cal.apply_planned(plan).unwrap();
        db.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            save_calendar_tx(&tx, &cal)?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn event_interactive_search_and_review_manual_grab_gate_and_preserve_blocklist() {
        let dir = tempdir().unwrap();
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = provider_calls.clone();
        let seen_queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let queries_ref = seen_queries.clone();

        let app = Router::new().route(
            "/api",
            get(move |uri: Uri| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                if let Some(q) = uri.query() {
                    queries_ref.lock().unwrap().push(q.to_string());
                }
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP</title>
      <guid>guid-full</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>2147483648</size>
      <torznab:attr name="seeders" value="15" />
    </item>
    <item>
      <title>Premier.League.2026.05.01.City.vs.United.Highlights.1080p.WEB-DL-GRP</title>
      <guid>guid-hl</guid>
      <link>magnet:?xt=urn:btih:fedcba9876543210fedcba9876543210fedcba98</link>
      <size>536870912</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "loopback".into(),
                name: "loopback".into(),
                url: format!("{base}/api"),
                kind: IndexerKind::Torznab,
                categories: Vec::new(),
                burst: 30,
                requests_per_minute: 120,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )
        .unwrap();

        let cfg = MediaConfig {
            tv_root: dir.path().join("tv"),
            movie_root: dir.path().join("movies"),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let item = make_tv_item(
            "tv-sports-1",
            "Premier League",
            true,
            dir.path().join("tv/Premier League"),
        );
        db.upsert_catalog_item(&item).await.unwrap();

        let unmon_node = make_event_node(
            "ev-unmon",
            &item.id,
            "City vs United",
            false,
            NodeStatus::Unmonitored,
        );
        db.upsert_catalog_node(&unmon_node).await.unwrap();

        // Unmonitored event must fail before network.
        assert!(mgr
            .interactive_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: Some("ev-unmon".into()),
                    ..Default::default()
                },
            )
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

        let ev_node = make_event_node("ev-1", &item.id, "City vs United", true, NodeStatus::Wanted);
        db.upsert_catalog_node(&ev_node).await.unwrap();
        persist_event(&db, &item.id, &ev_node.id, "City vs United").await;

        // Season selector with an event node must fail before network.
        assert!(mgr
            .interactive_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: Some("ev-1".into()),
                    season: Some(1),
                    ..Default::default()
                },
            )
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

        // One scoped TV search for explicit event.
        let report = mgr
            .interactive_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: Some("ev-1".into()),
                    include_youtube: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.queries.len(), 1);
        assert_eq!(report.queries[0].kind, Some(MediaKind::Tv));
        assert!(report.youtube_candidates.is_empty());
        assert_eq!(report.results.len(), 2);
        let full_res = report
            .results
            .iter()
            .find(|r| r.candidate.title.contains("Full.Event"))
            .unwrap();
        assert!(full_res.approved);
        assert_eq!(full_res.target_node_ids, vec!["ev-1".to_string()]);
        assert!(full_res.policy_revision.is_some());
        let hl_res = report
            .results
            .iter()
            .find(|r| r.candidate.title.contains("Highlights"))
            .unwrap();
        assert!(!hl_res.approved);
        assert_eq!(hl_res.target_node_ids, vec!["ev-1".to_string()]);

        // Supplied candidate review must never perform a network search and must forbid force.
        let good = make_candidate(
            "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP",
            "0123456789abcdef0123456789abcdef01234567",
        );
        let hl = make_candidate(
            "Premier.League.2026.05.01.City.vs.United.Highlights.1080p.WEB-DL-GRP",
            "fedcba9876543210fedcba9876543210fedcba98",
        );

        assert!(mgr
            .review_manual_grab(&item.id, &good, None, vec!["ev-1".into()], true)
            .await
            .is_err());
        assert!(mgr
            .review_manual_grab(&item.id, &hl, None, vec!["ev-1".into()], true)
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        let (target_ids, explanation) = mgr
            .review_manual_grab(&item.id, &good, None, vec!["ev-1".into()], false)
            .await
            .unwrap();
        assert_eq!(target_ids, vec!["ev-1".to_string()]);
        assert!(explanation.accepted);
        assert!(explanation.policy_revision.is_some());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        // Blocklist entry rejects previously approved candidate.
        db.insert_blocklist_entries_batch(&[BlocklistEntryRow {
            id: "bl-ev-1".into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec!["ev-1".into()],
            source_title: good.title.clone(),
            info_hash: good.info_hash.clone(),
            protocol: "torrent".into(),
            indexer: Some("loopback".into()),
            quality_json: json!({}),
            languages_json: json!([]),
            message: Some("blocklisted".into()),
            created_at: Utc::now(),
        }])
        .await
        .unwrap();
        assert!(mgr
            .review_manual_grab(&item.id, &good, None, vec!["ev-1".into()], false)
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn event_interactive_search_preserves_distinct_guids_with_same_title_and_collapses_duplicates(
    ) {
        let dir = tempdir().unwrap();
        let app = Router::new().route(
            "/api",
            get(|| async {
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>2147483648</size>
      <torznab:attr name="seeders" value="15" />
    </item>
    <item>
      <title>Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>2147483648</size>
      <torznab:attr name="seeders" value="15" />
    </item>
    <item>
      <title>Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP</title>
      <guid>guid-2</guid>
      <link>magnet:?xt=urn:btih:2222222222222222222222222222222222222222</link>
      <size>2147483648</size>
      <torznab:attr name="seeders" value="15" />
    </item>
    <item>
      <title>Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP</title>
      <guid>guid-hash-1</guid>
      <link>magnet:?xt=urn:btih:33333333333333333333333333333333333333aa</link>
      <size>2147483648</size>
      <torznab:attr name="seeders" value="15" />
      <torznab:attr name="infohash" value="33333333333333333333333333333333333333aa" />
    </item>
    <item>
      <title>Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP</title>
      <guid>guid-hash-2</guid>
      <link>magnet:?xt=urn:btih:4444444444444444444444444444444444444444</link>
      <size>2147483648</size>
      <torznab:attr name="seeders" value="15" />
      <torznab:attr name="infohash" value="33333333333333333333333333333333333333AA" />
    </item>
  </channel>
</rss>"#
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");

        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "loopback".into(),
                name: "loopback".into(),
                url: format!("{base}/api"),
                kind: IndexerKind::Torznab,
                categories: Vec::new(),
                burst: 30,
                requests_per_minute: 120,
                ..Default::default()
            }],
            db.clone(),
            events.clone(),
        )
        .unwrap();

        let cfg = MediaConfig {
            tv_root: dir.path().join("tv"),
            movie_root: dir.path().join("movies"),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );

        let item = make_tv_item(
            "tv-sports-dedup",
            "Premier League",
            true,
            dir.path().join("tv/Premier League"),
        );
        db.upsert_catalog_item(&item).await.unwrap();

        let ev_node = make_event_node(
            "ev-dedup-1",
            &item.id,
            "City vs United",
            true,
            NodeStatus::Wanted,
        );
        db.upsert_catalog_node(&ev_node).await.unwrap();
        persist_event(&db, &item.id, &ev_node.id, "City vs United").await;

        let report = mgr
            .interactive_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: Some(ev_node.id.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let urls: Vec<&str> = report
            .results
            .iter()
            .map(|r| r.candidate.download_url.as_str())
            .collect();
        assert_eq!(report.results.len(), 3);
        assert!(urls.contains(&"magnet:?xt=urn:btih:1111111111111111111111111111111111111111"));
        assert!(urls.contains(&"magnet:?xt=urn:btih:2222222222222222222222222222222222222222"));
        assert!(urls.contains(&"magnet:?xt=urn:btih:33333333333333333333333333333333333333aa"));
        assert!(!urls.contains(&"magnet:?xt=urn:btih:4444444444444444444444444444444444444444"));

        server.abort();
    }
}
