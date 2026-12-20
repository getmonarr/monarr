use crate::eligibility::instance_blockers_with_graph;
use crate::types::{
    AuthHarvestStatus, CutoverReadiness, DiscoveryReport, HardlinkStatus, MonarrLiveSnapshot,
    ParityBadge, ParityDimension, ParityScorecard, TopologyReport, UnresolvedSecretPrompt,
    UpstreamAppKind,
};
use chrono::Utc;
use monarr_core::TransferBackendKind;

pub fn collect_unresolved_secrets(
    discovery: &DiscoveryReport,
    sealed_vault_keys: &[String],
) -> Vec<UnresolvedSecretPrompt> {
    let mut prompts = Vec::new();
    for app in &discovery.apps {
        if let AuthHarvestStatus::NeedsManualSecret { missing_fields } = &app.auth_status {
            for field in missing_fields {
                let canonical_key = match (app.kind, field.as_str()) {
                    (UpstreamAppKind::Sonarr, "api_key" | "compat_api_key") => {
                        "web.sonarr_compat_api_key".to_string()
                    }
                    (UpstreamAppKind::Radarr, "api_key" | "compat_api_key") => {
                        "web.radarr_compat_api_key".to_string()
                    }
                    (UpstreamAppKind::Dispatcharr, f @ ("bearer_token" | "password")) => {
                        format!(
                            "dispatcharr.{}.{f}",
                            crate::harvesters::bounded_slot_fragment(&app.id, 60)
                        )
                    }
                    (UpstreamAppKind::Qbittorrent, "password") => {
                        if app.id == "qbittorrent" {
                            "clients.qbittorrent.password".to_string()
                        } else {
                            format!(
                                "clients.qbittorrent.{}.password",
                                crate::harvesters::bounded_slot_fragment(&app.id, 50)
                            )
                        }
                    }
                    (UpstreamAppKind::Transmission, "password") => {
                        if app.id == "transmission" {
                            "clients.transmission.password".to_string()
                        } else {
                            format!(
                                "clients.transmission.{}.password",
                                crate::harvesters::bounded_slot_fragment(&app.id, 50)
                            )
                        }
                    }
                    (UpstreamAppKind::Plex, "token") => {
                        if app.id == "plex" {
                            "plex.token".to_string()
                        } else {
                            format!(
                                "plex.{}.token",
                                crate::harvesters::bounded_slot_fragment(&app.id, 50)
                            )
                        }
                    }
                    _ => format!(
                        "arr_sync.{}.{}",
                        crate::harvesters::bounded_slot_fragment(&app.id, 55),
                        crate::harvesters::bounded_slot_fragment(field, 20)
                    ),
                };
                let legacy_key = format!("arr_sync.{}.{}", app.id, field);
                let has_default_qbit = app.kind == UpstreamAppKind::Qbittorrent
                    && field == "password"
                    && app.id == "qbittorrent"
                    && sealed_vault_keys
                        .iter()
                        .any(|k| k == "clients.qbittorrent.password");
                let has_dispatcharr_alt = app.kind == UpstreamAppKind::Dispatcharr
                    && field == "password"
                    && sealed_vault_keys.iter().any(|k| {
                        k == &format!(
                            "dispatcharr.{}.bearer_token",
                            crate::harvesters::bounded_slot_fragment(&app.id, 60)
                        )
                    });
                if sealed_vault_keys.contains(&canonical_key)
                    || sealed_vault_keys.contains(&legacy_key)
                    || has_default_qbit
                    || has_dispatcharr_alt
                {
                    continue;
                }
                prompts.push(UnresolvedSecretPrompt {
                    vault_key: canonical_key,
                    app_id: app.id.clone(),
                    app_name: app.name.clone(),
                    app_kind: app.kind,
                    field: field.clone(),
                    reason: format!(
                        "{} did not expose plaintext '{}' locally (hashed or remote-only)",
                        app.name, field
                    ),
                });
            }
        }
    }
    prompts
}

