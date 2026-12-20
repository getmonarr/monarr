//! Run failed-download searches through the same claimed path on wake and restart.
use super::*;
use crate::sonarr_radarr::{
    catalog_review::ACTIVE_GRAB_SEARCH_INTENT, local_format_points, InteractiveSearchRequest,
};
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::{RadarrDomain, RadarrMovieMeta};
use monarr_core::{
    edition::{movie_release_edition, normalize_movie_edition},
    IndexerSearchIntent,
};
use monarr_scoring::{ProperDownloadTypes, QualityModel, UpgradableSpecification};

tokio::task_local! { pub(super) static REPAIR_GUARD: AutomationGuard; }

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepairOutcome {
    Grabbed,
    NoMatch,
    Deferred,
}

impl MediaManager {
    pub(crate) fn torrent_repair_enabled(&self, item: &CatalogItem) -> bool {
        let cfg = self.media_cfg().domain_automation(item.kind);
        let mut ids = cfg
            .canary_item_ids
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .peekable();
        cfg.enabled
            && !cfg.dry_run
            && (ids.peek().is_none() || ids.any(|id| id == item.id))
            && self
                .ensure_domain_mutation_allowed(item.kind, "torrent_repair")
                .is_ok()
    }

    pub(crate) async fn recover_torrent_repairs(
        &self,
        allowed: Option<&HashSet<MediaKind>>,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        let enabled = |kind| {
            let cfg = self.media_cfg().domain_automation(kind);
            allowed.is_none_or(|kinds| kinds.contains(&kind))
                && cfg.enabled
                && !cfg.dry_run
                && self
                    .ensure_domain_mutation_allowed(kind, "torrent_repair")
                    .is_ok()
        };
        let tv = cfg!(feature = "tv") && enabled(MediaKind::Tv);
        let movies = cfg!(feature = "movies") && enabled(MediaKind::Movie);
        if (!tv && !movies) || cancel.is_cancelled() {
            return Ok(0);
        }
        let mut grabbed = 0;
        for id in self.db.due_torrent_repairs(tv, movies).await? {
            tokio::select! {
                biased;
                _=cancel.cancelled()=>break,
                result=Box::pin(self.run_torrent_repair(&id))=>match result {
                    Ok(true)=>grabbed+=1,
                    Ok(false)=>{},
                    Err(error)=>warn!(%error,repair_id=%id,"failed torrent replacement search"),
                }
            }
        }
        Ok(grabbed)
    }

    pub(crate) async fn run_torrent_repair(&self, id: &str) -> Result<bool> {
        let Some(claim) = self
            .db
            .claim_torrent_repair_with_withdrawal(id, self.media_cfg().withdrawal_repair_enabled)
            .await?
        else {
            return Ok(false);
        };
        let kind = if claim.node_id.is_some() {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        };
        let guard = self.automation_guard(kind);
        let withdrawal = claim.withdrawal_file_id();
        let Some(item) = self.db.get_catalog_item(&claim.item_id).await? else {
            self.db.finish_torrent_repair(&claim).await?;
            return Ok(false);
        };
        if item.kind != kind
            || !item.monitored
            || matches!(item.status.as_str(), "unmonitored" | "retired")
            || (withdrawal.is_some() && !self.media_cfg().withdrawal_repair_enabled)
        {
            self.db.finish_torrent_repair(&claim).await?;
            return Ok(false);
        }
        // Configuration and mounts can recover. Leave the lease to expire
        // rather than burning another budget slot or searching while offline.
        if !self.torrent_repair_enabled(&item) || !self.failed_search_root_available(&item).await {
            return Ok(false);
        }
        // Waiting for a release date is a hold, not a failed search. Leaving
        // the lease idle allows metadata corrections without advancing retries.
        if withdrawal.is_none() {
            match self
                .ensure_search_released(&item.id, claim.node_id.as_deref(), None)
                .await
            {
                Err(MonarrError::Policy(_)) => return Ok(false),
                Err(MonarrError::NotFound(_)) => {
                    self.db.finish_torrent_repair(&claim).await?;
                    return Ok(false);
                }
                other => other?,
            }
        }
        let search = async {
            match kind {
                #[cfg(feature = "tv")]
                MediaKind::Tv => {
                    let eligible = self.db.list_catalog_nodes(&item.id).await?.iter().any(|n| {
                        Some(&n.id) == claim.node_id.as_ref()
                            && n.node_kind == CatalogNodeKind::Episode
                            && n.monitored
                            && if withdrawal.is_some() {
                                matches!(n.status, NodeStatus::Available | NodeStatus::Upgradeable)
                            } else {
                                !matches!(n.status, NodeStatus::Available | NodeStatus::Unmonitored)
                            }
                            && (withdrawal.is_some()
                                || n.air_or_release_at.is_some_and(|at| at <= Utc::now()))
                    });
                    if !eligible {
                        return Ok(RepairOutcome::NoMatch);
                    }
                    if let Some(file_id) = withdrawal {
                        return self.search_withdrawal(&item, &claim, file_id).await;
                    }
                    let result = self
                        .sonarr_compat_search_item_with_intent(
                            &item.id,
                            claim.node_id.clone(),
                            IndexerSearchIntent::BacklogHunt,
                        )
                        .await?;
                    if result["grabbed"] == true {
                        Ok(RepairOutcome::Grabbed)
                    } else if result["deferred"] == true {
                        Ok(RepairOutcome::Deferred)
                    } else {
                        Ok(RepairOutcome::NoMatch)
                    }
                }
                #[cfg(feature = "movies")]
                MediaKind::Movie => {
                    if withdrawal.is_none()
                        && !RadarrDomain::can_search_missing_item(
                            &item,
                            &RadarrMovieMeta::from_catalog_item(&item),
                            Utc::now(),
                        )
                    {
                        return Ok(RepairOutcome::NoMatch);
                    }
                    if let Some(file_id) = withdrawal {
                        return self.search_withdrawal(&item, &claim, file_id).await;
                    }
                    let result = self
                        .radarr_compat_search_movie_with_intent(
                            &item.id,
                            IndexerSearchIntent::BacklogHunt,
                        )
                        .await?;
                    if result["grabbed"] == true {
                        Ok(RepairOutcome::Grabbed)
                    } else if result["deferred"] == true {
                        Ok(RepairOutcome::Deferred)
                    } else {
                        Ok(RepairOutcome::NoMatch)
                    }
                }
                _ => Ok(RepairOutcome::NoMatch),
            }
        };
        let result = claim.run(REPAIR_GUARD.scope(guard, Box::pin(search))).await;
        // Finish the claim ONLY on an authoritative completed NoMatch.
        // Reservations already consumed Grabbed; transient errors and rate-limit
        // deferrals must remain pending so the repair retries later.
        if matches!(result, Ok(RepairOutcome::NoMatch)) {
            self.db.finish_torrent_repair(&claim).await?;
        }
        result.map(|o| o == RepairOutcome::Grabbed)
    }

