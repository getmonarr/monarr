use crate::types::{
    DiscoveredApp, DiscoveryReport, HardlinkCheck, HardlinkStatus, HarvestedRemotePathMapping,
    MountMapping, PathMappingIssue, TopologyReport, TrackerWhitelistCheck, UpstreamAppKind,
};
use monarr_core::TransferBackendKind;
use monarr_storage::StorageEngine;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn remote_mapping_matches_app(rm: &HarvestedRemotePathMapping, app: &DiscoveredApp) -> bool {
    let host_low = rm.host.trim().to_ascii_lowercase();
    if host_low.is_empty() || rm.source_app_id == app.id {
        return true;
    }
    let is_loopback = |s: &str| matches!(s, "127.0.0.1" | "localhost" | "::1");
    let mut app_hosts: Vec<String> = Vec::new();
    for raw_u in app.url.iter().chain(app.candidate_urls.iter()) {
        if let Ok(parsed) = url::Url::parse(raw_u) {
            if let Some(h) = parsed.host_str() {
                app_hosts.push(h.to_ascii_lowercase());
            }
        }
    }
    if let Some(ref cn) = app.container_name {
        app_hosts.push(cn.trim().to_ascii_lowercase());
    }
    if let Some(ref cs) = app.compose_service {
        app_hosts.push(cs.trim().to_ascii_lowercase());
    }
    app_hosts.push(app.id.trim().to_ascii_lowercase());
    app_hosts.push(app.name.trim().to_ascii_lowercase());

    if app_hosts.iter().any(|h| h == &host_low) {
        return true;
    }
    if is_loopback(&host_low) && app_hosts.iter().any(|h| is_loopback(h)) {
        return true;
    }
    false
}

fn translate_with_mounts_only(raw: &Path, mounts: &[MountMapping]) -> Option<PathBuf> {
    let mut best_mount: Option<&MountMapping> = None;
    let mut best_len = 0usize;
    for m in mounts {
        if m.container_path.as_os_str().is_empty() || m.container_path.as_os_str() == "/" {
            continue;
        }
        if raw.starts_with(&m.container_path) {
            let len = m.container_path.as_os_str().len();
            if len > best_len {
                best_len = len;
                best_mount = Some(m);
            }
        }
    }
    let m = best_mount?;
    let rel = raw.strip_prefix(&m.container_path).ok()?;
    Some(if rel.as_os_str().is_empty() {
        m.host_path.clone()
    } else {
        m.host_path.join(rel)
    })
}

fn resolve_download_dir(
    dd: &Path,
    app: &DiscoveredApp,
    all_apps: &[DiscoveredApp],
    merged_mounts: &[MountMapping],
    remote_mappings: &[HarvestedRemotePathMapping],
) -> PathBuf {
    // 1. If the download client's own container mounts resolve `dd` directly, prefer that exact host path.
    if let Some(direct) = translate_with_mounts_only(dd, &app.mounts) {
        return direct;
    }

    // 2. Apply longest-prefix RemotePathMapping scoped to this client's host, then resolve through the *arr app's mounts.
    let scoped: Vec<HarvestedRemotePathMapping> = remote_mappings
        .iter()
        .filter(|rm| remote_mapping_matches_app(rm, app))
        .cloned()
        .collect();

    let mut best_rm: Option<&HarvestedRemotePathMapping> = None;
    let mut best_rm_len = 0usize;
    for rm in &scoped {
        if rm.remote_path.as_os_str().is_empty() || rm.remote_path.as_os_str() == "/" {
            continue;
        }
        if dd.starts_with(&rm.remote_path) {
            let len = rm.remote_path.as_os_str().len();
            if len > best_rm_len {
                best_rm_len = len;
                best_rm = Some(rm);
            }
        }
    }
    if let Some(rm) = best_rm {
        if let Ok(rel) = dd.strip_prefix(&rm.remote_path) {
            let local_in_arr = if rel.as_os_str().is_empty() {
                rm.local_path.clone()
            } else {
                rm.local_path.join(rel)
            };
            let arr_mounts = all_apps
                .iter()
                .find(|a| a.id == rm.source_app_id && !a.mounts.is_empty())
                .map(|a| a.mounts.as_slice())
                .unwrap_or(merged_mounts);
            if local_in_arr.exists() && arr_mounts.is_empty() {
                return local_in_arr;
            }
            return translate_with_mounts_only(&local_in_arr, arr_mounts).unwrap_or(local_in_arr);
        }
    }

    if app.mounts.is_empty() && dd.exists() {
        return dd.to_path_buf();
    }
    let fallback_mounts = if app.mounts.is_empty() {
        merged_mounts
    } else {
        &app.mounts
    };
    translate_with_mounts_only(dd, fallback_mounts).unwrap_or_else(|| dd.to_path_buf())
}

