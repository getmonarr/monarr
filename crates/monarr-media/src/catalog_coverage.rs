use super::*;
use monarr_db::{CatalogCoverage, MediaFileDetailsRow};

pub(crate) mod audio_pack;
mod audio_proof;
pub(crate) mod illustrated_pack;
mod music_pack;
#[cfg(test)]
mod reader_retry_tests;
mod score;
mod track_proof;

pub(super) use music_pack::resolve_music_pack_slots;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicTransferFailedOutcome {
    pub handled: bool,
    pub catalog_item_id: Option<String>,
    pub selector_node_id: Option<String>,
    pub target_node_ids: Vec<String>,
    pub blocklisted_inserted: bool,
    pub retry_triggered: bool,
    pub retries_in_window: usize,
    pub replacement_info_hash: Option<String>,
    pub retry_skipped_reason: Option<String>,
}

impl MediaManager {
    /// Handle `MonarrEvent::TransferFailed` for `MediaKind::Music` with strict
    /// binding, hierarchy, policy, blocklist, and bounded idempotent retry guards.
    pub async fn handle_music_transfer_failed(
        &self,
        ev: &MonarrEvent,
    ) -> Result<MusicTransferFailedOutcome> {
        self.handle_music_transfer_failed_with_cancel(ev, None)
            .await
    }

    pub(crate) async fn handle_music_transfer_failed_with_cancel(
        &self,
        ev: &MonarrEvent,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<MusicTransferFailedOutcome> {
        self.handle_catalog_transfer_failed_with_cancel(MediaKind::Music, ev, cancel)
            .await
    }

    fn validate_reader_retry_config(
        &self,
        kind: MediaKind,
        item_id: &str,
        event_category: Option<&str>,
    ) -> std::result::Result<String, String> {
        let domain_cfg = self.media_cfg().domain_automation(kind);
        if !domain_cfg.enabled {
            return Err("automation_disabled".to_string());
        }
        if domain_cfg.dry_run {
            return Err("automation_dry_run".to_string());
        }
        let in_canary = domain_cfg
            .canary_item_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .any(|id| id == item_id);
        if !in_canary {
            return Err("item_not_in_canary".to_string());
        }
        let live_category = domain_cfg.download_category.trim().to_string();
        if live_category.is_empty() {
            return Err("blank_download_category".to_string());
        }
        if event_category
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|cat| cat != live_category)
        {
            return Err("category_mismatch".to_string());
        }
        Ok(live_category)
    }

    fn uniform_binding_nodes(bindings: &[TransferBinding]) -> Option<Vec<String>> {
        let first_nodes = &bindings.first()?.node_ids;
        if first_nodes.is_empty()
            || first_nodes.iter().any(|id| id.trim().is_empty())
            || bindings.iter().any(|b| &b.node_ids != first_nodes)
        {
            None
        } else {
            Some(first_nodes.clone())
        }
    }

    async fn resolve_transfer_failed_protocol(
        &self,
        norm_hash: &str,
        bindings: &[TransferBinding],
        is_reader: bool,
        already_blocklisted: bool,
    ) -> Result<std::result::Result<&'static str, String>> {
        let mut binding_proto: Option<&'static str> = None;
        for b in bindings {
            if let Some(raw_proto) = b
                .grab_explanation
                .get("protocol")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let normalized = match raw_proto.to_ascii_lowercase().as_str() {
                    "torrent" => "torrent",
                    "usenet" | "nzb" => "usenet",
                    _ => return Ok(Err("unsupported_protocol".to_string())),
                };
                if binding_proto.is_some_and(|prev| prev != normalized) {
                    return Ok(Err("conflicting_protocol".to_string()));
                }
                binding_proto = Some(normalized);
            }
        }

        let hash_owned = norm_hash.to_string();
        let (
            has_usenet_job,
            has_active_usenet_job,
            has_torrent_attempt,
            has_active_torrent_attempt,
            has_usenet_transfer,
            has_torrent_transfer,
        ) = self
            .db
            .with_conn(move |conn| {
                let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let has_usenet_job: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash = ?1 COLLATE NOCASE)",
                        [&hash_owned],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let has_active_usenet_job: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM usenet_jobs
                            WHERE info_hash = ?1 COLLATE NOCASE
                              AND removed = 0
                              AND CASE
                                    WHEN json_valid(checkpoint) THEN COALESCE(lower(json_extract(checkpoint, '$.info.state')), '')
                                    ELSE ''
                                  END <> 'error'
                        )",
                        [&hash_owned],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let has_torrent_attempt: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash = ?1 COLLATE NOCASE)",
                        [&hash_owned],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let has_active_torrent_attempt: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM torrent_attempts
                            WHERE info_hash = ?1 COLLATE NOCASE AND ended_at IS NULL
                        )",
                        [&hash_owned],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let has_usenet_transfer: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM transfers
                            WHERE info_hash = ?1 COLLATE NOCASE AND backend = 'usenet'
                        )",
                        [&hash_owned],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let has_torrent_transfer: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM transfers
                            WHERE info_hash = ?1 COLLATE NOCASE
                              AND backend IN ('qbittorrent', 'transmission')
                        )",
                        [&hash_owned],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                Ok((
                    has_usenet_job,
                    has_active_usenet_job,
                    has_torrent_attempt,
                    has_active_torrent_attempt,
                    has_usenet_transfer,
                    has_torrent_transfer,
                ))
            })
            .await?;

        let is_usenet = has_usenet_job || has_usenet_transfer || binding_proto == Some("usenet");
        let is_torrent =
            has_torrent_attempt || has_torrent_transfer || binding_proto == Some("torrent");
        if is_usenet && is_torrent {
            return Ok(Err("conflicting_protocol".to_string()));
        }

        if is_reader {
            if has_active_usenet_job {
                return Ok(Err("pending_transfer_overlap".to_string()));
            }
            if has_active_torrent_attempt
                && (!already_blocklisted
                    || bindings.iter().any(|b| {
                        !b.blocklisted || b.state != monarr_core::TransferBindingState::Blocklisted
                    }))
            {
                return Ok(Err("pending_transfer_overlap".to_string()));
            }
        }

        Ok(Ok(if is_usenet { "usenet" } else { "torrent" }))
    }

    async fn validate_retry_targets_for_item(
        &self,
        item: &CatalogItem,
        target_nodes: &[String],
    ) -> Result<std::result::Result<(String, Vec<String>), String>> {
        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let selector = match CatalogCoverage::acquisition_selector(item, &nodes, target_nodes) {
            Ok(sel) => sel,
            Err(e) => return Ok(Err(e.to_string())),
        };
        let canonical_targets = match CatalogCoverage::acquisition_targets(item, &nodes, &selector)
        {
            Ok(targets) => targets,
            Err(e) => return Ok(Err(e.to_string())),
        };
        if canonical_targets != target_nodes {
            return Ok(Err("noncanonical_target_nodes".to_string()));
        }

        let coverage = self.db.catalog_coverage(&item.id).await?;
        let already_covered = canonical_targets.iter().any(|tid| {
            coverage.covered.contains(tid)
                || nodes.iter().any(|n| {
                    n.id == *tid
                        && n.catalog_item_id == item.id
                        && n.status == monarr_core::NodeStatus::Available
                })
        });
        if already_covered {
            return Ok(Err("target_already_available".to_string()));
        }

        let target_authorized = canonical_targets.iter().all(|tid| {
            coverage.missing.contains(tid)
                && nodes.iter().any(|n| {
                    n.id == *tid
                        && n.catalog_item_id == item.id
                        && n.monitored
                        && n.status != monarr_core::NodeStatus::Unmonitored
                })
        });
        if !target_authorized {
            return Ok(Err("target_not_authorized".to_string()));
        }

        Ok(Ok((selector, canonical_targets)))
    }

    /// Handle `MonarrEvent::TransferFailed` for `CatalogCoverage` media kinds
    /// (`Music`, `Book`, `Audiobook`, `Comic`, `Manga`) with strict binding,
    /// hierarchy, policy, blocklist, and bounded idempotent retry guards.
    pub(crate) async fn handle_catalog_transfer_failed_with_cancel(
        &self,
        expected_kind: MediaKind,
        ev: &MonarrEvent,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<MusicTransferFailedOutcome> {
        expected_kind.ensure_public_catalog()?;
        if !CatalogCoverage::supports(expected_kind) {
            return Err(MonarrError::Policy(format!(
                "unsupported catalog transfer failed kind '{}'",
                expected_kind.as_str()
            )));
        }

        let MonarrEvent::TransferFailed {
            info_hash,
            catalog_item_id,
            node_ids,
            kind,
            release_title,
            category,
            reason,
            should_blocklist,
            already_blocklisted,
            auto_retry,
            ..
        } = ev
        else {
            return Ok(MusicTransferFailedOutcome::default());
        };

        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Ok(MusicTransferFailedOutcome {
                retry_skipped_reason: Some("cancelled".to_string()),
                ..Default::default()
            });
        }
        if kind.is_some_and(|k| k != expected_kind) {
            return Ok(MusicTransferFailedOutcome::default());
        }

        let norm_hash = info_hash.trim().to_ascii_lowercase();
        if norm_hash.is_empty() {
            return Ok(MusicTransferFailedOutcome {
                retry_skipped_reason: Some("empty_info_hash".to_string()),
                ..Default::default()
            });
        }

        let bindings = self.db.find_transfer_bindings_by_hash(&norm_hash).await?;
        if kind.is_none() && bindings.is_empty() {
            return Ok(MusicTransferFailedOutcome::default());
        }
        let binding_item_ids: std::collections::BTreeSet<&str> = bindings
            .iter()
            .map(|b| b.catalog_item_id.as_str())
            .collect();
        if binding_item_ids.len() > 1 {
            return Ok(MusicTransferFailedOutcome {
                retry_skipped_reason: Some("ambiguous_binding_item".to_string()),
                ..Default::default()
            });
        }

        if expected_kind != MediaKind::Music
            && catalog_item_id
                .as_deref()
                .is_some_and(|s| s.trim().is_empty())
        {
            return Ok(MusicTransferFailedOutcome {
                retry_skipped_reason: Some("binding_item_mismatch".to_string()),
                ..Default::default()
            });
        }
        let event_item_id = catalog_item_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resolved_item_id = match (event_item_id, binding_item_ids.iter().next().copied()) {
            (Some(cid), Some(bid)) if cid != bid => {
                return Ok(MusicTransferFailedOutcome {
                    retry_skipped_reason: Some("binding_item_mismatch".to_string()),
                    ..Default::default()
                });
            }
            (Some(cid), _) => cid.to_string(),
            (None, Some(bid)) => bid.to_string(),
            (None, None) => return Ok(MusicTransferFailedOutcome::default()),
        };

        let Some(item) = self.db.get_catalog_item(&resolved_item_id).await? else {
            return Ok(MusicTransferFailedOutcome::default());
        };
        if item.kind != expected_kind {
            return Ok(MusicTransferFailedOutcome::default());
        }

        let entry_action = if expected_kind == MediaKind::Music {
            "handle_music_transfer_failed"
        } else {
            "handle_catalog_transfer_failed"
        };
        self.ensure_domain_mutation_allowed(expected_kind, entry_action)?;

        let mut outcome = MusicTransferFailedOutcome {
            handled: true,
            catalog_item_id: Some(item.id.clone()),
            ..Default::default()
        };

        if !self.failed_search_root_available(&item).await {
            outcome.retry_skipped_reason = Some("library_root_unavailable".to_string());
            return Ok(outcome);
        }

        let is_reader = expected_kind != MediaKind::Music;
        let binding_nodes = Self::uniform_binding_nodes(&bindings);
        let event_nodes: Vec<String> = node_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if is_reader {
            if bindings.is_empty() {
                outcome.retry_skipped_reason = Some("missing_failed_binding".to_string());
                return Ok(outcome);
            }
            if bindings.iter().any(|b| {
                !matches!(
                    b.state,
                    monarr_core::TransferBindingState::Failed
                        | monarr_core::TransferBindingState::Blocklisted
                )
            }) {
                outcome.retry_skipped_reason = Some("binding_not_fresh_failed".to_string());
                return Ok(outcome);
            }
            let Some(ref target_nodes) = binding_nodes else {
                outcome.retry_skipped_reason = Some("ambiguous_binding_nodes".to_string());
                return Ok(outcome);
            };
            if !event_nodes.is_empty() && target_nodes != &event_nodes {
                outcome.retry_skipped_reason = Some("binding_nodes_mismatch".to_string());
                return Ok(outcome);
            }
            let event_title = release_title.trim();
            if event_title.is_empty()
                || bindings.iter().any(|b| {
                    let bt = b.release_title.trim();
                    bt.is_empty() || bt != event_title
                })
            {
                outcome.retry_skipped_reason = Some("release_title_mismatch".to_string());
                return Ok(outcome);
            }
            let live_category = self
                .media_cfg()
                .domain_automation(expected_kind)
                .download_category;
            let live_category = live_category.trim();
            let event_category = category.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if !live_category.is_empty() && event_category.is_some_and(|cat| cat != live_category) {
                outcome.retry_skipped_reason = Some("category_mismatch".to_string());
                return Ok(outcome);
            }
            let item_id_owned = item.id.clone();
            let targets_owned = target_nodes.clone();
            let pending = self
                .db
                .with_conn(move |conn| {
                    CatalogCoverage::pending_overlap(conn, &item_id_owned, &targets_owned)
                })
                .await?;
            if pending {
                outcome.retry_skipped_reason = Some("pending_transfer_overlap".to_string());
                return Ok(outcome);
            }
        }

        let protocol = match self
            .resolve_transfer_failed_protocol(
                &norm_hash,
                &bindings,
                is_reader,
                *already_blocklisted,
            )
            .await?
        {
            Ok(proto) => proto,
            Err(reason) => {
                outcome.retry_skipped_reason = Some(reason);
                return Ok(outcome);
            }
        };

        let resolved_node_ids = match (&binding_nodes, event_nodes.is_empty()) {
            (Some(bn), true) => bn.clone(),
            (Some(bn), false) if bn == &event_nodes => bn.clone(),
            (Some(_), false) => Vec::new(),
            (None, _) if is_reader => Vec::new(),
            (None, _) => event_nodes.clone(),
        };

        let binding_non_failed = bindings.iter().any(|b| {
            if is_reader {
                !matches!(
                    b.state,
                    monarr_core::TransferBindingState::Failed
                        | monarr_core::TransferBindingState::Blocklisted
                )
            } else {
                matches!(
                    b.state,
                    monarr_core::TransferBindingState::Imported
                        | monarr_core::TransferBindingState::Seeding
                        | monarr_core::TransferBindingState::Held
                )
            }
        });
        let can_blocklist = if is_reader {
            !bindings.is_empty() && !binding_non_failed && !resolved_node_ids.is_empty()
        } else {
            true
        };

        let now = Utc::now();
        let need_mark_bindings = can_blocklist
            && (*should_blocklist || *already_blocklisted)
            && bindings.iter().any(|b| !b.blocklisted);
        let blocklist_entry =
            (can_blocklist && *should_blocklist && !*already_blocklisted).then(|| {
                monarr_db::BlocklistEntryRow {
                    id: uuid::Uuid::new_v4().to_string(),
                    catalog_item_id: Some(item.id.clone()),
                    node_ids: resolved_node_ids.clone(),
                    source_title: release_title.clone(),
                    info_hash: Some(norm_hash.clone()),
                    protocol: protocol.to_string(),
                    indexer: bindings.first().and_then(|b| b.indexer_id.clone()),
                    quality_json: serde_json::json!({}),
                    languages_json: serde_json::json!([]),
                    message: Some(reason.clone()),
                    created_at: now,
                }
            });
        if blocklist_entry.is_some() || need_mark_bindings {
            let (inserted, _) = self
                .db
                .commit_catalog_failed_blocklist(
                    blocklist_entry,
                    &norm_hash,
                    &item.id,
                    release_title,
                    reason,
                    need_mark_bindings,
                )
                .await?;
            if inserted {
                outcome.blocklisted_inserted = true;
                self.events.publish(MonarrEvent::ReleaseBlocklisted {
                    info_hash: norm_hash.clone(),
                    catalog_item_id: Some(item.id.clone()),
                    release_title: release_title.clone(),
                    reason: reason.clone(),
                    at: now,
                });
            }
        }

        if !*auto_retry {
            outcome.retry_skipped_reason = Some("auto_retry_disabled".to_string());
            return Ok(outcome);
        }
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            outcome.retry_skipped_reason = Some("cancelled".to_string());
            return Ok(outcome);
        }
        if let Err(e) = self.ensure_domain_mutation_allowed(expected_kind, "transfer_failed_retry")
        {
            outcome.retry_skipped_reason = Some(e.to_string());
            return Ok(outcome);
        }
        if is_reader {
            if let Err(reason) =
                self.validate_reader_retry_config(expected_kind, &item.id, category.as_deref())
            {
                outcome.retry_skipped_reason = Some(reason);
                return Ok(outcome);
            }
        }
        if bindings.is_empty() {
            outcome.retry_skipped_reason = Some("missing_failed_binding".to_string());
            return Ok(outcome);
        }
        if binding_non_failed {
            outcome.retry_skipped_reason = Some("binding_not_fresh_failed".to_string());
            return Ok(outcome);
        }
        let Some(target_nodes) = binding_nodes else {
            outcome.retry_skipped_reason = Some("ambiguous_binding_nodes".to_string());
            return Ok(outcome);
        };
        if !event_nodes.is_empty() && target_nodes != event_nodes {
            outcome.retry_skipped_reason = Some("binding_nodes_mismatch".to_string());
            return Ok(outcome);
        }
        if !item.monitored
            || (is_reader
                && (item.status.eq_ignore_ascii_case("unmonitored")
                    || item.status.eq_ignore_ascii_case("retired")))
        {
            outcome.retry_skipped_reason = Some(
                if is_reader {
                    "item_unmonitored"
                } else {
                    "artist_unmonitored"
                }
                .to_string(),
            );
            return Ok(outcome);
        }

        let (selector, canonical_targets) = match self
            .validate_retry_targets_for_item(&item, &target_nodes)
            .await?
        {
            Ok(res) => res,
            Err(reason) => {
                outcome.retry_skipped_reason = Some(reason);
                return Ok(outcome);
            }
        };

        if self.db.catalog_item_has_identity_hold(&item.id).await? {
            outcome.retry_skipped_reason = Some("catalog_identity_hold".to_string());
            return Ok(outcome);
        }

        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            outcome.retry_skipped_reason = Some("cancelled".to_string());
            return Ok(outcome);
        }

        let Some((admitted, retries_in_window)) = self
            .db
            .reserve_failed_search_unless_pending(
                &item.id,
                Some(selector.as_str()),
                &canonical_targets,
                &norm_hash,
                now,
            )
            .await?
        else {
            outcome.retry_skipped_reason = Some("pending_transfer_overlap".to_string());
            return Ok(outcome);
        };

        outcome.selector_node_id = Some(selector.clone());
        outcome.target_node_ids = canonical_targets.clone();
        outcome.retries_in_window = retries_in_window;
        if !admitted {
            outcome.retry_skipped_reason = Some(
                if retries_in_window >= 2 {
                    "retry_budget_exhausted"
                } else {
                    "duplicate_failed_transfer"
                }
                .to_string(),
            );
            return Ok(outcome);
        }

        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            outcome.retry_skipped_reason = Some("cancelled".to_string());
            return Ok(outcome);
        }

        let automation_guard = is_reader.then(|| self.automation_guard(expected_kind));
        let report = self
            .interactive_search(
                &item.id,
                crate::sonarr_radarr::InteractiveSearchRequest {
                    node_id: Some(selector),
                    profile: None,
                    user_invoked: is_reader.then_some(false),
                    ..Default::default()
                },
            )
            .await?;

        let mut selected = None;
        for row in report.results {
            if !row.approved
                || (is_reader && row.temporarily_rejected)
                || !row.title_matched
                || row.target_node_ids != canonical_targets
            {
                continue;
            }
            if row.explanation().is_none() {
                continue;
            }
            if row
                .candidate
                .info_hash
                .as_deref()
                .is_some_and(|h| h.trim().eq_ignore_ascii_case(&norm_hash))
            {
                continue;
            }
            if self
                .db
                .is_release_blocklisted(row.candidate.info_hash.as_deref(), &row.candidate.title)
                .await?
            {
                continue;
            }
            let expected_policy_revision = if is_reader {
                let Some(rev) = row.policy_revision.filter(|rev| !rev.trim().is_empty()) else {
                    continue;
                };
                Some(rev)
            } else {
                None
            };
            selected = Some((row.candidate, expected_policy_revision));
            break;
        }

        let Some((candidate, expected_policy_revision)) = selected else {
            outcome.retry_skipped_reason = Some("no_approved_replacement".to_string());
            return Ok(outcome);
        };

        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            outcome.retry_skipped_reason = Some("cancelled".to_string());
            return Ok(outcome);
        }

        let live_category = if is_reader {
            let live_category = match self.validate_reader_retry_config(
                expected_kind,
                &item.id,
                category.as_deref(),
            ) {
                Ok(cat) => cat,
                Err(reason) => {
                    outcome.retry_skipped_reason = Some(reason);
                    return Ok(outcome);
                }
            };
            if let Err(e) =
                self.ensure_domain_mutation_allowed(expected_kind, "transfer_failed_retry")
            {
                outcome.retry_skipped_reason = Some(e.to_string());
                return Ok(outcome);
            }
            let Some(fresh_item) = self.db.get_catalog_item(&item.id).await? else {
                outcome.retry_skipped_reason = Some("catalog_item_missing".to_string());
                return Ok(outcome);
            };
            if fresh_item.kind != expected_kind
                || !fresh_item.monitored
                || fresh_item.status.eq_ignore_ascii_case("unmonitored")
                || fresh_item.status.eq_ignore_ascii_case("retired")
            {
                outcome.retry_skipped_reason = Some("item_unmonitored".to_string());
                return Ok(outcome);
            }
            if !self.failed_search_root_available(&fresh_item).await {
                outcome.retry_skipped_reason = Some("library_root_unavailable".to_string());
                return Ok(outcome);
            }
            if self
                .db
                .catalog_item_has_identity_hold(&fresh_item.id)
                .await?
            {
                outcome.retry_skipped_reason = Some("catalog_identity_hold".to_string());
                return Ok(outcome);
            }
            match self
                .validate_retry_targets_for_item(&fresh_item, &canonical_targets)
                .await?
            {
                Ok((_, fresh_targets)) if fresh_targets == canonical_targets => {}
                Ok(_) => {
                    outcome.retry_skipped_reason = Some("noncanonical_target_nodes".to_string());
                    return Ok(outcome);
                }
                Err(reason) => {
                    outcome.retry_skipped_reason = Some(reason);
                    return Ok(outcome);
                }
            }
            let fresh_bindings = self.db.find_transfer_bindings_by_hash(&norm_hash).await?;
            if fresh_bindings.is_empty()
                || fresh_bindings.iter().any(|b| {
                    b.catalog_item_id != fresh_item.id
                        || matches!(
                            b.state,
                            monarr_core::TransferBindingState::Imported
                                | monarr_core::TransferBindingState::Seeding
                                | monarr_core::TransferBindingState::Held
                        )
                })
                || Self::uniform_binding_nodes(&fresh_bindings).as_ref() != Some(&canonical_targets)
            {
                outcome.retry_skipped_reason = Some("binding_not_fresh_failed".to_string());
                return Ok(outcome);
            }
            let item_id_owned = fresh_item.id.clone();
            let targets_owned = canonical_targets.clone();
            let pending = self
                .db
                .with_conn(move |conn| {
                    CatalogCoverage::pending_overlap(conn, &item_id_owned, &targets_owned)
                })
                .await?;
            if pending {
                outcome.retry_skipped_reason = Some("pending_transfer_overlap".to_string());
                return Ok(outcome);
            }
            Some(live_category)
        } else {
            None
        };

        let (reviewed_nodes, explanation) = self
            .review_manual_grab(&item.id, &candidate, None, canonical_targets.clone(), false)
            .await?;
        if is_reader {
            let reviewed_rev = explanation
                .policy_revision
                .as_deref()
                .filter(|rev| !rev.trim().is_empty());
            if reviewed_nodes != canonical_targets
                || !explanation.accepted
                || reviewed_rev != expected_policy_revision.as_deref()
            {
                outcome.retry_skipped_reason = Some("review_policy_mismatch".to_string());
                return Ok(outcome);
            }
        }

        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            outcome.retry_skipped_reason = Some("cancelled".to_string());
            return Ok(outcome);
        }

        if let Some(guard) = automation_guard {
            let live_cat = live_category.ok_or_else(|| {
                MonarrError::Policy("missing live download category for reader retry".into())
            })?;
            match self
                .grab_automated_candidate(
                    guard,
                    &item.id,
                    reviewed_nodes,
                    &candidate,
                    &explanation,
                    Some(live_cat),
                )
                .await
            {
                Ok(binding) => {
                    outcome.retry_triggered = true;
                    outcome.replacement_info_hash = Some(binding.info_hash);
                    Ok(outcome)
                }
                Err(err) => {
                    outcome.retry_skipped_reason = Some(err.to_string());
                    Ok(outcome)
                }
            }
        } else {
            let binding = self
                .grab_candidate_for_item(&item.id, reviewed_nodes, &candidate, &explanation, None)
                .await?;
            outcome.retry_triggered = true;
            outcome.replacement_info_hash = Some(binding.info_hash);
            Ok(outcome)
        }
    }
}