pub fn compute_parity_scorecard(
    discovery: &DiscoveryReport,
    topology: &TopologyReport,
    live: &MonarrLiveSnapshot,
) -> ParityScorecard {
    let mut dimensions = Vec::new();
    let mut blockers = Vec::new();
    let mut warnings = Vec::new();

    let resource_graph = crate::fence::collect_protected_resources(discovery, topology);
    let mut eligible = 0;
    for app in &discovery.apps {
        let reasons = instance_blockers_with_graph(discovery, app, &resource_graph);
        if reasons.is_empty() {
            eligible += 1;
        }
        blockers.extend(reasons.into_iter().map(|r| format!("{} — {r}", app.id)));
    }
    if discovery.apps.is_empty() {
        blockers.push("No discovered instances with inventory evidence".into());
    }
    dimensions.push(ParityDimension {
        key: "instance_evidence".into(),
        label: "Local cutover candidates".into(),
        badge: if blockers.is_empty() { ParityBadge::Pass } else { ParityBadge::Fail },
        score: (eligible * 100 / discovery.apps.len().max(1)) as u8,
        upstream_count: discovery.apps.len(),
        monarr_count: eligible,
        detail: format!("{eligible} of {} instances have a supported domain and inventory. Retirement remains unverified.", discovery.apps.len()),
    });

    // 1. Catalog parity (including live TV / Movie breakdown)
    let est_cat = discovery.ecosystem.estimated_catalog_items;
    let breakdown = format!("{} TV, {} movies", live.tv_items, live.movie_items);
    let up_tv: usize = discovery
        .apps
        .iter()
        .filter(|a| a.kind == UpstreamAppKind::Sonarr)
        .filter_map(|a| a.metadata.get("db_series_count").and_then(|v| v.as_u64()))
        .map(|n| usize::try_from(n).unwrap_or(0))
        .sum();
    let up_movies: usize = discovery
        .apps
        .iter()
        .filter(|a| a.kind == UpstreamAppKind::Radarr)
        .filter_map(|a| a.metadata.get("db_movies_count").and_then(|v| v.as_u64()))
        .map(|n| usize::try_from(n).unwrap_or(0))
        .sum();
    if up_tv > 0 && live.tv_items == 0 && live.catalog_items > 0 {
        warnings.push(format!(
            "Upstream Sonarr has ~{up_tv} series, but 0 TV items are synced in Monarr yet"
        ));
    }
    if up_movies > 0 && live.movie_items == 0 && live.catalog_items > 0 {
        warnings.push(format!(
            "Upstream Radarr has ~{up_movies} movie(s), but 0 movies are synced in Monarr yet"
        ));
    }
    let (cat_badge, cat_score, cat_detail) = if est_cat == 0
        && discovery.apps.iter().any(|a| {
            matches!(
                a.kind,
                UpstreamAppKind::Sonarr
                    | UpstreamAppKind::Radarr
                    | UpstreamAppKind::Lidarr
                    | UpstreamAppKind::Readarr
                    | UpstreamAppKind::Chaptarr
            )
        }) {
        (
            ParityBadge::Warn,
            0,
            "An empty or missing catalog estimate cannot demonstrate coverage".into(),
        )
    } else if est_cat == 0 {
        (
            ParityBadge::Pass,
            100,
            format!(
                "{} catalog item(s) ready in Monarr ({breakdown})",
                live.catalog_items
            ),
        )
    } else if (up_tv > live.tv_items || up_movies > live.movie_items)
        && live.catalog_items >= est_cat
    {
        warnings.push(format!(
            "Target catalog has fewer TV or movie items than upstream ({breakdown} vs ~{up_tv} TV, ~{up_movies} movies)"
        ));
        (
            ParityBadge::Warn,
            ((live.tv_items.min(up_tv) + live.movie_items.min(up_movies)) * 100
                / (up_tv + up_movies).max(1))
            .min(99) as u8,
            format!(
                "TV/movie breakdown incomplete ({breakdown} vs ~{up_tv} TV, ~{up_movies} movies)"
            ),
        )
    } else if live.catalog_items >= est_cat {
        (
            ParityBadge::Pass,
            100,
            format!(
                "Synced {}/{} upstream catalog items ({breakdown})",
                live.catalog_items, est_cat
            ),
        )
    } else if live.catalog_items > 0 {
        let pct = ((live.catalog_items * 100) / est_cat).min(99) as u8;
        warnings.push(format!(
            "Catalog partially synced ({} of ~{} items; {breakdown}); run Shadow Sync again after resolving API keys",
            live.catalog_items, est_cat
        ));
        (
            ParityBadge::Warn,
            pct,
            format!(
                "Synced {} of ~{} estimated items ({breakdown})",
                live.catalog_items, est_cat
            ),
        )
    } else {
        warnings.push("Shadow Sync has not populated catalog items yet".into());
        (
            ParityBadge::Warn,
            25,
            format!("0 of ~{est_cat} items synced yet ({breakdown})"),
        )
    };
    dimensions.push(ParityDimension {
        key: "catalog".into(),
        label: "Catalog & Library".into(),
        badge: cat_badge,
        score: cat_score,
        upstream_count: est_cat,
        monarr_count: live.catalog_items,
        detail: cat_detail,
    });

    // 2. Profiles & Rules parity
    let up_rules =
        discovery.ecosystem.quality_profile_count + discovery.ecosystem.custom_format_count;
    let mon_rules = live.quality_profiles + live.custom_formats;
    let (rule_badge, rule_score, rule_detail) = if up_rules == 0 || mon_rules >= up_rules {
        (
            ParityBadge::Pass,
            100,
            format!("{mon_rules} quality profiles & custom formats active"),
        )
    } else if mon_rules > 0 {
        (
            ParityBadge::Warn,
            75,
            format!("{mon_rules} of {up_rules} profiles/CFs synced"),
        )
    } else {
        (
            ParityBadge::Warn,
            50,
            format!("0 of {up_rules} upstream profiles/CFs synced yet"),
        )
    };
    dimensions.push(ParityDimension {
        key: "profiles_and_rules".into(),
        label: "Quality Profiles & Custom Formats".into(),
        badge: rule_badge,
        score: rule_score,
        upstream_count: up_rules,
        monarr_count: mon_rules,
        detail: rule_detail,
    });

    // 3. Indexers parity
    let up_idx = discovery.ecosystem.indexers.len();
    let (idx_badge, idx_score, idx_detail) = if up_idx == 0 {
        (
            ParityBadge::Pass,
            100,
            format!("{} indexer(s) active in Monarr", live.indexers_total),
        )
    } else if live.indexers_total >= up_idx {
        (
            ParityBadge::Pass,
            100,
            format!(
                "{}/{} indexers configured ({} native)",
                live.indexers_total, up_idx, live.native_indexers
            ),
        )
    } else if live.indexers_total > 0 {
        let pct = ((live.indexers_total * 100) / up_idx).min(95) as u8;
        warnings.push(format!(
            "{} of {} upstream indexers imported",
            live.indexers_total, up_idx
        ));
        (
            ParityBadge::Warn,
            pct,
            format!("{}/{} indexers imported", live.indexers_total, up_idx),
        )
    } else {
        warnings.push("No upstream indexers imported yet".into());
        (
            ParityBadge::Warn,
            20,
            format!("0/{up_idx} indexers imported"),
        )
    };
    dimensions.push(ParityDimension {
        key: "indexers".into(),
        label: "Indexers & Private Trackers".into(),
        badge: idx_badge,
        score: idx_score,
        upstream_count: up_idx,
        monarr_count: live.indexers_total,
        detail: idx_detail,
    });

    // 4. Storage & Hardlink safety
    let total_hl = topology.hardlink_checks.len();
    let ok_hl = topology
        .hardlink_checks
        .iter()
        .filter(|h| h.status == HardlinkStatus::VerifiedSameFs)
        .count();
    let cross_fs = topology
        .hardlink_checks
        .iter()
        .filter(|h| h.status == HardlinkStatus::CrossFilesystemCopy)
        .count();
    let (hl_badge, hl_score, hl_detail) = if total_hl == 0 && topology.path_issues.is_empty() {
        (
            ParityBadge::Pass,
            100,
            "No broken path mappings detected".into(),
        )
    } else if cross_fs > 0 {
        warnings.push(format!(
            "{cross_fs} download/library pair(s) sit on different filesystems; imports will copy instead of hardlink"
        ));
        (
            ParityBadge::Warn,
            60,
            format!("{ok_hl}/{total_hl} pairs same-FS; {cross_fs} cross-FS"),
        )
    } else if !topology.path_issues.is_empty() {
        warnings.push(format!(
            "{} path mapping(s) not reachable from host",
            topology.path_issues.len()
        ));
        (
            ParityBadge::Warn,
            65,
            format!("{} path mapping issue(s)", topology.path_issues.len()),
        )
    } else {
        (
            ParityBadge::Pass,
            100,
            format!(
                "{ok_hl}/{total_hl} download/library pairs verified same-FS (atomic hardlinks)"
            ),
        )
    };
    dimensions.push(ParityDimension {
        key: "storage_hardlinks".into(),
        label: "Mount Topology & Hardlink Proof".into(),
        badge: hl_badge,
        score: hl_score,
        upstream_count: total_hl,
        monarr_count: ok_hl,
        detail: hl_detail,
    });

    // 5. Transfers, Client Reachability & Strict-Whitelist Safety
    let preserved = &discovery.ecosystem.preserved_download_clients;
    if !preserved.is_empty() {
        let note = format!(
            "{} client and job records remain disabled for read-only review. Retain original services and exports.",
            preserved.len()
        );
        warnings.push(note.clone());
        dimensions.push(ParityDimension {
            key: "preserved_download_clients".into(),
            label: "Unsupported and historical download clients".into(),
            badge: ParityBadge::Warn,
            score: 0,
            upstream_count: preserved.len(),
            monarr_count: 0,
            detail: note,
        });
    }
    let has_qbit = discovery
        .apps
        .iter()
        .any(|a| a.kind == UpstreamAppKind::Qbittorrent)
        || discovery
            .ecosystem
            .download_clients
            .iter()
            .any(|d| d.kind == UpstreamAppKind::Qbittorrent);
    let strict_needed = topology
        .whitelist_checks
        .iter()
        .filter(|w| w.strict_whitelist)
        .count();
    let strict_pinned = topology
        .whitelist_checks
        .iter()
        .filter(|w| {
            let dom_low = w.domain.trim().to_ascii_lowercase();
            w.strict_whitelist
                && live.tracker_routes.iter().any(|(pat, backend)| {
                    let pat_low = pat.trim().to_ascii_lowercase();
                    !pat_low.is_empty()
                        && (dom_low == pat_low || dom_low.ends_with(&format!(".{pat_low}")))
                        && matches!(
                            backend,
                            TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
                        )
                })
        })
        .count();
    let (wl_badge, wl_score, wl_detail) = if strict_needed > 0 && strict_pinned < strict_needed {
        blockers.push(format!(
            "Strict-whitelist trackers ({strict_pinned}/{strict_needed}) must be pinned to an external whitelisted client before cutover"
        ));
        (
            ParityBadge::Fail,
            0,
            format!("{strict_pinned}/{strict_needed} strict-whitelist trackers pinned"),
        )
    } else if has_qbit && !live.qbit_reachable {
        warnings.push(
            "qBittorrent was discovered/configured but is currently unreachable from Monarr; verify URL and vault credentials before cutover"
                .into(),
        );
        (
            ParityBadge::Warn,
            50,
            if strict_needed > 0 {
                format!(
                    "{strict_pinned}/{strict_needed} strict-whitelist trackers pinned; qBittorrent unreachable ({} live transfer(s))",
                    live.transfers_total
                )
            } else {
                format!(
                    "qBittorrent unreachable ({} live transfer(s))",
                    live.transfers_total
                )
            },
        )
    } else if strict_needed > 0 {
        let client_note = if has_qbit {
            format!(
                "; qBittorrent reachable ({} active transfer(s))",
                live.transfers_total
            )
        } else {
            String::new()
        };
        (
            ParityBadge::Pass,
            100,
            format!(
                "{strict_pinned}/{strict_needed} strict-whitelist trackers pinned{client_note}"
            ),
        )
    } else if has_qbit {
        (
            ParityBadge::Pass,
            100,
            format!(
                "qBittorrent reachable ({} active transfer(s))",
                live.transfers_total
            ),
        )
    } else {
        (
            ParityBadge::Pass,
            100,
            format!(
                "No strict-whitelist tracker constraints pending ({} active transfer(s))",
                live.transfers_total
            ),
        )
    };
    dimensions.push(ParityDimension {
        key: "transfers_and_whitelist".into(),
        label: "Transfers & Whitelist Safety".into(),
        badge: wl_badge,
        score: wl_score,
        upstream_count: strict_needed.max(usize::from(has_qbit)),
        monarr_count: if strict_needed > 0 {
            strict_pinned
        } else {
            usize::from(has_qbit && live.qbit_reachable)
        },
        detail: wl_detail,
    });

    // 6. Secrets completeness
    let unresolved = collect_unresolved_secrets(discovery, &live.sealed_vault_keys);
    let total_apps = discovery.apps.len();
    let resolved_apps = total_apps.saturating_sub(unresolved.len());
    let (sec_badge, sec_score, sec_detail) = if unresolved.is_empty() {
        (
            ParityBadge::Pass,
            100,
            format!(
                "All {} required credential slots sealed in AES-256-GCM vault",
                live.sealed_vault_keys.len()
            ),
        )
    } else {
        warnings.push(format!(
            "{} credential(s) need manual entry in Transition Studio (Vault)",
            unresolved.len()
        ));
        (
            ParityBadge::Warn,
            ((resolved_apps * 100) / total_apps.max(1)) as u8,
            format!(
                "{} credential(s) still awaiting manual entry",
                unresolved.len()
            ),
        )
    };
    dimensions.push(ParityDimension {
        key: "secrets_completeness".into(),
        label: "Vault Secrets Completeness".into(),
        badge: sec_badge,
        score: sec_score,
        upstream_count: total_apps,
        monarr_count: resolved_apps,
        detail: sec_detail,
    });

    // 7. Plex Media Server live connectivity (when Plex is discovered)
    if discovery
        .apps
        .iter()
        .any(|a| a.kind == UpstreamAppKind::Plex)
    {
        let (plex_badge, plex_score, plex_detail) = if live.plex_connected {
            (
                ParityBadge::Pass,
                100,
                "Plex Media Server connected and verified".to_string(),
            )
        } else {
            warnings.push(
                "Plex Media Server was discovered but is not connected; verify Plex URL and plex.token in Vault"
                    .into(),
            );
            (
                ParityBadge::Warn,
                40,
                "Plex Media Server unreachable or token missing".to_string(),
            )
        };
        dimensions.push(ParityDimension {
            key: "plex_health".into(),
            label: "Plex Media Server Connectivity".into(),
            badge: plex_badge,
            score: plex_score,
            upstream_count: 1,
            monarr_count: usize::from(live.plex_connected),
            detail: plex_detail,
        });
    }

    if !unresolved.is_empty() {
        blockers.push("Resolve the missing credentials before activation".into());
    }
    if up_tv > live.tv_items || up_movies > live.movie_items {
        blockers.push(
            "The target catalog has fewer series or movies than the corresponding source".into(),
        );
    }
    if !topology.path_issues.is_empty()
        || topology
            .hardlink_checks
            .iter()
            .any(|h| h.status == HardlinkStatus::PathUnreachable)
    {
        blockers.push("A required path is unreachable".into());
    }
    let sum: usize = dimensions.iter().map(|d| usize::from(d.score)).sum();
    let overall_score = (sum / dimensions.len().max(1)) as u8;
    let readiness = if !blockers.is_empty() {
        CutoverReadiness::Blocked
    } else if !warnings.is_empty() {
        CutoverReadiness::ReadyWithWarnings
    } else {
        CutoverReadiness::Ready
    };

    ParityScorecard {
        evaluated_at: Utc::now(),
        overall_score,
        readiness,
        dimensions,
        unresolved_secrets: unresolved,
        blockers,
        warnings,
    }
}
