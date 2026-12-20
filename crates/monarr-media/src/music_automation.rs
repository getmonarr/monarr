use crate::sonarr_radarr::{InteractiveSearchReport, InteractiveSearchRequest};
use crate::MediaManager;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{
    CatalogItem, CatalogNode, IndexerSearchIntent, MediaKind, MonarrError, NodeStatus, Result,
};
use monarr_db::CatalogCoverage;
use monarr_scoring::{
    evaluate_catalog_candidate_with_invocation, DelayProfile, DownloadDecision,
    DownloadRejectionReason,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const MAX_CATALOG_ITEMS_PER_CYCLE: usize = 16;
const MAX_OCCURRENCES_PER_CYCLE: usize = 8;
const CATALOG_TARGET_COOLDOWN_SECS: i64 = 24 * 3600;
const MAX_DEFERRED_TARGETS: usize = 64;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedCatalogCursor {
    item_id: Option<String>,
    node_id: Option<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTargetCooldown {
    until_rfc3339: String,
    searched_at_rfc3339: String,
}

type AutomationClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Default)]
pub(crate) struct CatalogAutomationState {
    cycle_lock: tokio::sync::Mutex<()>,
    item_rotation_cursor: Mutex<Option<String>>,
    node_rotation_cursor: Mutex<Option<(String, String)>>,
    clock: Mutex<Option<AutomationClock>>,
}

#[derive(Clone, Default)]
pub(crate) struct ReaderAutomationStates {
    book: Arc<CatalogAutomationState>,
    audiobook: Arc<CatalogAutomationState>,
    comic: Arc<CatalogAutomationState>,
    manga: Arc<CatalogAutomationState>,
}

impl CatalogAutomationState {
    pub(crate) fn now_utc(&self) -> DateTime<Utc> {
        let guard = self.clock.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|c| c()).unwrap_or_else(Utc::now)
    }

    #[cfg(test)]
    pub(crate) fn set_clock(&self, clock: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>) {
        *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = clock;
    }

    fn item_cursor(&self) -> Option<String> {
        self.item_rotation_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_item_cursor(&self, item_id: String) {
        *self
            .item_rotation_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(item_id);
    }

    fn node_cursor(&self) -> Option<(String, String)> {
        self.node_rotation_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_node_cursor(&self, item_id: String, node_id: String) {
        *self
            .node_rotation_cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((item_id, node_id));
    }
}

fn catalog_cursor_kv_key(kind: MediaKind) -> String {
    format!("catalog.hunt.cursor.v1.{}", kind.as_str())
}

fn catalog_deferred_kv_key(kind: MediaKind) -> String {
    format!("catalog.hunt.deferred.v1.{}", kind.as_str())
}

fn catalog_cooldown_kv_key(kind: MediaKind, dry_run: bool, item_id: &str, node_id: &str) -> String {
    format!(
        "catalog.hunt.cooldown.v1.{}.{dry_run}.{item_id}:{node_id}",
        kind.as_str()
    )
}

fn is_deferrable_search_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("yielded")
        || low.contains("hourly quota")
        || low.contains("rate limit")
        || low.contains("circuit open")
        || low.contains("timed out")
        || low.contains("unavailable")
        || low.contains("429")
        || low.contains("503")
        || low.contains("502")
        || low.contains("disabled")
}

fn search_report_was_deferred(report: &InteractiveSearchReport) -> bool {
    report.results.is_empty()
        && !report.errors.is_empty()
        && report
            .errors
            .values()
            .any(|msg| is_deferrable_search_error(msg))
}

fn canary_item_set(canary_item_ids: &[String]) -> HashSet<String> {
    canary_item_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn ancestor_chain_eligible(
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &[CatalogNode],
    now: chrono::DateTime<Utc>,
) -> bool {
    let mut visited = HashSet::new();
    visited.insert(node.id.as_str());
    let mut cursor = node;
    while let Some(parent_id) = cursor.parent_node_id.as_deref() {
        let trimmed = parent_id.trim();
        if trimmed.is_empty() || !visited.insert(trimmed) {
            return false;
        }
        let Some(parent) = nodes.iter().find(|n| n.id == trimmed) else {
            return false;
        };
        if parent.catalog_item_id != item.id
            || !parent.monitored
            || parent.status == NodeStatus::Unmonitored
            || parent.air_or_release_at.is_some_and(|dt| dt > now)
        {
            return false;
        }
        cursor = parent;
    }
    true
}

fn is_eligible_missing_occurrence(
    kind: MediaKind,
    item: &CatalogItem,
    node: &CatalogNode,
    nodes: &[CatalogNode],
    coverage: &CatalogCoverage,
    now: chrono::DateTime<Utc>,
) -> bool {
    if item.kind != kind
        || node.catalog_item_id != item.id
        || !CatalogCoverage::occurrence(kind, node)
    {
        return false;
    }
    if !node.monitored || node.status == NodeStatus::Unmonitored {
        return false;
    }
    if node.status == NodeStatus::Available
        || coverage.covered.contains(&node.id)
        || !coverage.missing.contains(&node.id)
    {
        return false;
    }
    if node.air_or_release_at.is_some_and(|dt| dt > now) {
        return false;
    }
    if node.title.trim().is_empty() {
        return false;
    }
    if !ancestor_chain_eligible(item, node, nodes, now) {
        return false;
    }
    matches!(
        CatalogCoverage::acquisition_targets(item, nodes, &node.id),
        Ok(targets) if targets.len() == 1 && targets[0] == node.id
    )
}

fn blank_category_error(kind: MediaKind) -> MonarrError {
    if kind == MediaKind::Music {
        MonarrError::Policy("music_download_category cannot be blank for live automation".into())
    } else {
        MonarrError::Policy(format!(
            "reader_automation.{}.download_category cannot be blank for live automation",
            kind.as_str()
        ))
    }
}

fn automation_action_name(kind: MediaKind) -> &'static str {
    if kind == MediaKind::Music {
        "run_music_missing_cycle"
    } else {
        "run_catalog_missing_cycle"
    }
}

fn rotate_after_cursor<T>(items: &mut [T], is_after: impl Fn(&T) -> bool) {
    if let Some(pos) = items.iter().position(is_after) {
        if pos > 0 {
            items.rotate_left(pos);
        }
    }
}