impl MediaManager {
    /// Import a manually resolved occurrence or a single verified collection.
    /// Pack automation may use this only after resolving the individual slot.
    pub async fn import_catalog_occurrences(
        &self,
        item_id: &str,
        source: &Path,
        release: &str,
        source_hash: Option<String>,
        ids: &[String],
    ) -> Result<MediaImportResult> {
        let mut item = self
            .db
            .get_catalog_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound("catalog item".into()))?;
        self.ensure_domain_mutation_allowed(item.kind, "import_catalog_occurrences")?;
        let source_hash = source_hash.map(|h| score::canonicalize_source_hash(&h).into_owned());
        if !CatalogCoverage::supports(item.kind) || !CatalogCoverage::accepts(item.kind, source) {
            return Err(MonarrError::Policy(
                "file does not match catalog medium".into(),
            ));
        }
        let mut nodes = self.db.list_catalog_nodes(item_id).await?;
        CatalogCoverage::validate_targets(&item, &nodes, ids)?;
        if ids.len() > 1 && !matches!(item.kind, MediaKind::Comic | MediaKind::Manga) {
            return Err(MonarrError::Policy(
                "map each track, edition or audio part separately".into(),
            ));
        }
        let selected: std::collections::BTreeSet<_> = ids.iter().collect();
        let first = ids
            .first()
            .and_then(|id| nodes.iter().find(|n| n.id == *id))
            .ok_or_else(|| {
                MonarrError::Policy("resolve monitored occurrences before importing".into())
            })?;
        let title = sanitize_filename(&item.title);
        if title.is_empty() || matches!(title.as_str(), "." | "..") {
            return Err(MonarrError::Policy("unsafe library title".into()));
        }
        // A reversible, case-independent path component also distinguishes
        // the same filename on different discs, issues or translated editions.
        let anchor = selected.first().unwrap();
        if anchor.is_empty() || anchor.len() > 100 {
            return Err(MonarrError::Policy("invalid occurrence key length".into()));
        }
        let encoded: String = anchor.bytes().map(|b| format!("{b:02x}")).collect();
        let name = source
            .file_name()
            .ok_or_else(|| MonarrError::Policy("invalid filename".into()))?;
        let dest = item
            .root_path
            .join(title)
            .join(format!("part-{encoded}"))
            .join(name);
        let metadata = tokio::fs::symlink_metadata(source).await?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(MonarrError::Policy(
                "expected a nonempty regular file".into(),
            ));
        }
        let probed_source = match item.kind {
            MediaKind::Audiobook => {
                audio_proof::verify_audiobook_part_proof(
                    self,
                    &item,
                    first,
                    &nodes,
                    source,
                    source_hash.as_deref(),
                )
                .await?
            }
            _ => {
                track_proof::verify_music_track_proof(
                    self,
                    &item,
                    first,
                    &nodes,
                    source,
                    source_hash.as_deref(),
                )
                .await?
            }
        };
        let node_proof: Vec<String> = selected.iter().map(|id| (*id).clone()).collect();
        let is_manual = source_hash.is_none();
        let has_receipt = self
            .has_import_publication(&item.id, source_hash.as_deref(), source)
            .await?;
        let active_files = self.db.list_media_files(Some(item.id.clone())).await?;
        let active_by_id: HashMap<_, _> = active_files.iter().map(|f| (f.id.as_str(), f)).collect();
        let existing_details = self.db.list_media_file_details_for_item(&item.id).await?;
        let reserved_events = if has_receipt {
            self.db.reserved_import_events(&item.id).await?
        } else {
            HashSet::new()
        };
        let committed_manual_receipt_id = if has_receipt && is_manual && reserved_events.is_empty()
        {
            self.committed_manual_import_receipt_id(&item, source, &node_proof)
                .await?
        } else {
            None
        };
        let mut supersede_ids = Vec::new();
        for detail in &existing_details {
            if detail.node_ids.iter().any(|nid| selected.contains(nid))
                && active_by_id.contains_key(detail.media_file_id.as_str())
            {
                if detail.node_ids.iter().any(|nid| !selected.contains(nid)) {
                    return Err(MonarrError::Policy(
                        "cannot partially supersede multi-occurrence file".into(),
                    ));
                }
                let matches_reserved = reserved_events.contains(&detail.media_file_id);
                let matches_committed_manual = committed_manual_receipt_id
                    .as_deref()
                    .is_some_and(|id| id == detail.media_file_id);
                if !(has_receipt && (matches_reserved || matches_committed_manual)) {
                    let old_file = active_by_id[detail.media_file_id.as_str()];
                    let same_source_path = detail
                        .original_file_path
                        .as_deref()
                        .is_some_and(|p| p == source.to_string_lossy().as_ref());
                    let same_hash = source_hash.as_deref().is_some_and(|input_hash| {
                        old_file.source_info_hash.as_deref().is_some_and(|stored| {
                            score::canonicalize_source_hash(stored).as_ref() == input_hash
                        })
                    });
                    #[cfg(unix)]
                    let same_inode = {
                        use std::os::unix::fs::MetadataExt;
                        old_file.ino != 0
                            && (metadata.dev(), metadata.ino(), metadata.len())
                                == (old_file.dev, old_file.ino, old_file.size_bytes)
                    };
                    #[cfg(not(unix))]
                    let same_inode = false;
                    if same_source_path || same_hash || same_inode {
                        return Err(MonarrError::Policy(
                            "occupied occurrence destination requires review".into(),
                        ));
                    }
                }
                supersede_ids.push(detail.media_file_id.clone());
            }
        }
        let dest = if has_receipt {
            self.reserved_import_destination(&item.id, source_hash.as_deref(), source)
                .await?
                .unwrap_or(dest)
        } else {
            let known_paths: HashSet<PathBuf> = if supersede_ids.is_empty() {
                HashSet::new()
            } else {
                self.db
                    .list_media_files_including_superseded(Some(item.id.clone()))
                    .await?
                    .into_iter()
                    .map(|f| f.path)
                    .collect()
            };
            if tokio::fs::try_exists(&dest).await? || known_paths.contains(&dest) {
                if supersede_ids.is_empty() {
                    return Err(MonarrError::Policy(
                        "occupied occurrence destination requires review".into(),
                    ));
                }
                if tokio::fs::try_exists(&dest).await?
                    && !supersede_ids.iter().any(|id| {
                        active_by_id
                            .get(id.as_str())
                            .is_some_and(|f| f.path == dest)
                    })
                {
                    return Err(MonarrError::Policy(
                        "occupied occurrence destination requires review".into(),
                    ));
                }
                let stem = dest
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| MonarrError::Policy("invalid filename".into()))?;
                let ext = dest.extension().and_then(|e| e.to_str());
                let mut version = 2usize;
                loop {
                    let candidate_name = match ext {
                        Some(e) => format!("{stem} [{version}].{e}"),
                        None => format!("{stem} [{version}]"),
                    };
                    let candidate = dest.with_file_name(candidate_name);
                    if !tokio::fs::try_exists(&candidate).await?
                        && !known_paths.contains(&candidate)
                    {
                        break candidate;
                    }
                    version += 1;
                }
            } else {
                dest
            }
        };
        let recovered_eval =
            score::recover_approved_binding_score(self, &item, source, source_hash.as_deref(), ids)
                .await?;
        let quality_json = recovered_eval
            .as_ref()
            .map(|e| serde_json::json!({ "format": e.parsed.quality_label }))
            .unwrap_or_else(|| serde_json::json!({}));
        let custom_formats_json = recovered_eval
            .as_ref()
            .map(|e| {
                let names: Vec<&str> = e.hits.iter().map(|h| h.name.as_str()).collect();
                serde_json::json!(names)
            })
            .unwrap_or_else(|| serde_json::json!([]));
        let release_group = recovered_eval
            .as_ref()
            .and_then(|e| e.parsed.release_group.clone());
        let custom_format_score = recovered_eval.as_ref().map(|e| e.custom_format_score);

        let res = self
            .scope_occurrence_publication(
                node_proof,
                self.import_file_core(
                    item_id,
                    source,
                    release,
                    source_hash,
                    Some(dest),
                    recovered_eval,
                    None,
                    None,
                    false,
                    probed_source,
                ),
            )
            .await?;
        #[cfg(test)]
        tests::maybe_exit_after_import_core();
        let now = Utc::now();
        self.db
            .upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: res.media_file_id.clone(),
                node_ids: ids.to_vec(),
                quality_json,
                custom_formats_json,
                release_group: release_group.clone(),
                scene_name: Some(release.into()),
                edition: first.parent_node_id.clone().or_else(|| {
                    first
                        .domain_meta
                        .get("edition_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }),
                languages_json: first
                    .domain_meta
                    .get("language")
                    .and_then(Value::as_str)
                    .map(|l| serde_json::json!([l]))
                    .unwrap_or_else(|| serde_json::json!([])),
                original_file_path: Some(source.to_string_lossy().into_owned()),
                updated_at: now,
            })
            .await?;
        supersede_ids.retain(|id| *id != res.media_file_id);
        for old_id in &supersede_ids {
            self.db.mark_media_file_superseded(old_id).await?;
        }
        let is_upgrade = !supersede_ids.is_empty()
            || existing_details.iter().any(|d| {
                d.media_file_id != res.media_file_id
                    && d.node_ids.iter().any(|nid| selected.contains(nid))
            });
        let coverage = self.db.catalog_coverage(item_id).await?;
        if ids.iter().any(|id| !coverage.covered.contains(id)) {
            return Err(MonarrError::Policy(
                "file mapping could not be verified".into(),
            ));
        }
        let mut changed = Vec::new();
        for node in &mut nodes {
            let status = if coverage.covered.contains(&node.id) {
                NodeStatus::Available
            } else if coverage.missing.contains(&node.id) && node.status == NodeStatus::Available {
                NodeStatus::Missing
            } else {
                continue;
            };
            if node.status != status {
                node.status = status;
                node.updated_at = now;
                changed.push(node.clone());
            }
        }
        self.db.upsert_catalog_nodes_batch(&changed).await?;
        item.status = if coverage.complete() {
            "available"
        } else {
            "partial"
        }
        .into();
        item.updated_at = now;
        self.db.upsert_catalog_item(&item).await?;
        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id.clone(),
            kind: item.kind,
            source_path: source.to_owned(),
            dest_path: res.dest_path.clone(),
            hardlinked: res.hardlinked,
            media_file_id: Some(res.media_file_id.clone()),
            is_upgrade,
            quality_label: Some(res.quality_label.clone()),
            release_group,
            custom_format_score,
            season: None,
            episode: None,
            at: now,
        };
        self.db.record_import_event(&event).await?;
        #[cfg(test)]
        tests::maybe_exit_after_record_import_event();
        if is_manual {
            self.finish_manual_import(&item, source, &res.media_file_id)
                .await?;
        }
        self.events.publish(event);
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_libraries_keep_book_audio_and_illustrated_files_separate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("Books");
        for name in [
            "Example.epub",
            "Audiobooks/Example.M4B",
            "Comics/Example.cbz",
            "Manga/Example.cbr",
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, b"content")?;
            assert!(is_importable_file(&path));
        }
        let scan = scan_filesystem_libraries(vec![root.clone(), root.join("Comics")]);
        assert_eq!(scan.items.len(), 4);
        for kind in [
            MediaKind::Book,
            MediaKind::Audiobook,
            MediaKind::Comic,
            MediaKind::Manga,
        ] {
            let entries: Vec<_> = scan.items.iter().filter(|i| i.kind == kind).collect();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].files.len(), 1);
            assert!(CatalogCoverage::accepts(kind, &entries[0].files[0].0));
        }
        Ok(())
    }

    #[tokio::test]
    async fn catalog_occurrences_require_real_files_and_preserve_missing_sets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let mgr = MediaManager::new(
            MediaConfig {
                discovery_roots: vec![std::env::temp_dir()],
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        );
        for (kind, node_kind, ext) in [
            (MediaKind::Music, CatalogNodeKind::Track, "flac"),
            (MediaKind::Audiobook, CatalogNodeKind::Chapter, "m4b"),
            (MediaKind::Book, CatalogNodeKind::Edition, "epub"),
            (MediaKind::Comic, CatalogNodeKind::Issue, "cbz"),
            (MediaKind::Manga, CatalogNodeKind::Chapter, "cbr"),
        ] {
            let root = dir.path().join(kind.as_str());
            std::fs::create_dir_all(&root)?;
            let item = mgr
                .add_item(AddCatalogRequest {
                    kind,
                    title: "Fixture".into(),
                    year: None,
                    external_id: None,
                    quality_profile: None,
                    monitored: true,
                    root_path: Some(root.clone()),
                })
                .await?;
            let t = Utc::now();
            let parent_edition_id = if kind == MediaKind::Audiobook {
                let edition_id = format!("{}-edition", kind.as_str());
                db.upsert_catalog_node(&CatalogNode {
                    id: edition_id.clone(),
                    catalog_item_id: item.id.clone(),
                    node_kind: CatalogNodeKind::Edition,
                    parent_node_id: None,
                    index_number: None,
                    secondary_index: None,
                    monitored: true,
                    title: "Fixture Edition".into(),
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: serde_json::json!({}),
                    created_at: t,
                    updated_at: t,
                })
                .await?;
                Some(edition_id)
            } else {
                None
            };
            let mut targets = Vec::new();
            for i in 1..=3 {
                let node = CatalogNode {
                    id: format!("{}-{i}", kind.as_str()),
                    catalog_item_id: item.id.clone(),
                    node_kind,
                    parent_node_id: parent_edition_id.clone(),
                    index_number: Some(i),
                    secondary_index: None,
                    monitored: true,
                    title: "same title".into(),
                    air_or_release_at: None,
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: serde_json::json!({"language":if i==3 {"es"}else{"en"}}),
                    created_at: t,
                    updated_at: t,
                };
                db.upsert_catalog_node(&node).await?;
                targets.push(node.id);
            }
            let source = dir.path().join(format!("input.{ext}"));
            std::fs::write(&source, b"stable source bytes")?;
            assert!(mgr
                .import_catalog_occurrences(&item.id, &source, "fixture", None, &["foreign".into()])
                .await
                .is_err());
            assert!(mgr
                .import_catalog_occurrences(&item.id, &source, "fixture", None, &targets)
                .await
                .is_err());
            assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());
            let count = if matches!(kind, MediaKind::Comic | MediaKind::Manga) {
                2
            } else {
                1
            };
            let first = mgr
                .import_catalog_occurrences(&item.id, &source, "fixture", None, &targets[..count])
                .await?;
            let report = db.catalog_coverage(&item.id).await?;
            assert_eq!(report.covered.len(), count);
            assert!(!report.complete());
            assert_eq!(
                db.get_catalog_item(&item.id).await?.unwrap().status,
                "partial"
            );
            for i in count..3 {
                let next = dir
                    .path()
                    .join(format!("disc-{i}"))
                    .join(source.file_name().unwrap());
                std::fs::create_dir_all(next.parent().unwrap())?;
                std::fs::write(&next, format!("payload-{i}"))?;
                mgr.import_catalog_occurrences(&item.id, &next, "fixture", None, &targets[i..=i])
                    .await?;
            }
            assert!(db.catalog_coverage(&item.id).await?.complete());
            assert_eq!(
                db.get_catalog_item(&item.id).await?.unwrap().status,
                "available"
            );
            let scan = || -> Result<MediaFileEntry> {
                Ok(MediaFileEntry::discovered(
                    &item.id,
                    first.dest_path.clone(),
                    &std::fs::metadata(&first.dest_path)?,
                ))
            };
            db.register_discovered_media(&[], vec![scan()?]).await?;
            assert!(db.catalog_coverage(&item.id).await?.complete());
            std::fs::remove_file(&first.dest_path)?;
            let report = db.catalog_coverage(&item.id).await?;
            assert_eq!(report.missing, targets[..count].iter().cloned().collect());
            assert_eq!(std::fs::read(&source)?, b"stable source bytes");
            #[cfg(unix)]
            {
                let different = vec![b'X'; b"stable source bytes".len()];
                std::fs::write(&first.dest_path, &different)?;
                db.register_discovered_media(&[], vec![scan()?]).await?;
                assert_eq!(db.catalog_coverage(&item.id).await?, report);
                assert_eq!(std::fs::read(&first.dest_path)?, different);
                assert_eq!(std::fs::read(&source)?, b"stable source bytes");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn catalog_occurrence_recovers_after_pre_mapping_failure_and_holds_unreceipted_same_digest(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let root = dir.path().join("music");
        std::fs::create_dir_all(&root)?;

        let make_mgr = |db: &Database| -> Result<MediaManager> {
            let events = EventBus::default();
            Ok(MediaManager::new(
                MediaConfig {
                    discovery_roots: vec![std::env::temp_dir()],
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db.clone(), events.clone())?,
                TransferRouter::new(Default::default()),
                events,
            ))
        };

        let db = Database::open(&db_path)?;
        let mgr = make_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Fixture".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(root.clone()),
            })
            .await?;

        let now = Utc::now();
        let mut targets = Vec::new();
        for i in 1..=2 {
            let node = CatalogNode {
                id: format!("music-{i}"),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Track,
                parent_node_id: None,
                index_number: Some(i),
                secondary_index: None,
                monitored: true,
                title: format!("Track {i}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_node(&node).await?;
            targets.push(node.id);
        }

        let source = dir.path().join("track1.flac");
        let payload = b"receipted-occurrence-bytes";
        std::fs::write(&source, payload)?;

        // Fail after bytes install into the destination but before node mapping commits.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER block_occurrence_mapping
                 BEFORE INSERT ON media_file_details
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated crash before occurrence mapping');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        let selected = vec![targets[0].clone()];
        assert!(mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await
            .is_err());

        let encoded_0: String = selected[0].bytes().map(|b| format!("{b:02x}")).collect();
        let expected_dest = root
            .join("Fixture")
            .join(format!("part-{encoded_0}"))
            .join("track1.flac");
        assert!(expected_dest.exists());
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());

        // Reopen DB (clearing the connection-scoped TEMP trigger) and retry.
        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_mgr(&db)?;

        let res = mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await?;

        let files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].id, res.media_file_id);
        assert_eq!(files[0].path, res.dest_path);

        let details = db.list_media_file_details_for_item(&item.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].media_file_id, res.media_file_id);
        assert_eq!(details[0].node_ids, selected);

        let coverage = db.catalog_coverage(&item.id).await?;
        assert_eq!(coverage.covered, selected.iter().cloned().collect());

        let owner = item.id.clone();
        let effect_count: i64 = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM import_effects WHERE catalog_item_id = ?1",
                    [owner],
                    |row| row.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(effect_count, 1);

        // Control: identical bytes at an occupied destination without a publication receipt stay held.
        let control_source = dir.path().join("track2.flac");
        let control_payload = b"unreceipted-same-digest-bytes";
        std::fs::write(&control_source, control_payload)?;
        let encoded_1: String = targets[1].bytes().map(|b| format!("{b:02x}")).collect();
        let control_dest = root
            .join("Fixture")
            .join(format!("part-{encoded_1}"))
            .join("track2.flac");
        std::fs::create_dir_all(control_dest.parent().unwrap())?;
        std::fs::write(&control_dest, control_payload)?;

        let err = mgr
            .import_catalog_occurrences(&item.id, &control_source, "fixture", None, &targets[1..=1])
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        assert!(!db
            .catalog_coverage(&item.id)
            .await?
            .covered
            .contains(&targets[1]));

        Ok(())
    }

    #[tokio::test]
    async fn catalog_occurrence_holds_changed_revision_and_changed_node_set_with_receipt(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let root = dir.path().join("comics");
        std::fs::create_dir_all(&root)?;

        let make_mgr = |db: &Database| -> Result<MediaManager> {
            let events = EventBus::default();
            Ok(MediaManager::new(
                MediaConfig {
                    discovery_roots: vec![std::env::temp_dir()],
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db.clone(), events.clone())?,
                TransferRouter::new(Default::default()),
                events,
            ))
        };

        let db = Database::open(&db_path)?;
        let mgr = make_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Comic,
                title: "Fixture".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(root.clone()),
            })
            .await?;

        let now = Utc::now();
        let mut targets = Vec::new();
        for i in 1..=2 {
            let node = CatalogNode {
                id: format!("comic-{i}"),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Issue,
                parent_node_id: None,
                index_number: Some(i),
                secondary_index: None,
                monitored: true,
                title: format!("Issue {i}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_node(&node).await?;
            targets.push(node.id);
        }

        let source = dir.path().join("issue1.cbz");
        std::fs::write(&source, b"original-occurrence-bytes")?;

        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER block_occurrence_mapping
                 BEFORE INSERT ON media_file_details
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated crash before occurrence mapping');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        let selected = vec![targets[0].clone()];
        assert!(mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await
            .is_err());

        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_mgr(&db)?;

        // Changed node set on the same anchor destination must stay held.
        let err = mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &targets)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());

        // Changed source bytes / revision with an existing receipt must stay held.
        std::fs::write(&source, b"tampered-occurrence-bytes!")?;
        assert!(mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await
            .is_err());
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());
        assert!(db.catalog_coverage(&item.id).await?.covered.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn catalog_occurrence_recovers_after_post_mapping_event_failure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("monarr.db");
        let root = dir.path().join("music");
        std::fs::create_dir_all(&root)?;

        let make_mgr = |db: &Database| -> Result<MediaManager> {
            let events = EventBus::default();
            Ok(MediaManager::new(
                MediaConfig {
                    discovery_roots: vec![std::env::temp_dir()],
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db.clone(), events.clone())?,
                TransferRouter::new(Default::default()),
                events,
            ))
        };

        let db = Database::open(&db_path)?;
        let mgr = make_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Fixture".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(root.clone()),
            })
            .await?;

        let now = Utc::now();
        let node = CatalogNode {
            id: "music-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: None,
            monitored: true,
            title: "Track 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&node).await?;
        let selected = vec![node.id];

        let source = dir.path().join("track1.flac");
        let payload = b"post-mapping-event-recovery-bytes";
        std::fs::write(&source, payload)?;

        // Fail after mapping commits when transitioning import_effects from reserved -> pending.
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER block_occurrence_event
                 BEFORE UPDATE OF state ON import_effects
                 WHEN OLD.state = 'reserved' AND NEW.state = 'pending'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated crash before occurrence event');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        assert!(mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await
            .is_err());

        let encoded_0: String = selected[0].bytes().map(|b| format!("{b:02x}")).collect();
        let expected_dest = root
            .join("Fixture")
            .join(format!("part-{encoded_0}"))
            .join("track1.flac");
        assert!(expected_dest.exists());
        assert_eq!(std::fs::read(&expected_dest)?, payload);
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            1
        );
        let owner = item.id.clone();
        let reserved_states: Vec<String> = db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT state FROM import_effects WHERE catalog_item_id = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([owner], |row| row.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(reserved_states, vec!["reserved"]);

        // Reopen DB (clearing the connection-scoped TEMP trigger) and replay.
        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_mgr(&db)?;

        let res = mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await?;

        let files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].id, res.media_file_id);
        assert_eq!(files[0].path, res.dest_path);
        assert_eq!(std::fs::read(&res.dest_path)?, payload);

        let details = db.list_media_file_details_for_item(&item.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].media_file_id, res.media_file_id);
        assert_eq!(details[0].node_ids, selected);

        let coverage = db.catalog_coverage(&item.id).await?;
        assert_eq!(coverage.covered, selected.iter().cloned().collect());

        let owner = item.id.clone();
        let states: Vec<String> = db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT state FROM import_effects WHERE catalog_item_id = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([owner], |row| row.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(states, vec!["pending"]);
        assert!(!mgr.has_import_publication(&item.id, None, &source).await?);

        Ok(())
    }

    // Only the exact isolated child below arms this test-only exit hook. Exiting
    // skips Tokio and SQLite shutdown, the same cleanup that an abrupt stop misses.
    static EXIT_AFTER_IMPORT_CORE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    static EXIT_AFTER_RECORD_IMPORT_EVENT: std::sync::OnceLock<()> = std::sync::OnceLock::new();

    pub(super) fn maybe_exit_after_import_core() {
        if EXIT_AFTER_IMPORT_CORE.get().is_some() {
            std::process::exit(86);
        }
    }

    pub(super) fn maybe_exit_after_record_import_event() {
        if EXIT_AFTER_RECORD_IMPORT_EVENT.get().is_some() {
            std::process::exit(86);
        }
    }

    fn make_occurrence_mgr_with_mode(
        db: &Database,
        import_mode: ImportMode,
    ) -> Result<MediaManager> {
        let events = EventBus::default();
        Ok(MediaManager::new(
            MediaConfig {
                discovery_roots: vec![std::env::temp_dir()],
                ..Default::default()
            },
            import_mode,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(Default::default()),
            events,
        ))
    }

    fn make_occurrence_mgr(db: &Database) -> Result<MediaManager> {
        make_occurrence_mgr_with_mode(db, ImportMode::Hardlink)
    }

    async fn seed_music_occurrence_fixture(
        dir: &Path,
        track_count: i32,
    ) -> Result<(Database, MediaManager, CatalogItem, Vec<String>)> {
        let db_path = dir.join("monarr.db");
        let root = dir.join("music");
        std::fs::create_dir_all(&root)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Fixture".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(root),
            })
            .await?;

        let now = Utc::now();
        let mut targets = Vec::new();
        for i in 1..=track_count {
            let node = CatalogNode {
                id: format!("music-{i}"),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Track,
                parent_node_id: None,
                index_number: Some(i),
                secondary_index: None,
                monitored: true,
                title: format!("Track {i}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_node(&node).await?;
            targets.push(node.id);
        }

        Ok((db, mgr, item, targets))
    }

    async fn import_effect_count(db: &Database, item_id: &str) -> Result<i64> {
        let owner = item_id.to_owned();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM import_effects WHERE catalog_item_id = ?1",
                [owner],
                |row| row.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    fn build_cbz_with_comic_info(series: &str, number: &str, title: &str) -> Vec<u8> {
        let xml = format!("<ComicInfo><Series>{series}</Series><Number>{number}</Number><Title>{title}</Title></ComicInfo>");
        let (data, name) = (xml.as_bytes(), b"ComicInfo.xml");
        let crc = !data.iter().fold(0xffff_ffffu32, |c, &b| {
            (0..8).fold(c ^ u32::from(b), |x, _| {
                if x & 1 != 0 {
                    (x >> 1) ^ 0xedb8_8320
                } else {
                    x >> 1
                }
            })
        });
        let (len, nlen) = (data.len() as u32, name.len() as u16);
        let mut out = Vec::with_capacity(98 + name.len() * 2 + data.len());
        for w in [
            0x0403_4b50u32.to_le_bytes().as_slice(),
            &20u16.to_le_bytes(),
            &0u64.to_le_bytes(),
            &crc.to_le_bytes(),
            &len.to_le_bytes(),
            &len.to_le_bytes(),
            &nlen.to_le_bytes(),
            &0u16.to_le_bytes(),
            name,
            data,
        ] {
            out.extend_from_slice(w);
        }
        let cd_offset = out.len() as u32;
        for w in [
            0x0201_4b50u32.to_le_bytes().as_slice(),
            &20u16.to_le_bytes(),
            &20u16.to_le_bytes(),
            &0u64.to_le_bytes(),
            &crc.to_le_bytes(),
            &len.to_le_bytes(),
            &len.to_le_bytes(),
            &nlen.to_le_bytes(),
            &0u64.to_le_bytes(),
            &0u64.to_le_bytes(),
            name,
        ] {
            out.extend_from_slice(w);
        }
        let cd_size = (out.len() as u32) - cd_offset;
        for w in [
            0x0605_4b50u32.to_le_bytes().as_slice(),
            &0u32.to_le_bytes(),
            &1u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &cd_size.to_le_bytes(),
            &cd_offset.to_le_bytes(),
            &0u16.to_le_bytes(),
        ] {
            out.extend_from_slice(w);
        }
        out
    }

    async fn seed_cbz_digital_policy(db: &Database, kind: MediaKind) -> Result<()> {
        let now = Utc::now();
        let specs = vec![monarr_scoring::CustomFormatSpecification {
            name: "Digital".into(),
            negate: false,
            required: true,
            spec: monarr_scoring::CustomFormatSpecKind::ReleaseTitle {
                pattern: r"\bDigital\b".into(),
            },
        }];
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: format!("cf:{}:digital", kind.as_str()),
            name: "Digital".into(),
            kind,
            include_when_renaming: true,
            specs_json: serde_json::to_value(&specs).expect("serialize test custom format specs"),
            updated_at: now,
        })
        .await?;
        let mut qp = monarr_scoring::ArrQualityProfile::preset("cbz-hq", kind);
        qp.id = format!("{}:cbz-hq", kind.as_str());
        qp.name = "cbz-hq".into();
        qp.format_scores.insert("Digital".into(), 250);
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: qp.id.clone(),
            name: qp.name.clone(),
            kind,
            source_app: None,
            profile_json: serde_json::to_value(&qp).expect("serialize test quality profile"),
            updated_at: now,
        })
        .await
    }

    async fn grant_approved_cbz_binding(
        db: &Database,
        item: &CatalogItem,
        target_id: &str,
        title: &str,
        info_hash: &str,
    ) -> Result<(TransferBinding, monarr_scoring::ScoreExplanation)> {
        let now = Utc::now();
        let nodes = db.list_catalog_nodes(&item.id).await?;
        let target_ids = vec![target_id.to_string()];
        let candidate = ReleaseCandidate {
            id: format!("cand-{target_id}"),
            indexer_id: "idx-1".into(),
            indexer_name: "idx-1".into(),
            title: title.into(),
            download_url: format!("magnet:?xt=urn:btih:{info_hash}"),
            info_hash: Some(info_hash.into()),
            size_bytes: 25_000_000,
            seeders: Some(10),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(now),
            categories: Vec::new(),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (decision, eval) =
            monarr_scoring::evaluate_catalog_candidate(db, item, &nodes, &target_ids, &candidate)
                .await?;
        assert!(
            decision.approved,
            "unexpected rejections: {:?}",
            decision.rejections
        );
        assert!(eval.accepted);
        assert_eq!((eval.custom_format_score, eval.total_score), (250, 1250));
        let binding = TransferBinding {
            id: format!("tb-{target_id}"),
            info_hash: info_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: target_ids,
            indexer_id: Some("idx-1".into()),
            release_title: candidate.title,
            grab_score: Some(eval.total_score),
            grab_cf_score: eval.custom_format_score,
            grab_explanation: serde_json::to_value(&eval)
                .expect("serialize test score explanation"),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transfer_binding(&binding).await?;
        Ok((binding, eval))
    }

    const EXIT_ROOT_ENV: &str = "MONARR_TEST_CATALOG_OCCURRENCE_EXIT_ROOT";
    const EXIT_SCOPE_FILE: &str = "exit.scope";
    const EXIT_SCOPE_TOKEN: &str = "after_import_file_core";
    const EXIT_AFTER_EVENT_SCOPE_TOKEN: &str = "after_record_import_event";

    async fn exec_occurrence_exit_child_with_mode_if_armed(
        kind: MediaKind,
        source_name: &str,
        node_ids: &[&str],
        release: &str,
        import_mode: ImportMode,
        scope_token: &str,
    ) -> Result<bool> {
        let Some(root) = std::env::var_os(EXIT_ROOT_ENV) else {
            return Ok(false);
        };
        let path = PathBuf::from(root);
        assert!(path.join("monarr.db").is_file());
        assert_eq!(
            std::fs::read_to_string(path.join(EXIT_SCOPE_FILE))?,
            scope_token
        );
        let db = Database::open(&path.join("monarr.db"))?;
        let mgr = make_occurrence_mgr_with_mode(&db, import_mode)?;
        let mut items = db.list_catalog_items(Some(kind)).await?;
        assert_eq!(items.len(), 1);
        let item = items.remove(0);
        let source = path.join(source_name);
        let selected: Vec<String> = node_ids.iter().map(|id| (*id).to_string()).collect();

        if scope_token == EXIT_AFTER_EVENT_SCOPE_TOKEN {
            EXIT_AFTER_RECORD_IMPORT_EVENT.set(()).unwrap();
        } else {
            EXIT_AFTER_IMPORT_CORE.set(()).unwrap();
        }
        mgr.import_catalog_occurrences(&item.id, &source, release, None, &selected)
            .await?;
        panic!("occurrence import never reached exit hook '{scope_token}'");
    }

    async fn exec_occurrence_exit_child_ids_if_armed(
        kind: MediaKind,
        source_name: &str,
        node_ids: &[&str],
        release: &str,
    ) -> Result<bool> {
        exec_occurrence_exit_child_with_mode_if_armed(
            kind,
            source_name,
            node_ids,
            release,
            ImportMode::Hardlink,
            EXIT_SCOPE_TOKEN,
        )
        .await
    }

    async fn exec_occurrence_exit_child_if_armed(
        kind: MediaKind,
        source_name: &str,
        node_id: &str,
        release: &str,
    ) -> Result<bool> {
        exec_occurrence_exit_child_ids_if_armed(kind, source_name, &[node_id], release).await
    }

    async fn run_occurrence_exit_child(test_name: &str, root: &Path) -> Result<()> {
        let child_test = format!(
            "{}::{test_name}",
            module_path!().split_once("::").unwrap().1
        );
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tokio::process::Command::new(std::env::current_exe()?)
                .args(["--exact", &child_test, "--nocapture"])
                .env(EXIT_ROOT_ENV, root)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("catalog occurrence exit child timed out")?;
        assert_eq!(output.status.code(), Some(86), "{output:?}");
        Ok(())
    }

    #[tokio::test]
    async fn catalog_occurrence_process_exit_recovers_once_and_holds_controls() -> Result<()> {
        if exec_occurrence_exit_child_if_armed(
            MediaKind::Music,
            "track1.flac",
            "music-1",
            "fixture",
        )
        .await?
        {
            return Ok(());
        }

        async fn run_exit_child(root: &Path) -> Result<()> {
            run_occurrence_exit_child(
                "catalog_occurrence_process_exit_recovers_once_and_holds_controls",
                root,
            )
            .await
        }

        // 1. Real process exit after import_file_core success and before upsert_media_file_details.
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let (db, mgr, item, targets) = seed_music_occurrence_fixture(root_dir, 2).await?;
        let source = root_dir.join("track1.flac");
        let payload = b"process-exit-receipted-occurrence-bytes";
        std::fs::write(&source, payload)?;
        std::fs::write(root_dir.join(EXIT_SCOPE_FILE), EXIT_SCOPE_TOKEN)?;
        drop(mgr);
        drop(db);

        run_exit_child(root_dir).await?;

        let selected = vec![targets[0].clone()];
        let encoded_0: String = selected[0].bytes().map(|b| format!("{b:02x}")).collect();
        let expected_dest = root_dir
            .join("music")
            .join("Fixture")
            .join(format!("part-{encoded_0}"))
            .join("track1.flac");
        assert!(expected_dest.exists());
        assert_eq!(std::fs::read(&expected_dest)?, payload);
        let installed_before = StorageEngine::inspect_file(&expected_dest)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());
        assert!(db.catalog_coverage(&item.id).await?.covered.is_empty());
        assert_eq!(db.reserved_import_events(&item.id).await?.len(), 1);
        assert!(db.due_import_effects().await?.is_empty());
        assert!(mgr.has_import_publication(&item.id, None, &source).await?);

        // Reopen and replay: completes mapping and durable notification/effect once, preserving inode/bytes.
        let res = mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await?;
        assert_eq!(res.dest_path, expected_dest);
        let installed_after = StorageEngine::inspect_file(&res.dest_path)?;
        assert_eq!(installed_after.dev, installed_before.dev);
        assert_eq!(installed_after.ino, installed_before.ino);
        assert_eq!(std::fs::read(&res.dest_path)?, payload);

        let files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].id, res.media_file_id);
        assert_eq!(files[0].path, res.dest_path);

        let details = db.list_media_file_details_for_item(&item.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].media_file_id, res.media_file_id);
        assert_eq!(details[0].node_ids, selected);

        let coverage = db.catalog_coverage(&item.id).await?;
        assert_eq!(coverage.covered, selected.iter().cloned().collect());
        assert_eq!(coverage.missing, targets[1..].iter().cloned().collect());

        let nodes = db.list_catalog_nodes(&item.id).await?;
        assert!(nodes
            .iter()
            .any(|n| n.id == targets[0] && n.status == NodeStatus::Available));
        assert!(nodes
            .iter()
            .any(|n| n.id == targets[1] && n.status == NodeStatus::Wanted));
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "partial"
        );

        assert_eq!(
            db.due_import_effects().await?,
            vec![res.media_file_id.clone()]
        );
        assert_eq!(import_effect_count(&db, &item.id).await?, 1);
        assert!(db.reserved_import_events(&item.id).await?.is_empty());
        assert!(matches!(
            db.load_import_event(&res.media_file_id).await?,
            Some(MonarrEvent::FileImported {
                catalog_item_id,
                media_file_id: Some(ref id),
                ref dest_path,
                ..
            }) if catalog_item_id == item.id && id == &res.media_file_id && dest_path == &expected_dest
        ));
        assert!(!mgr.has_import_publication(&item.id, None, &source).await?);

        // Re-open DB again: verify no duplicates and replay remains held.
        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;

        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        assert_eq!(
            db.list_media_files_including_superseded(Some(item.id.clone()))
                .await?
                .len(),
            1
        );
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            1
        );
        assert_eq!(
            db.due_import_effects().await?,
            vec![res.media_file_id.clone()]
        );
        assert_eq!(import_effect_count(&db, &item.id).await?, 1);
        let reopened_stat = StorageEngine::inspect_file(&expected_dest)?;
        assert_eq!(reopened_stat.dev, installed_before.dev);
        assert_eq!(reopened_stat.ino, installed_before.ino);
        assert_eq!(std::fs::read(&expected_dest)?, payload);

        let dup_err = mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await
            .unwrap_err();
        assert!(matches!(dup_err, MonarrError::Policy(_)));
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            1
        );
        assert_eq!(import_effect_count(&db, &item.id).await?, 1);

        // Control: identical bytes at an occupied destination without a publication receipt stay held.
        let control_source = root_dir.join("track2.flac");
        let control_payload = b"unreceipted-same-digest-bytes";
        std::fs::write(&control_source, control_payload)?;
        let encoded_1: String = targets[1].bytes().map(|b| format!("{b:02x}")).collect();
        let control_dest = root_dir
            .join("music")
            .join("Fixture")
            .join(format!("part-{encoded_1}"))
            .join("track2.flac");
        std::fs::create_dir_all(control_dest.parent().unwrap())?;
        std::fs::write(&control_dest, control_payload)?;

        let unreceipted_err = mgr
            .import_catalog_occurrences(&item.id, &control_source, "fixture", None, &targets[1..=1])
            .await
            .unwrap_err();
        assert!(matches!(unreceipted_err, MonarrError::Policy(_)));
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        assert!(!db
            .catalog_coverage(&item.id)
            .await?
            .covered
            .contains(&targets[1]));
        assert!(db
            .list_catalog_nodes(&item.id)
            .await?
            .iter()
            .any(|n| n.id == targets[1] && n.status == NodeStatus::Wanted));

        // 2. Control: changed source bytes with an existing process-exit receipt stay held.
        drop(mgr);
        drop(db);
        let changed_dir = tempfile::tempdir()?;
        let changed_root = changed_dir.path();
        let (db2, mgr2, item2, targets2) = seed_music_occurrence_fixture(changed_root, 1).await?;
        let source2 = changed_root.join("track1.flac");
        std::fs::write(&source2, payload)?;
        std::fs::write(changed_root.join(EXIT_SCOPE_FILE), EXIT_SCOPE_TOKEN)?;
        drop(mgr2);
        drop(db2);

        run_exit_child(changed_root).await?;

        let db2 = Database::open(&changed_root.join("monarr.db"))?;
        let mgr2 = make_occurrence_mgr(&db2)?;
        std::fs::write(&source2, b"tampered-occurrence-bytes!")?;
        let changed_err = mgr2
            .import_catalog_occurrences(&item2.id, &source2, "fixture", None, &targets2)
            .await
            .unwrap_err();
        assert!(matches!(changed_err, MonarrError::Policy(_)));
        assert!(db2
            .list_media_file_details_for_item(&item2.id)
            .await?
            .is_empty());
        assert!(db2.catalog_coverage(&item2.id).await?.covered.is_empty());
        assert!(db2
            .list_catalog_nodes(&item2.id)
            .await?
            .iter()
            .any(|n| n.id == targets2[0] && n.status == NodeStatus::Wanted));

        Ok(())
    }

    #[tokio::test]
    async fn audiobook_ten_part_edition_process_exit_recovers_part7_once() -> Result<()> {
        if exec_occurrence_exit_child_if_armed(
            MediaKind::Audiobook,
            "part-07.m4b",
            "ab-en-7",
            "fixture-en",
        )
        .await?
        {
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let library_root = root_dir.join("audiobooks");
        std::fs::create_dir_all(&library_root)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let mut item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Audiobook,
                title: "Dune".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root.clone()),
            })
            .await?;
        let item_manual_meta = serde_json::json!({"manual_tags": ["unabridged", "keeper"]});
        item.metadata_json = item_manual_meta.clone();
        db.upsert_catalog_item(&item).await?;

        let now = Utc::now();
        let selected_edition_node = CatalogNode {
            id: "ed-en".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: None,
            monitored: true,
            title: "English Unabridged".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "en",
                "edition_id": "ed-en",
                "manual_tags": ["selected-edition"],
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&selected_edition_node).await?;

        let mut selected_parts = Vec::with_capacity(10);
        for i in 1..=10 {
            let id = format!("ab-en-{i}");
            let node = CatalogNode {
                id: id.clone(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Chapter,
                parent_node_id: Some("ed-en".into()),
                index_number: Some(i),
                secondary_index: None,
                monitored: true,
                title: format!("Part {i}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": "en",
                    "edition_id": "ed-en",
                    "manual_tags": [format!("manual-part-{i}")],
                }),
                created_at: now,
                updated_at: now,
            };
            db.upsert_catalog_node(&node).await?;
            selected_parts.push(id);
        }

        let other_edition_node = CatalogNode {
            id: "ed-es".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: Some(2),
            secondary_index: None,
            monitored: false,
            title: "Spanish Translation".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "es",
                "edition_id": "ed-es",
                "manual_tags": ["spanish-translation"],
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&other_edition_node).await?;

        let other_edition_part = CatalogNode {
            id: "ab-es-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Chapter,
            parent_node_id: Some("ed-es".into()),
            index_number: Some(1),
            secondary_index: None,
            monitored: false,
            title: "Parte 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "es",
                "edition_id": "ed-es",
                "manual_tags": ["other-edition-tag"],
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&other_edition_part).await?;

        // Monitored alternate recording on the same work plus a separate ebook item.
        let alt_recording_edition = CatalogNode {
            id: "ed-alt".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: Some(3),
            secondary_index: None,
            monitored: true,
            title: "Alternate Narrator".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "en",
                "edition_id": "ed-alt",
                "narrator": "Alternate",
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&alt_recording_edition).await?;

        let alt_recording_part = CatalogNode {
            id: "ab-alt-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Chapter,
            parent_node_id: Some("ed-alt".into()),
            index_number: Some(1),
            secondary_index: None,
            monitored: true,
            title: "Alternate Part 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "en",
                "edition_id": "ed-alt",
                "narrator": "Alternate",
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&alt_recording_part).await?;

        let alt_source = root_dir.join("alt-part-01.m4b");
        let alt_payload = b"audiobook-alternate-recording-bytes";
        std::fs::write(&alt_source, alt_payload)?;
        let res_alt = mgr
            .import_catalog_occurrences(
                &item.id,
                &alt_source,
                "fixture-alt",
                None,
                &["ab-alt-1".to_string()],
            )
            .await?;
        let alt_before = StorageEngine::inspect_file(&res_alt.dest_path)?;

        let ebook_root = root_dir.join("books");
        std::fs::create_dir_all(&ebook_root)?;
        let ebook_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Book,
                title: "Dune".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(ebook_root),
            })
            .await?;
        let ebook_node = CatalogNode {
            id: "book-en-1".into(),
            catalog_item_id: ebook_item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: None,
            monitored: true,
            title: "English Ebook".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en", "edition_id": "book-en-1"}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&ebook_node).await?;
        let ebook_source = root_dir.join("Dune.epub");
        let ebook_payload = b"ebook-dune-epub-bytes";
        std::fs::write(&ebook_source, ebook_payload)?;
        let res_ebook = mgr
            .import_catalog_occurrences(
                &ebook_item.id,
                &ebook_source,
                "fixture-ebook",
                None,
                &["book-en-1".to_string()],
            )
            .await?;
        let ebook_before = StorageEngine::inspect_file(&res_ebook.dest_path)?;

        // Verify 1..=6 and 8..=10, leaving only part 7 missing for the selected edition.
        for i in [1, 2, 3, 4, 5, 6, 8, 9, 10] {
            let source = root_dir.join(format!("part-{i:02}.m4b"));
            std::fs::write(&source, format!("audiobook-en-part-{i:02}-bytes"))?;
            mgr.import_catalog_occurrences(
                &item.id,
                &source,
                "fixture-en",
                None,
                &[format!("ab-en-{i}")],
            )
            .await?;
        }

        let pre_cov = db.catalog_coverage(&item.id).await?;
        assert_eq!(pre_cov.covered.len(), 10);
        assert_eq!(
            pre_cov.missing,
            std::collections::BTreeSet::from(["ab-en-7".to_string()])
        );
        assert!(!pre_cov.complete());
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "partial"
        );
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 10);
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            10
        );

        // Interrupt part 7 via real child process exit after bytes install and before mapping.
        let part7_source = root_dir.join("part-07.m4b");
        let part7_payload = b"audiobook-en-part-07-bytes";
        std::fs::write(&part7_source, part7_payload)?;
        std::fs::write(root_dir.join(EXIT_SCOPE_FILE), EXIT_SCOPE_TOKEN)?;
        drop(mgr);
        drop(db);

        run_occurrence_exit_child(
            "audiobook_ten_part_edition_process_exit_recovers_part7_once",
            root_dir,
        )
        .await?;

        let encoded_7: String = "ab-en-7".bytes().map(|b| format!("{b:02x}")).collect();
        let expected_dest_7 = library_root
            .join("Dune")
            .join(format!("part-{encoded_7}"))
            .join("part-07.m4b");
        assert!(expected_dest_7.exists());
        assert_eq!(std::fs::read(&expected_dest_7)?, part7_payload);
        let installed_before = StorageEngine::inspect_file(&expected_dest_7)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 11);
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            10
        );
        assert_eq!(
            db.catalog_coverage(&item.id).await?.missing,
            std::collections::BTreeSet::from(["ab-en-7".to_string()])
        );
        assert_eq!(db.reserved_import_events(&item.id).await?.len(), 1);
        assert!(
            mgr.has_import_publication(&item.id, None, &part7_source)
                .await?
        );

        // Replay #1: completes part 7 mapping, fulfills selected edition coverage, and records receipt.
        let part7_selected = vec!["ab-en-7".to_string()];
        let res7 = mgr
            .import_catalog_occurrences(
                &item.id,
                &part7_source,
                "fixture-en",
                None,
                &part7_selected,
            )
            .await?;
        assert_eq!(res7.dest_path, expected_dest_7);
        let installed_after = StorageEngine::inspect_file(&res7.dest_path)?;
        assert_eq!(installed_after.dev, installed_before.dev);
        assert_eq!(installed_after.ino, installed_before.ino);
        assert_eq!(std::fs::read(&res7.dest_path)?, part7_payload);
        assert!(
            !mgr.has_import_publication(&item.id, None, &part7_source)
                .await?
        );

        // Replay #2 (twice replay after reopen): must stay held without duplicating files, mappings, or receipts.
        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;

        let replay2_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &part7_source,
                "fixture-en",
                None,
                &part7_selected,
            )
            .await
            .unwrap_err();
        assert!(matches!(replay2_err, MonarrError::Policy(_)));

        // Prove 10 distinct mapping IDs for the selected edition, one fulfilled selected coverage
        // and receipt, and no changes to the alternate recording, ebook, other edition or manual tags.
        let files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(files.len(), 11);
        assert_eq!(
            db.list_media_files_including_superseded(Some(item.id.clone()))
                .await?
                .len(),
            11
        );

        let details = db.list_media_file_details_for_item(&item.id).await?;
        assert_eq!(details.len(), 11);
        let mapping_ids: HashSet<String> =
            details.iter().map(|d| d.media_file_id.clone()).collect();
        assert_eq!(mapping_ids.len(), 11);
        let mapped_nodes: std::collections::BTreeSet<String> = details
            .iter()
            .flat_map(|d| d.node_ids.iter().cloned())
            .collect();
        let mut expected_covered: std::collections::BTreeSet<String> =
            selected_parts.iter().cloned().collect();
        expected_covered.insert("ab-alt-1".to_string());
        assert_eq!(mapped_nodes, expected_covered);

        let cov = db.catalog_coverage(&item.id).await?;
        assert!(cov.complete());
        assert_eq!(cov.covered, expected_covered);
        assert!(cov.missing.is_empty());

        let persisted_item = db.get_catalog_item(&item.id).await?.unwrap();
        assert_eq!(persisted_item.status, "available");
        assert_eq!(persisted_item.metadata_json, item_manual_meta);

        assert!(db.reserved_import_events(&item.id).await?.is_empty());
        assert_eq!(import_effect_count(&db, &item.id).await?, 11);
        assert!(matches!(
            db.load_import_event(&res7.media_file_id).await?,
            Some(MonarrEvent::FileImported {
                catalog_item_id,
                media_file_id: Some(ref id),
                ref dest_path,
                ..
            }) if catalog_item_id == item.id && id == &res7.media_file_id && dest_path == &expected_dest_7
        ));

        let nodes = db.list_catalog_nodes(&item.id).await?;
        for i in 1..=10 {
            let id = format!("ab-en-{i}");
            let node = nodes.iter().find(|n| n.id == id).unwrap();
            assert_eq!(node.status, NodeStatus::Available);
            assert_eq!(
                node.domain_meta.get("manual_tags"),
                Some(&serde_json::json!([format!("manual-part-{i}")]))
            );
        }
        let persisted_selected_ed = nodes.iter().find(|n| n.id == "ed-en").unwrap();
        assert_eq!(
            persisted_selected_ed.domain_meta,
            selected_edition_node.domain_meta
        );
        let persisted_other_ed = nodes.iter().find(|n| n.id == "ed-es").unwrap();
        assert_eq!(persisted_other_ed.status, other_edition_node.status);
        assert!(!persisted_other_ed.monitored);
        assert_eq!(
            persisted_other_ed.domain_meta,
            other_edition_node.domain_meta
        );
        let persisted_other_part = nodes.iter().find(|n| n.id == "ab-es-1").unwrap();
        assert_eq!(persisted_other_part.status, other_edition_part.status);
        assert!(!persisted_other_part.monitored);
        assert_eq!(
            persisted_other_part.domain_meta,
            other_edition_part.domain_meta
        );

        // Alternate recording and ebook remain completely untouched.
        assert_eq!(std::fs::read(&res_alt.dest_path)?, alt_payload);
        let alt_after = StorageEngine::inspect_file(&res_alt.dest_path)?;
        assert_eq!(alt_after.dev, alt_before.dev);
        assert_eq!(alt_after.ino, alt_before.ino);
        assert!(files.iter().any(|f| f.id == res_alt.media_file_id));

        assert_eq!(std::fs::read(&res_ebook.dest_path)?, ebook_payload);
        let ebook_after = StorageEngine::inspect_file(&res_ebook.dest_path)?;
        assert_eq!(ebook_after.dev, ebook_before.dev);
        assert_eq!(ebook_after.ino, ebook_before.ino);
        assert_eq!(
            db.list_media_files(Some(ebook_item.id.clone()))
                .await?
                .len(),
            1
        );
        assert_eq!(import_effect_count(&db, &ebook_item.id).await?, 1);
        assert!(db.catalog_coverage(&ebook_item.id).await?.complete());

        // Same-name foreign occupant at an unreceipted destination stays held across reopen/replay.
        let foreign_root = root_dir.join("foreign-audiobooks");
        std::fs::create_dir_all(&foreign_root)?;
        let foreign_item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Audiobook,
                title: "Dune".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(foreign_root.clone()),
            })
            .await?;
        let foreign_node = CatalogNode {
            id: "ab-foreign-7".into(),
            catalog_item_id: foreign_item.id.clone(),
            node_kind: CatalogNodeKind::Chapter,
            parent_node_id: None,
            index_number: Some(7),
            secondary_index: None,
            monitored: true,
            title: "Part 7".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&foreign_node).await?;
        let encoded_foreign: String = "ab-foreign-7".bytes().map(|b| format!("{b:02x}")).collect();
        let foreign_dest = foreign_root
            .join("Dune")
            .join(format!("part-{encoded_foreign}"))
            .join("part-07.m4b");
        std::fs::create_dir_all(foreign_dest.parent().unwrap())?;
        let foreign_payload = b"same-name-foreign-occupant-bytes";
        std::fs::write(&foreign_dest, foreign_payload)?;
        let foreign_stat_before = StorageEngine::inspect_file(&foreign_dest)?;

        let mut db = db;
        let mut mgr = mgr;
        for attempt in 0..2 {
            let foreign_err = mgr
                .import_catalog_occurrences(
                    &foreign_item.id,
                    &part7_source,
                    "foreign-fixture",
                    None,
                    &["ab-foreign-7".to_string()],
                )
                .await
                .unwrap_err();
            assert!(matches!(foreign_err, MonarrError::Policy(_)));
            assert_eq!(std::fs::read(&foreign_dest)?, foreign_payload);
            let foreign_stat_after = StorageEngine::inspect_file(&foreign_dest)?;
            assert_eq!(foreign_stat_after.dev, foreign_stat_before.dev);
            assert_eq!(foreign_stat_after.ino, foreign_stat_before.ino);
            assert!(db
                .list_media_files(Some(foreign_item.id.clone()))
                .await?
                .is_empty());
            assert_eq!(import_effect_count(&db, &foreign_item.id).await?, 0);
            if attempt == 0 {
                drop(mgr);
                drop(db);
                db = Database::open(&db_path)?;
                mgr = make_occurrence_mgr(&db)?;
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn comic_six_issue_anthology_process_exit_recovers_and_holds_partial_or_occupied(
    ) -> Result<()> {
        let trade_ids: Vec<String> = (1..=6).map(|i| format!("comic-{i}")).collect();
        let trade_id_refs: Vec<&str> = trade_ids.iter().map(String::as_str).collect();
        if exec_occurrence_exit_child_ids_if_armed(
            MediaKind::Comic,
            "trade-1-6.cbz",
            &trade_id_refs,
            "trade-1-6",
        )
        .await?
        {
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let library_root = root_dir.join("comics");
        std::fs::create_dir_all(&library_root)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Comic,
                title: "Anthology Series".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root.clone()),
            })
            .await?;

        let now = Utc::now();
        for i in 1..=6 {
            db.upsert_catalog_node(&CatalogNode {
                id: format!("comic-{i}"),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Issue,
                parent_node_id: None,
                index_number: Some(i),
                secondary_index: None,
                monitored: true,
                title: format!("Issue #{i}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let trade_source = root_dir.join("trade-1-6.cbz");
        let trade_payload = b"comic-six-issue-anthology-bytes";
        std::fs::write(&trade_source, trade_payload)?;
        std::fs::write(root_dir.join(EXIT_SCOPE_FILE), EXIT_SCOPE_TOKEN)?;
        drop(mgr);
        drop(db);

        run_occurrence_exit_child(
            "comic_six_issue_anthology_process_exit_recovers_and_holds_partial_or_occupied",
            root_dir,
        )
        .await?;

        let encoded_1: String = "comic-1".bytes().map(|b| format!("{b:02x}")).collect();
        let expected_trade_dest = library_root
            .join("Anthology Series")
            .join(format!("part-{encoded_1}"))
            .join("trade-1-6.cbz");
        assert!(expected_trade_dest.exists());
        assert_eq!(std::fs::read(&expected_trade_dest)?, trade_payload);
        let installed_before = StorageEngine::inspect_file(&expected_trade_dest)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());
        assert!(db.catalog_coverage(&item.id).await?.covered.is_empty());
        assert_eq!(db.reserved_import_events(&item.id).await?.len(), 1);
        assert!(
            mgr.has_import_publication(&item.id, None, &trade_source)
                .await?
        );

        // Replay #1: completes the six-issue anthology mapping and event once.
        let res_trade = mgr
            .import_catalog_occurrences(&item.id, &trade_source, "trade-1-6", None, &trade_ids)
            .await?;
        assert_eq!(res_trade.dest_path, expected_trade_dest);
        let installed_after = StorageEngine::inspect_file(&res_trade.dest_path)?;
        assert_eq!(installed_after.dev, installed_before.dev);
        assert_eq!(installed_after.ino, installed_before.ino);
        assert_eq!(std::fs::read(&res_trade.dest_path)?, trade_payload);
        assert!(
            !mgr.has_import_publication(&item.id, None, &trade_source)
                .await?
        );

        // Replay #2 across reopen: stays held with no duplicate mappings or events.
        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let replay2_err = mgr
            .import_catalog_occurrences(&item.id, &trade_source, "trade-1-6", None, &trade_ids)
            .await
            .unwrap_err();
        assert!(matches!(replay2_err, MonarrError::Policy(_)));

        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        let details = db.list_media_file_details_for_item(&item.id).await?;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].media_file_id, res_trade.media_file_id);
        assert_eq!(details[0].node_ids, trade_ids);
        let cov = db.catalog_coverage(&item.id).await?;
        assert!(cov.complete());
        assert_eq!(
            cov.covered,
            trade_ids
                .iter()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        );
        assert_eq!(import_effect_count(&db, &item.id).await?, 1);
        assert!(db.reserved_import_events(&item.id).await?.is_empty());

        // Partial supersede of single issue 3 alone must stay held without dropping issues 1, 2, 4-6.
        let issue3_source = root_dir.join("issue-3.cbz");
        std::fs::write(&issue3_source, b"single-issue-3-bytes")?;
        let partial_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &issue3_source,
                "issue-3",
                None,
                &["comic-3".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(partial_err, MonarrError::Policy(_)));
        assert!(db.catalog_coverage(&item.id).await?.complete());
        assert_eq!(import_effect_count(&db, &item.id).await?, 1);

        // Occupied destination with different bytes stays held.
        db.upsert_catalog_node(&CatalogNode {
            id: "comic-annual-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Issue,
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: Some(1),
            monitored: true,
            title: "Annual #1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let encoded_annual: String = "comic-annual-1"
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect();
        let occupied_dest = library_root
            .join("Anthology Series")
            .join(format!("part-{encoded_annual}"))
            .join("annual-1.cbz");
        std::fs::create_dir_all(occupied_dest.parent().unwrap())?;
        let occupied_bytes = b"occupied-different-annual-bytes";
        std::fs::write(&occupied_dest, occupied_bytes)?;
        let annual_source = root_dir.join("annual-1.cbz");
        std::fs::write(&annual_source, b"incoming-annual-bytes")?;
        let occupied_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &annual_source,
                "annual-1",
                None,
                &["comic-annual-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(occupied_err, MonarrError::Policy(_)));
        assert_eq!(std::fs::read(&occupied_dest)?, occupied_bytes);
        assert_eq!(import_effect_count(&db, &item.id).await?, 1);

        Ok(())
    }

    #[tokio::test]
    async fn comic_single_issue_upgrade_rebinds_approved_grant_and_preserves_siblings() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let (root_dir, db_path, library_root) = (
            dir.path(),
            dir.path().join("monarr.db"),
            dir.path().join("comics"),
        );
        std::fs::create_dir_all(&library_root)?;
        let db = Database::open(&db_path)?;
        seed_cbz_digital_policy(&db, MediaKind::Comic).await?;
        let mgr = make_occurrence_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Comic,
                title: "Single Issue Series".into(),
                year: None,
                external_id: None,
                quality_profile: Some("cbz-hq".into()),
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        let mut initial = Vec::new();
        for i in 1..=6 {
            let nid = format!("comic-{i}");
            db.upsert_catalog_node(&CatalogNode {
                id: nid.clone(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Issue,
                parent_node_id: None,
                index_number: Some(i),
                secondary_index: None,
                monitored: true,
                title: format!("Issue #{i}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            let src = root_dir.join(format!("issue-{i}.cbz"));
            let bytes = build_cbz_with_comic_info(
                "Single Issue Series",
                &i.to_string(),
                &format!("Issue #{i}"),
            );
            std::fs::write(&src, &bytes)?;
            let res = mgr
                .import_catalog_occurrences(&item.id, &src, &format!("issue-{i}"), None, &[nid])
                .await?;
            assert_eq!(res.score, 0);
            let stat = StorageEngine::inspect_file(&res.dest_path)?;
            initial.push((i, res, bytes, stat));
        }
        assert!(db.catalog_coverage(&item.id).await?.complete());
        assert_eq!(import_effect_count(&db, &item.id).await?, 6);

        let target_ids = vec!["comic-3".to_string()];
        let (binding, eval) = grant_approved_cbz_binding(
            &db,
            &item,
            "comic-3",
            "Single Issue Series #3 [CBZ Digital]-GRP",
            "abcdef0123456789abcdef0123456789abcdef01",
        )
        .await?;
        let up_src = root_dir.join("issue-3-digital.cbz");
        std::fs::write(
            &up_src,
            build_cbz_with_comic_info("Single Issue Series", "3", "Issue #3 Digital"),
        )?;
        let upper_hash = Some(binding.info_hash.to_ascii_uppercase());
        let res_up = crate::IMPORT_BINDING
            .scope(
                binding.id.clone(),
                mgr.import_catalog_occurrences(
                    &item.id,
                    &up_src,
                    &binding.release_title,
                    upper_hash.clone(),
                    &target_ids,
                ),
            )
            .await?;
        assert_eq!(
            (res_up.score, res_up.quality_label.as_str()),
            (1250, eval.parsed.quality_label.as_str())
        );

        // First and second reopens: verify five untouched siblings, single active mapping for issue 3,
        // retained superseded history with original identity, and held replay with no extra effects.
        drop(mgr);
        drop(db);
        let retired_third_id = &initial
            .iter()
            .find(|(i, ..)| *i == 3)
            .unwrap()
            .1
            .media_file_id;
        for reopen in 0..2 {
            let db = Database::open(&db_path)?;
            let mgr = make_occurrence_mgr(&db)?;
            if reopen == 1 {
                let replay_err = crate::IMPORT_BINDING
                    .scope(
                        binding.id.clone(),
                        mgr.import_catalog_occurrences(
                            &item.id,
                            &up_src,
                            &binding.release_title,
                            upper_hash.clone(),
                            &target_ids,
                        ),
                    )
                    .await
                    .unwrap_err();
                assert!(matches!(replay_err, MonarrError::Policy(_)));
            }
            let active_files = db.list_media_files(Some(item.id.clone())).await?;
            assert_eq!(active_files.len(), 6);
            let active_ids: HashSet<&str> = active_files.iter().map(|f| f.id.as_str()).collect();
            assert!(active_ids.contains(res_up.media_file_id.as_str()));

            let all_files = db
                .list_media_files_including_superseded(Some(item.id.clone()))
                .await?;
            assert_eq!(all_files.len(), 7);
            for (i, orig_res, orig_bytes, orig_stat) in &initial {
                if *i == 3 {
                    assert!(!active_ids.contains(orig_res.media_file_id.as_str()));
                    let retired = all_files
                        .iter()
                        .find(|f| f.id == orig_res.media_file_id)
                        .expect("retired issue 3 file must remain in superseded history");
                    assert_eq!(retired.path, orig_res.dest_path);
                    assert_eq!(retired.score, 0);
                } else {
                    assert!(active_ids.contains(orig_res.media_file_id.as_str()));
                    assert_eq!(std::fs::read(&orig_res.dest_path)?, *orig_bytes);
                    let after = StorageEngine::inspect_file(&orig_res.dest_path)?;
                    assert_eq!((after.dev, after.ino), (orig_stat.dev, orig_stat.ino));
                }
            }

            let details = db.list_media_file_details_for_item(&item.id).await?;
            let active_third_mappings: Vec<_> = details
                .iter()
                .filter(|d| {
                    d.node_ids == target_ids && active_ids.contains(d.media_file_id.as_str())
                })
                .collect();
            assert_eq!(active_third_mappings.len(), 1);
            assert_eq!(active_third_mappings[0].media_file_id, res_up.media_file_id);
            assert_eq!(
                active_third_mappings[0].quality_json["format"],
                eval.parsed.quality_label
            );
            assert_eq!(
                active_third_mappings[0].custom_formats_json,
                serde_json::json!(["Digital"])
            );

            let retired_third_mappings: Vec<_> = details
                .iter()
                .filter(|d| {
                    d.node_ids == target_ids && !active_ids.contains(d.media_file_id.as_str())
                })
                .collect();
            assert_eq!(retired_third_mappings.len(), 1);
            assert_eq!(retired_third_mappings[0].media_file_id, *retired_third_id);
            assert_eq!(retired_third_mappings[0].node_ids, target_ids);
            assert_eq!(
                retired_third_mappings[0].quality_json,
                serde_json::json!({})
            );

            assert_eq!(import_effect_count(&db, &item.id).await?, 7);
            assert!(db.reserved_import_events(&item.id).await?.is_empty());
            assert!(db.catalog_coverage(&item.id).await?.complete());
        }
        Ok(())
    }

    #[tokio::test]
    async fn manga_chapter_10_and_10_5_translations_process_exit_recovers_once() -> Result<()> {
        if exec_occurrence_exit_child_if_armed(
            MediaKind::Manga,
            "ch10-en-v2.cbz",
            "manga-ch10-en",
            "ch10-en-v2",
        )
        .await?
        {
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let library_root = root_dir.join("manga");
        std::fs::create_dir_all(&library_root)?;

        let db = Database::open(&db_path)?;
        seed_cbz_digital_policy(&db, MediaKind::Manga).await?;
        let mgr = make_occurrence_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Manga,
                title: "Example Manga".into(),
                year: None,
                external_id: None,
                quality_profile: Some("cbz-hq".into()),
                monitored: true,
                root_path: Some(library_root.clone()),
            })
            .await?;

        let now = Utc::now();
        for (id, idx, title, lang) in [
            ("ed-en", 1, "English Translation", "en"),
            ("ed-es", 2, "Spanish Translation", "es"),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Edition,
                parent_node_id: None,
                index_number: Some(idx),
                secondary_index: None,
                monitored: true,
                title: title.into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": lang,
                    "edition_id": id,
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }
        for (id, edition, idx, sec, raw_label, lang) in [
            ("manga-ch10-en", "ed-en", 10, None, "10", "en"),
            ("manga-ch10_5-en", "ed-en", 10, Some(5), "10.5", "en"),
            ("manga-ch10-es", "ed-es", 10, None, "10", "es"),
            ("manga-ch10_5-es", "ed-es", 10, Some(5), "10.5", "es"),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Chapter,
                parent_node_id: Some(edition.into()),
                index_number: Some(idx),
                secondary_index: sec,
                monitored: true,
                title: format!("Chapter {raw_label} ({lang})"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "language": lang,
                    "edition_id": edition,
                    "raw_label": raw_label,
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let import_initial = |filename: &str, bytes: &[u8], node_id: &str| {
            let src = root_dir.join(filename);
            let mgr = mgr.clone();
            let item_id = item.id.clone();
            let node_id = node_id.to_string();
            let bytes = bytes.to_vec();
            let release = filename.to_string();
            async move {
                std::fs::write(&src, &bytes)?;
                mgr.import_catalog_occurrences(&item_id, &src, &release, None, &[node_id])
                    .await
            }
        };

        let res_ch10_en_v1 =
            import_initial("ch10-en-v1.cbz", b"ch10-en-v1-bytes", "manga-ch10-en").await?;
        let res_ch10_5_en =
            import_initial("ch10.5-en.cbr", b"ch10.5-en-bytes", "manga-ch10_5-en").await?;
        let res_ch10_es = import_initial("ch10-es.cbz", b"ch10-es-bytes", "manga-ch10-es").await?;
        let res_ch10_5_es =
            import_initial("ch10.5-es.cbz", b"ch10.5-es-bytes", "manga-ch10_5-es").await?;

        let ch10_5_en_before = StorageEngine::inspect_file(&res_ch10_5_en.dest_path)?;
        let ch10_es_before = StorageEngine::inspect_file(&res_ch10_es.dest_path)?;
        let ch10_5_es_before = StorageEngine::inspect_file(&res_ch10_5_es.dest_path)?;
        assert!(db.catalog_coverage(&item.id).await?.complete());
        assert_eq!(import_effect_count(&db, &item.id).await?, 4);

        // Interrupt upgrade of English chapter 10 alone via real child process exit.
        let ch10_en_v2_src = root_dir.join("ch10-en-v2.cbz");
        let ch10_en_v2_payload = b"ch10-en-v2-revised-bytes";
        std::fs::write(&ch10_en_v2_src, ch10_en_v2_payload)?;
        std::fs::write(root_dir.join(EXIT_SCOPE_FILE), EXIT_SCOPE_TOKEN)?;
        drop(mgr);
        drop(db);

        run_occurrence_exit_child(
            "manga_chapter_10_and_10_5_translations_process_exit_recovers_once",
            root_dir,
        )
        .await?;

        let encoded_10_en: String = "manga-ch10-en"
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect();
        let expected_v2_dest = library_root
            .join("Example Manga")
            .join(format!("part-{encoded_10_en}"))
            .join("ch10-en-v2.cbz");
        assert!(expected_v2_dest.exists());
        assert_eq!(std::fs::read(&expected_v2_dest)?, ch10_en_v2_payload);
        let v2_before = StorageEngine::inspect_file(&expected_v2_dest)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        assert!(
            mgr.has_import_publication(&item.id, None, &ch10_en_v2_src)
                .await?
        );
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 5);
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            4
        );
        assert_eq!(db.reserved_import_events(&item.id).await?.len(), 1);

        // Replay #1: completes English chapter 10 upgrade and supersedes only v1.
        let res_up = mgr
            .import_catalog_occurrences(
                &item.id,
                &ch10_en_v2_src,
                "ch10-en-v2",
                None,
                &["manga-ch10-en".to_string()],
            )
            .await?;
        assert_eq!(res_up.dest_path, expected_v2_dest);
        let v2_after = StorageEngine::inspect_file(&res_up.dest_path)?;
        assert_eq!(v2_after.dev, v2_before.dev);
        assert_eq!(v2_after.ino, v2_before.ino);
        assert!(
            !mgr.has_import_publication(&item.id, None, &ch10_en_v2_src)
                .await?
        );

        // Replay #2 across reopen: stays held with no duplicate mappings or events.
        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let replay2_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &ch10_en_v2_src,
                "ch10-en-v2",
                None,
                &["manga-ch10-en".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(replay2_err, MonarrError::Policy(_)));

        let active_files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(active_files.len(), 4);
        assert!(active_files.iter().any(|f| f.id == res_up.media_file_id));
        assert!(active_files
            .iter()
            .any(|f| f.id == res_ch10_5_en.media_file_id));
        assert!(active_files
            .iter()
            .any(|f| f.id == res_ch10_es.media_file_id));
        assert!(active_files
            .iter()
            .any(|f| f.id == res_ch10_5_es.media_file_id));
        assert!(!active_files
            .iter()
            .any(|f| f.id == res_ch10_en_v1.media_file_id));
        assert_eq!(
            db.list_media_files_including_superseded(Some(item.id.clone()))
                .await?
                .len(),
            5
        );

        // Other translation and 10.5 chapters retain their original file IDs and inodes.
        let ch10_5_en_after = StorageEngine::inspect_file(&res_ch10_5_en.dest_path)?;
        assert_eq!(ch10_5_en_after.dev, ch10_5_en_before.dev);
        assert_eq!(ch10_5_en_after.ino, ch10_5_en_before.ino);
        let ch10_es_after = StorageEngine::inspect_file(&res_ch10_es.dest_path)?;
        assert_eq!(ch10_es_after.dev, ch10_es_before.dev);
        assert_eq!(ch10_es_after.ino, ch10_es_before.ino);
        let ch10_5_es_after = StorageEngine::inspect_file(&res_ch10_5_es.dest_path)?;
        assert_eq!(ch10_5_es_after.dev, ch10_5_es_before.dev);
        assert_eq!(ch10_5_es_after.ino, ch10_5_es_before.ino);

        assert!(db.catalog_coverage(&item.id).await?.complete());
        assert!(db.reserved_import_events(&item.id).await?.is_empty());
        assert_eq!(import_effect_count(&db, &item.id).await?, 5);
        assert!(matches!(
            db.load_import_event(&res_up.media_file_id).await?,
            Some(MonarrEvent::FileImported {
                catalog_item_id,
                media_file_id: Some(ref id),
                ref dest_path,
                is_upgrade: true,
                ..
            }) if catalog_item_id == item.id && id == &res_up.media_file_id && dest_path == &expected_v2_dest
        ));

        // Approved binding grant on replacement (v3) recovers score for manga-ch10-en only.
        let (binding, eval) = grant_approved_cbz_binding(
            &db,
            &item,
            "manga-ch10-en",
            "Example Manga Chapter 10 [CBZ Digital]-GRP",
            "fedcba9876543210fedcba9876543210fedcba98",
        )
        .await?;
        let ch10_en_v3_src = root_dir.join("ch10-en-v3.cbz");
        std::fs::write(
            &ch10_en_v3_src,
            build_cbz_with_comic_info("Example Manga", "10", "Chapter 10 Digital"),
        )?;
        let res_v3 = crate::IMPORT_BINDING
            .scope(
                binding.id.clone(),
                mgr.import_catalog_occurrences(
                    &item.id,
                    &ch10_en_v3_src,
                    &binding.release_title,
                    Some(binding.info_hash.to_ascii_uppercase()),
                    &["manga-ch10-en".to_string()],
                ),
            )
            .await?;
        assert_eq!(
            (res_v3.score, res_v3.quality_label.as_str()),
            (1250, eval.parsed.quality_label.as_str())
        );
        let v3_det = db
            .get_media_file_details(&res_v3.media_file_id)
            .await?
            .unwrap();
        assert_eq!(v3_det.quality_json["format"], eval.parsed.quality_label);
        assert_eq!(v3_det.custom_formats_json, serde_json::json!(["Digital"]));
        assert!(matches!(
            db.load_import_event(&res_v3.media_file_id).await?,
            Some(MonarrEvent::FileImported {
                is_upgrade: true, custom_format_score: Some(250), quality_label: Some(ref ql), ..
            }) if ql == &eval.parsed.quality_label
        ));
        let final_files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(final_files.len(), 4);
        for (untouched, prev) in [
            (&res_ch10_5_en, &ch10_5_en_before),
            (&res_ch10_es, &ch10_es_before),
            (&res_ch10_5_es, &ch10_5_es_before),
        ] {
            assert!(final_files.iter().any(|f| f.id == untouched.media_file_id));
            assert_eq!(
                db.get_media_file_details(&untouched.media_file_id)
                    .await?
                    .unwrap()
                    .quality_json,
                serde_json::json!({})
            );
            let st = StorageEngine::inspect_file(&untouched.dest_path)?;
            assert_eq!((st.dev, st.ino), (prev.dev, prev.ino));
        }

        Ok(())
    }

    #[tokio::test]
    async fn manga_chapter_with_missing_parent_edition_is_rejected_without_import() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let library_root = root_dir.join("manga");
        std::fs::create_dir_all(&library_root)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Manga,
                title: "Example Manga".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        db.upsert_catalog_node(&CatalogNode {
            id: "manga-ch1-en".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Chapter,
            parent_node_id: Some("ed-missing".into()),
            index_number: Some(1),
            secondary_index: None,
            monitored: true,
            title: "Chapter 1 (en)".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "language": "en",
                "edition_id": "ed-missing",
                "raw_label": "1",
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let source = root_dir.join("ch1-en.cbz");
        std::fs::write(&source, b"manga-ch1-en-bytes")?;

        let err = mgr
            .import_catalog_occurrences(
                &item.id,
                &source,
                "ch1-en",
                None,
                &["manga-ch1-en".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MonarrError::Policy(ref msg)
                if msg.contains("missing parent node 'ed-missing' for node 'manga-ch1-en'")
        ));
        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());
        assert_eq!(import_effect_count(&db, &item.id).await?, 0);
        assert!(!mgr.has_import_publication(&item.id, None, &source).await?);

        Ok(())
    }

    #[tokio::test]
    async fn music_multidisc_same_recording_upgrade_process_exit_preserves_seed_and_other_occurrence(
    ) -> Result<()> {
        if exec_occurrence_exit_child_if_armed(
            MediaKind::Music,
            "upgrade-d1/track1.flac",
            "music-d1-1",
            "upgrade-d1",
        )
        .await?
        {
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Same Recording Album".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root.clone()),
            })
            .await?;

        let now = Utc::now();
        for (id, node_kind, parent_node_id, index_number, monitored, title, domain_meta) in [
            (
                "ed-d1",
                CatalogNodeKind::Edition,
                None,
                Some(1),
                true,
                "Disc 1",
                serde_json::json!({"language": "en", "edition_id": "ed-d1", "disc": 1}),
            ),
            (
                "music-d1-1",
                CatalogNodeKind::Track,
                Some("ed-d1".to_string()),
                Some(1),
                true,
                "Same Recording",
                serde_json::json!({"language": "en", "edition_id": "ed-d1", "disc": 1}),
            ),
            (
                "ed-d2",
                CatalogNodeKind::Edition,
                None,
                Some(2),
                true,
                "Disc 2",
                serde_json::json!({"language": "en", "edition_id": "ed-d2", "disc": 2}),
            ),
            (
                "music-d2-1",
                CatalogNodeKind::Track,
                Some("ed-d2".to_string()),
                Some(1),
                true,
                "Same Recording",
                serde_json::json!({"language": "en", "edition_id": "ed-d2", "disc": 2}),
            ),
            (
                "ed-wrong",
                CatalogNodeKind::Edition,
                None,
                Some(3),
                false,
                "Wrong Edition",
                serde_json::json!({"language": "jp", "edition_id": "ed-wrong"}),
            ),
            (
                "music-wrong-1",
                CatalogNodeKind::Track,
                Some("ed-wrong".to_string()),
                Some(1),
                false,
                "Same Recording",
                serde_json::json!({"language": "jp", "edition_id": "ed-wrong"}),
            ),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                node_kind,
                parent_node_id,
                index_number,
                secondary_index: None,
                monitored,
                title: title.into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta,
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let old_seed_d1 = root_dir.join("seed-d1").join("track1.flac");
        let old_payload_d1 = b"old-d1-seed-bytes";
        std::fs::create_dir_all(old_seed_d1.parent().unwrap())?;
        std::fs::write(&old_seed_d1, old_payload_d1)?;
        let old_seed_id = StorageEngine::inspect_file(&old_seed_d1)?;

        let seed_d2 = root_dir.join("seed-d2").join("track1.flac");
        let payload_d2 = b"d2-recording-bytes";
        std::fs::create_dir_all(seed_d2.parent().unwrap())?;
        std::fs::write(&seed_d2, payload_d2)?;
        let seed_d2_id = StorageEngine::inspect_file(&seed_d2)?;

        let res_d1_old = mgr
            .import_catalog_occurrences(
                &item.id,
                &old_seed_d1,
                "initial-d1",
                None,
                &["music-d1-1".to_string()],
            )
            .await?;
        let res_d2 = mgr
            .import_catalog_occurrences(
                &item.id,
                &seed_d2,
                "initial-d2",
                None,
                &["music-d2-1".to_string()],
            )
            .await?;
        let dest_d2_before = StorageEngine::inspect_file(&res_d2.dest_path)?;

        let cov_before = db.catalog_coverage(&item.id).await?;
        assert!(cov_before.complete());
        assert_eq!(
            cov_before.covered,
            std::collections::BTreeSet::from(["music-d1-1".to_string(), "music-d2-1".to_string(),])
        );
        assert!(cov_before.missing.is_empty());
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "available"
        );
        let nodes_before = db.list_catalog_nodes(&item.id).await?;
        assert!(nodes_before
            .iter()
            .any(|n| n.id == "music-d1-1" && n.status == NodeStatus::Available));
        assert!(nodes_before
            .iter()
            .any(|n| n.id == "music-d2-1" && n.status == NodeStatus::Available));
        assert!(nodes_before
            .iter()
            .any(|n| n.id == "music-wrong-1" && !n.monitored && n.status == NodeStatus::Wanted));
        assert!(nodes_before
            .iter()
            .any(|n| n.id == "ed-wrong" && !n.monitored && n.status == NodeStatus::Wanted));
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);

        // Wrong edition must reject without publication.
        let wrong_ed_src = root_dir.join("wrong-ed").join("track1.flac");
        std::fs::create_dir_all(wrong_ed_src.parent().unwrap())?;
        std::fs::write(&wrong_ed_src, b"wrong-edition-bytes")?;
        let wrong_ed_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &wrong_ed_src,
                "wrong-ed",
                None,
                &["music-wrong-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(wrong_ed_err, MonarrError::Policy(_)));
        assert!(
            !mgr.has_import_publication(&item.id, None, &wrong_ed_src)
                .await?
        );
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);
        assert_eq!(
            db.list_media_files_including_superseded(Some(item.id.clone()))
                .await?
                .len(),
            2
        );

        // Interrupt upgrade of music-d1-1 after import_file_core via real child process exit.
        let upgrade_src = root_dir.join("upgrade-d1").join("track1.flac");
        let upgrade_payload = b"upgraded-d1-24bit-bytes";
        std::fs::create_dir_all(upgrade_src.parent().unwrap())?;
        std::fs::write(&upgrade_src, upgrade_payload)?;
        std::fs::write(root_dir.join(EXIT_SCOPE_FILE), EXIT_SCOPE_TOKEN)?;
        drop(mgr);
        drop(db);

        run_occurrence_exit_child(
            "music_multidisc_same_recording_upgrade_process_exit_preserves_seed_and_other_occurrence",
            root_dir,
        )
        .await?;

        let encoded_d1: String = "music-d1-1".bytes().map(|b| format!("{b:02x}")).collect();
        let expected_upgrade_dest = library_root
            .join("Same Recording Album")
            .join(format!("part-{encoded_d1}"))
            .join("track1 [2].flac");
        assert!(expected_upgrade_dest.exists());
        assert_eq!(std::fs::read(&expected_upgrade_dest)?, upgrade_payload);
        let upgrade_before = StorageEngine::inspect_file(&expected_upgrade_dest)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        assert!(
            mgr.has_import_publication(&item.id, None, &upgrade_src)
                .await?
        );
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 3);
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            2
        );
        assert_eq!(db.reserved_import_events(&item.id).await?.len(), 1);

        // Changed selected occurrence on replay must reject without publication.
        let changed_occ_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &upgrade_src,
                "upgrade-d1",
                None,
                &["music-d2-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(changed_occ_err, MonarrError::Policy(_)));
        assert!(
            mgr.has_import_publication(&item.id, None, &upgrade_src)
                .await?
        );
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            2
        );

        // Replay with the original selected occurrence completes the upgrade once.
        let res_up = mgr
            .import_catalog_occurrences(
                &item.id,
                &upgrade_src,
                "upgrade-d1",
                None,
                &["music-d1-1".to_string()],
            )
            .await?;
        assert_eq!(res_up.dest_path, expected_upgrade_dest);
        let upgrade_after = StorageEngine::inspect_file(&res_up.dest_path)?;
        assert_eq!(upgrade_after.dev, upgrade_before.dev);
        assert_eq!(upgrade_after.ino, upgrade_before.ino);
        assert_eq!(std::fs::read(&res_up.dest_path)?, upgrade_payload);
        assert!(
            !mgr.has_import_publication(&item.id, None, &upgrade_src)
                .await?
        );

        // Reopen DB and verify duplicate replay stays held without duplicating files or mappings.
        drop(mgr);
        drop(db);
        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let replay2_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &upgrade_src,
                "upgrade-d1",
                None,
                &["music-d1-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(replay2_err, MonarrError::Policy(_)));

        let active_files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(active_files.len(), 2);
        assert!(active_files.iter().any(|f| f.id == res_up.media_file_id));
        assert!(active_files.iter().any(|f| f.id == res_d2.media_file_id));
        assert!(!active_files
            .iter()
            .any(|f| f.id == res_d1_old.media_file_id));

        assert_eq!(
            db.list_media_files_including_superseded(Some(item.id.clone()))
                .await?
                .len(),
            3
        );

        let details = db.list_media_file_details_for_item(&item.id).await?;
        let up_det = details
            .iter()
            .find(|d| d.media_file_id == res_up.media_file_id)
            .unwrap();
        assert_eq!(up_det.node_ids, vec!["music-d1-1".to_string()]);
        assert_eq!(
            up_det.original_file_path.as_deref(),
            Some(upgrade_src.to_string_lossy().as_ref())
        );

        let d2_det = details
            .iter()
            .find(|d| d.media_file_id == res_d2.media_file_id)
            .unwrap();
        assert_eq!(d2_det.node_ids, vec!["music-d2-1".to_string()]);
        assert_eq!(
            d2_det.original_file_path.as_deref(),
            Some(seed_d2.to_string_lossy().as_ref())
        );

        let cov = db.catalog_coverage(&item.id).await?;
        assert!(cov.complete());
        assert_eq!(
            cov.covered,
            std::collections::BTreeSet::from(["music-d1-1".to_string(), "music-d2-1".to_string(),])
        );
        assert!(cov.missing.is_empty());
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "available"
        );
        let nodes_after = db.list_catalog_nodes(&item.id).await?;
        assert!(nodes_after
            .iter()
            .any(|n| n.id == "music-d1-1" && n.status == NodeStatus::Available));
        assert!(nodes_after
            .iter()
            .any(|n| n.id == "music-d2-1" && n.status == NodeStatus::Available));
        assert!(nodes_after
            .iter()
            .any(|n| n.id == "music-wrong-1" && !n.monitored && n.status == NodeStatus::Wanted));
        assert!(nodes_after
            .iter()
            .any(|n| n.id == "ed-wrong" && !n.monitored && n.status == NodeStatus::Wanted));

        // Old source seed and other occurrence remain completely unchanged.
        assert_eq!(std::fs::read(&old_seed_d1)?, old_payload_d1);
        let old_seed_after = StorageEngine::inspect_file(&old_seed_d1)?;
        assert_eq!(old_seed_after.dev, old_seed_id.dev);
        assert_eq!(old_seed_after.ino, old_seed_id.ino);

        assert_eq!(std::fs::read(&seed_d2)?, payload_d2);
        let seed_d2_after = StorageEngine::inspect_file(&seed_d2)?;
        assert_eq!(seed_d2_after.dev, seed_d2_id.dev);
        assert_eq!(seed_d2_after.ino, seed_d2_id.ino);

        assert_eq!(std::fs::read(&res_d2.dest_path)?, payload_d2);
        let dest_d2_after = StorageEngine::inspect_file(&res_d2.dest_path)?;
        assert_eq!(dest_d2_after.dev, dest_d2_before.dev);
        assert_eq!(dest_d2_after.ino, dest_d2_before.ino);

        assert!(db.reserved_import_events(&item.id).await?.is_empty());
        assert_eq!(import_effect_count(&db, &item.id).await?, 3);
        assert!(matches!(
            db.load_import_event(&res_up.media_file_id).await?,
            Some(MonarrEvent::FileImported {
                catalog_item_id,
                media_file_id: Some(ref id),
                ref dest_path,
                is_upgrade: true,
                ..
            }) if catalog_item_id == item.id && id == &res_up.media_file_id && dest_path == &expected_upgrade_dest
        ));

        Ok(())
    }

    #[tokio::test]
    async fn music_multidisc_same_occurrence_upgrade_distinct_filename_preserves_other_occurrence(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr(&db)?;
        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Same Recording Album".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root.clone()),
            })
            .await?;

        let now = Utc::now();
        for (id, node_kind, parent_node_id, index_number, monitored, title, domain_meta) in [
            (
                "ed-d1",
                CatalogNodeKind::Edition,
                None,
                Some(1),
                true,
                "Disc 1",
                serde_json::json!({"language": "en", "edition_id": "ed-d1", "disc": 1}),
            ),
            (
                "music-d1-1",
                CatalogNodeKind::Track,
                Some("ed-d1".to_string()),
                Some(1),
                true,
                "Same Recording",
                serde_json::json!({"language": "en", "edition_id": "ed-d1", "disc": 1}),
            ),
            (
                "ed-d2",
                CatalogNodeKind::Edition,
                None,
                Some(2),
                true,
                "Disc 2",
                serde_json::json!({"language": "en", "edition_id": "ed-d2", "disc": 2}),
            ),
            (
                "music-d2-1",
                CatalogNodeKind::Track,
                Some("ed-d2".to_string()),
                Some(1),
                true,
                "Same Recording",
                serde_json::json!({"language": "en", "edition_id": "ed-d2", "disc": 2}),
            ),
            (
                "ed-wrong",
                CatalogNodeKind::Edition,
                None,
                Some(3),
                false,
                "Wrong Edition",
                serde_json::json!({"language": "jp", "edition_id": "ed-wrong"}),
            ),
            (
                "music-wrong-1",
                CatalogNodeKind::Track,
                Some("ed-wrong".to_string()),
                Some(1),
                false,
                "Same Recording",
                serde_json::json!({"language": "jp", "edition_id": "ed-wrong"}),
            ),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                node_kind,
                parent_node_id,
                index_number,
                secondary_index: None,
                monitored,
                title: title.into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta,
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let old_seed_d1 = root_dir.join("seed-d1").join("track1.flac");
        let old_payload_d1 = b"old-d1-seed-bytes";
        std::fs::create_dir_all(old_seed_d1.parent().unwrap())?;
        std::fs::write(&old_seed_d1, old_payload_d1)?;
        let old_seed_id = StorageEngine::inspect_file(&old_seed_d1)?;

        let seed_d2 = root_dir.join("seed-d2").join("track1.flac");
        let payload_d2 = b"d2-recording-bytes";
        std::fs::create_dir_all(seed_d2.parent().unwrap())?;
        std::fs::write(&seed_d2, payload_d2)?;
        let seed_d2_id = StorageEngine::inspect_file(&seed_d2)?;

        let res_d1_old = mgr
            .import_catalog_occurrences(
                &item.id,
                &old_seed_d1,
                "initial-d1",
                None,
                &["music-d1-1".to_string()],
            )
            .await?;
        let res_d2 = mgr
            .import_catalog_occurrences(
                &item.id,
                &seed_d2,
                "initial-d2",
                None,
                &["music-d2-1".to_string()],
            )
            .await?;
        let dest_d2_before = StorageEngine::inspect_file(&res_d2.dest_path)?;

        let cov_before = db.catalog_coverage(&item.id).await?;
        assert!(cov_before.complete());
        assert_eq!(
            cov_before.covered,
            std::collections::BTreeSet::from(["music-d1-1".to_string(), "music-d2-1".to_string(),])
        );
        assert!(cov_before.missing.is_empty());

        // Upgrade the same occurrence with a distinct better filename.
        let upgrade_src = root_dir.join("upgrade-d1").join("track1-24bit.flac");
        let upgrade_payload = b"upgraded-d1-24bit-distinct-filename-bytes";
        std::fs::create_dir_all(upgrade_src.parent().unwrap())?;
        std::fs::write(&upgrade_src, upgrade_payload)?;

        let res_up = mgr
            .import_catalog_occurrences(
                &item.id,
                &upgrade_src,
                "upgrade-d1-24bit",
                None,
                &["music-d1-1".to_string()],
            )
            .await?;

        let encoded_d1: String = "music-d1-1".bytes().map(|b| format!("{b:02x}")).collect();
        let expected_upgrade_dest = library_root
            .join("Same Recording Album")
            .join(format!("part-{encoded_d1}"))
            .join("track1-24bit.flac");
        assert_eq!(res_up.dest_path, expected_upgrade_dest);
        assert!(expected_upgrade_dest.exists());
        assert_eq!(std::fs::read(&expected_upgrade_dest)?, upgrade_payload);

        let active_files = db.list_media_files(Some(item.id.clone())).await?;
        assert_eq!(active_files.len(), 2);
        assert!(active_files.iter().any(|f| f.id == res_up.media_file_id));
        assert!(active_files.iter().any(|f| f.id == res_d2.media_file_id));
        assert!(!active_files
            .iter()
            .any(|f| f.id == res_d1_old.media_file_id));
        assert_eq!(
            db.list_media_files_including_superseded(Some(item.id.clone()))
                .await?
                .len(),
            3
        );

        let cov_after = db.catalog_coverage(&item.id).await?;
        assert!(cov_after.complete());
        assert_eq!(
            cov_after.covered,
            std::collections::BTreeSet::from(["music-d1-1".to_string(), "music-d2-1".to_string(),])
        );
        assert!(cov_after.missing.is_empty());
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "available"
        );

        let nodes_after = db.list_catalog_nodes(&item.id).await?;
        assert!(nodes_after
            .iter()
            .any(|n| n.id == "music-d1-1" && n.status == NodeStatus::Available));
        assert!(nodes_after
            .iter()
            .any(|n| n.id == "music-d2-1" && n.status == NodeStatus::Available));
        assert!(nodes_after
            .iter()
            .any(|n| n.id == "music-wrong-1" && !n.monitored && n.status == NodeStatus::Wanted));

        // Duplicate replay of the distinct-filename upgrade stays held.
        let dup_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &upgrade_src,
                "upgrade-d1-24bit",
                None,
                &["music-d1-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(dup_err, MonarrError::Policy(_)));
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);

        // Old seed and other occurrence remain unchanged.
        assert_eq!(std::fs::read(&old_seed_d1)?, old_payload_d1);
        let old_seed_after = StorageEngine::inspect_file(&old_seed_d1)?;
        assert_eq!(old_seed_after.dev, old_seed_id.dev);
        assert_eq!(old_seed_after.ino, old_seed_id.ino);

        assert_eq!(std::fs::read(&seed_d2)?, payload_d2);
        let seed_d2_after = StorageEngine::inspect_file(&seed_d2)?;
        assert_eq!(seed_d2_after.dev, seed_d2_id.dev);
        assert_eq!(seed_d2_after.ino, seed_d2_id.ino);

        assert_eq!(std::fs::read(&res_d2.dest_path)?, payload_d2);
        let dest_d2_after = StorageEngine::inspect_file(&res_d2.dest_path)?;
        assert_eq!(dest_d2_after.dev, dest_d2_before.dev);
        assert_eq!(dest_d2_after.ino, dest_d2_before.ino);

        assert_eq!(import_effect_count(&db, &item.id).await?, 3);
        assert!(matches!(
            db.load_import_event(&res_up.media_file_id).await?,
            Some(MonarrEvent::FileImported {
                catalog_item_id,
                media_file_id: Some(ref id),
                ref dest_path,
                is_upgrade: true,
                ..
            }) if catalog_item_id == item.id && id == &res_up.media_file_id && dest_path == &expected_upgrade_dest
        ));

        Ok(())
    }

    fn build_tagged_flac(tags: &[(&str, &str)]) -> Vec<u8> {
        const SILENCE: &[u8] = b"fLaC\x80\0\0\"\x02@\x02@\0\0\r\0\0\r\x01\xf4\0\xf0\0\0\x01\x90\
            kC\x1b\xf2\xda|\x93\x12\xb3\xe5\xc2\x1eg\xf6Y\x1b\xff\xf8t\x08\0\x01\x8f$\0\0\0}_";
        let mut bytes = SILENCE.to_vec();
        if tags.is_empty() {
            return bytes;
        }
        bytes[4] = 0;
        let mut comment_block = Vec::new();
        comment_block.extend_from_slice(&0u32.to_le_bytes());
        comment_block.extend_from_slice(&(tags.len() as u32).to_le_bytes());
        for (k, v) in tags {
            let entry = format!("{k}={v}");
            comment_block.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            comment_block.extend_from_slice(entry.as_bytes());
        }
        let len = comment_block.len() as u32;
        let header = [
            0x84,
            ((len >> 16) & 0xff) as u8,
            ((len >> 8) & 0xff) as u8,
            (len & 0xff) as u8,
        ];
        bytes.splice(42..42, header.into_iter().chain(comment_block));
        bytes
    }

    #[tokio::test]
    async fn musicbrainz_flac_exact_match_and_disc_positions_import_cleanly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let mgr = make_occurrence_mgr(&db)?;
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Double Album".into(),
                year: None,
                external_id: Some("musicbrainz_artist:art-1".into()),
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        let release_id = "11111111-1111-1111-1111-111111111111";
        let rec_d1_2 = "22222222-2222-2222-2222-222222222222";
        let rt_d1_2 = "33333333-3333-3333-3333-333333333333";
        let rec_d2_1 = "44444444-4444-4444-4444-444444444444";
        let rt_d2_1 = "55555555-5555-5555-5555-555555555555";
        db.upsert_catalog_node(&CatalogNode {
            id: "ed-main".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "Main 2CD Edition".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "foreign_release_id": release_id,
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        for (id, track, disc, rec, ftrack) in [
            ("track-d1-2", 2, 1, rec_d1_2, rt_d1_2),
            ("track-d2-1", 1, 2, rec_d2_1, rt_d2_1),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Track,
                parent_node_id: Some("ed-main".into()),
                index_number: Some(track),
                secondary_index: Some(disc),
                monitored: true,
                title: format!("Track {disc}-{track}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "provider": "musicbrainz",
                    "edition_id": "ed-main",
                    "recording_id": rec,
                    "foreign_track_id": ftrack,
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        // Wrong disc position must be rejected before publication.
        let wrong_disc_src = root_dir.join("01 - Track.flac");
        std::fs::write(
            &wrong_disc_src,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", rec_d2_1),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", rt_d2_1),
            ]),
        )?;
        assert!(monarr_probe::flac_track_tags(&wrong_disc_src)?.is_some());
        let disc_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &wrong_disc_src,
                "wrong-disc",
                Some("hash-wrong-disc".into()),
                &["track-d2-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            disc_err,
            MonarrError::Policy(ref msg)
                if msg.contains("FLAC disc number 1 conflicts with expected 2")
        ));
        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());

        // Exact matches for Disc 1 Track 2 and Disc 2 Track 1 succeed.
        let d1_src = root_dir.join("02 - Disc 1.flac");
        std::fs::write(
            &d1_src,
            build_tagged_flac(&[
                ("TRACKNUMBER", "2"),
                ("DISCNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", rec_d1_2),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", rt_d1_2),
            ]),
        )?;
        assert!(monarr_probe::flac_track_tags(&d1_src)?.is_some());
        mgr.import_catalog_occurrences(
            &item.id,
            &d1_src,
            "d1-t2",
            Some("hash-d1-t2".into()),
            &["track-d1-2".to_string()],
        )
        .await?;

        let d2_src = root_dir.join("01 - Disc 2.flac");
        std::fs::write(
            &d2_src,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "2"),
                ("MUSICBRAINZ_TRACKID", rec_d2_1),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", rt_d2_1),
            ]),
        )?;
        assert!(monarr_probe::flac_track_tags(&d2_src)?.is_some());
        mgr.import_catalog_occurrences(
            &item.id,
            &d2_src,
            "d2-t1",
            Some("hash-d2-t1".into()),
            &["track-d2-1".to_string()],
        )
        .await?;

        let cov = db.catalog_coverage(&item.id).await?;
        assert!(cov.complete());
        assert_eq!(import_effect_count(&db, &item.id).await?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn musicbrainz_flac_rejects_wrong_edition_reused_recording_and_local_id_confusion(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let mgr = make_occurrence_mgr(&db)?;
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Edition Bound Album".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        let us_release_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let jp_release_id = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
        let shared_recording_id = "cccccccc-cccc-cccc-cccc-cccccccccccc";
        let us_track_id = "dddddddd-dddd-dddd-dddd-dddddddddddd";
        let jp_track_id = "eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee";

        db.upsert_catalog_node(&CatalogNode {
            id: "ed-us".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "US Edition".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "foreign_release_id": us_release_id,
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "track-us-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: Some("ed-us".into()),
            index_number: Some(1),
            secondary_index: Some(1),
            monitored: true,
            title: "Shared Recording".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "edition_id": "ed-us",
                "recording_id": shared_recording_id,
                "foreign_track_id": us_track_id,
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        // Right filename, same recording_id, same track/disc, but wrong edition release_id.
        let wrong_edition_src = root_dir.join("01 - Shared Recording.flac");
        std::fs::write(
            &wrong_edition_src,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", shared_recording_id),
                ("MUSICBRAINZ_ALBUMID", jp_release_id),
                ("MUSICBRAINZ_RELEASETRACKID", jp_track_id),
            ]),
        )?;
        assert!(monarr_probe::flac_track_tags(&wrong_edition_src)?.is_some());
        let err = mgr
            .import_catalog_occurrences(
                &item.id,
                &wrong_edition_src,
                "wrong-edition",
                Some("hash-wrong-ed".into()),
                &["track-us-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            MonarrError::Policy(ref msg)
                if msg.contains("FLAC release_id") && msg.contains("conflicts with expected")
        ));

        // Local node IDs in MusicBrainz tags must never match remote foreign IDs.
        let local_id_src = root_dir.join("01 - Local Id.flac");
        std::fs::write(
            &local_id_src,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", shared_recording_id),
                ("MUSICBRAINZ_ALBUMID", "ed-us"),
                ("MUSICBRAINZ_RELEASETRACKID", "track-us-1"),
            ]),
        )?;
        assert!(monarr_probe::flac_track_tags(&local_id_src)?.is_none());
        let local_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &local_id_src,
                "local-id",
                None,
                &["track-us-1".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            local_err,
            MonarrError::Policy(ref msg)
                if msg.contains("FLAC track metadata missing, malformed, or unreadable")
        ));

        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());
        assert!(db
            .list_media_file_details_for_item(&item.id)
            .await?
            .is_empty());
        assert_eq!(import_effect_count(&db, &item.id).await?, 0);
        assert!(
            !mgr.has_import_publication(&item.id, Some("hash-wrong-ed"), &wrong_edition_src)
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn musicbrainz_flac_rejects_absent_tags_and_missing_evidence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let mgr = make_occurrence_mgr(&db)?;
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Absent Evidence Album".into(),
                year: None,
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let now = Utc::now();
        let release_id = "12121212-1212-1212-1212-121212121212";
        let recording_id = "34343434-3434-3434-3434-343434343434";
        let recording_id_2 = "78787878-7878-7878-7878-787878787878";
        let track_id = "56565656-5656-5656-5656-565656565656";

        db.upsert_catalog_node(&CatalogNode {
            id: "ed-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Edition,
            parent_node_id: None,
            index_number: None,
            secondary_index: None,
            monitored: true,
            title: "Edition 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "foreign_release_id": release_id,
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "track-full".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: Some("ed-1".into()),
            index_number: Some(1),
            secondary_index: Some(1),
            monitored: true,
            title: "Track 1".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "edition_id": "ed-1",
                "recording_id": recording_id,
                "foreign_track_id": track_id,
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_node(&CatalogNode {
            id: "track-incomplete-meta".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Track,
            parent_node_id: Some("ed-1".into()),
            index_number: Some(2),
            secondary_index: Some(1),
            monitored: true,
            title: "Track 2".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({
                "provider": "musicbrainz",
                "edition_id": "ed-1",
                "recording_id": recording_id_2,
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;

        let non_flac = root_dir.join("non-flac.flac");
        std::fs::write(&non_flac, b"not-a-real-flac")?;
        let tagless_flac = root_dir.join("tagless.flac");
        std::fs::write(&tagless_flac, build_tagged_flac(&[]))?;
        let missing_release_flac = root_dir.join("missing-release.flac");
        std::fs::write(
            &missing_release_flac,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", recording_id),
                ("MUSICBRAINZ_RELEASETRACKID", track_id),
            ]),
        )?;
        let missing_disc_flac = root_dir.join("missing-disc.flac");
        std::fs::write(
            &missing_disc_flac,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", recording_id),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", track_id),
            ]),
        )?;

        for (idx, (path, expect_probe, expected_reason)) in [
            (
                &non_flac,
                false,
                "FLAC stream failed structural probe verification before import",
            ),
            (&tagless_flac, true, "FLAC missing required track number 1"),
            (
                &missing_release_flac,
                true,
                "FLAC missing required release_id",
            ),
            (
                &missing_disc_flac,
                true,
                "FLAC missing required disc number 1",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(monarr_probe::flac_track_tags(path)?.is_some(), expect_probe);
            let hash = format!("hash-absent-{idx}");
            let err = mgr
                .import_catalog_occurrences(
                    &item.id,
                    path,
                    "absent-case",
                    Some(hash.clone()),
                    &["track-full".to_string()],
                )
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                MonarrError::Policy(ref msg) if msg.contains(expected_reason)
            ));
            assert!(
                !mgr.has_import_publication(&item.id, Some(&hash), path)
                    .await?
            );
        }

        // Provider-qualified automatic acquisition rejects absent foreign_track_id on catalog node.
        let incomplete_src = root_dir.join("02 - Incomplete Meta.flac");
        std::fs::write(
            &incomplete_src,
            build_tagged_flac(&[
                ("TRACKNUMBER", "2"),
                ("DISCNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", recording_id_2),
                ("MUSICBRAINZ_ALBUMID", release_id),
            ]),
        )?;
        assert!(monarr_probe::flac_track_tags(&incomplete_src)?.is_some());
        let meta_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &incomplete_src,
                "incomplete-meta",
                Some("hash-incomplete-meta".into()),
                &["track-incomplete-meta".to_string()],
            )
            .await
            .unwrap_err();
        assert!(matches!(
            meta_err,
            MonarrError::Policy(ref msg)
                if msg.contains("catalog node missing required release_track_id")
        ));

        assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());
        assert_eq!(import_effect_count(&db, &item.id).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn music_multidisc_approved_binding_recovers_per_track_score_and_rejects_wrong_grants(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db = Database::open(&root_dir.join("monarr.db"))?;
        let mgr = make_occurrence_mgr(&db)?;
        let library_root = root_dir.join("music");
        std::fs::create_dir_all(&library_root)?;

        let now = Utc::now();
        let cf_specs = vec![monarr_scoring::CustomFormatSpecification {
            name: "24bit".into(),
            negate: false,
            required: true,
            spec: monarr_scoring::CustomFormatSpecKind::ReleaseTitle {
                pattern: r"\b24bit\b".into(),
            },
        }];
        db.upsert_custom_format(&monarr_db::CustomFormatRow {
            id: "cf:24bit".into(),
            name: "24bit".into(),
            kind: MediaKind::Music,
            include_when_renaming: true,
            specs_json: serde_json::to_value(&cf_specs)
                .expect("serialize test custom format specs"),
            updated_at: now,
        })
        .await?;
        let mut qp = monarr_scoring::ArrQualityProfile::preset("lossless-flac", MediaKind::Music);
        qp.id = "music:lossless-flac".into();
        qp.name = "lossless-flac".into();
        qp.format_scores.insert("24bit".into(), 250);
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: qp.id.clone(),
            name: qp.name.clone(),
            kind: MediaKind::Music,
            source_app: None,
            profile_json: serde_json::to_value(&qp).expect("serialize test quality profile"),
            updated_at: now,
        })
        .await?;

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Music,
                title: "Double Album".into(),
                year: None,
                external_id: None,
                quality_profile: Some("lossless-flac".into()),
                monitored: true,
                root_path: Some(library_root),
            })
            .await?;

        let release_id = "11111111-1111-1111-1111-111111111111";
        let other_release_id = "88888888-8888-8888-8888-888888888888";
        let rec_d1 = "22222222-2222-2222-2222-222222222222";
        let rt_d1 = "33333333-3333-3333-3333-333333333333";
        let rec_d2 = "44444444-4444-4444-4444-444444444444";
        let rt_d2 = "55555555-5555-5555-5555-555555555555";
        let rec_d3 = "66666666-6666-6666-6666-666666666666";
        let rt_d3 = "77777777-7777-7777-7777-777777777777";

        for (ed_id, ed_title, ed_release_id) in [
            ("ed-main", "Main 2CD Edition", release_id),
            ("ed-other", "Other Edition", other_release_id),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: ed_id.into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Edition,
                parent_node_id: None,
                index_number: None,
                secondary_index: None,
                monitored: true,
                title: ed_title.into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "provider": "musicbrainz",
                    "foreign_release_id": ed_release_id,
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        for (id, edition_id, track, disc, rec, ftrack) in [
            ("track-d1-2", "ed-main", 2, 1, rec_d1, rt_d1),
            ("track-d2-1", "ed-main", 1, 2, rec_d2, rt_d2),
            ("track-d3-1", "ed-other", 1, 3, rec_d3, rt_d3),
        ] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Track,
                parent_node_id: Some(edition_id.into()),
                index_number: Some(track),
                secondary_index: Some(disc),
                monitored: true,
                title: format!("Track {disc}-{track}"),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({
                    "provider": "musicbrainz",
                    "edition_id": edition_id,
                    "recording_id": rec,
                    "foreign_track_id": ftrack,
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        // Initial standalone MP3 imports remain unbound (0 / Unknown-Unknown).
        for (nid, fname) in [("track-d1-2", "d1.mp3"), ("track-d2-1", "d2.mp3")] {
            let mp3 = root_dir.join(fname);
            std::fs::write(&mp3, format!("mp3-bytes-{nid}"))?;
            let res = mgr
                .import_catalog_occurrences(&item.id, &mp3, "initial-mp3", None, &[nid.into()])
                .await?;
            assert_eq!(res.score, 0);
            assert_eq!(res.quality_label, "Unknown-Unknown");
        }

        let nodes = db.list_catalog_nodes(&item.id).await?;
        let target_ids = vec!["track-d1-2".to_string(), "track-d2-1".to_string()];
        let candidate = ReleaseCandidate {
            id: "cand-flac-upgrade".into(),
            indexer_id: "idx-1".into(),
            indexer_name: "idx-1".into(),
            title: "Double Album - Main 2CD Edition [English] [FLAC 24bit]-GRP".into(),
            download_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            size_bytes: 50_000_000,
            seeders: Some(12),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(now),
            categories: Vec::new(),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let (decision, eval) =
            monarr_scoring::evaluate_catalog_candidate(&db, &item, &nodes, &target_ids, &candidate)
                .await?;
        assert!(
            decision.approved,
            "unexpected rejections: {:?}",
            decision.rejections
        );
        assert!(eval.accepted);
        assert_eq!(eval.custom_format_score, 250);
        assert_eq!(eval.total_score, 1250);
        assert!(eval.policy_revision.is_some());

        let binding = TransferBinding {
            id: "tb-approved-multidisc".into(),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            catalog_item_id: item.id.clone(),
            node_ids: target_ids.clone(),
            indexer_id: Some("idx-1".into()),
            release_title: candidate.title.clone(),
            grab_score: Some(eval.total_score),
            grab_cf_score: eval.custom_format_score,
            grab_explanation: serde_json::to_value(&eval)
                .expect("serialize test score explanation"),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transfer_binding(&binding).await?;

        let d1_flac = root_dir.join("02 - Disc 1.flac");
        std::fs::write(
            &d1_flac,
            build_tagged_flac(&[
                ("TRACKNUMBER", "2"),
                ("DISCNUMBER", "1"),
                ("MUSICBRAINZ_TRACKID", rec_d1),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", rt_d1),
            ]),
        )?;
        let d2_flac = root_dir.join("01 - Disc 2.flac");
        std::fs::write(
            &d2_flac,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "2"),
                ("MUSICBRAINZ_TRACKID", rec_d2),
                ("MUSICBRAINZ_ALBUMID", release_id),
                ("MUSICBRAINZ_RELEASETRACKID", rt_d2),
            ]),
        )?;

        let upper_hash = Some(binding.info_hash.to_ascii_uppercase());
        let res_d1 = crate::IMPORT_BINDING
            .scope(
                binding.id.clone(),
                mgr.import_catalog_occurrences(
                    &item.id,
                    &d1_flac,
                    "02 - Disc 1",
                    upper_hash.clone(),
                    &["track-d1-2".to_string()],
                ),
            )
            .await?;
        let res_d2 = crate::IMPORT_BINDING
            .scope(
                binding.id.clone(),
                mgr.import_catalog_occurrences(
                    &item.id,
                    &d2_flac,
                    "01 - Disc 2",
                    upper_hash.clone(),
                    &["track-d2-1".to_string()],
                ),
            )
            .await?;

        for res in [&res_d1, &res_d2] {
            assert_eq!(res.score, 1250);
            assert_eq!(res.quality_label, eval.parsed.quality_label);
            let details = db
                .get_media_file_details(&res.media_file_id)
                .await?
                .unwrap();
            assert_eq!(details.quality_json["format"], eval.parsed.quality_label);
            assert_eq!(details.custom_formats_json, serde_json::json!(["24bit"]));
            assert!(matches!(
                db.load_import_event(&res.media_file_id).await?,
                Some(MonarrEvent::FileImported {
                    is_upgrade: true,
                    custom_format_score: Some(250),
                    quality_label: Some(ref ql),
                    ..
                }) if ql == &eval.parsed.quality_label
            ));
        }

        // Wrong grant (unlisted node_id, wrong binding ID, or unapproved/incompatible metadata)
        // must not adopt the grant's score or quality.
        let d3_flac = root_dir.join("01 - Disc 3.flac");
        std::fs::write(
            &d3_flac,
            build_tagged_flac(&[
                ("TRACKNUMBER", "1"),
                ("DISCNUMBER", "3"),
                ("MUSICBRAINZ_TRACKID", rec_d3),
                ("MUSICBRAINZ_ALBUMID", other_release_id),
                ("MUSICBRAINZ_RELEASETRACKID", rt_d3),
            ]),
        )?;
        let res_wrong_node = crate::IMPORT_BINDING
            .scope(
                binding.id.clone(),
                mgr.import_catalog_occurrences(
                    &item.id,
                    &d3_flac,
                    "01 - Disc 3",
                    upper_hash,
                    &["track-d3-1".to_string()],
                ),
            )
            .await?;
        assert_eq!(res_wrong_node.score, 0);
        assert_eq!(res_wrong_node.quality_label, "Unknown-Unknown");
        let wrong_details = db
            .get_media_file_details(&res_wrong_node.media_file_id)
            .await?
            .unwrap();
        assert_eq!(wrong_details.quality_json, serde_json::json!({}));

        Ok(())
    }

    #[tokio::test]
    async fn catalog_occurrence_manual_move_process_exit_after_record_event_retires_source_once(
    ) -> Result<()> {
        if exec_occurrence_exit_child_with_mode_if_armed(
            MediaKind::Music,
            "track1.flac",
            &["music-1"],
            "fixture",
            ImportMode::Move,
            EXIT_AFTER_EVENT_SCOPE_TOKEN,
        )
        .await?
        {
            return Ok(());
        }

        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("monarr.db");
        let (db, _hardlink_mgr, item, targets) = seed_music_occurrence_fixture(root_dir, 2).await?;
        let mgr = make_occurrence_mgr_with_mode(&db, ImportMode::Move)?;

        // Import sibling track2 first, and keep an unrelated sibling file in root_dir.
        let sibling_source = root_dir.join("track2.flac");
        let sibling_payload = b"manual-move-sibling-track2-bytes";
        std::fs::write(&sibling_source, sibling_payload)?;
        let res_sibling = mgr
            .import_catalog_occurrences(
                &item.id,
                &sibling_source,
                "sibling-fixture",
                None,
                &targets[1..=1],
            )
            .await?;
        assert!(!sibling_source.exists());
        let sibling_before = StorageEngine::inspect_file(&res_sibling.dest_path)?;

        let unrelated_sibling = root_dir.join("unrelated-sibling.flac");
        let unrelated_payload = b"unrelated-sibling-bytes";
        std::fs::write(&unrelated_sibling, unrelated_payload)?;

        // Interrupt track1 via real child process exit after record_import_event and before finish_manual_import.
        let source = root_dir.join("track1.flac");
        let payload = b"manual-move-after-record-event-bytes";
        std::fs::write(&source, payload)?;
        std::fs::write(root_dir.join(EXIT_SCOPE_FILE), EXIT_AFTER_EVENT_SCOPE_TOKEN)?;
        drop(mgr);
        drop(_hardlink_mgr);
        drop(db);

        run_occurrence_exit_child(
            "catalog_occurrence_manual_move_process_exit_after_record_event_retires_source_once",
            root_dir,
        )
        .await?;

        let selected = vec![targets[0].clone()];
        let encoded_0: String = selected[0].bytes().map(|b| format!("{b:02x}")).collect();
        let expected_dest = root_dir
            .join("music")
            .join("Fixture")
            .join(format!("part-{encoded_0}"))
            .join("track1.flac");
        assert!(expected_dest.exists());
        assert_eq!(std::fs::read(&expected_dest)?, payload);
        assert!(
            source.exists(),
            "manual Move source should remain until finish_manual_import"
        );
        let installed_before = StorageEngine::inspect_file(&expected_dest)?;

        let db = Database::open(&db_path)?;
        let mgr = make_occurrence_mgr_with_mode(&db, ImportMode::Move)?;
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);
        assert_eq!(
            db.list_media_file_details_for_item(&item.id).await?.len(),
            2
        );
        assert!(db.catalog_coverage(&item.id).await?.complete());
        assert!(db.reserved_import_events(&item.id).await?.is_empty());
        assert_eq!(import_effect_count(&db, &item.id).await?, 2);
        assert!(mgr.has_import_publication(&item.id, None, &source).await?);

        // Mismatched binding or selected targets must not bypass duplicate rejection.
        let wrong_binding_err = crate::IMPORT_BINDING
            .scope(
                "wrong-binding".into(),
                mgr.import_catalog_occurrences(&item.id, &source, "fixture", None, &selected),
            )
            .await
            .unwrap_err();
        assert!(matches!(wrong_binding_err, MonarrError::Policy(_)));
        assert!(source.exists());

        let wrong_target_err = mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &targets[1..=1])
            .await
            .unwrap_err();
        assert!(matches!(wrong_target_err, MonarrError::Policy(_)));
        assert!(source.exists());

        // Replay with exact matching item, source, binding, and targets finishes cleanly.
        let res = mgr
            .import_catalog_occurrences(&item.id, &source, "fixture", None, &selected)
            .await?;
        assert_eq!(res.dest_path, expected_dest);
        let installed_after = StorageEngine::inspect_file(&res.dest_path)?;
        assert_eq!(installed_after.dev, installed_before.dev);
        assert_eq!(installed_after.ino, installed_before.ino);
        assert_eq!(std::fs::read(&res.dest_path)?, payload);

        // Clean source retirement and receipt cleanup.
        assert!(!source.exists());
        assert!(!mgr.has_import_publication(&item.id, None, &source).await?);

        // Exactly one publication event for track1 (2 total including sibling).
        assert_eq!(import_effect_count(&db, &item.id).await?, 2);
        assert!(db.reserved_import_events(&item.id).await?.is_empty());
        let due = db.due_import_effects().await?;
        assert_eq!(due.len(), 2);
        assert!(due.contains(&res.media_file_id));
        assert!(due.contains(&res_sibling.media_file_id));
        assert!(matches!(
            db.load_import_event(&res.media_file_id).await?,
            Some(MonarrEvent::FileImported {
                catalog_item_id,
                media_file_id: Some(ref id),
                ref dest_path,
                ..
            }) if catalog_item_id == item.id && id == &res.media_file_id && dest_path == &expected_dest
        ));

        // Sibling media file and unrelated sibling file remain untouched.
        let sibling_after = StorageEngine::inspect_file(&res_sibling.dest_path)?;
        assert_eq!(sibling_after.dev, sibling_before.dev);
        assert_eq!(sibling_after.ino, sibling_before.ino);
        assert_eq!(std::fs::read(&res_sibling.dest_path)?, sibling_payload);
        assert_eq!(std::fs::read(&unrelated_sibling)?, unrelated_payload);

        Ok(())
    }

    #[tokio::test]
    async fn catalog_occurrence_canonicalizes_40hex_hashes_and_preserves_opaque_case() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let (db, mgr, item, targets) = seed_music_occurrence_fixture(root_dir, 2).await?;
        let now = Utc::now();

        // 1. Stored uppercase 40-hex torrent hash must match lowercase 40-hex input.
        let upper_hex = "0123456789ABCDEF0123456789ABCDEF01234567";
        let lower_hex = "0123456789abcdef0123456789abcdef01234567";
        let stored_dest_1 = root_dir.join("music").join("stored-hex.flac");
        std::fs::create_dir_all(stored_dest_1.parent().unwrap())?;
        std::fs::write(&stored_dest_1, b"stored-hex-bytes")?;
        let stat_1 = StorageEngine::inspect_file(&stored_dest_1)?;
        db.insert_media_files_batch(&[MediaFileEntry {
            id: "mf-hex-upper".into(),
            catalog_item_id: item.id.clone(),
            path: stored_dest_1.clone(),
            size_bytes: stat_1.size_bytes,
            dev: stat_1.dev,
            ino: stat_1.ino,
            quality_label: "Unknown-Unknown".into(),
            score: 0,
            source_info_hash: Some(upper_hex.into()),
            imported_at: now,
        }])
        .await?;
        db.upsert_media_file_details(&MediaFileDetailsRow {
            media_file_id: "mf-hex-upper".into(),
            node_ids: vec![targets[0].clone()],
            quality_json: serde_json::json!({}),
            custom_formats_json: serde_json::json!([]),
            release_group: None,
            scene_name: None,
            edition: None,
            languages_json: serde_json::json!([]),
            original_file_path: Some(
                root_dir
                    .join("orig-hex.flac")
                    .to_string_lossy()
                    .into_owned(),
            ),
            updated_at: now,
        })
        .await?;

        let replay_hex_src = root_dir.join("new-path-hex.flac");
        std::fs::write(&replay_hex_src, b"new-hex-bytes")?;
        let hex_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &replay_hex_src,
                "hex-replay",
                Some(lower_hex.into()),
                &targets[0..=0],
            )
            .await
            .unwrap_err();
        assert!(matches!(hex_err, MonarrError::Policy(_)));

        // 2. Opaque non-40-hex IDs remain strictly case-sensitive.
        let opaque_upper = "Opaque-Id-Case-123";
        let opaque_lower = "opaque-id-case-123";
        let opaque_src_1 = root_dir.join("opaque-1.flac");
        std::fs::write(&opaque_src_1, b"opaque-1-bytes")?;
        mgr.import_catalog_occurrences(
            &item.id,
            &opaque_src_1,
            "opaque-1",
            Some(opaque_upper.into()),
            &targets[1..=1],
        )
        .await?;

        // Exact-case opaque ID is rejected as duplicate.
        let opaque_same_case_src = root_dir.join("opaque-2.flac");
        std::fs::write(&opaque_same_case_src, b"opaque-2-bytes")?;
        let opaque_err = mgr
            .import_catalog_occurrences(
                &item.id,
                &opaque_same_case_src,
                "opaque-2",
                Some(opaque_upper.into()),
                &targets[1..=1],
            )
            .await
            .unwrap_err();
        assert!(matches!(opaque_err, MonarrError::Policy(_)));

        // Different-case opaque ID is NOT treated as the same hash and supersedes cleanly.
        let opaque_diff_case_src = root_dir.join("opaque-3.flac");
        std::fs::write(&opaque_diff_case_src, b"opaque-3-bytes")?;
        let res_diff = mgr
            .import_catalog_occurrences(
                &item.id,
                &opaque_diff_case_src,
                "opaque-3",
                Some(opaque_lower.into()),
                &targets[1..=1],
            )
            .await?;
        assert!(res_diff.dest_path.exists());

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_denial_gates_and_blocklist_without_unsafe_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let (db, mgr, mut item, targets) = seed_music_occurrence_fixture(root_dir, 2).await?;
        let mut cfg = mgr.media_cfg();
        cfg.music_root = item.root_path.clone();
        mgr.update_media_config(cfg);
        let now = Utc::now();

        let make_binding = |id: &str,
                            hash: &str,
                            item_id: &str,
                            node_ids: Vec<String>,
                            state: monarr_core::TransferBindingState| {
            TransferBinding {
                id: id.into(),
                info_hash: hash.into(),
                catalog_item_id: item_id.into(),
                node_ids,
                indexer_id: Some("idx-1".into()),
                release_title: format!("Release-{hash}"),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            }
        };
        let make_event = |hash: &str, cid: Option<&str>, nids: Vec<String>, auto_retry: bool| {
            MonarrEvent::TransferFailed {
                info_hash: hash.into(),
                catalog_item_id: cid.map(str::to_string),
                node_ids: nids,
                kind: Some(MediaKind::Music),
                release_title: format!("Release-{hash}"),
                category: Some("music".into()),
                verdict: "failed".into(),
                reason: "stalled".into(),
                should_blocklist: true,
                already_blocklisted: false,
                auto_retry,
                at: now,
            }
        };

        // 1. auto_retry=false blocklists failed identity but skips retry.
        let h_no_auto = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        db.upsert_transfer_binding(&make_binding(
            "tb-no-auto",
            h_no_auto,
            &item.id,
            vec![targets[0].clone()],
            monarr_core::TransferBindingState::Downloading,
        ))
        .await?;
        let out_no_auto = mgr
            .handle_music_transfer_failed(&make_event(
                h_no_auto,
                Some(&item.id),
                vec![targets[0].clone()],
                false,
            ))
            .await?;
        assert!(out_no_auto.handled);
        assert!(out_no_auto.blocklisted_inserted);
        assert!(!out_no_auto.retry_triggered);
        assert_eq!(
            out_no_auto.retry_skipped_reason.as_deref(),
            Some("auto_retry_disabled")
        );
        assert!(db.is_release_blocklisted(Some(h_no_auto), "").await?);

        // 2. Missing failed binding (unconfirmed submission) cannot retry.
        let h_missing = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let out_missing = mgr
            .handle_music_transfer_failed(&make_event(
                h_missing,
                Some(&item.id),
                vec![targets[0].clone()],
                true,
            ))
            .await?;
        assert!(out_missing.handled);
        assert!(!out_missing.retry_triggered);
        assert_eq!(
            out_missing.retry_skipped_reason.as_deref(),
            Some("missing_failed_binding")
        );

        // 3. Non-fresh binding (Imported / Held) cannot retry.
        let h_imported = "cccccccccccccccccccccccccccccccccccccccc";
        db.upsert_transfer_binding(&make_binding(
            "tb-imported",
            h_imported,
            &item.id,
            vec![targets[0].clone()],
            monarr_core::TransferBindingState::Imported,
        ))
        .await?;
        let out_imported = mgr
            .handle_music_transfer_failed(&make_event(
                h_imported,
                Some(&item.id),
                vec![targets[0].clone()],
                true,
            ))
            .await?;
        assert!(!out_imported.retry_triggered);
        assert_eq!(
            out_imported.retry_skipped_reason.as_deref(),
            Some("binding_not_fresh_failed")
        );

        // 4. Cancelled token denies before doing work.
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let out_cancelled = mgr
            .handle_music_transfer_failed_with_cancel(
                &make_event(h_no_auto, Some(&item.id), vec![targets[0].clone()], true),
                Some(&cancel),
            )
            .await?;
        assert!(!out_cancelled.handled);
        assert_eq!(
            out_cancelled.retry_skipped_reason.as_deref(),
            Some("cancelled")
        );

        // 5. Unmonitored artist denies retry.
        item.monitored = false;
        db.upsert_catalog_item(&item).await?;
        let h_unmon_artist = "dddddddddddddddddddddddddddddddddddddddd";
        db.upsert_transfer_binding(&make_binding(
            "tb-unmon-artist",
            h_unmon_artist,
            &item.id,
            vec![targets[0].clone()],
            monarr_core::TransferBindingState::Failed,
        ))
        .await?;
        let out_unmon_artist = mgr
            .handle_music_transfer_failed(&make_event(
                h_unmon_artist,
                Some(&item.id),
                vec![targets[0].clone()],
                true,
            ))
            .await?;
        assert!(!out_unmon_artist.retry_triggered);
        assert_eq!(
            out_unmon_artist.retry_skipped_reason.as_deref(),
            Some("artist_unmonitored")
        );

        // Restore artist monitored and test unmonitored track/node gate.
        item.monitored = true;
        db.upsert_catalog_item(&item).await?;
        let mut nodes = db.list_catalog_nodes(&item.id).await?;
        let track0 = nodes.iter_mut().find(|n| n.id == targets[0]).unwrap();
        track0.monitored = false;
        db.upsert_catalog_node(track0).await?;
        let h_unmon_track = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        db.upsert_transfer_binding(&make_binding(
            "tb-unmon-track",
            h_unmon_track,
            &item.id,
            vec![targets[0].clone()],
            monarr_core::TransferBindingState::Failed,
        ))
        .await?;
        let out_unmon_track = mgr
            .handle_music_transfer_failed(&make_event(
                h_unmon_track,
                Some(&item.id),
                vec![targets[0].clone()],
                true,
            ))
            .await?;
        assert!(!out_unmon_track.retry_triggered);
        assert!(out_unmon_track
            .retry_skipped_reason
            .as_deref()
            .is_some_and(|r| r.contains("unmonitored")));

        // 6. Locked MutationPolicy denies Music handler.
        mgr.set_mutation_policy(monarr_core::MutationPolicy {
            lock_runtime_mutations: true,
            ..Default::default()
        });
        let err = mgr
            .handle_music_transfer_failed(&make_event(
                h_unmon_track,
                Some(&item.id),
                vec![targets[0].clone()],
                true,
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_replay_idempotency_and_retry_cap_survive_restart() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("music-retry-restart.db");
        let db = Database::open(&db_path)?;
        let (_mem_db, base_mgr, mut item, targets) =
            seed_music_occurrence_fixture(root_dir, 2).await?;
        item.root_path = root_dir.join("music-lib");
        std::fs::create_dir_all(&item.root_path)?;
        db.upsert_catalog_item(&item).await?;
        for node in _mem_db.list_catalog_nodes(&item.id).await? {
            db.upsert_catalog_node(&node).await?;
        }

        let mut cfg = base_mgr.media_cfg();
        cfg.music_root = item.root_path.clone();

        let mgr = MediaManager::new(
            cfg.clone(),
            base_mgr.import_mode(),
            db.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );
        let now = Utc::now();
        let track_id = targets[0].clone();

        let seed_failed = |db_ref: &Database, hash: &str| {
            let db_ref = db_ref.clone();
            let item_id = item.id.clone();
            let tid = track_id.clone();
            let h = hash.to_string();
            async move {
                db_ref
                    .upsert_transfer_binding(&TransferBinding {
                        id: format!("tb-{h}"),
                        info_hash: h.clone(),
                        catalog_item_id: item_id,
                        node_ids: vec![tid],
                        indexer_id: Some("idx-1".into()),
                        release_title: format!("Failed-{h}"),
                        grab_score: Some(100),
                        grab_cf_score: 0,
                        grab_explanation: serde_json::json!({}),
                        state: monarr_core::TransferBindingState::Failed,
                        hnr_protected: false,
                        blocklisted: false,
                        blocklist_reason: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .await
            }
        };
        let make_event = |hash: &str| MonarrEvent::TransferFailed {
            info_hash: hash.into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![track_id.clone()],
            kind: Some(MediaKind::Music),
            release_title: format!("Failed-{hash}"),
            category: Some("music".into()),
            verdict: "failed".into(),
            reason: "bad_hash".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };

        // Attempt 1: admitted (1 of 2 in window).
        let h1 = "1111111111111111111111111111111111111111";
        seed_failed(&db, h1).await?;
        let out1 = mgr.handle_music_transfer_failed(&make_event(h1)).await?;
        assert!(out1.handled);
        assert!(out1.blocklisted_inserted);
        assert_eq!(out1.retries_in_window, 1);
        assert_eq!(
            out1.retry_skipped_reason.as_deref(),
            Some("no_approved_replacement")
        );

        // Simulate restart by reopening the persisted SQLite database.
        drop(mgr);
        drop(db);
        let db_reopened = Database::open(&db_path)?;
        let mgr_reopened = MediaManager::new(
            cfg,
            base_mgr.import_mode(),
            db_reopened.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );

        // Replay of h1 after restart must NOT charge retry budget twice.
        let out1_replay = mgr_reopened
            .handle_music_transfer_failed(&make_event(h1))
            .await?;
        assert_eq!(out1_replay.retries_in_window, 1);
        assert_eq!(
            out1_replay.retry_skipped_reason.as_deref(),
            Some("duplicate_failed_transfer")
        );

        // Attempt 2 with a new failed hash: admitted (2 of 2 in window).
        let h2 = "2222222222222222222222222222222222222222";
        seed_failed(&db_reopened, h2).await?;
        let out2 = mgr_reopened
            .handle_music_transfer_failed(&make_event(h2))
            .await?;
        assert_eq!(out2.retries_in_window, 2);
        assert_eq!(
            out2.retry_skipped_reason.as_deref(),
            Some("no_approved_replacement")
        );

        // Attempt 3 with another hash: denied by bounded 2-per-window retry cap.
        let h3 = "3333333333333333333333333333333333333333";
        seed_failed(&db_reopened, h3).await?;
        let out3 = mgr_reopened
            .handle_music_transfer_failed(&make_event(h3))
            .await?;
        assert_eq!(out3.retries_in_window, 2);
        assert_eq!(
            out3.retry_skipped_reason.as_deref(),
            Some("retry_budget_exhausted")
        );

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_cancellation_before_search_spends_no_budget_with_persisted_state(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("music-cancel-persisted.db");
        let db = Database::open(&db_path)?;
        let (_mem_db, base_mgr, mut item, targets) =
            seed_music_occurrence_fixture(root_dir, 2).await?;
        item.root_path = root_dir.join("music-lib");
        std::fs::create_dir_all(&item.root_path)?;
        db.upsert_catalog_item(&item).await?;
        for node in _mem_db.list_catalog_nodes(&item.id).await? {
            db.upsert_catalog_node(&node).await?;
        }

        let mut cfg = base_mgr.media_cfg();
        cfg.music_root = item.root_path.clone();

        let mgr = MediaManager::new(
            cfg.clone(),
            base_mgr.import_mode(),
            db.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );
        let now = Utc::now();
        let track_id = targets[0].clone();
        let h1 = "4444444444444444444444444444444444444444";
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-cancel-h1".into(),
            info_hash: h1.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![track_id.clone()],
            indexer_id: Some("idx-1".into()),
            release_title: format!("Failed-{h1}"),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Failed,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let ev = MonarrEvent::TransferFailed {
            info_hash: h1.into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![track_id.clone()],
            kind: Some(MediaKind::Music),
            release_title: format!("Failed-{h1}"),
            category: Some("music".into()),
            verdict: "failed".into(),
            reason: "cancelled_before_search".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };

        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let out_cancel = mgr
            .handle_music_transfer_failed_with_cancel(&ev, Some(&cancel))
            .await?;
        assert!(!out_cancel.handled);
        assert!(!out_cancel.blocklisted_inserted);
        assert!(!out_cancel.retry_triggered);
        assert_eq!(out_cancel.retries_in_window, 0);
        assert_eq!(
            out_cancel.retry_skipped_reason.as_deref(),
            Some("cancelled")
        );
        assert!(!db.is_release_blocklisted(Some(h1), "").await?);

        // Reopen persisted DB and confirm no retry budget was consumed by the cancelled call.
        drop(mgr);
        drop(db);
        let db_reopened = Database::open(&db_path)?;
        let mgr_reopened = MediaManager::new(
            cfg,
            base_mgr.import_mode(),
            db_reopened.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );
        let out_after = mgr_reopened.handle_music_transfer_failed(&ev).await?;
        assert!(out_after.handled);
        assert!(out_after.blocklisted_inserted);
        assert!(!out_after.retry_triggered);
        assert_eq!(out_after.retries_in_window, 1);
        assert_eq!(
            out_after.retry_skipped_reason.as_deref(),
            Some("no_approved_replacement")
        );

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_two_failures_for_same_pending_recording_spend_no_budget_with_persisted_state(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("music-pending-overlap-persisted.db");
        let db = Database::open(&db_path)?;
        let (_mem_db, base_mgr, mut item, targets) =
            seed_music_occurrence_fixture(root_dir, 2).await?;
        item.root_path = root_dir.join("music-lib");
        std::fs::create_dir_all(&item.root_path)?;
        db.upsert_catalog_item(&item).await?;
        for node in _mem_db.list_catalog_nodes(&item.id).await? {
            db.upsert_catalog_node(&node).await?;
        }

        let mut cfg = base_mgr.media_cfg();
        cfg.music_root = item.root_path.clone();

        let mgr = MediaManager::new(
            cfg.clone(),
            base_mgr.import_mode(),
            db.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );
        let now = Utc::now();
        let track_id = targets[0].clone();

        // Active unconfirmed submission (remote_id = None) for the same recording.
        let pending_hash = "5555555555555555555555555555555555555555";
        let pending_binding = TransferBinding {
            id: "tb-pending-unknown".into(),
            info_hash: pending_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![track_id.clone()],
            indexer_id: Some("idx-1".into()),
            release_title: "Pending-Track-1".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let pending_attempt = db
            .reserve_torrent(
                monarr_core::TransferBackendKind::Qbittorrent,
                "qbit-1",
                None,
                &pending_binding,
            )
            .await?;

        let seed_failed = |db_ref: &Database, hash: &str| {
            let db_ref = db_ref.clone();
            let item_id = item.id.clone();
            let tid = track_id.clone();
            let h = hash.to_string();
            async move {
                db_ref
                    .upsert_transfer_binding(&TransferBinding {
                        id: format!("tb-{h}"),
                        info_hash: h.clone(),
                        catalog_item_id: item_id,
                        node_ids: vec![tid],
                        indexer_id: Some("idx-1".into()),
                        release_title: format!("Failed-{h}"),
                        grab_score: Some(100),
                        grab_cf_score: 0,
                        grab_explanation: serde_json::json!({}),
                        state: monarr_core::TransferBindingState::Failed,
                        hnr_protected: false,
                        blocklisted: false,
                        blocklist_reason: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .await
            }
        };
        let make_event = |hash: &str| MonarrEvent::TransferFailed {
            info_hash: hash.into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![track_id.clone()],
            kind: Some(MediaKind::Music),
            release_title: format!("Failed-{hash}"),
            category: Some("music".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };

        // Failure 1 while unconfirmed submission is pending: no replacement, no budget cost.
        let h1 = "6666666666666666666666666666666666666666";
        seed_failed(&db, h1).await?;
        let out1 = mgr.handle_music_transfer_failed(&make_event(h1)).await?;
        assert!(out1.handled);
        assert!(out1.blocklisted_inserted);
        assert!(!out1.retry_triggered);
        assert_eq!(out1.retries_in_window, 0);
        assert_eq!(
            out1.retry_skipped_reason.as_deref(),
            Some("pending_transfer_overlap")
        );

        // Reopen persisted DB: pending unknown must remain unreleased, and Failure 2 must also cost 0 budget.
        drop(mgr);
        drop(db);
        let db_reopened = Database::open(&db_path)?;
        let mgr_reopened = MediaManager::new(
            cfg,
            base_mgr.import_mode(),
            db_reopened.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );

        let attempts = db_reopened.torrent_attempts_for_hash(pending_hash).await?;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].job_id, pending_attempt.job_id);
        assert!(attempts[0].remote_id.is_none());

        let h2 = "7777777777777777777777777777777777777777";
        seed_failed(&db_reopened, h2).await?;
        let out2 = mgr_reopened
            .handle_music_transfer_failed(&make_event(h2))
            .await?;
        assert!(out2.handled);
        assert!(out2.blocklisted_inserted);
        assert!(!out2.retry_triggered);
        assert_eq!(out2.retries_in_window, 0);
        assert_eq!(
            out2.retry_skipped_reason.as_deref(),
            Some("pending_transfer_overlap")
        );

        // Confirm the pending submission -> confirmed active binding also blocks without budget cost.
        let info = monarr_core::TransferInfo {
            id: "remote-pending-1".into(),
            info_hash: pending_hash.into(),
            instance_id: "qbit-1".into(),
            backend: monarr_core::TransferBackendKind::Qbittorrent,
            tags: vec![pending_attempt.marker()],
            ..Default::default()
        };
        db_reopened
            .accept_torrent(&pending_attempt.job_id, &info)
            .await?;

        let h3 = "8888888888888888888888888888888888888888";
        seed_failed(&db_reopened, h3).await?;
        let out3 = mgr_reopened
            .handle_music_transfer_failed(&make_event(h3))
            .await?;
        assert!(out3.handled);
        assert!(out3.blocklisted_inserted);
        assert!(!out3.retry_triggered);
        assert_eq!(out3.retries_in_window, 0);
        assert_eq!(
            out3.retry_skipped_reason.as_deref(),
            Some("pending_transfer_overlap")
        );

        // Acknowledged transfer cannot be dismissed via reject_torrent; once removal is confirmed,
        // a new failure sees full 2-slot budget untouched (1 of 2).
        assert!(
            !db_reopened
                .reject_torrent(&pending_attempt.reference()?)
                .await?
        );
        db_reopened
            .confirm_torrent_removal(&pending_attempt.reference()?)
            .await?;
        let h4 = "9999999999999999999999999999999999999999";
        seed_failed(&db_reopened, h4).await?;
        let out4 = mgr_reopened
            .handle_music_transfer_failed(&make_event(h4))
            .await?;
        assert_eq!(out4.retries_in_window, 1);
        assert_eq!(
            out4.retry_skipped_reason.as_deref(),
            Some("no_approved_replacement")
        );

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_unconfirmed_pending_rejection_releases_overlap_and_preserves_budget(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("music-pending-reject-persisted.db");
        let db = Database::open(&db_path)?;
        let (_mem_db, base_mgr, mut item, targets) =
            seed_music_occurrence_fixture(root_dir, 2).await?;
        item.root_path = root_dir.join("music-lib");
        std::fs::create_dir_all(&item.root_path)?;
        db.upsert_catalog_item(&item).await?;
        for node in _mem_db.list_catalog_nodes(&item.id).await? {
            db.upsert_catalog_node(&node).await?;
        }

        let mut cfg = base_mgr.media_cfg();
        cfg.music_root = item.root_path.clone();

        let mgr = MediaManager::new(
            cfg.clone(),
            base_mgr.import_mode(),
            db.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );
        let now = Utc::now();
        let track_id = targets[0].clone();

        let pending_hash = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
        let pending_binding = TransferBinding {
            id: "tb-pending-reject".into(),
            info_hash: pending_hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![track_id.clone()],
            indexer_id: Some("idx-1".into()),
            release_title: "Pending-Reject-Track-1".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let pending_attempt = db
            .reserve_torrent(
                monarr_core::TransferBackendKind::Qbittorrent,
                "qbit-1",
                None,
                &pending_binding,
            )
            .await?;

        let seed_failed = |db_ref: &Database, hash: &str| {
            let db_ref = db_ref.clone();
            let item_id = item.id.clone();
            let tid = track_id.clone();
            let h = hash.to_string();
            async move {
                db_ref
                    .upsert_transfer_binding(&TransferBinding {
                        id: format!("tb-{h}"),
                        info_hash: h.clone(),
                        catalog_item_id: item_id,
                        node_ids: vec![tid],
                        indexer_id: Some("idx-1".into()),
                        release_title: format!("Failed-{h}"),
                        grab_score: Some(100),
                        grab_cf_score: 0,
                        grab_explanation: serde_json::json!({}),
                        state: monarr_core::TransferBindingState::Failed,
                        hnr_protected: false,
                        blocklisted: false,
                        blocklist_reason: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .await
            }
        };
        let make_event = |hash: &str| MonarrEvent::TransferFailed {
            info_hash: hash.into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![track_id.clone()],
            kind: Some(MediaKind::Music),
            release_title: format!("Failed-{hash}"),
            category: Some("music".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };

        let h1 = "6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a";
        seed_failed(&db, h1).await?;
        let out1 = mgr.handle_music_transfer_failed(&make_event(h1)).await?;
        assert!(out1.handled);
        assert!(out1.blocklisted_inserted);
        assert!(!out1.retry_triggered);
        assert_eq!(out1.retries_in_window, 0);
        assert_eq!(
            out1.retry_skipped_reason.as_deref(),
            Some("pending_transfer_overlap")
        );

        drop(mgr);
        drop(db);
        let db_reopened = Database::open(&db_path)?;
        let mgr_reopened = MediaManager::new(
            cfg,
            base_mgr.import_mode(),
            db_reopened.clone(),
            base_mgr.storage.clone(),
            base_mgr.indexers.clone(),
            base_mgr.transfers.clone(),
            base_mgr.events.clone(),
        );

        assert!(
            db_reopened
                .reject_torrent(&pending_attempt.reference()?)
                .await?
        );
        let h2 = "7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a";
        seed_failed(&db_reopened, h2).await?;
        let out2 = mgr_reopened
            .handle_music_transfer_failed(&make_event(h2))
            .await?;
        assert_eq!(out2.retries_in_window, 1);
        assert_eq!(
            out2.retry_skipped_reason.as_deref(),
            Some("no_approved_replacement")
        );

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_denies_unavailable_library_root() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let (db, mgr, item, targets) = seed_music_occurrence_fixture(root_dir, 2).await?;
        let mut cfg = mgr.media_cfg();
        cfg.music_root = item.root_path.clone();
        mgr.update_media_config(cfg);

        let now = Utc::now();
        let h_unavail = "abababababababababababababababababababab";
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-unavail-root".into(),
            info_hash: h_unavail.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![targets[0].clone()],
            indexer_id: Some("idx-1".into()),
            release_title: format!("Failed-{h_unavail}"),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Failed,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let ev = MonarrEvent::TransferFailed {
            info_hash: h_unavail.into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![targets[0].clone()],
            kind: Some(MediaKind::Music),
            release_title: format!("Failed-{h_unavail}"),
            category: Some("music".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };

        std::fs::remove_dir_all(&item.root_path)?;
        let out_unavail = mgr.handle_music_transfer_failed(&ev).await?;
        assert!(out_unavail.handled);
        assert!(!out_unavail.blocklisted_inserted);
        assert!(!out_unavail.retry_triggered);
        assert_eq!(out_unavail.retries_in_window, 0);
        assert_eq!(
            out_unavail.retry_skipped_reason.as_deref(),
            Some("library_root_unavailable")
        );
        assert!(!db.is_release_blocklisted(Some(h_unavail), "").await?);

        std::fs::create_dir_all(&item.root_path)?;
        let out_restored = mgr.handle_music_transfer_failed(&ev).await?;
        assert!(out_restored.handled);
        assert!(out_restored.blocklisted_inserted);
        assert!(!out_restored.retry_triggered);
        assert_eq!(out_restored.retries_in_window, 1);
        assert_eq!(
            out_restored.retry_skipped_reason.as_deref(),
            Some("no_approved_replacement")
        );
        assert!(db.is_release_blocklisted(Some(h_unavail), "").await?);

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_atomic_pending_overlap_preserves_empty_selector_and_budget(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let (db, mgr, item, targets) = seed_music_occurrence_fixture(root_dir, 2).await?;
        let mut cfg = mgr.media_cfg();
        cfg.music_root = item.root_path.clone();
        mgr.update_media_config(cfg);

        let now = Utc::now();
        let track_id = targets[0].clone();

        let seed_binding = |id: &str, hash: &str, state: monarr_core::TransferBindingState| {
            let db = db.clone();
            let item_id = item.id.clone();
            let tid = track_id.clone();
            let id = id.to_string();
            let hash = hash.to_string();
            async move {
                db.upsert_transfer_binding(&TransferBinding {
                    id,
                    info_hash: hash.clone(),
                    catalog_item_id: item_id,
                    node_ids: vec![tid],
                    indexer_id: Some("idx-1".into()),
                    release_title: format!("Release-{hash}"),
                    grab_score: Some(100),
                    grab_cf_score: 0,
                    grab_explanation: serde_json::json!({}),
                    state,
                    hnr_protected: false,
                    blocklisted: false,
                    blocklist_reason: None,
                    created_at: now,
                    updated_at: now,
                })
                .await
            }
        };
        let make_event = |hash: &str| MonarrEvent::TransferFailed {
            info_hash: hash.into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![track_id.clone()],
            kind: Some(MediaKind::Music),
            release_title: format!("Release-{hash}"),
            category: Some("music".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };

        // Active overlapping transfer blocks reservation atomically before selector fields are populated.
        let active_hash = "1212121212121212121212121212121212121212";
        seed_binding(
            "tb-active-overlap",
            active_hash,
            monarr_core::TransferBindingState::Downloading,
        )
        .await?;

        let h1 = "3434343434343434343434343434343434343434";
        let h2 = "5656565656565656565656565656565656565656";
        seed_binding("tb-fail-1", h1, monarr_core::TransferBindingState::Failed).await?;
        seed_binding("tb-fail-2", h2, monarr_core::TransferBindingState::Failed).await?;

        let ev1 = make_event(h1);
        let ev2 = make_event(h2);
        let (res1, res2) = tokio::join!(
            mgr.handle_music_transfer_failed(&ev1),
            mgr.handle_music_transfer_failed(&ev2),
        );
        for out in [res1?, res2?] {
            assert!(out.handled);
            assert!(out.blocklisted_inserted);
            assert!(!out.retry_triggered);
            assert_eq!(out.retries_in_window, 0);
            assert_eq!(
                out.retry_skipped_reason.as_deref(),
                Some("pending_transfer_overlap")
            );
            assert!(out.selector_node_id.is_none());
            assert!(out.target_node_ids.is_empty());
        }

        // Once the overlapping transfer is no longer active, concurrent failures for the same hash
        // admit at most one reservation and populate selector fields.
        seed_binding(
            "tb-active-overlap",
            active_hash,
            monarr_core::TransferBindingState::Failed,
        )
        .await?;
        let h3 = "7878787878787878787878787878787878787878";
        seed_binding("tb-fail-3", h3, monarr_core::TransferBindingState::Failed).await?;

        let ev3_a = make_event(h3);
        let ev3_b = make_event(h3);
        let (c1, c2) = tokio::join!(
            mgr.handle_music_transfer_failed(&ev3_a),
            mgr.handle_music_transfer_failed(&ev3_b),
        );
        let outs = [c1?, c2?];
        assert!(outs.iter().all(|o| o.retries_in_window == 1));
        assert!(outs.iter().all(|o| o.selector_node_id.is_some()));
        assert!(outs
            .iter()
            .all(|o| o.target_node_ids == vec![track_id.clone()]));
        assert_eq!(
            outs.iter()
                .filter(|o| o.retry_skipped_reason.as_deref() == Some("no_approved_replacement"))
                .count(),
            1
        );
        assert_eq!(
            outs.iter()
                .filter(|o| o.retry_skipped_reason.as_deref() == Some("duplicate_failed_transfer"))
                .count(),
            1
        );

        Ok(())
    }

    #[tokio::test]
    async fn music_transfer_failed_recovers_distinct_replacement_and_prevents_replay_submission(
    ) -> Result<()> {
        use axum::{routing::get, Router};
        use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind};
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        struct MockQbitBackend {
            instance: &'static str,
            rows: Mutex<HashMap<String, TransferInfo>>,
            submissions: Mutex<Vec<AddTransferRequest>>,
        }

        impl MockQbitBackend {
            fn new(instance: &'static str) -> Arc<Self> {
                Arc::new(Self {
                    instance,
                    rows: Mutex::new(HashMap::new()),
                    submissions: Mutex::new(Vec::new()),
                })
            }

            fn submission_count(&self) -> usize {
                self.submissions.lock().unwrap().len()
            }
        }

        #[async_trait]
        impl TransferBackend for MockQbitBackend {
            fn kind(&self) -> TransferBackendKind {
                TransferBackendKind::Qbittorrent
            }

            fn name(&self) -> &str {
                self.instance
            }

            async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
                Ok(self.rows.lock().unwrap().values().cloned().collect())
            }

            async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
                Ok(self
                    .rows
                    .lock()
                    .unwrap()
                    .get(&info_hash.to_ascii_lowercase())
                    .cloned())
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
                let mut submissions = self.submissions.lock().unwrap();
                submissions.push(req.clone());
                let info = TransferInfo {
                    id: format!("qbit-remote-{}", submissions.len()),
                    info_hash: info_hash.clone(),
                    name: "Golden Hour Daybreak FLAC-GOOD".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: self.instance.to_string(),
                    state: TransferState::Downloading,
                    tags: req.tags,
                    ..Default::default()
                };
                self.rows.lock().unwrap().insert(info_hash, info.clone());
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

        let h_failed = "1111111111111111111111111111111111111111";
        let h_replacement = "2222222222222222222222222222222222222222";
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = provider_calls.clone();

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
      <title>Golden Hour Daybreak MP3-BAD</title>
      <guid>guid-failed</guid>
      <link>magnet:?xt=urn:btih:{h_failed}</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
    <item>
      <title>Golden Hour Daybreak FLAC-GOOD</title>
      <guid>guid-replacement</guid>
      <link>magnet:?xt=urn:btih:{h_replacement}</link>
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
        let base = format!("http://{addr}");

        let dir = tempfile::tempdir()?;
        let root_dir = dir.path();
        let db_path = root_dir.join("music-recovery.db");
        let music_root = root_dir.join("music-lib");
        std::fs::create_dir_all(&music_root)?;

        let db = Database::open(&db_path)?;
        let events = EventBus::default();
        let indexer_cfgs = vec![IndexerConfig {
            id: "loopback".into(),
            name: "loopback".into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Torznab,
            categories: Vec::new(),
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        }];
        let indexers = IndexerHub::from_configs(&indexer_cfgs, db.clone(), events.clone())?;
        let backend = MockQbitBackend::new("qbit-mock");
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let cfg = MediaConfig {
            music_root: music_root.clone(),
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg.clone(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            indexers,
            router.clone(),
            events,
        );

        let item = mgr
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
        let album_node = CatalogNode {
            id: "album-1".into(),
            catalog_item_id: item.id.clone(),
            node_kind: CatalogNodeKind::Album,
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: None,
            monitored: true,
            title: "Golden Hour".into(),
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({"language": "en"}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_node(&album_node).await?;
        for (id, idx, title) in [("track-1", 1, "Daybreak"), ("track-2", 2, "Starlight")] {
            db.upsert_catalog_node(&CatalogNode {
                id: id.into(),
                catalog_item_id: item.id.clone(),
                node_kind: CatalogNodeKind::Track,
                parent_node_id: Some(album_node.id.clone()),
                index_number: Some(idx),
                secondary_index: None,
                monitored: true,
                title: title.into(),
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            })
            .await?;
        }

        let track_id = "track-1".to_string();
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-failed-music".into(),
            info_hash: h_failed.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![track_id.clone()],
            indexer_id: Some("loopback".into()),
            release_title: "Golden Hour Daybreak MP3-BAD".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Failed,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let ev = MonarrEvent::TransferFailed {
            info_hash: h_failed.into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![track_id.clone()],
            kind: Some(MediaKind::Music),
            release_title: "Golden Hour Daybreak MP3-BAD".into(),
            category: Some("music".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };

        let out = mgr.handle_music_transfer_failed(&ev).await?;
        assert!(out.handled);
        assert!(out.blocklisted_inserted);
        assert!(out.retry_triggered);
        assert_eq!(out.retry_skipped_reason, None);
        assert_eq!(out.selector_node_id.as_deref(), Some(track_id.as_str()));
        assert_eq!(out.target_node_ids, vec![track_id.clone()]);
        assert_eq!(out.retries_in_window, 1);
        assert_eq!(out.replacement_info_hash.as_deref(), Some(h_replacement));
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.submission_count(), 1);
        assert!(
            db.is_release_blocklisted(Some(h_failed), "Golden Hour Daybreak MP3-BAD")
                .await?
        );

        let replacement_bindings = db.find_transfer_bindings_by_hash(h_replacement).await?;
        assert_eq!(replacement_bindings.len(), 1);
        let binding = &replacement_bindings[0];
        assert_eq!(binding.catalog_item_id, item.id);
        assert_eq!(binding.node_ids, vec![track_id.clone()]);
        assert_eq!(binding.state, monarr_core::TransferBindingState::Snatched);
        assert!(!binding.blocklisted);
        let grab_score = binding.grab_score.expect("replacement grab_score");
        assert!(grab_score > 0);
        assert_eq!(
            binding
                .grab_explanation
                .get("total_score")
                .and_then(Value::as_i64),
            Some(i64::from(grab_score))
        );
        assert!(binding
            .grab_explanation
            .get("policy_revision")
            .and_then(Value::as_str)
            .is_some_and(|rev| !rev.trim().is_empty()));

        let attempts = db.torrent_attempts_for_hash(h_replacement).await?;
        assert_eq!(attempts.len(), 1);
        assert!(attempts[0].remote_id.is_some());

        let grabs = db.list_grab_history_for_item(&item.id).await?;
        assert_eq!(grabs.len(), 1);
        assert_eq!(grabs[0].info_hash.as_deref(), Some(h_replacement));
        assert_eq!(grabs[0].outcome, "snatched");
        assert_eq!(grabs[0].score, grab_score);

        // Reopen persisted DB and replay the same failure: no second backend submission.
        drop(mgr);
        drop(db);
        let db_reopened = Database::open(&db_path)?;
        let events_reopened = EventBus::default();
        let indexers_reopened =
            IndexerHub::from_configs(&indexer_cfgs, db_reopened.clone(), events_reopened.clone())?;
        let mgr_reopened = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db_reopened.clone(),
            StorageEngine::new(db_reopened),
            indexers_reopened,
            router,
            events_reopened,
        );

        let out_replay = mgr_reopened.handle_music_transfer_failed(&ev).await?;
        assert!(out_replay.handled);
        assert!(!out_replay.retry_triggered);
        assert_eq!(out_replay.replacement_info_hash, None);
        assert!(out_replay.retry_skipped_reason.is_some());
        assert_eq!(backend.submission_count(), 1);
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn catalog_transfer_failed_book_gates_and_canary_automated_retry() -> Result<()> {
        use axum::{routing::get, Router};
        use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind};
        use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        struct MockBookBackend {
            instance: &'static str,
            submissions: Mutex<Vec<AddTransferRequest>>,
        }

        impl MockBookBackend {
            fn new(instance: &'static str) -> Arc<Self> {
                Arc::new(Self {
                    instance,
                    submissions: Mutex::new(Vec::new()),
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
        impl TransferBackend for MockBookBackend {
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
                let mut submissions = self.submissions.lock().unwrap();
                submissions.push(req.clone());
                Ok(TransferInfo {
                    id: format!("qbit-book-{}", submissions.len()),
                    info_hash,
                    name: "Dune First Edition English EPUB".into(),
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

        let h_failed = "1111111111111111111111111111111111111111";
        let h_replacement = "2222222222222222222222222222222222222222";
        let app = Router::new().route(
            "/api",
            get(move || async move {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Dune First Edition English PDF-BAD</title>
      <guid>guid-book-failed</guid>
      <link>magnet:?xt=urn:btih:{h_failed}</link>
      <size>2097152</size>
      <torznab:attr name="seeders" value="5" />
    </item>
    <item>
      <title>Dune First Edition English EPUB</title>
      <guid>guid-book-replacement</guid>
      <link>magnet:?xt=urn:btih:{h_replacement}</link>
      <size>4194304</size>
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
        let backend = MockBookBackend::new("qbit-book");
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
        let edition_id = "book-ed-1".to_string();
        db.upsert_catalog_node(&CatalogNode {
            id: edition_id.clone(),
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

        // 1. None event kind without authoritative binding must be ignored.
        let ev_unbound_none = MonarrEvent::TransferFailed {
            info_hash: h_failed.into(),
            catalog_item_id: Some(book.id.clone()),
            node_ids: vec![edition_id.clone()],
            kind: None,
            release_title: "Dune First Edition English PDF-BAD".into(),
            category: Some("books".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };
        let out_unbound = mgr
            .handle_catalog_transfer_failed_with_cancel(MediaKind::Book, &ev_unbound_none, None)
            .await?;
        assert!(!out_unbound.handled);
        assert!(!out_unbound.blocklisted_inserted);
        assert!(!out_unbound.retry_triggered);
        assert!(!db.is_release_blocklisted(Some(h_failed), "").await?);

        // 2. Seed authoritative failed binding; disabled reader automation skips retry without spending budget.
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-failed-book".into(),
            info_hash: h_failed.into(),
            catalog_item_id: book.id.clone(),
            node_ids: vec![edition_id.clone()],
            indexer_id: Some("loopback".into()),
            release_title: "Dune First Edition English PDF-BAD".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Failed,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let ev_book = MonarrEvent::TransferFailed {
            info_hash: h_failed.into(),
            catalog_item_id: Some(book.id.clone()),
            node_ids: vec![edition_id.clone()],
            kind: Some(MediaKind::Book),
            release_title: "Dune First Edition English PDF-BAD".into(),
            category: Some("books".into()),
            verdict: "failed".into(),
            reason: "stalled".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        };
        let out_disabled = mgr
            .handle_catalog_transfer_failed_with_cancel(MediaKind::Book, &ev_book, None)
            .await?;
        assert!(out_disabled.handled);
        assert!(out_disabled.blocklisted_inserted);
        assert!(!out_disabled.retry_triggered);
        assert_eq!(out_disabled.retries_in_window, 0);
        assert_eq!(
            out_disabled.retry_skipped_reason.as_deref(),
            Some("automation_disabled")
        );
        assert_eq!(backend.submission_count(), 0);

        // 3. Enable live non-dry-run canary with matching category -> automated retry succeeds.
        let mut live_cfg = MediaConfig {
            book_root,
            ..Default::default()
        };
        live_cfg.reader_automation.book.enabled = true;
        live_cfg.reader_automation.book.dry_run = false;
        live_cfg.reader_automation.book.canary_item_ids = vec![book.id.clone()];
        live_cfg.reader_automation.book.download_category = "books".to_string();
        mgr.update_media_config(live_cfg);

        let out_live = mgr
            .handle_catalog_transfer_failed_with_cancel(MediaKind::Book, &ev_book, None)
            .await?;
        assert!(out_live.handled);
        assert!(out_live.retry_triggered);
        assert_eq!(out_live.retry_skipped_reason, None);
        assert_eq!(out_live.retries_in_window, 1);
        assert_eq!(
            out_live.replacement_info_hash.as_deref(),
            Some(h_replacement)
        );
        assert_eq!(backend.submission_count(), 1);
        assert_eq!(backend.last_category().as_deref(), Some("books"));

        let replacement_bindings = db.find_transfer_bindings_by_hash(h_replacement).await?;
        assert_eq!(replacement_bindings.len(), 1);
        assert_eq!(replacement_bindings[0].catalog_item_id, book.id);
        assert_eq!(replacement_bindings[0].node_ids, vec![edition_id]);
        assert!(replacement_bindings[0]
            .grab_explanation
            .get("policy_revision")
            .and_then(Value::as_str)
            .is_some_and(|rev| !rev.trim().is_empty()));

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn reader_transfer_failed_rejects_stale_release_active_job_and_conflicting_binding_without_mutation(
    ) -> Result<()> {
        use monarr_core::config::ExternalClientsConfig;

        let dir = tempfile::tempdir()?;
        let book_root = dir.path().join("books");
        std::fs::create_dir_all(&book_root)?;
        let db = Database::open_in_memory()?;
        let events = EventBus::default();
        let indexers = IndexerHub::from_configs(&[], db.clone(), events.clone())?;
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let mut cfg = MediaConfig {
            book_root: book_root.clone(),
            ..Default::default()
        };
        cfg.reader_automation.book.enabled = true;
        cfg.reader_automation.book.dry_run = false;
        cfg.reader_automation.book.download_category = "books".to_string();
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
                root_path: Some(book_root),
            })
            .await?;

        let mut live_cfg = mgr.media_cfg();
        live_cfg.reader_automation.book.canary_item_ids = vec![book.id.clone()];
        mgr.update_media_config(live_cfg);

        let now = Utc::now();
        let edition_id = "book-ed-guard".to_string();
        db.upsert_catalog_node(&CatalogNode {
            id: edition_id.clone(),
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

        let h_failed = "1234567890abcdef1234567890abcdef12345678";
        let failed_title = "Dune First Edition English PDF-BAD";
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-guard-failed".into(),
            info_hash: h_failed.into(),
            catalog_item_id: book.id.clone(),
            node_ids: vec![edition_id.clone()],
            indexer_id: Some("loopback".into()),
            release_title: failed_title.into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Failed,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let make_ev = |hash: &str, nodes: Vec<String>, title: &str, cat: &str, auto_retry: bool| {
            MonarrEvent::TransferFailed {
                info_hash: hash.into(),
                catalog_item_id: Some(book.id.clone()),
                node_ids: nodes,
                kind: Some(MediaKind::Book),
                release_title: title.into(),
                category: Some(cat.into()),
                verdict: "failed".into(),
                reason: "stalled".into(),
                should_blocklist: true,
                already_blocklisted: false,
                auto_retry,
                at: now,
            }
        };

        // 1. Stale mismatched release title -> zero changes.
        let out_stale_title = mgr
            .handle_catalog_transfer_failed_with_cancel(
                MediaKind::Book,
                &make_ev(
                    h_failed,
                    vec![edition_id.clone()],
                    "Dune First Edition English STALE-OLD",
                    "books",
                    true,
                ),
                None,
            )
            .await?;
        assert!(!out_stale_title.blocklisted_inserted);
        assert!(!out_stale_title.retry_triggered);
        assert_eq!(
            out_stale_title.retry_skipped_reason.as_deref(),
            Some("release_title_mismatch")
        );
        assert!(
            !db.is_release_blocklisted(Some(h_failed), failed_title)
                .await?
        );

        // 2. Conflicting binding nodes -> zero changes.
        let out_conflict_nodes = mgr
            .handle_catalog_transfer_failed_with_cancel(
                MediaKind::Book,
                &make_ev(
                    h_failed,
                    vec!["other-edition".into()],
                    failed_title,
                    "books",
                    true,
                ),
                None,
            )
            .await?;
        assert!(!out_conflict_nodes.blocklisted_inserted);
        assert!(!out_conflict_nodes.retry_triggered);
        assert_eq!(
            out_conflict_nodes.retry_skipped_reason.as_deref(),
            Some("binding_nodes_mismatch")
        );
        assert!(
            !db.is_release_blocklisted(Some(h_failed), failed_title)
                .await?
        );

        // 3. Stale category -> zero changes even for explicit blocklist (auto_retry = false).
        let out_stale_cat = mgr
            .handle_catalog_transfer_failed_with_cancel(
                MediaKind::Book,
                &make_ev(
                    h_failed,
                    vec![edition_id.clone()],
                    failed_title,
                    "books-stale",
                    false,
                ),
                None,
            )
            .await?;
        assert!(!out_stale_cat.blocklisted_inserted);
        assert!(!out_stale_cat.retry_triggered);
        assert_eq!(
            out_stale_cat.retry_skipped_reason.as_deref(),
            Some("category_mismatch")
        );
        assert!(
            !db.is_release_blocklisted(Some(h_failed), failed_title)
                .await?
        );

        // 4. Active sibling job on same target node -> zero changes (no blocklist, no retry).
        let h_active = "abcdef1234567890abcdef1234567890abcdef12";
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-guard-active".into(),
            info_hash: h_active.into(),
            catalog_item_id: book.id.clone(),
            node_ids: vec![edition_id.clone()],
            indexer_id: Some("loopback".into()),
            release_title: "Dune First Edition English ACTIVE".into(),
            grab_score: Some(110),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let out_active_sibling = mgr
            .handle_catalog_transfer_failed_with_cancel(
                MediaKind::Book,
                &make_ev(
                    h_failed,
                    vec![edition_id.clone()],
                    failed_title,
                    "books",
                    true,
                ),
                None,
            )
            .await?;
        assert!(!out_active_sibling.blocklisted_inserted);
        assert!(!out_active_sibling.retry_triggered);
        assert_eq!(
            out_active_sibling.retry_skipped_reason.as_deref(),
            Some("pending_transfer_overlap")
        );
        assert!(
            !db.is_release_blocklisted(Some(h_failed), failed_title)
                .await?
        );

        // Active binding itself cannot be blocklisted either.
        let out_active_self = mgr
            .handle_catalog_transfer_failed_with_cancel(
                MediaKind::Book,
                &make_ev(
                    h_active,
                    vec![edition_id.clone()],
                    "Dune First Edition English ACTIVE",
                    "books",
                    true,
                ),
                None,
            )
            .await?;
        assert!(!out_active_self.blocklisted_inserted);
        assert!(!out_active_self.retry_triggered);
        assert_eq!(
            out_active_self.retry_skipped_reason.as_deref(),
            Some("binding_not_fresh_failed")
        );
        assert!(
            !db.is_release_blocklisted(Some(h_active), "Dune First Edition English ACTIVE")
                .await?
        );

        // 5. Clear active job -> explicit blocklist (auto_retry = false) succeeds when scope matches.
        db.upsert_transfer_binding(&TransferBinding {
            id: "tb-guard-active".into(),
            info_hash: h_active.into(),
            catalog_item_id: book.id.clone(),
            node_ids: vec![edition_id.clone()],
            indexer_id: Some("loopback".into()),
            release_title: "Dune First Edition English ACTIVE".into(),
            grab_score: Some(110),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Failed,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        })
        .await?;

        let out_explicit_bl = mgr
            .handle_catalog_transfer_failed_with_cancel(
                MediaKind::Book,
                &make_ev(h_failed, vec![edition_id], failed_title, "books", false),
                None,
            )
            .await?;
        assert!(out_explicit_bl.handled);
        assert!(out_explicit_bl.blocklisted_inserted);
        assert!(!out_explicit_bl.retry_triggered);
        assert_eq!(
            out_explicit_bl.retry_skipped_reason.as_deref(),
            Some("auto_retry_disabled")
        );
        assert!(
            db.is_release_blocklisted(Some(h_failed), failed_title)
                .await?
        );

        Ok(())
    }
}