/// Reconcile container/host paths, verify POSIX same-filesystem hardlinkability,
/// and enforce strict-whitelist tracker pinning.
pub fn analyze_topology(discovery: &DiscoveryReport) -> TopologyReport {
    let mut report = TopologyReport::default();

    // Collect deduplicated mounts
    let mut mount_set: BTreeSet<(PathBuf, PathBuf, bool)> = BTreeSet::new();
    for app in &discovery.apps {
        for m in &app.mounts {
            mount_set.insert((m.host_path.clone(), m.container_path.clone(), m.read_only));
        }
    }
    report.merged_mounts = mount_set
        .into_iter()
        .map(|(host_path, container_path, read_only)| MountMapping {
            host_path,
            container_path,
            read_only,
        })
        .collect();

    // Resolve root folders per domain (never apply download-client RemotePathMappings to library root folders)
    for app in &discovery.apps {
        let app_mounts = if app.mounts.is_empty() {
            &report.merged_mounts
        } else {
            &app.mounts
        };
        for rf in &app.root_folders {
            let resolved = if app.mounts.is_empty() && rf.exists() {
                rf.clone()
            } else {
                translate_container_path(rf, app_mounts, &[])
            };
            if !resolved.exists() {
                report.path_issues.push(PathMappingIssue {
                    app_id: app.id.clone(),
                    container_path: rf.clone(),
                    resolved_host_path: Some(resolved.clone()),
                    exists_on_host: false,
                    issue: format!(
                        "{} root folder '{}' -> '{}' is not reachable from Monarr host",
                        app.name,
                        rf.display(),
                        resolved.display()
                    ),
                    fix_hint: format!("-v /path/on/host:{}:rw", rf.display()),
                });
            }
            match app.kind {
                UpstreamAppKind::Sonarr => push_unique(&mut report.resolved_tv_roots, resolved),
                UpstreamAppKind::Radarr => push_unique(&mut report.resolved_movie_roots, resolved),
                UpstreamAppKind::Lidarr => push_unique(&mut report.resolved_music_roots, resolved),
                UpstreamAppKind::Readarr | UpstreamAppKind::Chaptarr => {
                    push_unique(&mut report.resolved_book_roots, resolved)
                }
                UpstreamAppKind::Kapowarr => {
                    push_unique(&mut report.resolved_comic_roots, resolved)
                }
                UpstreamAppKind::Whisparr => {
                    push_unique(&mut report.resolved_adult_roots, resolved)
                }
                _ => {}
            }
        }
        for dd in &app.download_dirs {
            let resolved = resolve_download_dir(
                dd,
                app,
                &discovery.apps,
                &report.merged_mounts,
                &discovery.ecosystem.remote_path_mappings,
            );
            if !resolved.exists() {
                report.path_issues.push(PathMappingIssue {
                    app_id: app.id.clone(),
                    container_path: dd.clone(),
                    resolved_host_path: Some(resolved.clone()),
                    exists_on_host: false,
                    issue: format!(
                        "{} download path '{}' -> '{}' is not reachable from Monarr host",
                        app.name,
                        dd.display(),
                        resolved.display()
                    ),
                    fix_hint: format!("-v /path/on/host:{}:rw", dd.display()),
                });
            }
            push_unique(&mut report.resolved_download_roots, resolved);
        }
    }

    // Hardlink proof across (download_root, library_root) pairs
    let domain_pairs: &[(&str, &[PathBuf])] = &[
        ("tv", &report.resolved_tv_roots),
        ("movies", &report.resolved_movie_roots),
        ("music", &report.resolved_music_roots),
        ("books", &report.resolved_book_roots),
    ];
    for (domain, lib_roots) in domain_pairs {
        for lib_root in *lib_roots {
            for dl_root in &report.resolved_download_roots {
                report
                    .hardlink_checks
                    .push(check_hardlink_pair(domain, dl_root, lib_root));
            }
        }
    }

    // Strict-whitelist tracker checks (emit canonical announce domains: broadcasthe.net + landof.tv for BTN, passthepopcorn.me for PTP)
    let has_qbit = discovery
        .apps
        .iter()
        .any(|a| a.kind == UpstreamAppKind::Qbittorrent)
        || discovery
            .ecosystem
            .download_clients
            .iter()
            .any(|d| d.kind == UpstreamAppKind::Qbittorrent);
    let has_transmission = discovery
        .apps
        .iter()
        .any(|a| a.kind == UpstreamAppKind::Transmission)
        || discovery
            .ecosystem
            .download_clients
            .iter()
            .any(|d| d.kind == UpstreamAppKind::Transmission);
    let forced_backend = if has_qbit || !has_transmission {
        TransferBackendKind::Qbittorrent
    } else {
        TransferBackendKind::Transmission
    };

    let mut seen_domains = BTreeSet::new();
    for idx in &discovery.ecosystem.indexers {
        if !idx.strict_whitelist {
            continue;
        }
        let dom_low = idx
            .tracker_domain
            .as_deref()
            .map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase());
        let is_btn = idx.kind == "btn_json_rpc"
            || idx.preset_id.as_deref() == Some("btn")
            || dom_low.as_deref().is_some_and(|d| {
                d == "broadcasthe.net"
                    || d.ends_with(".broadcasthe.net")
                    || d == "landof.tv"
                    || d.ends_with(".landof.tv")
            });
        let is_ptp = idx.kind == "ptp"
            || idx.preset_id.as_deref() == Some("ptp")
            || dom_low
                .as_deref()
                .is_some_and(|d| d == "passthepopcorn.me" || d.ends_with(".passthepopcorn.me"));

        let domains: Vec<String> = if is_btn {
            vec!["broadcasthe.net".to_string(), "landof.tv".to_string()]
        } else if is_ptp {
            vec!["passthepopcorn.me".to_string()]
        } else if let Some(d) = dom_low {
            vec![d]
        } else {
            Vec::new()
        };

        for dom in domains {
            if !seen_domains.insert(dom.clone()) {
                continue;
            }
            report.whitelist_checks.push(TrackerWhitelistCheck {
                domain: dom.clone(),
                indexer_name: idx.name.clone(),
                strict_whitelist: true,
                forced_backend,
                reason: format!(
                    "Strict-whitelist private tracker '{dom}' automatically pinned to external {forced_backend} (native_bt blocked by default)"
                ),
            });
        }
    }

    // Synthesize deduplicated Docker volume flags for Monarr container
    let mut seen_host_mounts = BTreeSet::new();
    for m in &report.merged_mounts {
        let dst_low = m.container_path.to_string_lossy().to_ascii_lowercase();
        if dst_low == "/config"
            || dst_low.starts_with("/config/")
            || dst_low == "/var/run/docker.sock"
        {
            continue;
        }
        if seen_host_mounts.insert(m.host_path.clone()) {
            let mode = if m.read_only { "ro" } else { "rw" };
            report.docker_volume_flags.push(format!(
                "{}:{}:{}",
                m.host_path.display(),
                m.host_path.display(),
                mode
            ));
        }
    }
    for root in report
        .resolved_tv_roots
        .iter()
        .chain(report.resolved_movie_roots.iter())
        .chain(report.resolved_music_roots.iter())
        .chain(report.resolved_book_roots.iter())
        .chain(report.resolved_download_roots.iter())
    {
        if seen_host_mounts.insert(root.clone()) {
            report
                .docker_volume_flags
                .push(format!("{}:{}:rw", root.display(), root.display()));
        }
    }

    report
}

