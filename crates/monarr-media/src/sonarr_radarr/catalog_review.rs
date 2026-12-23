//! Interactive search preview and manual grab review for `CatalogCoverage` media kinds.

use super::{
    catalog_candidate_dedup_key, resolve_catalog_coverage_target_node_ids, InteractiveSearchReport,
    InteractiveSearchRequest, InteractiveSearchResultItem,
};
use crate::MediaManager;
use monarr_core::{
    CatalogItem, CatalogNode, IndexerSearchIntent, MonarrError, ReleaseCandidate, Result,
    SearchQuery,
};

tokio::task_local! {
    pub(crate) static ACTIVE_GRAB_SEARCH_INTENT: IndexerSearchIntent;
}

#[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(dead_code))]
pub(crate) fn is_transient_indexer_deferral_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("yielded for")
        || lower.contains("hourly quota exhausted")
        || lower.contains("rate limited")
        || lower.contains("rate/call limit exceeded (-32002)")
        || lower.contains("http 429")
        || lower.contains("circuit open")
        || lower.contains("circuit breaker open")
        || lower.contains("search cancelled")
}

#[cfg_attr(not(any(feature = "tv", feature = "movies")), allow(dead_code))]
pub(crate) fn search_report_deferred_all(
    queried_indexers: &[String],
    errors: &std::collections::BTreeMap<String, String>,
    results_empty: bool,
) -> bool {
    if !results_empty || errors.is_empty() {
        return false;
    }
    // A skipped, hunt-disabled provider is not an attempted search. Only
    // providers actually queried can turn a deferral into a completed miss.
    if queried_indexers.is_empty() {
        return errors
            .values()
            .all(|msg| is_transient_indexer_deferral_msg(msg));
    }
    queried_indexers.iter().all(|id| {
        errors
            .get(id)
            .is_some_and(|msg| is_transient_indexer_deferral_msg(msg))
    })
}
use monarr_db::CatalogCoverage;
use monarr_scoring::{evaluate_catalog_candidate_with_invocation, DownloadRejectionReason};
use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

fn build_catalog_search_query(
    item: &CatalogItem,
    target_node: Option<&CatalogNode>,
    custom_query: Option<&str>,
) -> SearchQuery {
    let text = if let Some(cq) = custom_query.map(str::trim).filter(|s| !s.is_empty()) {
        cq.to_string()
    } else {
        let base = item.title.trim();
        let node_title = target_node
            .map(|n| n.title.trim())
            .filter(|nt| !nt.is_empty() && !nt.eq_ignore_ascii_case(base));
        match node_title {
            Some(nt) if !base.is_empty() => {
                if nt.to_ascii_lowercase().contains(&base.to_ascii_lowercase()) {
                    nt.to_string()
                } else {
                    format!("{base} {nt}")
                }
            }
            Some(nt) => nt.to_string(),
            None => match target_node.and_then(|n| n.index_number) {
                Some(idx) if !base.is_empty() => format!("{base} {idx}"),
                _ => base.to_string(),
            },
        }
    };

    SearchQuery {
        text: (!text.is_empty()).then_some(text),
        kind: Some(item.kind),
        year: item.year,
        ..Default::default()
    }
}

