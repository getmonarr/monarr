use crate::types::{
    DiscoveryReport, HardlinkCheck, HardlinkStatus, MountMapping, PathMappingIssue, TopologyReport,
    TrackerWhitelistCheck, UpstreamAppKind,
};
use monarr_core::TransferBackendKind;
use monarr_storage::StorageEngine;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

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

    // Resolve root folders per domain
    for app in &discovery.apps {
        let app_mounts = if app.mounts.is_empty() {
            &report.merged_mounts
        } else {
            &app.mounts
        };
        for rf in &app.root_folders {
            let resolved =
                translate_container_path(rf, app_mounts, &discovery.ecosystem.remote_path_mappings);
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
            let resolved =
                translate_container_path(dd, app_mounts, &discovery.ecosystem.remote_path_mappings);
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

    // Strict-whitelist tracker checks
    let mut seen_domains = BTreeSet::new();
    for idx in &discovery.ecosystem.indexers {
        if let Some(ref dom) = idx.tracker_domain {
            if !seen_domains.insert(dom.clone()) {
                continue;
            }
            if idx.strict_whitelist {
                report.whitelist_checks.push(TrackerWhitelistCheck {
                    domain: dom.clone(),
                    indexer_name: idx.name.clone(),
                    strict_whitelist: true,
                    forced_backend: TransferBackendKind::Qbittorrent,
                    reason: format!(
                        "Strict-whitelist private tracker '{dom}' automatically pinned to external qBittorrent (native_bt blocked by default)"
                    ),
                });
            }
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
    remote_mappings: &[crate::types::HarvestedRemotePathMapping],
) -> PathBuf {
    // 1. Check remote path mappings first (e.g. /downloads -> /data/torrents)
    let mut candidate = raw.to_path_buf();
    let mut best_rm_len = 0usize;
    for rm in remote_mappings {
        if candidate.starts_with(&rm.remote_path) {
            let len = rm.remote_path.as_os_str().len();
            if len > best_rm_len {
                if let Ok(rel) = candidate.strip_prefix(&rm.remote_path) {
                    candidate = if rel.as_os_str().is_empty() {
                        rm.local_path.clone()
                    } else {
                        rm.local_path.join(rel)
                    };
                    best_rm_len = len;
                }
            }
        }
    }

    // 2. If it already exists on host directly, keep it unless a Docker mount overrides a container prefix
    let mut best_mount: Option<&MountMapping> = None;
    let mut best_len = 0usize;
    for m in mounts {
        if m.container_path.as_os_str() == "/" {
            continue;
        }
        if candidate.starts_with(&m.container_path) {
            let len = m.container_path.as_os_str().len();
            if len > best_len {
                best_len = len;
                best_mount = Some(m);
            }
        }
    }

    if let Some(m) = best_mount {
        if let Ok(rel) = candidate.strip_prefix(&m.container_path) {
            return if rel.as_os_str().is_empty() {
                m.host_path.clone()
            } else {
                m.host_path.join(rel)
            };
        }
    }
    candidate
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
