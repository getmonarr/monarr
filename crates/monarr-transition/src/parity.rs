use crate::types::{
    AuthHarvestStatus, CutoverReadiness, DiscoveryReport, HardlinkStatus, MonarrLiveSnapshot,
    ParityBadge, ParityDimension, ParityScorecard, TopologyReport, UnresolvedSecretPrompt,
};
use chrono::Utc;

pub fn collect_unresolved_secrets(
    discovery: &DiscoveryReport,
    sealed_vault_keys: &[String],
) -> Vec<UnresolvedSecretPrompt> {
    let mut prompts = Vec::new();
    for app in &discovery.apps {
        if let AuthHarvestStatus::NeedsManualSecret { missing_fields } = &app.auth_status {
            for field in missing_fields {
                let vault_key = format!("arr_sync.{}.{}", app.id, field);
                let alt_key = match (app.kind, field.as_str()) {
                    (crate::types::UpstreamAppKind::Qbittorrent, "password") => {
                        "clients.qbittorrent.password".to_string()
                    }
                    (crate::types::UpstreamAppKind::Transmission, "password") => {
                        "clients.transmission.password".to_string()
                    }
                    (crate::types::UpstreamAppKind::Plex, "token") => "plex.token".to_string(),
                    _ => vault_key.clone(),
                };
                if sealed_vault_keys.contains(&alt_key) || sealed_vault_keys.contains(&vault_key) {
                    continue;
                }
                prompts.push(UnresolvedSecretPrompt {
                    vault_key: alt_key,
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

    // 1. Catalog parity
    let est_cat = discovery.ecosystem.estimated_catalog_items;
    let (cat_badge, cat_score, cat_detail) = if est_cat == 0 {
        (
            ParityBadge::Pass,
            100,
            format!("{} catalog item(s) ready in Monarr", live.catalog_items),
        )
    } else if live.catalog_items >= est_cat {
        (
            ParityBadge::Pass,
            100,
            format!(
                "Synced {}/{} upstream catalog items",
                live.catalog_items, est_cat
            ),
        )
    } else if live.catalog_items > 0 {
        let pct = ((live.catalog_items * 100) / est_cat).min(99) as u8;
        warnings.push(format!(
            "Catalog partially synced ({} of ~{} items); run Shadow Sync again after resolving API keys",
            live.catalog_items, est_cat
        ));
        (
            ParityBadge::Warn,
            pct,
            format!(
                "Synced {} of ~{} estimated items",
                live.catalog_items, est_cat
            ),
        )
    } else {
        warnings.push("Shadow Sync has not populated catalog items yet".into());
        (
            ParityBadge::Warn,
            25,
            format!("0 of ~{est_cat} items synced yet"),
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

    // 5. Transfers & Strict-Whitelist Safety
    let strict_needed = topology
        .whitelist_checks
        .iter()
        .filter(|w| w.strict_whitelist)
        .count();
    let strict_pinned = topology
        .whitelist_checks
        .iter()
        .filter(|w| {
            w.strict_whitelist
                && live.tracker_routes.get(&w.domain).copied()
                    == Some(monarr_core::TransferBackendKind::Qbittorrent)
        })
        .count();
    let (wl_badge, wl_score, wl_detail) = if strict_needed == 0 {
        (
            ParityBadge::Pass,
            100,
            "No strict-whitelist tracker constraints pending".into(),
        )
    } else if strict_pinned == strict_needed {
        (
            ParityBadge::Pass,
            100,
            format!(
                "{strict_pinned}/{strict_needed} strict-whitelist trackers pinned to qBittorrent"
            ),
        )
    } else {
        blockers.push(format!(
            "Strict-whitelist trackers ({strict_pinned}/{strict_needed}) must be pinned to external qBittorrent before cutover"
        ));
        (
            ParityBadge::Fail,
            0,
            format!("{strict_pinned}/{strict_needed} strict-whitelist trackers pinned"),
        )
    };
    dimensions.push(ParityDimension {
        key: "transfers_and_whitelist".into(),
        label: "Transfers & Whitelist Safety".into(),
        badge: wl_badge,
        score: wl_score,
        upstream_count: strict_needed,
        monarr_count: strict_pinned,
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