pub fn translate_container_path(
    raw: &Path,
    mounts: &[MountMapping],
    remote_mappings: &[HarvestedRemotePathMapping],
) -> PathBuf {
    // 1. Find longest-prefix remote path mapping against unmodified `raw`.
    let mut best_rm: Option<&HarvestedRemotePathMapping> = None;
    let mut best_rm_len = 0usize;
    for rm in remote_mappings {
        if rm.remote_path.as_os_str().is_empty() || rm.remote_path.as_os_str() == "/" {
            continue;
        }
        if raw.starts_with(&rm.remote_path) {
            let len = rm.remote_path.as_os_str().len();
            if len > best_rm_len {
                best_rm_len = len;
                best_rm = Some(rm);
            }
        }
    }
    let candidate = if let Some(rm) = best_rm {
        if let Ok(rel) = raw.strip_prefix(&rm.remote_path) {
            if rel.as_os_str().is_empty() {
                rm.local_path.clone()
            } else {
                rm.local_path.join(rel)
            }
        } else {
            raw.to_path_buf()
        }
    } else {
        raw.to_path_buf()
    };

    // 2. Apply longest-prefix container-to-host Docker mount mapping.
    translate_with_mounts_only(&candidate, mounts).unwrap_or(candidate)
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.exists() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

fn check_hardlink_pair(domain: &str, dl: &Path, lib: &Path) -> HardlinkCheck {
    let Some(dl_existing) = nearest_existing_ancestor(dl) else {
        return HardlinkCheck {
            domain: domain.to_string(),
            download_path: dl.to_path_buf(),
            library_path: lib.to_path_buf(),
            status: HardlinkStatus::PathUnreachable,
            download_dev: None,
            library_dev: None,
            fix_hint: Some(format!(
                "Ensure '{}' exists or is mounted into Monarr",
                dl.display()
            )),
        };
    };
    let Some(lib_existing) = nearest_existing_ancestor(lib) else {
        return HardlinkCheck {
            domain: domain.to_string(),
            download_path: dl.to_path_buf(),
            library_path: lib.to_path_buf(),
            status: HardlinkStatus::PathUnreachable,
            download_dev: None,
            library_dev: None,
            fix_hint: Some(format!(
                "Ensure '{}' exists or is mounted into Monarr",
                lib.display()
            )),
        };
    };

    let dl_dev = StorageEngine::inspect_file(&dl_existing)
        .ok()
        .map(|f| f.dev);
    let lib_dev = StorageEngine::inspect_file(&lib_existing)
        .ok()
        .map(|f| f.dev);

    match StorageEngine::same_filesystem(&dl_existing, &lib_existing) {
        Ok(true) => HardlinkCheck {
            domain: domain.to_string(),
            download_path: dl.to_path_buf(),
            library_path: lib.to_path_buf(),
            status: HardlinkStatus::VerifiedSameFs,
            download_dev: dl_dev,
            library_dev: lib_dev,
            fix_hint: None,
        },
        Ok(false) => HardlinkCheck {
            domain: domain.to_string(),
            download_path: dl.to_path_buf(),
            library_path: lib.to_path_buf(),
            status: HardlinkStatus::CrossFilesystemCopy,
            download_dev: dl_dev,
            library_dev: lib_dev,
            fix_hint: Some(format!(
                "Mount a shared parent volume containing both '{}' and '{}' (e.g. -v /data:/data) so atomic hardlinks work instead of slow copies",
                dl.display(),
                lib.display()
            )),
        },
        Err(_) => HardlinkCheck {
            domain: domain.to_string(),
            download_path: dl.to_path_buf(),
            library_path: lib.to_path_buf(),
            status: HardlinkStatus::PathUnreachable,
            download_dev: dl_dev,
            library_dev: lib_dev,
            fix_hint: Some("Check filesystem permissions on download and library paths".into()),
        },
    }
}

fn push_unique(vec: &mut Vec<PathBuf>, val: PathBuf) {
    if !val.as_os_str().is_empty() && !vec.contains(&val) {
        vec.push(val);
    }
}
