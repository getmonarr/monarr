use crate::TransferRouter;
use monarr_core::{
    AddTransferRequest, DeletePolicy, MigratedSeedStats, MonarrError, Result, TransferAction,
    TransferBackend, TransferBackendKind, TransferInfo, TransferMigrationItem,
    TransferMigrationReport, TransferMigrationRequest, TransferMigrationStatus, TransferSource,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

fn check_local_files_exist(meta: &TorrentMetainfo, save_path: &std::path::Path) -> Vec<String> {
    meta.resolved_file_paths(save_path)
        .into_iter()
        .filter_map(|(p, _)| {
            if p.exists() {
                None
            } else {
                Some(p.to_string_lossy().to_string())
            }
        })
        .collect()
}

pub async fn migrate_transfers(
    router: &TransferRouter,
    req: &TransferMigrationRequest,
) -> Result<TransferMigrationReport> {
    if req.source_backend == req.target_backend {
        return Err(MonarrError::Config(
            "source_backend and target_backend must differ".into(),
        ));
    }

    let source_backends = router.backends_for_kind(req.source_backend).await;
    if source_backends.is_empty() {
        return Err(MonarrError::Transfer {
            backend: req.source_backend.to_string(),
            message: format!("source backend '{}' is not registered", req.source_backend),
        });
    }
    let target = router
        .backend_for_kind(req.target_backend)
        .await
        .ok_or_else(|| MonarrError::Transfer {
            backend: req.target_backend.to_string(),
            message: format!("target backend '{}' is not registered", req.target_backend),
        })?;

    let hash_filter: HashSet<String> = req
        .info_hashes
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect();
    let tracker_filter_low = req
        .tracker_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut owned_candidates: Vec<(Arc<dyn TransferBackend>, TransferInfo)> = Vec::new();
    for src in &source_backends {
        let mut transfers = src.list_transfers().await?;
        if tracker_filter_low.is_some() && transfers.iter().any(|t| t.tracker_domain.is_none()) {
            let _ = src.hydrate_transfer_details(&mut transfers).await;
        }
        for t in transfers {
            let h_low = t.info_hash.to_ascii_lowercase();
            if !hash_filter.is_empty() && !hash_filter.contains(&h_low) {
                continue;
            }
            if let Some(ref tf) = tracker_filter_low {
                let matches_tracker = t
                    .tracker_domain
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(tf));
                if !matches_tracker {
                    continue;
                }
            }
            owned_candidates.push((Arc::clone(src), t));
        }
    }

    let mut report = TransferMigrationReport {
        source_backend: req.source_backend,
        target_backend: req.target_backend,
        dry_run: req.dry_run,
        total_candidates: owned_candidates.len(),
        migrated: 0,
        planned: 0,
        skipped: 0,
        failed: 0,
        flipped_routes: Vec::new(),
        items: Vec::with_capacity(owned_candidates.len()),
    };

    let mut migrated_domains = BTreeSet::new();

    for (src, candidate) in owned_candidates {
        let hash = candidate.info_hash.to_ascii_lowercase();
        let raw_bytes = match src.export_torrent(&hash).await {
            Ok(bytes) => bytes,
            Err(e) => {
                report.failed += 1;
                report.items.push(TransferMigrationItem {
                    info_hash: hash,
                    name: candidate.name,
                    tracker_domain: candidate.tracker_domain,
                    save_path: candidate.save_path,
                    status: TransferMigrationStatus::Failed,
                    detail: format!("export_torrent failed: {e}"),
                });
                continue;
            }
        };

        let meta = match TorrentMetainfo::from_bytes(&raw_bytes) {
            Ok(m) => m,
            Err(e) => {
                report.failed += 1;
                report.items.push(TransferMigrationItem {
                    info_hash: hash,
                    name: candidate.name,
                    tracker_domain: candidate.tracker_domain,
                    save_path: candidate.save_path,
                    status: TransferMigrationStatus::Failed,
                    detail: format!("exported .torrent failed metainfo validation: {e}"),
                });
                continue;
            }
        };

        if meta.info_hash_v1_hex != hash {
            report.failed += 1;
            report.items.push(TransferMigrationItem {
                info_hash: hash.clone(),
                name: candidate.name,
                tracker_domain: candidate.tracker_domain,
                save_path: candidate.save_path,
                status: TransferMigrationStatus::Failed,
                detail: format!(
                    "exported .torrent info_hash '{}' does not match source '{}'",
                    meta.info_hash_v1_hex, hash
                ),
            });
            continue;
        }

        let missing = check_local_files_exist(&meta, &candidate.save_path);
        if !missing.is_empty() {
            report.skipped += 1;
            report.items.push(TransferMigrationItem {
                info_hash: hash,
                name: candidate.name,
                tracker_domain: candidate.tracker_domain,
                save_path: candidate.save_path,
                status: TransferMigrationStatus::Skipped,
                detail: format!(
                    "missing {} file(s) on disk at save_path (first: {}); refusing migration to avoid re-download",
                    missing.len(),
                    missing[0]
                ),
            });
            continue;
        }

        let resolved_domain = candidate
            .tracker_domain
            .clone()
            .or_else(|| meta.tracker_domain());

        if req.target_backend == TransferBackendKind::NativeBt
            && resolved_domain.as_deref().is_some_and(|d| {
                crate::is_strict_whitelist_tracker_domain(d)
                    && !router.is_native_bt_tracker_approved(d)
            })
        {
            report.skipped += 1;
            report.items.push(TransferMigrationItem {
                info_hash: hash,
                name: candidate.name,
                tracker_domain: resolved_domain,
                save_path: candidate.save_path,
                status: TransferMigrationStatus::Skipped,
                detail: "strict-whitelist interlock: refusing migration of BTN/PTP torrent onto unapproved native_bt".into(),
            });
            continue;
        }

        if req.dry_run {
            report.planned += 1;
            report.items.push(TransferMigrationItem {
                info_hash: hash,
                name: candidate.name,
                tracker_domain: resolved_domain,
                save_path: candidate.save_path,
                status: TransferMigrationStatus::Planned,
                detail: format!(
                    "ready: {} bytes verified on disk; would pause source, import to {}, {}",
                    meta.total_size,
                    req.target_backend,
                    if req.remove_source {
                        "and remove source (torrent-only)"
                    } else {
                        "keeping source paused for rollback"
                    }
                ),
            });
            continue;
        }

        if let Err(e) = src
            .control_transfer(&hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
        {
            report.failed += 1;
            report.items.push(TransferMigrationItem {
                info_hash: hash,
                name: candidate.name,
                tracker_domain: resolved_domain,
                save_path: candidate.save_path,
                status: TransferMigrationStatus::Failed,
                detail: format!("failed to pause source before handoff: {e}"),
            });
            continue;
        }

        if req.settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(req.settle_ms)).await;
        }

        let add_req = AddTransferRequest {
            source: TransferSource::TorrentBytes(raw_bytes),
            save_path: Some(candidate.save_path.clone()),
            category: candidate.category.clone(),
            tags: candidate.tags.clone(),
            paused: req.start_paused,
            skip_hash_check: req.skip_hash_check,
            preferred_backend: Some(req.target_backend),
            tracker_hint: resolved_domain.clone(),
            auto_tmm: None,
            content_layout: None,
            preferred_backend_name: None,
            initial_file_priorities: None,
            ratio_limit: None,
            seeding_time_limit_mins: None,
        };
        let stats = MigratedSeedStats {
            downloaded_bytes: candidate.downloaded_bytes,
            uploaded_bytes: candidate.uploaded_bytes,
            seed_time_secs: candidate.seed_time_secs,
            added_at: candidate.added_at,
            completed_at: candidate.completed_at,
        };

        match target.import_migrated_transfer(add_req, Some(stats)).await {
            Ok(_) => {
                if req.remove_source {
                    if let Err(e) = src
                        .control_transfer(&hash, TransferAction::Remove, DeletePolicy::TorrentOnly)
                        .await
                    {
                        report.failed += 1;
                        report.items.push(TransferMigrationItem {
                            info_hash: hash,
                            name: candidate.name,
                            tracker_domain: resolved_domain,
                            save_path: candidate.save_path,
                            status: TransferMigrationStatus::Failed,
                            detail: format!(
                                "imported to {} but failed to remove source (torrent-only): {e}",
                                req.target_backend
                            ),
                        });
                        continue;
                    }
                }
                if let Some(ref d) = resolved_domain {
                    migrated_domains.insert(d.clone());
                }
                report.migrated += 1;
                report.items.push(TransferMigrationItem {
                    info_hash: hash,
                    name: candidate.name,
                    tracker_domain: resolved_domain,
                    save_path: candidate.save_path,
                    status: TransferMigrationStatus::Migrated,
                    detail: format!(
                        "migrated to {}{}",
                        req.target_backend,
                        if req.remove_source {
                            " and removed from source (torrent-only)"
                        } else {
                            " (source kept paused)"
                        }
                    ),
                });
            }
            Err(e) => {
                let rollback_msg = match src
                    .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
                    .await
                {
                    Ok(()) => "source resumed (rolled back)",
                    Err(_) => "warning: source resume rollback also failed",
                };
                report.failed += 1;
                report.items.push(TransferMigrationItem {
                    info_hash: hash,
                    name: candidate.name,
                    tracker_domain: resolved_domain,
                    save_path: candidate.save_path,
                    status: TransferMigrationStatus::Failed,
                    detail: format!("target import failed ({rollback_msg}): {e}"),
                });
            }
        }
    }

    if !req.dry_run && req.flip_tracker_route && report.failed == 0 && report.migrated > 0 {
        let mut to_flip: Vec<String> = Vec::new();
        if let Some(ref tf) = tracker_filter_low {
            to_flip.push(tf.clone());
        } else {
            to_flip.extend(migrated_domains);
        }
        for domain in to_flip {
            router.set_tracker_route(domain.clone(), req.target_backend);
            report.flipped_routes.push((domain, req.target_backend));
        }
    }

    Ok(report)
}