    // Keep the original in the ordinary on-disk scoring snapshot. A tracker
    // withdrawal is a reason to search, never an override for an equal copy.
    async fn search_withdrawal(
        &self,
        item: &CatalogItem,
        claim: &monarr_db::TorrentRepairClaim,
        file_id: &str,
    ) -> Result<RepairOutcome> {
        let Some(details) = self.db.get_media_file_details(file_id).await? else {
            return Ok(RepairOutcome::NoMatch);
        };
        let Ok(old) = serde_json::from_value::<QualityModel>(details.quality_json.clone()) else {
            return Ok(RepairOutcome::NoMatch);
        };
        let profile = self
            .resolve_arr_quality_profile(item.kind, &item.quality_profile)
            .await;
        let formats = self.load_custom_formats_for(item.kind).await;
        let Some(old_score) = local_format_points(&details, &profile, &formats) else {
            return Ok(RepairOutcome::NoMatch);
        };
        let edition = normalize_movie_edition(details.edition.as_deref());
        let dual = item
            .metadata_json
            .get("allow_dual_version")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !profile.upgrade_allowed
            || old.quality.resolution_px() == 0
            || details.node_ids.as_slice() != claim.node_id.as_slice()
            || details.edition.is_some() && edition.is_none()
            || !self.media_cfg().withdrawal_repair_enabled
        {
            return Ok(RepairOutcome::NoMatch);
        }
        let report = self
            .backlog_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: claim.node_id.clone(),
                    include_youtube: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        let deferred_all = crate::sonarr_radarr::catalog_review::search_report_deferred_all(
            &report.queried_indexers,
            &report.errors,
            report.results.is_empty(),
        );
        let Some(best) = report.results.into_iter().find(|r| {
            r.approved
                && !r.temporarily_rejected
                && r.target_node_ids.as_slice() == claim.node_id.as_slice()
                && r.candidate.protocol.eq_ignore_ascii_case("torrent")
                && (item.kind != MediaKind::Movie
                    || movie_release_edition(&r.candidate.title) == edition)
                && (!dual
                    || (old.quality.resolution_px() >= 2160)
                        == (r.quality.quality.resolution_px() >= 2160))
                && !r
                    .candidate
                    .info_hash
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&claim.failed_hash))
                && r.quality.quality.resolution_px() >= old.quality.resolution_px()
                && UpgradableSpecification::is_upgradable(
                    &profile,
                    ProperDownloadTypes::PreferAndUpgrade,
                    &old,
                    old_score,
                    &r.quality,
                    r.custom_format_score,
                )
                .is_ok()
        }) else {
            return Ok(if deferred_all {
                RepairOutcome::Deferred
            } else {
                RepairOutcome::NoMatch
            });
        };
        let _dispatch = self.lock_item_dispatch(&item.id).await;
        let (targets, eval) = self
            .review_manual_grab(&item.id, &best.candidate, None, best.target_node_ids, false)
            .await?;
        let cfg = self.media_cfg();
        if !cfg.withdrawal_repair_enabled || targets.as_slice() != claim.node_id.as_slice() {
            return Ok(RepairOutcome::NoMatch);
        }
        let category = if claim.node_id.is_some() {
            cfg.tv_download_category
        } else {
            cfg.movie_download_category
        };
        ACTIVE_GRAB_SEARCH_INTENT
            .scope(
                IndexerSearchIntent::BacklogHunt,
                self.grab_candidate_for_item(
                    &item.id,
                    targets,
                    &best.candidate,
                    &eval,
                    Some(category),
                ),
            )
            .await?;
        Ok(RepairOutcome::Grabbed)
    }
}