impl MediaManager {
    fn automation_state(&self, kind: MediaKind) -> Option<&Arc<CatalogAutomationState>> {
        match kind {
            MediaKind::Music => Some(&self.music_automation),
            MediaKind::Book => Some(&self.reader_automation_states.book),
            MediaKind::Audiobook => Some(&self.reader_automation_states.audiobook),
            MediaKind::Comic => Some(&self.reader_automation_states.comic),
            MediaKind::Manga => Some(&self.reader_automation_states.manga),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_catalog_clock_for_test(
        &self,
        kind: MediaKind,
        clock: Option<Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>>,
    ) {
        if let Some(st) = self.automation_state(kind) {
            st.set_clock(clock);
        }
    }

    /// Run one bounded sequential missing-track automation cycle for `MediaKind::Music`.
    #[cfg(test)]
    pub(crate) async fn run_music_missing_cycle(&self, cancel: &CancellationToken) -> Result<()> {
        self.run_catalog_missing_cycle(MediaKind::Music, cancel)
            .await
    }

    /// Run one bounded sequential missing-occurrence automation cycle for `Music`, `Book`,
    /// `Audiobook`, `Comic`, or `Manga`.
    ///
    /// Strictly opt-in: does not search when disabled or when `canary_item_ids` is empty.
    /// Dry-run simulates evaluation without dispatching transfers; live mode rechecks cancellation,
    /// live config, policy revision, eligibility, and `CatalogCoverage::pending_overlap` right
    /// before `review_manual_grab` + `grab_automated_candidate`.
    pub(crate) async fn run_catalog_missing_cycle(
        &self,
        kind: MediaKind,
        cancel: &CancellationToken,
    ) -> Result<()> {
        kind.ensure_public_catalog()?;
        let Some(state) = self.automation_state(kind) else {
            return Err(MonarrError::Policy(format!(
                "unsupported catalog automation kind '{}'",
                kind.as_str()
            )));
        };

        if cancel.is_cancelled() {
            return Ok(());
        }

        let automation_guard = self.automation_guard(kind);

        let _cycle_guard = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            guard = state.cycle_lock.lock() => guard,
        };

        if cancel.is_cancelled() {
            return Ok(());
        }

        let cfg = self.media_cfg();
        let domain_cfg = cfg.domain_automation(kind);
        if !domain_cfg.enabled {
            return Ok(());
        }

        let canary_ids = canary_item_set(&domain_cfg.canary_item_ids);
        if canary_ids.is_empty() {
            return Ok(());
        }

        let dry_run = domain_cfg.dry_run;
        let category = domain_cfg.download_category.trim().to_string();
        let action = automation_action_name(kind);
        if !dry_run {
            self.ensure_domain_mutation_allowed(kind, action)?;
            if category.is_empty() {
                return Err(blank_category_error(kind));
            }
        }

        let cursor_key = catalog_cursor_kv_key(kind);
        let deferred_key = catalog_deferred_kv_key(kind);
        let mut persisted_cursor: PersistedCatalogCursor = self
            .db
            .get_kv(&cursor_key)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        if state.item_cursor().is_none() {
            if let Some(ref saved_item) = persisted_cursor.item_id {
                state.set_item_cursor(saved_item.clone());
            }
        }
        if state.node_cursor().is_none() {
            if let Some((ref saved_item, ref saved_node)) = persisted_cursor.node_id {
                state.set_node_cursor(saved_item.clone(), saved_node.clone());
            }
        }
        let mut deferred_targets: Vec<(String, String)> = self
            .db
            .get_kv(&deferred_key)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        deferred_targets.retain(|(item_id, _)| canary_ids.contains(item_id));
        let deferred_set: HashSet<(String, String)> = deferred_targets.iter().cloned().collect();

        let mut ordered_canary_ids: Vec<String> = canary_ids.iter().cloned().collect();
        ordered_canary_ids.sort();
        if let Some(last_item) = state.item_cursor() {
            rotate_after_cursor(&mut ordered_canary_ids, |id| {
                id.as_str() > last_item.as_str()
            });
        }
        ordered_canary_ids.truncate(MAX_CATALOG_ITEMS_PER_CYCLE);
        let last_selected_item = ordered_canary_ids.last().cloned();
        let mut fetch_item_ids = ordered_canary_ids;
        for (def_item_id, _) in &deferred_targets {
            if !fetch_item_ids.contains(def_item_id) {
                fetch_item_ids.push(def_item_id.clone());
            }
        }

        let mut items = self.db.get_catalog_items_by_ids(&fetch_item_ids).await?;
        items.retain(|item| item.kind == kind && item.monitored && canary_ids.contains(&item.id));
        items.sort_by(|a, b| a.id.cmp(&b.id));

        let now = state.now_utc();
        let sources = self.rss_sources().await?;
        let queried_ids: Vec<String> = sources.keys().cloned().collect();
        let mut delayed_pending = self
            .pending_releases(kind, sources, &queried_ids, &BTreeMap::new())
            .await?;
        delayed_pending.set_now(now);
        let delay_profiles = self.load_delay_profiles_for(kind).await;
        let mut evaluated_pending_targets: HashSet<(String, Vec<String>)> = HashSet::new();
        let mut candidates_to_search: Vec<(CatalogItem, CatalogNode)> = Vec::new();
        let mut skipped_cooldown_keys: HashSet<(String, String)> = HashSet::new();

        for item in items {
            if cancel.is_cancelled() {
                delayed_pending.retain_unevaluated(&evaluated_pending_targets, now);
                let _ = delayed_pending.save(self, dry_run).await;
                return Ok(());
            }
            if !self.failed_search_root_available(&item).await {
                debug!(kind = %kind.as_str(), item_id = %item.id, "skipping catalog automation for unavailable root");
                continue;
            }
            if self.db.catalog_item_has_identity_hold(&item.id).await? {
                debug!(kind = %kind.as_str(), item_id = %item.id, "skipping catalog automation due to identity hold");
                continue;
            }

            let nodes = self.db.list_catalog_nodes(&item.id).await?;
            let coverage = self.db.catalog_coverage(&item.id).await?;
            let mut occurrences: Vec<CatalogNode> = nodes
                .iter()
                .filter(|node| {
                    is_eligible_missing_occurrence(kind, &item, node, &nodes, &coverage, now)
                })
                .cloned()
                .collect();
            occurrences.sort_by(|a, b| a.id.cmp(&b.id));

            for occurrence in occurrences {
                let item_id = item.id.clone();
                let target_ids = vec![occurrence.id.clone()];
                let target_ids_conn = target_ids.clone();
                let pending = self
                    .db
                    .with_conn(move |conn| {
                        CatalogCoverage::pending_overlap(conn, &item_id, &target_ids_conn)
                    })
                    .await?;
                if pending {
                    continue;
                }
                let cd_key = catalog_cooldown_kv_key(kind, dry_run, &item.id, &occurrence.id);
                let in_cooldown = self
                    .db
                    .get_kv(&cd_key)
                    .await?
                    .and_then(|v| serde_json::from_value::<PersistedTargetCooldown>(v).ok())
                    .and_then(|cd| DateTime::parse_from_rfc3339(&cd.until_rfc3339).ok())
                    .is_some_and(|until| until.with_timezone(&Utc) > now);
                let has_matured =
                    delayed_pending.has_matured_for_target(&item.id, &target_ids, now);
                if in_cooldown && !has_matured {
                    skipped_cooldown_keys.insert((item.id.clone(), occurrence.id.clone()));
                    continue;
                }
                candidates_to_search.push((item.clone(), occurrence));
            }
        }

        // Prune deferred targets that are now resolved/pending/unmonitored so queue cannot grow stale.
        let eligible_pairs: HashSet<(String, String)> = candidates_to_search
            .iter()
            .map(|(it, oc)| (it.id.clone(), oc.id.clone()))
            .collect();
        let before_def_len = deferred_targets.len();
        deferred_targets
            .retain(|pair| eligible_pairs.contains(pair) || skipped_cooldown_keys.contains(pair));
        if deferred_targets.len() != before_def_len {
            let val = serde_json::to_value(&deferred_targets)
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
            self.db.set_kv(&deferred_key, &val).await?;
        }

        if candidates_to_search.is_empty() {
            if let Some(last_selected) = last_selected_item {
                state.set_item_cursor(last_selected.clone());
                persisted_cursor.item_id = Some(last_selected);
                let val = serde_json::to_value(&persisted_cursor)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                self.db.set_kv(&cursor_key, &val).await?;
            }
            delayed_pending.retain_unevaluated(&evaluated_pending_targets, now);
            delayed_pending.save(self, dry_run).await?;
            return Ok(());
        }

        let mut prioritized_deferred = Vec::new();
        let mut normal_candidates = Vec::new();
        for pair in candidates_to_search {
            let key = (pair.0.id.clone(), pair.1.id.clone());
            if deferred_set.contains(&key) {
                prioritized_deferred.push(pair);
            } else {
                normal_candidates.push(pair);
            }
        }
        prioritized_deferred.sort_by_key(|(it, oc)| {
            deferred_targets
                .iter()
                .position(|(di, dn)| di == &it.id && dn == &oc.id)
                .unwrap_or(usize::MAX)
        });
        if let Some((last_item, last_node)) = state.node_cursor() {
            rotate_after_cursor(&mut normal_candidates, |(item, node)| {
                (item.id.as_str(), node.id.as_str()) > (last_item.as_str(), last_node.as_str())
            });
        }
        let mut candidates_to_search = prioritized_deferred;
        candidates_to_search.extend(normal_candidates);
        candidates_to_search.truncate(MAX_OCCURRENCES_PER_CYCLE);

        let save_deferred = |targets: &[(String, String)]| {
            serde_json::to_value(targets).map_err(|e| MonarrError::Internal(e.to_string()))
        };
        let push_deferred = |targets: &mut Vec<(String, String)>, pair: (String, String)| {
            if !targets.contains(&pair) {
                if targets.len() >= MAX_DEFERRED_TARGETS {
                    targets.remove(0);
                }
                targets.push(pair);
            }
        };

        let mut broke_on_defer = false;
        for (item, occurrence) in candidates_to_search {
            if cancel.is_cancelled() {
                delayed_pending.retain_unevaluated(&evaluated_pending_targets, now);
                let _ = delayed_pending.save(self, dry_run).await;
                return Ok(());
            }

            let target_pair = (item.id.clone(), occurrence.id.clone());
            let target_nodes = vec![occurrence.id.clone()];
            let item_tags = self.db.list_item_tags(&item.id).await?;
            let delay_profile = DelayProfile::best_for_tags(&delay_profiles, &item_tags).clone();
            let matured_held = delayed_pending.matured_for_target(&item.id, &target_nodes, now);
            let active_held = delayed_pending.all_active_for_target(&item.id, &target_nodes, now);
            evaluated_pending_targets.insert((item.id.clone(), target_nodes.clone()));
            let report = self
                .backlog_search(
                    &item.id,
                    InteractiveSearchRequest {
                        node_id: Some(occurrence.id.clone()),
                        profile: None,
                        user_invoked: Some(false),
                        ..Default::default()
                    },
                )
                .await?;

            if search_report_was_deferred(&report) && matured_held.is_empty() {
                push_deferred(&mut deferred_targets, target_pair);
                self.db
                    .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                    .await?;
                debug!(
                    kind = %kind.as_str(),
                    catalog_item_id = %item.id,
                    node_id = %occurrence.id,
                    "catalog missing-occurrence search deferred without cooldown"
                );
                broke_on_defer = true;
                break;
            }

            let mut selected = None;
            let mut held_by_delay = false;
            for row in report.results {
                if !row.title_matched
                    || row.target_node_ids.is_empty()
                    || row.target_node_ids != target_nodes
                {
                    continue;
                }
                if self
                    .db
                    .is_release_blocklisted(
                        row.candidate.info_hash.as_deref(),
                        &row.candidate.title,
                    )
                    .await?
                {
                    continue;
                }
                if row.temporarily_rejected
                    && row
                        .rejections
                        .iter()
                        .any(|r| r.reason == DownloadRejectionReason::MinimumAgeDelay)
                {
                    let delay_decision = DownloadDecision {
                        release_title: row.candidate.title.clone(),
                        approved: false,
                        temporarily_rejected: true,
                        quality: row.quality,
                        custom_format_score: row.custom_format_score,
                        matched_custom_formats: Vec::new(),
                        indexer_flags: 0,
                        rejections: row.rejections.clone(),
                        policy_revision: row.policy_revision.clone(),
                    };
                    if delayed_pending.consider(
                        &item.id,
                        &row.target_node_ids,
                        &row.candidate,
                        &delay_decision,
                        &delay_profile,
                    ) {
                        held_by_delay = true;
                    }
                    continue;
                }
                if !row.approved || row.temporarily_rejected || row.explanation().is_none() {
                    continue;
                }
                let Some(policy_revision) =
                    row.policy_revision.filter(|rev| !rev.trim().is_empty())
                else {
                    continue;
                };
                selected = Some((row.candidate, policy_revision));
                break;
            }

            // On delayed release maturation or re-check when RSS omits the row, re-evaluate
            // policy revision, identity, availability, min requirements, blocklist, and coverage.
            if selected.is_none() && !active_held.is_empty() {
                let fresh_nodes = self.db.list_catalog_nodes(&item.id).await?;
                for held_cand in active_held {
                    if self
                        .db
                        .is_release_blocklisted(held_cand.info_hash.as_deref(), &held_cand.title)
                        .await?
                    {
                        continue;
                    }
                    let (dec, exp) = evaluate_catalog_candidate_with_invocation(
                        &self.db,
                        &item,
                        &fresh_nodes,
                        &target_nodes,
                        &held_cand,
                        false,
                    )
                    .await?;
                    if dec.temporarily_rejected
                        && dec
                            .rejections
                            .iter()
                            .any(|r| r.reason == DownloadRejectionReason::MinimumAgeDelay)
                    {
                        if delayed_pending.consider(
                            &item.id,
                            &target_nodes,
                            &held_cand,
                            &dec,
                            &delay_profile,
                        ) {
                            held_by_delay = true;
                        }
                        continue;
                    }
                    if dec.approved && !dec.temporarily_rejected && exp.accepted {
                        if let Some(policy_revision) = dec
                            .policy_revision
                            .clone()
                            .filter(|rev| !rev.trim().is_empty())
                        {
                            delayed_pending.consider(
                                &item.id,
                                &target_nodes,
                                &held_cand,
                                &dec,
                                &delay_profile,
                            );
                            selected = Some((held_cand, policy_revision));
                            break;
                        }
                    }
                }
            }

            let record_completed_and_cooldown =
                |deferred: &mut Vec<(String, String)>, enter_cooldown: bool| {
                    deferred.retain(|pair| pair != &target_pair);
                    enter_cooldown
                };

            let Some((candidate, expected_policy_revision)) = selected else {
                let _ = record_completed_and_cooldown(&mut deferred_targets, !held_by_delay);
                self.db
                    .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                    .await?;
                state.set_node_cursor(item.id.clone(), occurrence.id.clone());
                persisted_cursor.node_id = Some(target_pair.clone());
                self.db
                    .set_kv(
                        &cursor_key,
                        &serde_json::to_value(&persisted_cursor)
                            .map_err(|e| MonarrError::Internal(e.to_string()))?,
                    )
                    .await?;
                if !held_by_delay {
                    let cd_now = state.now_utc();
                    let cd = PersistedTargetCooldown {
                        until_rfc3339: (cd_now
                            + ChronoDuration::seconds(CATALOG_TARGET_COOLDOWN_SECS))
                        .to_rfc3339(),
                        searched_at_rfc3339: cd_now.to_rfc3339(),
                    };
                    self.db
                        .set_kv(
                            &catalog_cooldown_kv_key(kind, dry_run, &item.id, &occurrence.id),
                            &serde_json::to_value(&cd)
                                .map_err(|e| MonarrError::Internal(e.to_string()))?,
                        )
                        .await?;
                }
                continue;
            };

            if cancel.is_cancelled() {
                push_deferred(&mut deferred_targets, target_pair);
                self.db
                    .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                    .await?;
                return Ok(());
            }

            let live_domain = self.media_cfg().domain_automation(kind);
            if !live_domain.enabled {
                push_deferred(&mut deferred_targets, target_pair);
                self.db
                    .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                    .await?;
                return Ok(());
            }
            let live_canary = canary_item_set(&live_domain.canary_item_ids);
            if !live_canary.contains(&item.id) {
                deferred_targets.retain(|pair| pair != &target_pair);
                self.db
                    .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                    .await?;
                continue;
            }
            if dry_run || live_domain.dry_run {
                info!(
                    kind = %kind.as_str(),
                    catalog_item_id = %item.id,
                    node_id = %occurrence.id,
                    node_title = %occurrence.title,
                    release_title = %candidate.title,
                    "dry-run catalog missing-occurrence match"
                );
                deferred_targets.retain(|pair| pair != &target_pair);
                self.db
                    .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                    .await?;
                state.set_node_cursor(item.id.clone(), occurrence.id.clone());
                persisted_cursor.node_id = Some(target_pair.clone());
                self.db
                    .set_kv(
                        &cursor_key,
                        &serde_json::to_value(&persisted_cursor)
                            .map_err(|e| MonarrError::Internal(e.to_string()))?,
                    )
                    .await?;
                let cd_now = state.now_utc();
                let cd = PersistedTargetCooldown {
                    until_rfc3339: (cd_now + ChronoDuration::seconds(CATALOG_TARGET_COOLDOWN_SECS))
                        .to_rfc3339(),
                    searched_at_rfc3339: cd_now.to_rfc3339(),
                };
                self.db
                    .set_kv(
                        &catalog_cooldown_kv_key(kind, dry_run, &item.id, &occurrence.id),
                        &serde_json::to_value(&cd)
                            .map_err(|e| MonarrError::Internal(e.to_string()))?,
                    )
                    .await?;
                continue;
            }

            let live_category = live_domain.download_category.trim().to_string();
            if live_category.is_empty() {
                return Err(blank_category_error(kind));
            }
            self.ensure_domain_mutation_allowed(kind, action)?;

            let Some(fresh_item) = self.db.get_catalog_item(&item.id).await? else {
                continue;
            };
            if fresh_item.kind != kind || !fresh_item.monitored {
                continue;
            }
            if !self.failed_search_root_available(&fresh_item).await {
                continue;
            }
            if self
                .db
                .catalog_item_has_identity_hold(&fresh_item.id)
                .await?
            {
                continue;
            }

            let fresh_nodes = self.db.list_catalog_nodes(&fresh_item.id).await?;
            let fresh_coverage = self.db.catalog_coverage(&fresh_item.id).await?;
            let fresh_now = state.now_utc();
            let Some(fresh_occurrence) = fresh_nodes.iter().find(|n| n.id == occurrence.id) else {
                continue;
            };
            if !is_eligible_missing_occurrence(
                kind,
                &fresh_item,
                fresh_occurrence,
                &fresh_nodes,
                &fresh_coverage,
                fresh_now,
            ) {
                continue;
            }

            let item_id_owned = fresh_item.id.clone();
            let target_owned = target_nodes.clone();
            let pending = self
                .db
                .with_conn(move |conn| {
                    CatalogCoverage::pending_overlap(conn, &item_id_owned, &target_owned)
                })
                .await?;
            if pending {
                continue;
            }

            let (reviewed_nodes, explanation) = match self
                .review_manual_grab(
                    &fresh_item.id,
                    &candidate,
                    None,
                    target_nodes.clone(),
                    false,
                )
                .await
            {
                Ok(res) => res,
                Err(err) => {
                    warn!(
                        kind = %kind.as_str(),
                        catalog_item_id = %fresh_item.id,
                        node_id = %occurrence.id,
                        release_title = %candidate.title,
                        error = %err,
                        "catalog missing-occurrence candidate failed strict review"
                    );
                    continue;
                }
            };
            if reviewed_nodes.is_empty() || reviewed_nodes != target_nodes || !explanation.accepted
            {
                continue;
            }
            if explanation
                .policy_revision
                .as_deref()
                .filter(|rev| !rev.trim().is_empty())
                != Some(expected_policy_revision.as_str())
            {
                continue;
            }

            if cancel.is_cancelled() {
                push_deferred(&mut deferred_targets, target_pair);
                self.db
                    .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                    .await?;
                return Ok(());
            }

            if let Err(err) = delayed_pending
                .ensure_source(self, &candidate.indexer_id)
                .await
            {
                warn!(
                    kind = %kind.as_str(),
                    catalog_item_id = %fresh_item.id,
                    node_id = %occurrence.id,
                    error = %err,
                    "catalog indexer scope changed before dispatch"
                );
                continue;
            }
            match crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
                .scope(IndexerSearchIntent::BacklogHunt, async {
                    self.grab_automated_candidate(
                        automation_guard,
                        &fresh_item.id,
                        reviewed_nodes.clone(),
                        &candidate,
                        &explanation,
                        Some(live_category),
                    )
                    .await
                })
                .await
            {
                Ok(binding) => {
                    delayed_pending.fulfilled(&fresh_item.id, &reviewed_nodes);
                    deferred_targets.retain(|pair| pair != &target_pair);
                    self.db
                        .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                        .await?;
                    state.set_node_cursor(item.id.clone(), occurrence.id.clone());
                    persisted_cursor.node_id = Some(target_pair);
                    self.db
                        .set_kv(
                            &cursor_key,
                            &serde_json::to_value(&persisted_cursor)
                                .map_err(|e| MonarrError::Internal(e.to_string()))?,
                        )
                        .await?;
                    info!(
                        kind = %kind.as_str(),
                        catalog_item_id = %fresh_item.id,
                        node_id = %occurrence.id,
                        info_hash = %binding.info_hash,
                        release_title = %binding.release_title,
                        "catalog missing-occurrence grab submitted"
                    );
                }
                Err(err) => {
                    push_deferred(&mut deferred_targets, target_pair);
                    self.db
                        .set_kv(&deferred_key, &save_deferred(&deferred_targets)?)
                        .await?;
                    warn!(
                        kind = %kind.as_str(),
                        catalog_item_id = %fresh_item.id,
                        node_id = %occurrence.id,
                        release_title = %candidate.title,
                        error = %err,
                        "catalog missing-occurrence grab skipped"
                    );
                }
            }
        }

        // Advance the persisted item rotation cursor ONLY after the cycle finishes without
        // cancellation or early quota deferral so interrupted windows are never skipped.
        if !broke_on_defer {
            if let Some(last_selected) = last_selected_item {
                state.set_item_cursor(last_selected.clone());
                persisted_cursor.item_id = Some(last_selected);
                let val = serde_json::to_value(&persisted_cursor)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                self.db.set_kv(&cursor_key, &val).await?;
            }
        }

        delayed_pending.retain_unevaluated(&evaluated_pending_targets, now);
        delayed_pending.save(self, dry_run).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AddCatalogRequest;
    use async_trait::async_trait;
    use axum::{routing::get, Router};
    use monarr_clients::TransferRouter;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
    use monarr_core::{
        AddTransferRequest, CatalogNodeKind, DeletePolicy, EventBus, ImportMode, TransferAction,
        TransferBackend, TransferBackendKind, TransferBindingState, TransferInfo, TransferSource,
        TransferState,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::net::TcpListener;

    struct MockMusicQbit {
        instance: &'static str,
        submissions: StdMutex<Vec<AddTransferRequest>>,
    }

    impl MockMusicQbit {
        fn new(instance: &'static str) -> Arc<Self> {
            Arc::new(Self {
                instance,
                submissions: StdMutex::new(Vec::new()),
            })
        }

        fn submission_count(&self) -> usize {
            self.submissions.lock().unwrap().len()
        }

        fn last_category(&self) -> Option<String> {
            self.submissions
                .lock()
                .unwrap()
                .last()
                .and_then(|r| r.category.clone())
        }
    }

    #[async_trait]
    impl TransferBackend for MockMusicQbit {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }

        fn name(&self) -> &str {
            self.instance
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(Vec::new())
        }

        async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(None)
        }

        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let info_hash = match &req.source {
                TransferSource::Magnet(uri) => uri
                    .split("btih:")
                    .nth(1)
                    .and_then(|rest| rest.split('&').next())
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase(),
                _ => String::new(),
            };
            let mut subs = self.submissions.lock().unwrap();
            subs.push(req.clone());
            Ok(TransferInfo {
                id: format!("qbit-music-{}", subs.len()),
                info_hash,
                name: "Golden Hour Starlight FLAC-GOOD".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: self.instance.to_string(),
                state: TransferState::Downloading,
                tags: req.tags,
                ..Default::default()
            })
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
    async fn music_missing_cycle_respects_opt_in_canary_and_dry_run_without_dispatch() -> Result<()>
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let h_match = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Golden Hour Daybreak FLAC-GOOD</title>
      <guid>guid-daybreak</guid>
      <link>magnet:?xt=urn:btih:{h_match}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="15" />
    </item>
  </channel>
</rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: false,
                music_automation_dry_run: true,
                music_canary_item_ids: Vec::new(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let artist = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Golden Hour".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;

        let now = Utc::now();
        db.upsert_catalog_node(&CatalogNode {
            id: "track-daybreak".into(),
            catalog_item_id: artist.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: None,
            title: "Daybreak".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let cancel = CancellationToken::new();

        // 1. Disabled: no search.
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.submission_count(), 0);

        // 2. Enabled without canary: no search.
        mgr.update_media_config(MediaConfig {
            music_root: music_root.clone(),
            music_automation_enabled: true,
            music_automation_dry_run: true,
            music_canary_item_ids: Vec::new(),
            ..Default::default()
        });
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.submission_count(), 0);

        // 3. Enabled + canary + dry_run: searches without dispatching.
        mgr.update_media_config(MediaConfig {
            music_root: music_root.clone(),
            music_automation_enabled: true,
            music_automation_dry_run: true,
            music_canary_item_ids: vec![artist.id.clone()],
            ..Default::default()
        });
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.submission_count(), 0);
        assert!(db
            .list_transfer_bindings_for_item(&artist.id)
            .await?
            .is_empty());

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn music_missing_cycle_live_grabs_exact_missing_track_and_avoids_starvation_and_duplicates(
    ) -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let h_starlight = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Golden Hour Starlight FLAC-GOOD</title>
      <guid>guid-starlight</guid>
      <link>magnet:?xt=urn:btih:{h_starlight}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="12" />
    </item>
  </channel>
</rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: Vec::new(),
                music_download_category: "music".to_string(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let artist = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Golden Hour".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;
        let non_canary = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Other Artist".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;

        mgr.update_media_config(MediaConfig {
            music_root: music_root.clone(),
            music_automation_enabled: true,
            music_automation_dry_run: false,
            music_canary_item_ids: vec![artist.id.clone()],
            music_download_category: "music".to_string(),
            ..Default::default()
        });

        let clock_now = Arc::new(StdMutex::new(Utc::now()));
        let clock_ref = clock_now.clone();
        mgr.set_catalog_clock_for_test(
            MediaKind::Music,
            Some(Arc::new(move || *clock_ref.lock().unwrap())),
        );

        let now = Utc::now();
        let album = CatalogNode {
            id: "album-1".into(),
            catalog_item_id: artist.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Album,
            index_number: Some(1),
            secondary_index: None,
            title: "Golden Hour".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&album).await?;

        // Track 1 (unavailable on indexer), Track 2 (eligible & matched), Track 3 (disabled),
        // Track 4 (future), and Non-canary track (not allowlisted).
        for (id, idx, title, monitored, air_at) in [
            ("track-1", 1, "Daybreak", true, None),
            ("track-2", 2, "Starlight", true, None),
            ("track-3", 3, "DisabledTrack", false, None),
            (
                "track-4",
                4,
                "FutureTrack",
                true,
                Some(now + ChronoDuration::days(7)),
            ),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: artist.id.clone(),
                parent_node_id: Some(album.id.clone()),
                node_kind: CatalogNodeKind::Track,
                index_number: Some(idx),
                secondary_index: None,
                title: title.into(),
                monitored,
                air_or_release_at: air_at,
                status: if monitored {
                    NodeStatus::Wanted
                } else {
                    NodeStatus::Unmonitored
                },
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        db.upsert_catalog_node(&CatalogNode {
            id: "other-track".into(),
            catalog_item_id: non_canary.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: None,
            title: "Starlight".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let cancel = CancellationToken::new();
        mgr.run_music_missing_cycle(&cancel).await?;

        // Track 1 unavailable did not starve Track 2; non-canary, disabled, and future were skipped.
        assert_eq!(backend.submission_count(), 1);
        assert_eq!(backend.last_category().as_deref(), Some("music"));
        let bindings = db.list_transfer_bindings_for_item(&artist.id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].info_hash, h_starlight);
        assert_eq!(bindings[0].node_ids, vec!["track-2".to_string()]);
        assert_eq!(bindings[0].state, TransferBindingState::Snatched);
        assert!(db
            .list_transfer_bindings_for_item(&non_canary.id)
            .await?
            .is_empty());

        // Second cycle after cooldown expiry must not duplicate Track 2 while pending_overlap is active.
        *clock_now.lock().unwrap() += ChronoDuration::hours(25);
        let calls_after_first = calls.load(Ordering::SeqCst);
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), calls_after_first + 1);
        assert_eq!(backend.submission_count(), 1);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn music_missing_cycle_rotates_past_16_canary_items_to_select_17th() -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let h_match = "cccccccccccccccccccccccccccccccccccccccc";
        let target_title = Arc::new(StdMutex::new(String::new()));
        let target_title_ref = target_title.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let artist_name = target_title_ref.lock().unwrap().clone();
                async move {
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{artist_name} Starlight FLAC-GOOD</title>
      <guid>guid-17th-starlight</guid>
      <link>magnet:?xt=urn:btih:{h_match}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="14" />
    </item>
  </channel>
</rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: Vec::new(),
                music_download_category: "music".to_string(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let mut items = Vec::with_capacity(17);
        for idx in 0..17 {
            let item = mgr
                .add_item(AddCatalogRequest {
                    kind: MediaKind::Music,
                    title: format!("Artist {idx:02}"),
                    year: Some(2024),
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: Some(music_root.clone()),
                })
                .await?;
            items.push(item);
        }
        items.sort_by(|a, b| a.id.cmp(&b.id));
        let seventeenth = items[16].clone();
        *target_title.lock().unwrap() = seventeenth.title.clone();

        let now = Utc::now();
        for (idx, item) in items.iter().enumerate() {
            let track_title = if idx == 16 { "Starlight" } else { "Daybreak" };
            db.upsert_catalog_node(&CatalogNode {
                id: format!("track-{idx:02}"),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Track,
                index_number: Some(1),
                secondary_index: None,
                title: track_title.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let all_ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
        mgr.update_media_config(MediaConfig {
            music_root: music_root.clone(),
            music_automation_enabled: true,
            music_automation_dry_run: false,
            music_canary_item_ids: all_ids,
            music_download_category: "music".to_string(),
            ..Default::default()
        });

        let cancel = CancellationToken::new();

        // Cycle 1: bounded to MAX_CATALOG_ITEMS_PER_CYCLE (16) and MAX_OCCURRENCES_PER_CYCLE (8);
        // 17th item is outside the first 16-item window.
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), MAX_OCCURRENCES_PER_CYCLE);
        assert_eq!(backend.submission_count(), 0);

        // Cycle 2: item cursor rotates past the 16th ID so the 17th item enters the cycle and is grabbed.
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), MAX_OCCURRENCES_PER_CYCLE * 2);
        assert_eq!(backend.submission_count(), 1);
        let bindings = db.list_transfer_bindings_for_item(&seventeenth.id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].info_hash, h_match);
        assert_eq!(bindings[0].node_ids, vec!["track-16".to_string()]);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn music_missing_cycle_isolates_state_across_manager_instances() -> Result<()> {
        let h_match = "dddddddddddddddddddddddddddddddddddddddd";
        let target_title = Arc::new(StdMutex::new(String::new()));
        let target_title_ref = target_title.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                let artist_name = target_title_ref.lock().unwrap().clone();
                async move {
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{artist_name} Starlight FLAC-GOOD</title>
      <guid>guid-isolated-starlight</guid>
      <link>magnet:?xt=urn:btih:{h_match}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        async fn setup_manager_with_17(
            addr: std::net::SocketAddr,
            prefix: &str,
        ) -> Result<(
            tempfile::TempDir,
            Database,
            Arc<MockMusicQbit>,
            MediaManager,
            CatalogItem,
        )> {
            let dir = tempfile::tempdir()?;
            let music_root = dir.path().join("music");
            std::fs::create_dir_all(&music_root)?;
            let db = Database::open_in_memory()?;
            let events = EventBus::default();
            let indexer_cfgs = vec![IndexerConfig {
                id: "loopback".into(),
                name: "loopback".into(),
                url: format!("http://{addr}/api"),
                kind: IndexerKind::Torznab,
                burst: 60,
                requests_per_minute: 240,
                ..Default::default()
            }];
            let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
            let backend = MockMusicQbit::new("qbit-mock");
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let mgr = MediaManager::new(
                MediaConfig {
                    music_root: music_root.clone(),
                    music_automation_enabled: true,
                    music_automation_dry_run: false,
                    music_canary_item_ids: Vec::new(),
                    music_download_category: "music".to_string(),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                indexers,
                router,
                events,
            );

            let mut items = Vec::with_capacity(17);
            for idx in 0..17 {
                let item = mgr
                    .add_item(AddCatalogRequest {
                        kind: MediaKind::Music,
                        title: format!("{prefix} {idx:02}"),
                        year: Some(2024),
                        external_id: None,
                        quality_profile: None,
                        monitored: true,
                        root_path: Some(music_root.clone()),
                    })
                    .await?;
                items.push(item);
            }
            items.sort_by(|a, b| a.id.cmp(&b.id));
            let seventeenth = items[16].clone();

            let now = Utc::now();
            for (idx, item) in items.iter().enumerate() {
                let track_title = if idx == 16 { "Starlight" } else { "Daybreak" };
                db.upsert_catalog_node(&CatalogNode {
                    id: format!("{prefix}-track-{idx:02}"),
                    catalog_item_id: item.id.clone(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Track,
                    index_number: Some(1),
                    secondary_index: None,
                    title: track_title.into(),
                    monitored: true,
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: serde_json::json!({"language": "en"}),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
            }

            let all_ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
            mgr.update_media_config(MediaConfig {
                music_root,
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: all_ids,
                music_download_category: "music".to_string(),
                ..Default::default()
            });

            Ok((dir, db, backend, mgr, seventeenth))
        }

        let (_dir_a, _db_a, backend_a, mgr_a, seventeenth_a) =
            setup_manager_with_17(addr, "Alpha").await?;
        let (_dir_b, _db_b, backend_b, mgr_b, seventeenth_b) =
            setup_manager_with_17(addr, "Beta").await?;

        assert!(!Arc::ptr_eq(
            &mgr_a.music_automation,
            &mgr_b.music_automation
        ));
        assert!(Arc::ptr_eq(
            &mgr_a.music_automation,
            &mgr_a.clone().music_automation
        ));

        let cancel = CancellationToken::new();

        // Advance mgr_a through Cycle 1 & Cycle 2 for Alpha 17th; mgr_b's cursors remain untouched.
        *target_title.lock().unwrap() = seventeenth_a.title.clone();
        mgr_a.run_music_missing_cycle(&cancel).await?;
        assert_eq!(backend_a.submission_count(), 0);
        mgr_a.run_music_missing_cycle(&cancel).await?;
        assert_eq!(backend_a.submission_count(), 1);

        // mgr_b must still start from its own fresh cursor (Cycle 1 skips 17th, Cycle 2 selects 17th).
        *target_title.lock().unwrap() = seventeenth_b.title.clone();
        mgr_b.run_music_missing_cycle(&cancel).await?;
        assert_eq!(backend_b.submission_count(), 0);
        mgr_b.run_music_missing_cycle(&cancel).await?;
        assert_eq!(backend_b.submission_count(), 1);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn music_missing_cycle_rejects_ambiguous_edition_namesake_and_self_titled_track_without_evidence(
    ) -> Result<()> {
        let h_starlight = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let app = Router::new().route(
            "/api",
            get(move || async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Golden Hour Starlight FLAC-GOOD</title>
      <guid>guid-ambig-starlight</guid>
      <link>magnet:?xt=urn:btih:{h_starlight}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="12" />
    </item>
  </channel>
</rss>"#
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: Vec::new(),
                music_download_category: "music".to_string(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let ambig_root = music_root.join("ambig");
        let self_root = music_root.join("self");
        std::fs::create_dir_all(&ambig_root)?;
        std::fs::create_dir_all(&self_root)?;
        let artist_ambig = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Golden Hour".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(ambig_root),
            })
            .await?;
        let artist_self = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Golden Hour".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(self_root),
            })
            .await?;

        let now = Utc::now();
        // Ambiguous namesake tracks across Standard vs Deluxe Edition under artist_ambig.
        for (id, kind, parent, title) in [
            ("ambig-alb", CatalogNodeKind::Album, None, "Golden Hour"),
            (
                "ambig-ed-std",
                CatalogNodeKind::Edition,
                Some("ambig-alb"),
                "Standard",
            ),
            (
                "ambig-ed-dlx",
                CatalogNodeKind::Edition,
                Some("ambig-alb"),
                "Deluxe Edition",
            ),
            (
                "ambig-trk-std",
                CatalogNodeKind::Track,
                Some("ambig-ed-std"),
                "Starlight",
            ),
            (
                "ambig-trk-dlx",
                CatalogNodeKind::Track,
                Some("ambig-ed-dlx"),
                "Starlight",
            ),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: artist_ambig.id.clone(),
                parent_node_id: parent.map(ToOwned::to_owned),
                node_kind: kind,
                index_number: if kind == CatalogNodeKind::Track {
                    Some(1)
                } else {
                    None
                },
                secondary_index: None,
                title: title.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        // Self-titled track ("Golden Hour") + distinct track ("Starlight") under artist_self.
        db.upsert_catalog_node(&CatalogNode {
            id: "self-alb".into(),
            catalog_item_id: artist_self.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Album,
            index_number: Some(1),
            secondary_index: None,
            title: "Golden Hour".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        for (id, idx, title) in [
            ("self-trk-1", 1, "Golden Hour"),
            ("self-trk-2", 2, "Starlight"),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: artist_self.id.clone(),
                parent_node_id: Some("self-alb".into()),
                node_kind: CatalogNodeKind::Track,
                index_number: Some(idx),
                secondary_index: None,
                title: title.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        mgr.update_media_config(MediaConfig {
            music_root,
            music_automation_enabled: true,
            music_automation_dry_run: false,
            music_canary_item_ids: vec![artist_ambig.id.clone(), artist_self.id.clone()],
            music_download_category: "music".to_string(),
            ..Default::default()
        });

        let cancel = CancellationToken::new();
        mgr.run_music_missing_cycle(&cancel).await?;

        // Neither ambiguous namesake track is grabbed; only self-trk-2 ("Starlight") is grabbed.
        assert!(db
            .list_transfer_bindings_for_item(&artist_ambig.id)
            .await?
            .is_empty());
        let self_bindings = db.list_transfer_bindings_for_item(&artist_self.id).await?;
        assert_eq!(self_bindings.len(), 1);
        assert_eq!(self_bindings[0].node_ids, vec!["self-trk-2".to_string()]);
        assert_eq!(backend.submission_count(), 1);

        server.abort();
        Ok(())
    }

    fn format_interactive_search_diagnostics(
        report: &crate::sonarr_radarr::InteractiveSearchReport,
    ) -> String {
        let rows: Vec<String> = report
            .results
            .iter()
            .map(|row| {
                let hard_rejections: Vec<String> = row
                    .rejections
                    .iter()
                    .filter(|r| r.rejection_type == monarr_scoring::RejectionType::Permanent)
                    .map(|r| format!("{:?}: {}", r.reason, r.message))
                    .collect();
                format!(
                    "title={:?} approved={} title_matched={} temp_rejected={} hard_rejections={:?}",
                    row.candidate.title,
                    row.approved,
                    row.title_matched,
                    row.temporarily_rejected,
                    hard_rejections
                )
            })
            .collect();
        format!(
            "total_results={} approved_count={} results=[{}]",
            report.total_results,
            report.approved_count,
            rows.join("; ")
        )
    }

    #[tokio::test]
    async fn music_missing_cycle_vetoes_contradictory_musicbrainz_ids_and_grabs_exact_evidence_match(
    ) -> Result<()> {
        let std_release_id = "11111111-1111-4111-8111-111111111111";
        let std_recording_id = "22222222-2222-4222-8222-222222222222";
        let std_track_id = "33333333-3333-4333-8333-333333333333";

        let dlx_release_id = "44444444-4444-4444-8444-444444444444";
        let dlx_recording_id = "55555555-5555-4555-8555-555555555555";
        let dlx_track_id = "66666666-6666-4666-8666-666666666666";

        let wrong_recording_id = "77777777-7777-4777-8777-777777777777";
        let wrong_release_id = "88888888-8888-4888-8888-888888888888";
        let wrong_track_id = "99999999-9999-4999-8999-999999999999";

        let h_ambig = "1010101010101010101010101010101010101010";
        let h_bad_rec = "2020202020202020202020202020202020202020";
        let h_bad_rel = "3030303030303030303030303030303030303030";
        let h_bad_trk = "4040404040404040404040404040404040404040";
        let h_exact = "5050505050505050505050505050505050505050";

        let include_exact = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let include_exact_ref = include_exact.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();

        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let with_exact = include_exact_ref.load(Ordering::SeqCst);
                async move {
                    let exact_item = if with_exact {
                        format!(
                            r#"
    <item>
      <title>Golden Hour Deluxe Edition Disc 1 Track 2 Starlight English FLAC-GOOD</title>
      <guid>guid-mb-exact</guid>
      <link>magnet:?xt=urn:btih:{h_exact}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="16" />
      <torznab:attr name="recording_id" value="{dlx_recording_id}" />
      <torznab:attr name="foreign_release_id" value="{dlx_release_id}" />
      <torznab:attr name="foreign_track_id" value="{dlx_track_id}" />
    </item>"#
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Golden Hour Starlight FLAC-GOOD</title>
      <guid>guid-mb-ambig</guid>
      <link>magnet:?xt=urn:btih:{h_ambig}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="20" />
    </item>
    <item>
      <title>Golden Hour Deluxe Edition Disc 1 Track 2 Starlight English FLAC-GOOD</title>
      <guid>guid-mb-wrong-rec</guid>
      <link>magnet:?xt=urn:btih:{h_bad_rec}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="18" />
      <torznab:attr name="recording_id" value="{wrong_recording_id}" />
      <torznab:attr name="foreign_release_id" value="{dlx_release_id}" />
      <torznab:attr name="foreign_track_id" value="{dlx_track_id}" />
    </item>
    <item>
      <title>Golden Hour Deluxe Edition Disc 1 Track 2 Starlight English FLAC-GOOD</title>
      <guid>guid-mb-wrong-rel</guid>
      <link>magnet:?xt=urn:btih:{h_bad_rel}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="18" />
      <torznab:attr name="recording_id" value="{dlx_recording_id}" />
      <torznab:attr name="foreign_release_id" value="{wrong_release_id}" />
      <torznab:attr name="foreign_track_id" value="{dlx_track_id}" />
    </item>
    <item>
      <title>Golden Hour Deluxe Edition Disc 1 Track 2 Starlight English FLAC-GOOD</title>
      <guid>guid-mb-wrong-trk</guid>
      <link>magnet:?xt=urn:btih:{h_bad_trk}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="18" />
      <torznab:attr name="recording_id" value="{dlx_recording_id}" />
      <torznab:attr name="foreign_release_id" value="{dlx_release_id}" />
      <torznab:attr name="foreign_track_id" value="{wrong_track_id}" />
    </item>{exact_item}
  </channel>
</rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: Vec::new(),
                music_download_category: "music".to_string(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let artist = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Golden Hour".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;

        let now = Utc::now();
        for node in [
            CatalogNode {
                id: "mb-alb".into(),
                catalog_item_id: artist.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Album,
                index_number: Some(1),
                secondary_index: None,
                title: "Golden Hour".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "mb-ed-std".into(),
                catalog_item_id: artist.id.clone(),
                parent_node_id: Some("mb-alb".into()),
                node_kind: CatalogNodeKind::Edition,
                index_number: None,
                secondary_index: None,
                title: "Standard".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "foreign_release_id": std_release_id,
                }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "mb-ed-dlx".into(),
                catalog_item_id: artist.id.clone(),
                parent_node_id: Some("mb-alb".into()),
                node_kind: CatalogNodeKind::Edition,
                index_number: None,
                secondary_index: None,
                title: "Deluxe Edition".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "foreign_release_id": dlx_release_id,
                }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "mb-trk-std".into(),
                catalog_item_id: artist.id.clone(),
                parent_node_id: Some("mb-ed-std".into()),
                node_kind: CatalogNodeKind::Track,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Starlight".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "recording_id": std_recording_id,
                    "foreign_track_id": std_track_id,
                }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "mb-trk-dlx".into(),
                catalog_item_id: artist.id.clone(),
                parent_node_id: Some("mb-ed-dlx".into()),
                node_kind: CatalogNodeKind::Track,
                index_number: Some(2),
                secondary_index: Some(1),
                title: "Starlight".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "recording_id": dlx_recording_id,
                    "foreign_track_id": dlx_track_id,
                }),
                created_at: now,
                updated_at: now,
            },
        ] {
            db.upsert_catalog_node(&node).await?;
        }

        mgr.update_media_config(MediaConfig {
            music_root,
            music_automation_enabled: true,
            music_automation_dry_run: false,
            music_canary_item_ids: vec![artist.id.clone()],
            music_download_category: "music".to_string(),
            ..Default::default()
        });

        let clock_now = Arc::new(StdMutex::new(Utc::now()));
        let clock_ref = clock_now.clone();
        mgr.set_catalog_clock_for_test(
            MediaKind::Music,
            Some(Arc::new(move || *clock_ref.lock().unwrap())),
        );

        let cancel = CancellationToken::new();

        // Cycle 1: ambiguous candidate without evidence and candidates contradicting any exact
        // track/edition MusicBrainz ID must produce zero grabs.
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(backend.submission_count(), 0);
        assert!(db
            .list_transfer_bindings_for_item(&artist.id)
            .await?
            .is_empty());

        // Cycle 2 (after cooldown window expires): exact evidence + matching title/position/edition/language
        // yields one grab for the matching Deluxe Edition track and none for its same-name sibling.
        *clock_now.lock().unwrap() += ChronoDuration::hours(25);
        include_exact.store(true, Ordering::SeqCst);
        mgr.run_music_missing_cycle(&cancel).await?;
        if backend.submission_count() != 1 {
            let report = mgr
                .interactive_search(
                    &artist.id,
                    InteractiveSearchRequest {
                        node_id: Some("mb-trk-dlx".into()),
                        user_invoked: Some(false),
                        ..Default::default()
                    },
                )
                .await?;
            let diag = format_interactive_search_diagnostics(&report);
            assert_eq!(
                backend.submission_count(),
                1,
                "cycle 2 grab mismatch: {diag}"
            );
        }
        let bindings = db.list_transfer_bindings_for_item(&artist.id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].info_hash, h_exact);
        assert_ne!(bindings[0].info_hash, h_ambig);
        assert_ne!(bindings[0].info_hash, h_bad_rec);
        assert_ne!(bindings[0].info_hash, h_bad_rel);
        assert_ne!(bindings[0].info_hash, h_bad_trk);
        assert_eq!(bindings[0].node_ids, vec!["mb-trk-dlx".to_string()]);
        assert_eq!(bindings[0].state, TransferBindingState::Snatched);

        // Cycle 3 (after cooldown window expires): no duplicate grab while pending_overlap is active.
        *clock_now.lock().unwrap() += ChronoDuration::hours(25);
        let calls_after_grab = calls.load(Ordering::SeqCst);
        mgr.run_music_missing_cycle(&cancel).await?;
        assert_eq!(calls.load(Ordering::SeqCst), calls_after_grab + 1);
        assert_eq!(backend.submission_count(), 1);
        assert_eq!(
            db.list_transfer_bindings_for_item(&artist.id).await?.len(),
            1
        );

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn catalog_missing_cycle_rejects_unsupported_kinds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                movie_root: dir.path().join("movies"),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db,
            StorageEngine::new(Database::open_in_memory()?),
            indexers,
            router,
            events,
        );

        let cancel = CancellationToken::new();
        for kind in [
            MediaKind::Tv,
            MediaKind::Movie,
            MediaKind::Subtitle,
            MediaKind::LiveChannel,
            MediaKind::Adult,
            MediaKind::ChannelFeed,
        ] {
            let err = mgr
                .run_catalog_missing_cycle(kind, &cancel)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for unsupported kind {kind:?}, got {err:?}"
            );
        }
        assert_eq!(backend.submission_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn catalog_missing_cycle_isolates_reader_scope_and_siblings() -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let h_book = "ffffffffffffffffffffffffffffffffffffffff";
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Dune First Edition EPUB</title>
      <guid>guid-book-edition</guid>
      <link>magnet:?xt=urn:btih:{h_book}</link>
      <size>4194304</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let book_root = dir.path().join("books");
        let audiobook_root = book_root.join("audiobooks");
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&book_root)?;
        std::fs::create_dir_all(&audiobook_root)?;
        std::fs::create_dir_all(&music_root)?;

        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let cfg = MediaConfig {
            book_root: book_root.clone(),
            music_root: music_root.clone(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers.clone(),
            router.clone(),
            events.clone(),
        );
        let other_mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        assert!(!Arc::ptr_eq(
            &mgr.reader_automation_states.book,
            &other_mgr.reader_automation_states.book
        ));
        assert!(!Arc::ptr_eq(
            &mgr.reader_automation_states.book,
            &mgr.reader_automation_states.audiobook
        ));

        let book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".into(),
                year: Some(1965),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root.clone()),
            })
            .await?;
        let audiobook = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Audiobook,
                title: "Dune Audio".into(),
                year: Some(1965),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(audiobook_root),
            })
            .await?;
        let music = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Dune OST".into(),
                year: Some(2021),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;

        let now = Utc::now();
        for (id, item_id, node_kind, title) in [
            (
                "book-ed-1",
                &book.id,
                CatalogNodeKind::Edition,
                "First Edition",
            ),
            (
                "book-wrong-kind",
                &book.id,
                CatalogNodeKind::Chapter,
                "Chapter 1",
            ),
            (
                "audio-ch-1",
                &audiobook.id,
                CatalogNodeKind::Chapter,
                "Chapter 1",
            ),
            (
                "music-trk-1",
                &music.id,
                CatalogNodeKind::Track,
                "Main Theme",
            ),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item_id.clone(),
                parent_node_id: None,
                node_kind,
                index_number: Some(1),
                secondary_index: None,
                title: title.into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        // Enable only Book (dry-run), with cross-kind IDs injected into book.canary_item_ids.
        let mut updated = MediaConfig {
            book_root,
            music_root,
            ..Default::default()
        };
        updated.reader_automation.book.enabled = true;
        updated.reader_automation.book.dry_run = true;
        updated.reader_automation.book.canary_item_ids =
            vec![book.id.clone(), audiobook.id.clone(), music.id.clone()];
        updated.reader_automation.book.download_category = "books".to_string();
        mgr.update_media_config(updated);

        let cancel = CancellationToken::new();
        mgr.run_catalog_missing_cycle(MediaKind::Book, &cancel)
            .await?;
        // Only the single Book Edition occurrence is searched; wrong node kind and other MediaKinds are ignored.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.submission_count(), 0);

        // Sibling reader kinds and Music remain disabled and perform zero searches.
        for sibling in [
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
            MediaKind::Music,
        ] {
            mgr.run_catalog_missing_cycle(sibling, &cancel).await?;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.submission_count(), 0);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn catalog_missing_cycle_live_reader_grab_records_non_empty_policy_revision() -> Result<()>
    {
        let h_book = "1111111111111111111111111111111111111111";
        let app = Router::new().route(
            "/api",
            get(move || async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Dune First Edition English EPUB</title>
      <guid>guid-book-live</guid>
      <link>magnet:?xt=urn:btih:{h_book}</link>
      <size>4194304</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let book_root = dir.path().join("books");
        std::fs::create_dir_all(&book_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let cfg = MediaConfig {
            book_root: book_root.clone(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".into(),
                year: Some(1965),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root.clone()),
            })
            .await?;

        let now = Utc::now();
        db.upsert_catalog_node(&CatalogNode {
            id: "book-ed-live".into(),
            catalog_item_id: book.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "First Edition".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let mut live_cfg = MediaConfig {
            book_root,
            ..Default::default()
        };
        live_cfg.reader_automation.book.enabled = true;
        live_cfg.reader_automation.book.dry_run = false;
        live_cfg.reader_automation.book.canary_item_ids = vec![book.id.clone()];
        live_cfg.reader_automation.book.download_category = "books".to_string();
        mgr.update_media_config(live_cfg);

        let cancel = CancellationToken::new();
        mgr.run_catalog_missing_cycle(MediaKind::Book, &cancel)
            .await?;

        assert_eq!(backend.submission_count(), 1);
        assert_eq!(backend.last_category().as_deref(), Some("books"));
        let bindings = db.list_transfer_bindings_for_item(&book.id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].info_hash, h_book);
        assert_eq!(bindings[0].node_ids, vec!["book-ed-live".to_string()]);
        assert!(bindings[0]
            .grab_explanation
            .get("policy_revision")
            .and_then(|v| v.as_str())
            .is_some_and(|rev| !rev.trim().is_empty()));

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn catalog_missing_cycle_live_book_skips_release_without_explicit_language_evidence(
    ) -> Result<()> {
        let h_book = "1212121212121212121212121212121212121212";
        let app = Router::new().route(
            "/api",
            get(move || async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Dune First Edition EPUB</title>
      <guid>guid-book-no-lang</guid>
      <link>magnet:?xt=urn:btih:{h_book}</link>
      <size>4194304</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let book_root = dir.path().join("books");
        std::fs::create_dir_all(&book_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let cfg = MediaConfig {
            book_root: book_root.clone(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let book = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".into(),
                year: Some(1965),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(book_root.clone()),
            })
            .await?;

        let now = Utc::now();
        db.upsert_catalog_node(&CatalogNode {
            id: "book-ed-no-lang".into(),
            catalog_item_id: book.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Edition,
            index_number: Some(1),
            secondary_index: None,
            title: "First Edition".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let mut live_cfg = MediaConfig {
            book_root,
            ..Default::default()
        };
        live_cfg.reader_automation.book.enabled = true;
        live_cfg.reader_automation.book.dry_run = false;
        live_cfg.reader_automation.book.canary_item_ids = vec![book.id.clone()];
        live_cfg.reader_automation.book.download_category = "books".to_string();
        mgr.update_media_config(live_cfg);

        let cancel = CancellationToken::new();
        mgr.run_catalog_missing_cycle(MediaKind::Book, &cancel)
            .await?;

        assert_eq!(backend.submission_count(), 0);
        assert!(db
            .list_transfer_bindings_for_item(&book.id)
            .await?
            .is_empty());

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn catalog_missing_cycle_holds_grab_when_config_changes_while_waiting() -> Result<()> {
        let h_match = "2222222222222222222222222222222222222222";
        let request_started = Arc::new(tokio::sync::Notify::new());
        let allow_response = Arc::new(tokio::sync::Notify::new());
        let gate_next_request = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let started_ref = request_started.clone();
        let allow_ref = allow_response.clone();
        let gate_ref = gate_next_request.clone();

        let app = Router::new().route(
            "/api",
            get(move || {
                let started = started_ref.clone();
                let allow = allow_ref.clone();
                let should_gate = gate_ref.swap(false, Ordering::SeqCst);
                async move {
                    if should_gate {
                        started.notify_one();
                        allow.notified().await;
                    }
                    format!(
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Golden Hour Starlight FLAC-GOOD</title>
      <guid>guid-withdraw-while-waiting</guid>
      <link>magnet:?xt=urn:btih:{h_match}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="12" />
    </item>
  </channel>
</rss>"#
                    )
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("http://{addr}/api"),
            kind: IndexerKind::Torznab,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockMusicQbit::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: Vec::new(),
                music_download_category: "music".to_string(),
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router,
            events,
        );

        let artist = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Golden Hour".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(music_root.clone()),
            })
            .await?;

        let now = Utc::now();
        db.upsert_catalog_node(&CatalogNode {
            id: "track-withdraw".into(),
            catalog_item_id: artist.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Track,
            index_number: Some(1),
            secondary_index: None,
            title: "Starlight".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let live_cfg = MediaConfig {
            music_root: music_root.clone(),
            music_automation_enabled: true,
            music_automation_dry_run: false,
            music_canary_item_ids: vec![artist.id.clone()],
            music_download_category: "music".to_string(),
            ..Default::default()
        };
        let withdrawn_cfg = MediaConfig {
            music_root,
            music_automation_enabled: false,
            music_automation_dry_run: false,
            music_canary_item_ids: vec![artist.id.clone()],
            music_download_category: "music".to_string(),
            ..Default::default()
        };
        mgr.update_media_config(live_cfg.clone());

        let cancel = CancellationToken::new();
        let mgr_task = mgr.clone();
        let cancel_task = cancel.clone();
        let cycle = tokio::spawn(async move {
            mgr_task
                .run_catalog_missing_cycle(MediaKind::Music, &cancel_task)
                .await
        });

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            request_started.notified(),
        )
        .await
        .map_err(|_| MonarrError::Internal("timed out waiting for indexer request".into()))?;

        // Withdraw automation while waiting on the search, then restore live_cfg so only the
        // captured AutomationGuard generation detects the intervening change.
        mgr.update_media_config(withdrawn_cfg);
        mgr.update_media_config(live_cfg);
        allow_response.notify_waiters();

        cycle
            .await
            .map_err(|e| MonarrError::Internal(format!("cycle task join error: {e}")))??;

        assert_eq!(backend.submission_count(), 0);
        assert!(db
            .list_transfer_bindings_for_item(&artist.id)
            .await?
            .is_empty());

        // Subsequent cycle without intervening config change proceeds with the grab.
        mgr.run_catalog_missing_cycle(MediaKind::Music, &cancel)
            .await?;
        assert_eq!(backend.submission_count(), 1);
        let bindings = db.list_transfer_bindings_for_item(&artist.id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].info_hash, h_match);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn w07_exit_catalog_intent_cooldown_and_fair_deferred_resume() -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let h_match_b = "7777777777777777777777777777777777777777";
        let app = Router::new().route(
            "/api",
            get(
                move |axum::extract::Query(params): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    calls_ref.fetch_add(1, Ordering::SeqCst);
                    let q = params.get("q").cloned().unwrap_or_default();
                    async move {
                        if q.contains("ResumeTrack") {
                            format!(
                                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Resume Artist ResumeTrack FLAC-GOOD</title>
      <guid>guid-resume-track</guid>
      <link>magnet:?xt=urn:btih:{h_match_b}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="12" />
    </item>
  </channel>
</rss>"#
                            )
                        } else {
                            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel />
</rss>"#
                                .to_string()
                        }
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("w07_catalog.db");
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;
        let backend = MockMusicQbit::new("qbit-mock");
        let base_now = Utc::now();
        let clock_now = Arc::new(StdMutex::new(base_now));

        // Phase 1: quota allows 1 background search (cap=3, reserve=2). Track A runs cleanly with no match
        // (persists cooldown), Track B yields on interactive reserve (persisted as deferred without cooldown).
        let artist_id: String;
        {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let indexer_cfgs = vec![IndexerConfig {
                id: "loopback".into(),
                name: "loopback".into(),
                url: format!("http://{addr}/api"),
                kind: IndexerKind::Torznab,
                burst: 10,
                requests_per_minute: 60,
                max_queries_per_hour: Some(3),
                interactive_reserve: Some(2),
                hunt_enabled: true,
                ..Default::default()
            }];
            let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
            indexers.hydrate_from_db().await?;
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let mgr = MediaManager::new(
                MediaConfig {
                    music_root: music_root.clone(),
                    music_automation_enabled: true,
                    music_automation_dry_run: false,
                    music_canary_item_ids: Vec::new(),
                    music_download_category: "music".to_string(),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                indexers.clone(),
                router,
                events,
            );
            let artist = mgr
                .add_item(AddCatalogRequest {
                    kind: MediaKind::Music,
                    title: "Resume Artist".into(),
                    year: Some(2024),
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: Some(music_root.clone()),
                })
                .await?;
            artist_id = artist.id.clone();
            mgr.update_media_config(MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: vec![artist_id.clone()],
                music_download_category: "music".to_string(),
                ..Default::default()
            });
            for (nid, idx, title) in [
                ("trk-a", 1, "NoMatchTrack"),
                ("trk-b", 2, "ResumeTrack"),
                ("trk-c", 3, "TailTrack"),
            ] {
                db.upsert_catalog_node(&CatalogNode {
                    id: nid.into(),
                    catalog_item_id: artist_id.clone(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Track,
                    index_number: Some(idx),
                    secondary_index: None,
                    title: title.into(),
                    monitored: true,
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: serde_json::json!({"language": "en"}),
                    created_at: base_now,
                    updated_at: base_now,
                })
                .await?;
            }
            let c_ref = clock_now.clone();
            mgr.set_catalog_clock_for_test(
                MediaKind::Music,
                Some(Arc::new(move || *c_ref.lock().unwrap())),
            );

            let cancel = CancellationToken::new();
            mgr.run_music_missing_cycle(&cancel).await?;
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(backend.submission_count(), 0);
            // Interactive search still succeeds on the protected 2-slot reserve even while backlog yielded!
            let interactive_rep = mgr
                .interactive_search(
                    &artist_id,
                    InteractiveSearchRequest {
                        node_id: Some("trk-b".into()),
                        user_invoked: Some(false),
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(interactive_rep.results.len(), 1);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            // Only trk-a completed, so trk-a entered cooldown while trk-b was deferred.
            assert!(db
                .get_kv(&catalog_cooldown_kv_key(
                    MediaKind::Music,
                    false,
                    &artist_id,
                    "trk-a"
                ))
                .await?
                .is_some());
            assert!(db
                .get_kv(&catalog_cooldown_kv_key(
                    MediaKind::Music,
                    false,
                    &artist_id,
                    "trk-b"
                ))
                .await?
                .is_none());
        }

        // Phase 2 (simulated restart with fresh DB + fresh cap, only 1h later while trk-a cooldown is active):
        // trk-a stays skipped on cooldown, deferred trk-b resumes first and grabs!
        {
            *clock_now.lock().unwrap() = base_now + ChronoDuration::hours(2);
            let db2 = Database::open(&db_path)?;
            db2.set_kv("quota.hourly.indexer:loopback", &serde_json::json!([]))
                .await?;
            let events2 = EventBus::default();
            let indexer_cfgs = vec![IndexerConfig {
                id: "loopback".into(),
                name: "loopback".into(),
                url: format!("http://{addr}/api"),
                kind: IndexerKind::Torznab,
                burst: 10,
                requests_per_minute: 60,
                max_queries_per_hour: Some(5),
                interactive_reserve: Some(2),
                hunt_enabled: true,
                ..Default::default()
            }];
            let indexers2 = IndexerHub::from_configs(&indexer_cfgs, db2.clone(), events2.clone())?;
            indexers2.hydrate_from_db().await?;
            let router2 = TransferRouter::new(ExternalClientsConfig::default());
            router2.register_backend(backend.clone()).await;

            let mgr2 = MediaManager::new(
                MediaConfig {
                    music_root,
                    music_automation_enabled: true,
                    music_automation_dry_run: false,
                    music_canary_item_ids: vec![artist_id.clone()],
                    music_download_category: "music".to_string(),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db2.clone(),
                StorageEngine::new(db2.clone()),
                indexers2,
                router2,
                events2,
            );
            let c_ref2 = clock_now.clone();
            mgr2.set_catalog_clock_for_test(
                MediaKind::Music,
                Some(Arc::new(move || *c_ref2.lock().unwrap())),
            );
            let cancel = CancellationToken::new();
            mgr2.run_music_missing_cycle(&cancel).await?;
            assert_eq!(backend.submission_count(), 1);
            let bindings = db2.list_transfer_bindings_for_item(&artist_id).await?;
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].node_ids, vec!["trk-b".to_string()]);
            assert_eq!(bindings[0].info_hash, h_match_b);
            // trk-a was skipped due to persisted 24h cooldown (only trk-b and trk-c ran).
            assert_eq!(calls.load(Ordering::SeqCst), 4);
        }

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn catalog_missing_cycle_cancel_before_evaluation_preserves_item_cursor_and_resumes_after_restart(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("cancel_cursor.db");
        let music_root = dir.path().join("music");
        std::fs::create_dir_all(&music_root)?;

        let item_ids: Vec<String>;
        {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
            let router = TransferRouter::new(ExternalClientsConfig::default());
            let mgr = MediaManager::new(
                MediaConfig {
                    music_root: music_root.clone(),
                    music_automation_enabled: true,
                    music_automation_dry_run: true,
                    music_canary_item_ids: Vec::new(),
                    music_download_category: "music".to_string(),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                indexers,
                router,
                events,
            );
            let mut ids = Vec::new();
            for idx in 0..3 {
                let it = mgr
                    .add_item(AddCatalogRequest {
                        kind: MediaKind::Music,
                        title: format!("Cancel Artist {idx}"),
                        year: Some(2024),
                        external_id: None,
                        quality_profile: None,
                        monitored: true,
                        root_path: Some(music_root.clone()),
                    })
                    .await?;
                ids.push(it.id);
            }
            ids.sort();
            item_ids = ids.clone();
            mgr.update_media_config(MediaConfig {
                music_root: music_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: true,
                music_canary_item_ids: ids,
                music_download_category: "music".to_string(),
                ..Default::default()
            });

            // Cancelled cycle must not advance or persist item_cursor.
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            mgr.run_music_missing_cycle(&cancelled).await?;
            assert!(db
                .get_kv(&catalog_cursor_kv_key(MediaKind::Music))
                .await?
                .is_none());
        }

        // After restart, an active dry-run cycle advances item_cursor cleanly to the last item.
        {
            let db2 = Database::open(&db_path)?;
            let events2 = EventBus::default();
            let indexers2 = IndexerHub::from_configs(&[], db2.clone(), events2.clone())?;
            let router2 = TransferRouter::new(ExternalClientsConfig::default());
            let mgr2 = MediaManager::new(
                MediaConfig {
                    music_root,
                    music_automation_enabled: true,
                    music_automation_dry_run: true,
                    music_canary_item_ids: item_ids.clone(),
                    music_download_category: "music".to_string(),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db2.clone(),
                StorageEngine::new(db2.clone()),
                indexers2,
                router2,
                events2,
            );
            let active = CancellationToken::new();
            mgr2.run_music_missing_cycle(&active).await?;
            let saved: PersistedCatalogCursor = serde_json::from_value(
                db2.get_kv(&catalog_cursor_kv_key(MediaKind::Music))
                    .await?
                    .expect("cursor persisted after uncancelled cycle"),
            )
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
            assert_eq!(
                saved.item_id.as_deref(),
                item_ids.last().map(String::as_str)
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn w15_exit_music_and_reading_share_decision_parity_across_ui_api_scheduler_and_preserve_jobs_on_disable(
    ) -> Result<()> {
        let h_music = "abababababababababababababababababababab";
        let h_book = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
        let app = Router::new().route(
            "/api",
            get(
                move |axum::extract::Query(params): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let q = params.get("q").cloned().unwrap_or_default();
                    async move {
                        if q.contains("ParityTrack") {
                            format!(
                                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Parity Artist ParityTrack FLAC-GOOD</title>
      <guid>guid-parity-music</guid>
      <link>magnet:?xt=urn:btih:{h_music}</link>
      <size>31457280</size>
      <torznab:attr name="seeders" value="15" />
    </item>
  </channel>
</rss>"#
                            )
                        } else if q.contains("Parity Book") {
                            format!(
                                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Parity Book First Edition English EPUB</title>
      <guid>guid-parity-book</guid>
      <link>magnet:?xt=urn:btih:{h_book}</link>
      <size>4194304</size>
      <torznab:attr name="seeders" value="9" />
    </item>
  </channel>
</rss>"#
                            )
                        } else {
                            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel />
</rss>"#
                                .to_string()
                        }
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("w15_exit.db");
        let music_root = dir.path().join("music");
        let book_root = dir.path().join("books");
        std::fs::create_dir_all(&music_root)?;
        std::fs::create_dir_all(&book_root)?;

        let backend = MockMusicQbit::new("qbit-w15");
        let music_item_id: String;
        let book_item_id: String;
        let now = Utc::now();

        // Start 1: verify UI (interactive_search), API (review_manual_grab), and Scheduler
        // (run_catalog_missing_cycle) yield identical approval & policy_revision for the same intent.
        {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let indexer_cfgs = vec![IndexerConfig {
                id: "loopback".into(),
                name: "loopback".into(),
                url: format!("http://{addr}/api"),
                kind: IndexerKind::Torznab,
                burst: 20,
                requests_per_minute: 120,
                hunt_enabled: true,
                ..Default::default()
            }];
            let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
            let router = TransferRouter::new(ExternalClientsConfig::default());
            router.register_backend(backend.clone()).await;

            let mgr = MediaManager::new(
                MediaConfig {
                    music_root: music_root.clone(),
                    book_root: book_root.clone(),
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                indexers,
                router,
                events,
            );

            let music_item = mgr
                .add_item(AddCatalogRequest {
                    kind: MediaKind::Music,
                    title: "Parity Artist".into(),
                    year: Some(2024),
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: Some(music_root.clone()),
                })
                .await?;
            music_item_id = music_item.id.clone();
            db.upsert_catalog_node(&CatalogNode {
                id: "trk-parity-1".into(),
                catalog_item_id: music_item_id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Track,
                index_number: Some(1),
                secondary_index: None,
                title: "ParityTrack".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "language": "en" }),
                created_at: now,
                updated_at: now,
            })
            .await?;

            let book_item = mgr
                .add_item(AddCatalogRequest {
                    kind: MediaKind::Book,
                    title: "Parity Book".into(),
                    year: Some(2024),
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: Some(book_root.clone()),
                })
                .await?;
            book_item_id = book_item.id.clone();
            db.upsert_catalog_node(&CatalogNode {
                id: "ed-parity-book".into(),
                catalog_item_id: book_item_id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Edition,
                index_number: Some(1),
                secondary_index: None,
                title: "First Edition".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;

            // UI vs API decision parity for Music (same automated intent `user_invoked = false`).
            let music_ui = mgr
                .interactive_search(
                    &music_item_id,
                    InteractiveSearchRequest {
                        node_id: Some("trk-parity-1".into()),
                        user_invoked: Some(false),
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(music_ui.results.len(), 1);
            let music_ui_row = &music_ui.results[0];
            assert!(music_ui_row.approved);
            let (_, music_api_exp) = mgr
                .review_manual_grab(
                    &music_item_id,
                    &music_ui_row.candidate,
                    None,
                    vec!["trk-parity-1".into()],
                    false,
                )
                .await?;
            assert_eq!(music_ui_row.approved, music_api_exp.accepted);
            assert_eq!(music_ui_row.policy_revision, music_api_exp.policy_revision);

            // UI vs API decision parity for Book.
            let book_ui = mgr
                .interactive_search(
                    &book_item_id,
                    InteractiveSearchRequest {
                        node_id: Some("ed-parity-book".into()),
                        user_invoked: Some(false),
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(book_ui.results.len(), 1);
            let book_ui_row = &book_ui.results[0];
            assert!(book_ui_row.approved);
            let (_, book_api_exp) = mgr
                .review_manual_grab(
                    &book_item_id,
                    &book_ui_row.candidate,
                    None,
                    vec!["ed-parity-book".into()],
                    false,
                )
                .await?;
            assert_eq!(book_ui_row.approved, book_api_exp.accepted);
            assert_eq!(book_ui_row.policy_revision, book_api_exp.policy_revision);

            // Scheduler grabs ONLY Music when Music is enabled and Book is disabled.
            let mut cfg = MediaConfig {
                music_root: music_root.clone(),
                book_root: book_root.clone(),
                music_automation_enabled: true,
                music_automation_dry_run: false,
                music_canary_item_ids: vec![music_item_id.clone()],
                music_download_category: "music".into(),
                ..Default::default()
            };
            cfg.reader_automation.book.enabled = false;
            cfg.reader_automation.book.canary_item_ids = vec![book_item_id.clone()];
            cfg.reader_automation.book.download_category = "books".into();
            mgr.update_media_config(cfg);

            let cancel = CancellationToken::new();
            mgr.run_catalog_missing_cycle(MediaKind::Music, &cancel)
                .await?;
            mgr.run_catalog_missing_cycle(MediaKind::Book, &cancel)
                .await?;
            assert_eq!(backend.submission_count(), 1);

            let music_bindings = db.list_transfer_bindings_for_item(&music_item_id).await?;
            assert_eq!(music_bindings.len(), 1);
            assert_eq!(music_bindings[0].info_hash, h_music);
            assert_eq!(
                music_bindings[0].grab_explanation["policy_revision"]
                    .as_str()
                    .map(str::to_owned),
                music_ui_row.policy_revision
            );
            assert!(db
                .list_transfer_bindings_for_item(&book_item_id)
                .await?
                .is_empty());
        }

        // Start 2: disable Music; existing accepted Music binding is preserved and Book remains disabled.
        {
            let db2 = Database::open(&db_path)?;
            let events2 = EventBus::default();
            let indexers2 = IndexerHub::from_configs(&[], db2.clone(), events2.clone())?;
            let router2 = TransferRouter::new(ExternalClientsConfig::default());
            router2.register_backend(backend.clone()).await;
            let mgr2 = MediaManager::new(
                MediaConfig {
                    music_root: music_root.clone(),
                    book_root: book_root.clone(),
                    music_automation_enabled: false,
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db2.clone(),
                StorageEngine::new(db2.clone()),
                indexers2,
                router2,
                events2,
            );
            let cancel = CancellationToken::new();
            mgr2.run_catalog_missing_cycle(MediaKind::Music, &cancel)
                .await?;
            mgr2.run_catalog_missing_cycle(MediaKind::Book, &cancel)
                .await?;
            // Existing accepted job is not abandoned, and no new jobs are issued.
            let preserved = db2.list_transfer_bindings_for_item(&music_item_id).await?;
            assert_eq!(preserved.len(), 1);
            assert_eq!(preserved[0].info_hash, h_music);
            assert_eq!(backend.submission_count(), 1);

            // Coverage rebuild across restart remains deterministic.
            let cov = db2.catalog_coverage(&music_item_id).await?;
            assert!(cov.missing.contains("trk-parity-1"));
        }

        server.abort();
        Ok(())
    }
}