impl MediaManager {
    #[cfg(test)]
    pub(super) async fn interactive_search_catalog_coverage(
        &self,
        item: CatalogItem,
        nodes: &[CatalogNode],
        req: InteractiveSearchRequest,
        supplied: Option<&ReleaseCandidate>,
        active_indexer_count: usize,
        started: Instant,
    ) -> Result<InteractiveSearchReport> {
        self.interactive_search_catalog_coverage_with_intent(
            item,
            nodes,
            req,
            supplied,
            active_indexer_count,
            started,
            IndexerSearchIntent::Interactive,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn interactive_search_catalog_coverage_with_intent(
        &self,
        item: CatalogItem,
        nodes: &[CatalogNode],
        req: InteractiveSearchRequest,
        supplied: Option<&ReleaseCandidate>,
        active_indexer_count: usize,
        started: Instant,
        intent: IndexerSearchIntent,
    ) -> Result<InteractiveSearchReport> {
        if !item.monitored {
            return Err(MonarrError::Policy(format!(
                "catalog item '{}' is unmonitored",
                item.id
            )));
        }

        let target_node_ids =
            resolve_catalog_coverage_target_node_ids(&item, nodes, req.node_id.as_deref())?;
        let selector_id = CatalogCoverage::acquisition_selector(&item, nodes, &target_node_ids)?;
        let target_node = nodes.iter().find(|n| n.id == selector_id);

        let mut queries = Vec::new();
        let mut all_candidates = Vec::new();
        let mut errors = BTreeMap::new();
        let mut queried_indexers = Vec::new();

        if let Some(candidate) = supplied {
            all_candidates.push(candidate.clone());
        } else {
            let query = build_catalog_search_query(&item, target_node, req.query.as_deref());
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

        let mut eval_item = item.clone();
        if let Some(ref profile_name) = req.profile {
            let trimmed = profile_name.trim();
            if !trimmed.is_empty() {
                eval_item.quality_profile = trimmed.to_string();
            }
        }

        let user_invoked_search = match intent {
            IndexerSearchIntent::BacklogHunt | IndexerSearchIntent::CrossSeed => false,
            _ => req.user_invoked.unwrap_or(true),
        };
        let mut results = Vec::with_capacity(all_candidates.len());
        for candidate in all_candidates {
            let (decision, explanation) = evaluate_catalog_candidate_with_invocation(
                &self.db,
                &eval_item,
                nodes,
                &target_node_ids,
                &candidate,
                user_invoked_search,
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
                target_node_ids: target_node_ids.clone(),
                quality: decision.quality,
                quality_label,
                custom_format_score: decision.custom_format_score,
                matched_custom_formats: decision.matched_custom_formats,
                rejections: decision.rejections,
            });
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
}

#[cfg(test)]
mod tests {
    use super::super::InteractiveSearchRequest;
    use crate::MediaManager;
    use axum::{http::Uri, routing::get, Router};
    use chrono::Utc;
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
    use monarr_core::{
        CatalogItem, CatalogNode, CatalogNodeKind, EventBus, ImportMode, MediaKind, NodeStatus,
        ReleaseCandidate,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    #[test]
    fn search_deferral_distinguishes_throttled_providers_from_clean_misses() {
        let queried = ["btn".to_owned()];
        let mut errors = BTreeMap::from([(
            "other".to_owned(),
            "skipped: backlog_hunt disabled for this indexer".to_owned(),
        )]);
        assert!(!super::search_report_deferred_all(&[], &errors, true));
        for msg in [
            "BTN API rate/call limit exceeded (-32002)",
            "HTTP 429 Too Many Requests",
        ] {
            errors.insert("btn".into(), msg.into());
            assert!(super::search_report_deferred_all(&queried, &errors, true));
            assert!(!super::search_report_deferred_all(&queried, &errors, false));
            assert!(!super::search_report_deferred_all(
                &["btn".into(), "success".into()],
                &errors,
                true
            ));
        }
        errors.insert("btn".into(), "HTTP 403 Forbidden".into());
        assert!(!super::search_report_deferred_all(&queried, &errors, true));
    }

    fn make_item(
        id: &str,
        kind: MediaKind,
        title: &str,
        monitored: bool,
        root_path: PathBuf,
    ) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.to_string(),
            kind,
            title: title.to_string(),
            year: Some(2024),
            external_id: None,
            monitored,
            quality_profile: "default".to_string(),
            root_path,
            status: "wanted".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_node(
        id: &str,
        item_id: &str,
        node_kind: CatalogNodeKind,
        title: &str,
        monitored: bool,
        index_number: i32,
    ) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.to_string(),
            catalog_item_id: item_id.to_string(),
            parent_node_id: None,
            node_kind,
            index_number: Some(index_number),
            secondary_index: None,
            title: title.to_string(),
            monitored,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn make_candidate(title: &str) -> ReleaseCandidate {
        ReleaseCandidate {
            id: "cand-1".to_string(),
            indexer_id: "loopback".to_string(),
            indexer_name: "loopback".to_string(),
            title: title.to_string(),
            download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
                .to_string(),
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
            size_bytes: 10_485_760,
            seeders: Some(10),
            leechers: Some(1),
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

    #[tokio::test]
    async fn catalog_coverage_review_manual_grab_and_unmonitored_precheck_avoid_network() {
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
      <title>Dune.First.Edition.2024.EPUB-GRP</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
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
            music_root: dir.path().join("music"),
            book_root: dir.path().join("books"),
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

        // Unmonitored catalog item must fail before any network call.
        let unmon_item = make_item(
            "book-unmon",
            MediaKind::Book,
            "Unmonitored Book",
            false,
            dir.path().join("books/unmon"),
        );
        db.upsert_catalog_item(&unmon_item).await.unwrap();
        db.upsert_catalog_node(&make_node(
            "ed-unmon",
            &unmon_item.id,
            CatalogNodeKind::Edition,
            "First Edition",
            true,
            1,
        ))
        .await
        .unwrap();
        assert!(mgr
            .interactive_search(&unmon_item.id, InteractiveSearchRequest::default())
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 0);

        // Monitored book with two editions: preview query includes item + selected node title.
        let book_item = make_item(
            "book-1",
            MediaKind::Book,
            "Dune",
            true,
            dir.path().join("books/dune"),
        );
        db.upsert_catalog_item(&book_item).await.unwrap();
        db.upsert_catalog_node(&make_node(
            "ed-1",
            &book_item.id,
            CatalogNodeKind::Edition,
            "First Edition",
            true,
            1,
        ))
        .await
        .unwrap();
        db.upsert_catalog_node(&make_node(
            "ed-2",
            &book_item.id,
            CatalogNodeKind::Edition,
            "Second Edition",
            true,
            2,
        ))
        .await
        .unwrap();

        let report = mgr
            .interactive_search(
                &book_item.id,
                InteractiveSearchRequest {
                    node_id: Some("ed-1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.queries.len(), 1);
        assert_eq!(report.queries[0].kind, Some(MediaKind::Book));
        assert_eq!(
            report.queries[0].text.as_deref(),
            Some("Dune First Edition")
        );
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].target_node_ids, vec!["ed-1".to_string()]);
        assert!(report.results[0].policy_revision.is_some());

        // Supplied review_manual_grab with multiple requested_nodes must fail with zero search.
        let good_cand = make_candidate("Dune.First.Edition.2024.EPUB-GRP");
        assert!(mgr
            .review_manual_grab(
                &book_item.id,
                &good_cand,
                None,
                vec!["ed-1".into(), "ed-2".into()],
                false,
            )
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        // Supplied review_manual_grab with mismatched/unknown candidate must reject even with force=true and zero search.
        let bad_cand = make_candidate("Unrelated.Release.UNKNOWN-GRP");
        assert!(mgr
            .review_manual_grab(&book_item.id, &bad_cand, None, vec!["ed-1".into()], true,)
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        // Supplied review_manual_grab with valid candidate and explicit requested node succeeds with zero search.
        let (target_ids, explanation) = mgr
            .review_manual_grab(&book_item.id, &good_cand, None, vec!["ed-1".into()], false)
            .await
            .unwrap();
        assert_eq!(target_ids, vec!["ed-1".to_string()]);
        assert!(explanation.accepted);
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[tokio::test]
    async fn catalog_coverage_automated_search_obeys_delay_profile_and_manual_bypasses() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap();
        let cfg = MediaConfig {
            tv_root: dir.path().join("tv"),
            movie_root: dir.path().join("movies"),
            music_root: dir.path().join("music"),
            book_root: dir.path().join("books"),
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

        let music_item = make_item(
            "music-1",
            MediaKind::Music,
            "Miles Davis",
            true,
            dir.path().join("music/miles-davis"),
        );
        let track_node = make_node(
            "track-1",
            &music_item.id,
            CatalogNodeKind::Track,
            "So What",
            true,
            1,
        );
        db.upsert_catalog_item(&music_item).await.unwrap();
        db.upsert_catalog_node(&track_node).await.unwrap();

        let mut young_cand = make_candidate("Miles.Davis.So.What.2024.FLAC-GRP");
        young_cand.published_at = Some(Utc::now() - chrono::Duration::minutes(5));

        let nodes = vec![track_node];
        let target_ids = vec!["track-1".to_string()];

        // Without configured delay profile, automated search approves the young track.
        let baseline_report = mgr
            .interactive_search_catalog_coverage(
                music_item.clone(),
                &nodes,
                InteractiveSearchRequest {
                    node_id: Some("track-1".into()),
                    user_invoked: Some(false),
                    ..Default::default()
                },
                Some(&young_cand),
                0,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(baseline_report.results.len(), 1);
        assert!(baseline_report.results[0].approved);
        let baseline_revision = baseline_report.results[0].policy_revision.clone();
        assert!(baseline_revision.is_some());

        // Configure explicit nonzero minimum delay for music torrents.
        let delay_profile = monarr_scoring::DelayProfile {
            id: "music-delay".to_string(),
            name: "Music Delay".to_string(),
            kind: MediaKind::Music,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "torrent".to_string(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 60,
            order: 1,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        };
        db.upsert_delay_profile(&monarr_db::DelayProfileRow {
            id: delay_profile.id.clone(),
            name: delay_profile.name.clone(),
            kind: delay_profile.kind,
            order_index: delay_profile.order,
            profile_json: serde_json::to_value(&delay_profile).unwrap(),
            updated_at: Utc::now(),
        })
        .await
        .unwrap();

        // Automated search (user_invoked = Some(false)) obeys MinimumAgeDelay and updates policy_revision.
        let automated_report = mgr
            .interactive_search_catalog_coverage(
                music_item.clone(),
                &nodes,
                InteractiveSearchRequest {
                    node_id: Some("track-1".into()),
                    user_invoked: Some(false),
                    ..Default::default()
                },
                Some(&young_cand),
                0,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(automated_report.results.len(), 1);
        let automated_res = &automated_report.results[0];
        assert!(!automated_res.approved);
        assert!(automated_res.temporarily_rejected);
        assert!(automated_res
            .rejections
            .iter()
            .any(|r| r.reason == monarr_scoring::DownloadRejectionReason::MinimumAgeDelay));
        assert_ne!(automated_res.policy_revision, baseline_revision);

        // Explicit manual search (user_invoked = Some(true)) bypasses delay and preserves policy_revision.
        let manual_report = mgr
            .interactive_search_catalog_coverage(
                music_item.clone(),
                &nodes,
                InteractiveSearchRequest {
                    node_id: Some("track-1".into()),
                    user_invoked: Some(true),
                    ..Default::default()
                },
                Some(&young_cand),
                0,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(manual_report.results.len(), 1);
        assert!(manual_report.results[0].approved);
        assert!(manual_report.results[0].rejections.is_empty());
        assert_eq!(
            manual_report.results[0].policy_revision,
            automated_res.policy_revision
        );

        // Default user_invoked = None remains manual.
        let default_report = mgr
            .interactive_search_catalog_coverage(
                music_item.clone(),
                &nodes,
                InteractiveSearchRequest {
                    node_id: Some("track-1".into()),
                    ..Default::default()
                },
                Some(&young_cand),
                0,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(default_report.results.len(), 1);
        assert!(default_report.results[0].approved);
        assert_eq!(
            default_report.results[0].policy_revision,
            automated_res.policy_revision
        );

        // Direct evaluator wrapper and helper match expected invocation semantics.
        let (helper_auto, _) = monarr_scoring::evaluate_catalog_candidate_with_invocation(
            &db,
            &music_item,
            &nodes,
            &target_ids,
            &young_cand,
            false,
        )
        .await
        .unwrap();
        assert!(!helper_auto.approved);
        assert!(helper_auto
            .rejections
            .iter()
            .any(|r| r.reason == monarr_scoring::DownloadRejectionReason::MinimumAgeDelay));
        assert_eq!(helper_auto.policy_revision, automated_res.policy_revision);

        let (wrapper_manual, _) = monarr_scoring::evaluate_catalog_candidate(
            &db,
            &music_item,
            &nodes,
            &target_ids,
            &young_cand,
        )
        .await
        .unwrap();
        assert!(wrapper_manual.approved);
        assert_eq!(
            wrapper_manual.policy_revision,
            automated_res.policy_revision
        );

        // Aged candidate past torrent_delay_mins is approved by automated search.
        let mut aged_cand = young_cand.clone();
        aged_cand.published_at = Some(Utc::now() - chrono::Duration::minutes(120));
        let aged_report = mgr
            .interactive_search_catalog_coverage(
                music_item.clone(),
                &nodes,
                InteractiveSearchRequest {
                    node_id: Some("track-1".into()),
                    user_invoked: Some(false),
                    ..Default::default()
                },
                Some(&aged_cand),
                0,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(aged_report.results.len(), 1);
        assert!(aged_report.results[0].approved);
        assert!(aged_report.results[0].rejections.is_empty());
        assert_eq!(
            aged_report.results[0].policy_revision,
            automated_res.policy_revision
        );
    }

    #[tokio::test]
    async fn catalog_review_forwards_backlog_intent_and_keeps_scoring_user_invoked_separate(
    ) -> monarr_core::Result<()> {
        let app = axum::Router::new().route(
            "/api",
            axum::routing::get(|| async { r#"<rss><channel></channel></rss>"# }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        // Cap = 2, reserve = 1: warmup uses 1st slot, then BacklogHunt yields before wire call while Interactive consumes the reserve.
        let indexer_cfg = IndexerConfig {
            id: "idx-intent".into(),
            name: "idx-intent".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            categories: vec![3000],
            max_queries_per_hour: Some(2),
            interactive_reserve: Some(1),
            hunt_enabled: true,
            ..Default::default()
        };
        let indexers = IndexerHub::from_configs(&[indexer_cfg], db.clone(), events.clone())?;
        let router = monarr_clients::TransferRouter::new(
            monarr_core::config::ExternalClientsConfig::default(),
        );
        let mgr = MediaManager::new(
            crate::MediaConfig {
                music_root: music_root.clone(),
                ..Default::default()
            },
            crate::ImportMode::Hardlink,
            db.clone(),
            monarr_storage::StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let music_item = mgr
            .add_item(crate::AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Dummy Music".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root),
            })
            .await?;
        let now = Utc::now();
        let node = CatalogNode {
            id: "trk-1".into(),
            catalog_item_id: music_item.id.clone(),
            parent_node_id: None,
            node_kind: monarr_core::CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: None,
            title: "Track One".into(),
            monitored: true,
            air_or_release_at: None,
            status: monarr_core::NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&node).await?;

        // Warm up the non-reserved slot so only the interactive reserve (1) remains.
        let _warmup = mgr
            .indexers
            .search_with_intent(
                &monarr_core::SearchQuery {
                    text: Some("warmup".into()),
                    kind: Some(MediaKind::Music),
                    ..Default::default()
                },
                monarr_core::IndexerSearchIntent::RssSync,
            )
            .await;
        assert_eq!(
            mgr.indexers.remaining_hourly_quota("idx-intent").await,
            Some(1)
        );

        // 1. backlog_search uses BacklogHunt -> yields cleanly on reserve without touching wire or reserve.
        let backlog_rep = mgr
            .backlog_search(
                &music_item.id,
                InteractiveSearchRequest {
                    node_id: Some("trk-1".into()),
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        assert!(backlog_rep
            .errors
            .get("idx-intent")
            .is_some_and(|e| e.contains("yielded")));
        assert_eq!(
            mgr.indexers.remaining_hourly_quota("idx-intent").await,
            Some(1)
        );

        // Configure explicit nonzero minimum delay so scoring `user_invoked = false` stays distinct from transport intent.
        let delay_profile = monarr_scoring::DelayProfile {
            id: "music-intent-delay".to_string(),
            name: "Music Intent Delay".to_string(),
            kind: MediaKind::Music,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "torrent".to_string(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 60,
            order: 1,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        };
        db.upsert_delay_profile(&monarr_db::DelayProfileRow {
            id: delay_profile.id.clone(),
            name: delay_profile.name.clone(),
            kind: delay_profile.kind,
            order_index: delay_profile.order,
            profile_json: serde_json::to_value(&delay_profile).unwrap(),
            updated_at: now,
        })
        .await?;

        // 2. Interactive intent can run EVEN with scoring `user_invoked = false` (decoupled from transport intent).
        let young_cand = ReleaseCandidate {
            id: "rel-sep".into(),
            indexer_id: "idx-intent".into(),
            indexer_name: "idx-intent".into(),
            title: "Dummy Music Track One FLAC-GOOD".into(),
            download_url: "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            info_hash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
            size_bytes: 30 * 1024 * 1024,
            seeders: Some(10),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(now),
            categories: vec![3000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: std::collections::BTreeMap::new(),
        };
        let sep_rep = mgr
            .interactive_search_catalog_coverage_with_intent(
                music_item.clone(),
                std::slice::from_ref(&node),
                InteractiveSearchRequest {
                    node_id: Some("trk-1".into()),
                    user_invoked: Some(false),
                    ..Default::default()
                },
                Some(&young_cand),
                1,
                std::time::Instant::now(),
                monarr_core::IndexerSearchIntent::Interactive,
            )
            .await?;
        assert_eq!(sep_rep.results.len(), 1);
        assert!(sep_rep.results[0]
            .rejections
            .iter()
            .any(|r| r.reason == monarr_scoring::DownloadRejectionReason::MinimumAgeDelay));

        // 3. Real catalog review wire call with Interactive consumes the interactive reserve slot cleanly.
        let _interactive_wire = mgr
            .interactive_search_catalog_coverage_with_intent(
                music_item,
                &[node],
                InteractiveSearchRequest {
                    node_id: Some("trk-1".into()),
                    user_invoked: Some(false),
                    ..Default::default()
                },
                None,
                1,
                std::time::Instant::now(),
                monarr_core::IndexerSearchIntent::Interactive,
            )
            .await?;
        assert_eq!(
            mgr.indexers.remaining_hourly_quota("idx-intent").await,
            Some(0)
        );

        Ok(())
    }
}
