use crate::types::{
    DiscoveredApp, DiscoveryReport, HardlinkCheck, HardlinkStatus, HarvestedRemotePathMapping,
    MountMapping, PathMappingIssue, TopologyReport, TrackerWhitelistCheck, UpstreamAppKind,
};
use monarr_core::TransferBackendKind;
use monarr_storage::StorageEngine;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

fn is_retired_downloader(kind: UpstreamAppKind) -> bool {
    matches!(kind, UpstreamAppKind::Sabnzbd | UpstreamAppKind::Nzbget)
}

fn app_non_loopback_hosts(app: &DiscoveredApp) -> Vec<String> {
    let is_loopback = |s: &str| matches!(s, "127.0.0.1" | "localhost" | "::1");
    let mut hosts = Vec::new();
    for raw_u in app.url.iter().chain(app.candidate_urls.iter()) {
        if let Ok(parsed) = url::Url::parse(raw_u) {
            if let Some(h) = parsed.host_str() {
                let h_low = h.trim().to_ascii_lowercase();
                if !h_low.is_empty() && !is_loopback(&h_low) {
                    hosts.push(h_low);
                }
            }
        }
    }
    for val in [&app.container_name, &app.compose_service]
        .into_iter()
        .flatten()
    {
        let v = val.trim().to_ascii_lowercase();
        if !v.is_empty() && !is_loopback(&v) {
            hosts.push(v);
        }
    }
    for s in [&app.id, &app.name] {
        let v = s.trim().to_ascii_lowercase();
        if !v.is_empty() && !is_loopback(&v) {
            hosts.push(v);
        }
    }
    hosts
}

pub(crate) fn is_retired_downloader_remote_mapping(
    rm: &HarvestedRemotePathMapping,
    all_apps: &[DiscoveredApp],
) -> bool {
    let source_low = rm.source_app_id.trim().to_ascii_lowercase();
    if matches!(source_low.as_str(), "sabnzbd" | "nzbget")
        || all_apps
            .iter()
            .any(|a| is_retired_downloader(a.kind) && a.id.trim().eq_ignore_ascii_case(&source_low))
    {
        return true;
    }
    let host_low = rm.host.trim().to_ascii_lowercase();
    if host_low.is_empty() {
        return false;
    }
    if matches!(host_low.as_str(), "sabnzbd" | "nzbget") {
        return true;
    }
    all_apps
        .iter()
        .filter(|a| is_retired_downloader(a.kind))
        .any(|a| app_non_loopback_hosts(a).iter().any(|h| h == &host_low))
}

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
        .filter(|rm| {
            !is_retired_downloader_remote_mapping(rm, all_apps)
                && remote_mapping_matches_app(rm, app)
        })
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
                .find(|a| {
                    !is_retired_downloader(a.kind)
                        && a.id == rm.source_app_id
                        && !a.mounts.is_empty()
                })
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

    // Collect deduplicated mounts (retired Usenet downloaders cannot grant storage mounts)
    let mut mount_set: BTreeSet<(PathBuf, PathBuf, bool)> = BTreeSet::new();
    for app in &discovery.apps {
        if is_retired_downloader(app.kind) {
            continue;
        }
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

    struct TranslatedRoot<'a> {
        app: &'a DiscoveredApp,
        container_path: &'a Path,
        resolved: PathBuf,
    }

    // Book roots are claimed per scanner instance first so duplicate or nested
    // ownership across Readarr and Chaptarr is resolved before any assignment.
    let mut book_claims: Vec<RootClaim> = Vec::new();
    let mut public_media_roots: Vec<TranslatedRoot<'_>> = Vec::new();
    let mut download_roots: Vec<TranslatedRoot<'_>> = Vec::new();

    // Resolve root folders and download dirs via mount + remote translation first
    // so disallowed Whisparr roots are known before any probes or public assignment.
    // Retired Usenet downloaders (SABnzbd/NZBGet) never contribute library or download roots.
    for app in &discovery.apps {
        if is_retired_downloader(app.kind) {
            continue;
        }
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
            match app.kind {
                UpstreamAppKind::Whisparr => {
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
                    push_unique(&mut report.resolved_adult_roots, resolved);
                }
                UpstreamAppKind::Sonarr
                | UpstreamAppKind::Radarr
                | UpstreamAppKind::Lidarr
                | UpstreamAppKind::Readarr
                | UpstreamAppKind::Chaptarr
                | UpstreamAppKind::Kapowarr => {
                    public_media_roots.push(TranslatedRoot {
                        app,
                        container_path: rf.as_path(),
                        resolved,
                    });
                }
                _ => {}
            }
        }
        if app.kind != UpstreamAppKind::Whisparr {
            for dd in &app.download_dirs {
                let resolved = resolve_download_dir(
                    dd,
                    app,
                    &discovery.apps,
                    &report.merged_mounts,
                    &discovery.ecosystem.remote_path_mappings,
                );
                download_roots.push(TranslatedRoot {
                    app,
                    container_path: dd.as_path(),
                    resolved,
                });
            }
        }
    }

    // Disjoint root check: exclude any public media or download root that is equal to,
    // nested under, or an ancestor of a resolved Whisparr root before any probes/scans.
    let disallowed_keys: Vec<Vec<PathBuf>> = report
        .resolved_adult_roots
        .iter()
        .map(|r| ownership_keys(r.as_path()))
        .collect();
    let conflicts_with_whisparr = |p: &Path| {
        if p.as_os_str().is_empty() || disallowed_keys.is_empty() {
            return false;
        }
        let keys = ownership_keys(p);
        disallowed_keys.iter().any(|wk| {
            keys.iter()
                .any(|k| wk.iter().any(|w| k.starts_with(w) || w.starts_with(k)))
        })
    };

    for item in public_media_roots {
        if conflicts_with_whisparr(&item.resolved) {
            report.path_issues.push(PathMappingIssue {
                app_id: item.app.id.clone(),
                container_path: PathBuf::new(),
                resolved_host_path: None,
                exists_on_host: false,
                issue: format!(
                    "{} root folder conflicts with a restricted root and was excluded",
                    item.app.name,
                ),
                fix_hint: "Configure a disjoint root folder that does not overlap with restricted roots, then rerun discovery".to_string(),
            });
            continue;
        }
        let unreachable_issue = (!item.resolved.exists()).then_some(report.path_issues.len());
        if unreachable_issue.is_some() {
            report.path_issues.push(PathMappingIssue {
                app_id: item.app.id.clone(),
                container_path: item.container_path.to_path_buf(),
                resolved_host_path: Some(item.resolved.clone()),
                exists_on_host: false,
                issue: format!(
                    "{} root folder '{}' -> '{}' is not reachable from Monarr host",
                    item.app.name,
                    item.container_path.display(),
                    item.resolved.display()
                ),
                fix_hint: format!("-v /path/on/host:{}:rw", item.container_path.display()),
            });
        }
        match item.app.kind {
            UpstreamAppKind::Sonarr => push_unique(&mut report.resolved_tv_roots, item.resolved),
            UpstreamAppKind::Radarr => push_unique(&mut report.resolved_movie_roots, item.resolved),
            UpstreamAppKind::Lidarr => push_unique(&mut report.resolved_music_roots, item.resolved),
            UpstreamAppKind::Readarr | UpstreamAppKind::Chaptarr => claim_root(
                &mut book_claims,
                item.app,
                item.container_path,
                item.resolved,
                unreachable_issue,
            ),
            UpstreamAppKind::Kapowarr => {
                push_unique(&mut report.resolved_comic_roots, item.resolved)
            }
            _ => {}
        }
    }

    for item in download_roots {
        if conflicts_with_whisparr(&item.resolved) {
            report.path_issues.push(PathMappingIssue {
                app_id: item.app.id.clone(),
                container_path: PathBuf::new(),
                resolved_host_path: None,
                exists_on_host: false,
                issue: format!(
                    "{} download path conflicts with a restricted root and was excluded",
                    item.app.name,
                ),
                fix_hint: "Configure a disjoint download path that does not overlap with restricted roots, then rerun discovery".to_string(),
            });
            continue;
        }
        if !item.resolved.exists() {
            report.path_issues.push(PathMappingIssue {
                app_id: item.app.id.clone(),
                container_path: item.container_path.to_path_buf(),
                resolved_host_path: Some(item.resolved.clone()),
                exists_on_host: false,
                issue: format!(
                    "{} download path '{}' -> '{}' is not reachable from Monarr host",
                    item.app.name,
                    item.container_path.display(),
                    item.resolved.display()
                ),
                fix_hint: format!("-v /path/on/host:{}:rw", item.container_path.display()),
            });
        }
        push_unique(&mut report.resolved_download_roots, item.resolved);
    }

    // Fail closed on duplicate or nested book ownership. Conflicted roots stay
    // unassigned, get no hardlink proof and only ever receive read-only advice.
    let book_rivals = root_ownership_conflicts(&book_claims);
    let mut locked_roots: Vec<PathBuf> = Vec::new();
    for (claim, rivals) in book_claims.iter().zip(&book_rivals) {
        if rivals.is_empty() {
            push_unique(&mut report.resolved_book_roots, claim.resolved.clone());
            continue;
        }
        push_unique(&mut locked_roots, claim.resolved.clone());
        let ro_hint = format!("-v /path/on/host:{}:ro", claim.container_path.display());
        for &idx in &claim.unreachable_issues {
            report.path_issues[idx].fix_hint = ro_hint.clone();
        }
        let rival_desc = rivals
            .iter()
            .map(|&j| {
                format!(
                    "{} '{}'",
                    book_claims[j].owner_name,
                    book_claims[j].resolved.display()
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        report.path_issues.push(PathMappingIssue {
            app_id: claim.owner_id.clone(),
            container_path: claim.container_path.clone(),
            resolved_host_path: Some(claim.resolved.clone()),
            exists_on_host: claim.resolved.exists(),
            issue: format!(
                "{} book root '{}' -> '{}' duplicates or nests with {rival_desc}. The root stays unassigned and read-only until one instance owns it",
                claim.owner_name,
                claim.container_path.display(),
                claim.resolved.display(),
            ),
            fix_hint: "Give each Readarr or Chaptarr instance a disjoint sibling root such as /books and /audiobooks, then rerun discovery".to_string(),
        });
    }
    let locked_keys: Vec<Vec<PathBuf>> = locked_roots
        .iter()
        .map(|r| ownership_keys(r.as_path()))
        .collect();
    let is_locked = |p: &Path| {
        !locked_keys.is_empty() && {
            let keys = ownership_keys(p);
            locked_keys
                .iter()
                .any(|lk| keys.iter().any(|k| lk.iter().any(|l| k.starts_with(l))))
        }
    };

    // Hardlink proof across (download_root, library_root) pairs
    let domain_pairs: &[(&str, &[PathBuf])] = &[
        ("tv", &report.resolved_tv_roots),
        ("movies", &report.resolved_movie_roots),
        ("music", &report.resolved_music_roots),
        ("books", &report.resolved_book_roots),
        ("comics", &report.resolved_comic_roots),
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
                    "Strict-whitelist private tracker '{dom}' automatically pinned to verified external {forced_backend}"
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
            || conflicts_with_whisparr(&m.host_path)
        {
            continue;
        }
        if seen_host_mounts.insert(m.host_path.clone()) {
            let mode = if m.read_only || is_locked(&m.host_path) {
                "ro"
            } else {
                "rw"
            };
            report.docker_volume_flags.push(format!(
                "{}:{}:{}",
                m.host_path.display(),
                m.host_path.display(),
                mode
            ));
        }
    }
    // A nested read-only overlay keeps a conflicted root read-only even when a
    // broader shared parent volume stays writable.
    for root in &locked_roots {
        if seen_host_mounts.insert(root.clone()) {
            report
                .docker_volume_flags
                .push(format!("{}:{}:ro", root.display(), root.display()));
        }
    }
    for root in report
        .resolved_tv_roots
        .iter()
        .chain(report.resolved_movie_roots.iter())
        .chain(report.resolved_music_roots.iter())
        .chain(report.resolved_book_roots.iter())
        .chain(report.resolved_comic_roots.iter())
        .chain(report.resolved_download_roots.iter())
    {
        if seen_host_mounts.insert(root.clone()) {
            let mode = if is_locked(root) { "ro" } else { "rw" };
            report.docker_volume_flags.push(format!(
                "{}:{}:{mode}",
                root.display(),
                root.display()
            ));
        }
    }

    report
}

/// A library root claimed by one upstream scanner instance.
struct RootClaim {
    owner_id: String,
    owner_name: String,
    container_path: PathBuf,
    resolved: PathBuf,
    unreachable_issues: Vec<usize>,
}

/// Record a root claim, folding repeats of the same root by the same instance
/// into one claim (coherent dedup).
fn claim_root(
    claims: &mut Vec<RootClaim>,
    app: &DiscoveredApp,
    container_path: &Path,
    resolved: PathBuf,
    unreachable_issue: Option<usize>,
) {
    if resolved.as_os_str().is_empty() {
        return;
    }
    if let Some(existing) = claims
        .iter_mut()
        .find(|c| c.owner_id == app.id && c.resolved == resolved)
    {
        existing.unreachable_issues.extend(unreachable_issue);
        return;
    }
    claims.push(RootClaim {
        owner_id: app.id.clone(),
        owner_name: app.name.clone(),
        container_path: container_path.to_path_buf(),
        resolved,
        unreachable_issues: unreachable_issue.into_iter().collect(),
    });
}

/// For each claim, the indices of claims from other instances whose root is
/// identical, an ancestor or a descendant.
fn root_ownership_conflicts(claims: &[RootClaim]) -> Vec<Vec<usize>> {
    let keys: Vec<Vec<PathBuf>> = claims.iter().map(|c| ownership_keys(&c.resolved)).collect();
    let mut rivals = vec![Vec::new(); claims.len()];
    for i in 0..claims.len() {
        for j in (i + 1)..claims.len() {
            if claims[i].owner_id == claims[j].owner_id {
                continue;
            }
            let overlap = keys[i]
                .iter()
                .any(|a| keys[j].iter().any(|b| a.starts_with(b) || b.starts_with(a)));
            if overlap {
                rivals[i].push(j);
                rivals[j].push(i);
            }
        }
    }
    rivals
}

/// Comparison forms for a host path. The lexical form folds `.` and `..`, and
/// the canonical form (when the path exists) also catches symlinked aliases.
pub(crate) fn ownership_keys(path: &Path) -> Vec<PathBuf> {
    let mut lexical = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match lexical.components().next_back() {
                Some(Component::Normal(_)) => {
                    lexical.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => lexical.push(".."),
            },
            other => lexical.push(other.as_os_str()),
        }
    }
    let mut keys = vec![lexical.clone()];
    if let Ok(canonical) = std::fs::canonicalize(path) {
        if !keys.contains(&canonical) {
            keys.push(canonical);
        }
    } else {
        let mut cur = Some(lexical.as_path());
        while let Some(p) = cur {
            if let Ok(canon_ancestor) = std::fs::canonicalize(p) {
                let resolved = match lexical.strip_prefix(p) {
                    Ok(tail) if !tail.as_os_str().is_empty() => canon_ancestor.join(tail),
                    _ => canon_ancestor,
                };
                if !keys.contains(&resolved) {
                    keys.push(resolved);
                }
                break;
            }
            cur = p.parent();
        }
    }
    keys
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

fn check_hardlink_pair(domain: &str, dl: &Path, lib: &Path) -> HardlinkCheck {
    if !dl.exists() {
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
    }
    if !lib.exists() {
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
    }

    let dl_dev = StorageEngine::inspect_file(dl).ok().map(|f| f.dev);
    let lib_dev = StorageEngine::inspect_file(lib).ok().map(|f| f.dev);

    match StorageEngine::same_filesystem(dl, lib) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AuthHarvestStatus, DiscoverySource, HarvestedEcosystemData};
    use std::collections::BTreeMap;

    fn host(rel: &str) -> PathBuf {
        Path::new("/nonexistent-monarr-p11a").join(rel)
    }

    fn synthetic_app(
        id: &str,
        kind: UpstreamAppKind,
        mounts: &[(&str, &str)],
        roots: &[&str],
        downloads: &[&str],
    ) -> DiscoveredApp {
        DiscoveredApp {
            id: id.to_string(),
            kind,
            name: id.to_string(),
            family: kind.family(),
            sources: vec![DiscoverySource::ManualRemote],
            url: None,
            candidate_urls: Vec::new(),
            url_base: None,
            port: None,
            reachable: false,
            container_id: None,
            container_name: None,
            container_image: None,
            container_running: None,
            compose_file: None,
            compose_service: None,
            unraid_template: None,
            config_dir: None,
            config_file: None,
            db_file: None,
            mounts: mounts
                .iter()
                .map(|(h, c)| MountMapping {
                    host_path: host(h),
                    container_path: PathBuf::from(c),
                    read_only: false,
                })
                .collect(),
            root_folders: roots.iter().map(PathBuf::from).collect(),
            download_dirs: downloads.iter().map(PathBuf::from).collect(),
            username: None,
            vault_slots: Vec::new(),
            auth_status: AuthHarvestStatus::NoAuthRequired,
            recommended_modules: Vec::new(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn nested_and_duplicate_book_roots_across_instances_fail_closed() {
        // Readarr owns /books, Chaptarr owns /books/audio beneath it, both claim
        // /shared, and Chaptarr's sibling /books2 must not be mistaken for /books.
        let readarr = synthetic_app(
            "readarr-ebooks",
            UpstreamAppKind::Readarr,
            &[
                ("books", "/books"),
                ("shared", "/shared"),
                ("downloads", "/downloads"),
            ],
            &["/books", "/books", "/shared"],
            &["/downloads"],
        );
        let chaptarr = synthetic_app(
            "chaptarr-audio",
            UpstreamAppKind::Chaptarr,
            &[
                ("books/audio", "/audiobooks"),
                ("books2", "/books2"),
                ("shared", "/shared"),
            ],
            &["/audiobooks", "/books2", "/books2", "/shared"],
            &[],
        );
        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![readarr, chaptarr],
            ecosystem: HarvestedEcosystemData::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };
        let report = analyze_topology(&discovery);
        let conflicted = [host("books"), host("books/audio"), host("shared")];
        let books2 = host("books2");

        // Only the sibling survives, and repeats by one instance fold into one root.
        assert_eq!(report.resolved_book_roots, vec![books2.clone()]);

        // Every conflicted (instance, root) pair is reported exactly once.
        let mut conflicts: Vec<(String, PathBuf)> = report
            .path_issues
            .iter()
            .filter(|i| i.issue.contains("duplicates or nests"))
            .map(|i| (i.app_id.clone(), i.resolved_host_path.clone().unwrap()))
            .collect();
        conflicts.sort();
        assert_eq!(
            conflicts,
            vec![
                ("chaptarr-audio".to_string(), host("books/audio")),
                ("chaptarr-audio".to_string(), host("shared")),
                ("readarr-ebooks".to_string(), host("books")),
                ("readarr-ebooks".to_string(), host("shared")),
            ]
        );

        // Conflicted roots get no hardlink proof.
        let book_libs: Vec<&Path> = report
            .hardlink_checks
            .iter()
            .filter(|c| c.domain == "books")
            .map(|c| c.library_path.as_path())
            .collect();
        assert_eq!(book_libs, vec![books2.as_path()]);

        // No fix hint or volume flag can make a conflicted root writable.
        let under_conflict = |p: &Path| conflicted.iter().any(|c| p.starts_with(c));
        for issue in &report.path_issues {
            if issue
                .resolved_host_path
                .as_deref()
                .is_some_and(under_conflict)
            {
                assert!(!issue.fix_hint.contains(":rw"), "{issue:?}");
            }
        }
        for flag in &report.docker_volume_flags {
            if let Some(spec) = flag.strip_suffix(":rw") {
                let host_path = Path::new(spec.split(':').next().unwrap_or_default());
                assert!(
                    !under_conflict(host_path),
                    "writable conflicted flag {flag}"
                );
            }
        }
        let flag = |p: &Path, mode: &str| format!("{}:{}:{mode}", p.display(), p.display());
        for root in &conflicted {
            assert!(
                report.docker_volume_flags.contains(&flag(root, "ro")),
                "missing read-only flag for {}",
                root.display()
            );
        }

        // The non-conflicting sibling keeps its normal writable advice.
        assert!(report.docker_volume_flags.contains(&flag(&books2, "rw")));
        assert!(report.path_issues.iter().any(|i| {
            i.resolved_host_path.as_deref() == Some(books2.as_path())
                && i.fix_hint == "-v /path/on/host:/books2:rw"
        }));
    }

    #[test]
    fn whisparr_roots_exclude_overlapping_public_and_download_roots_after_translation() {
        let tmp = tempfile::tempdir().expect("create inert tempdir");
        let base = tmp.path();
        let adult = base.join("adult");
        let adult_nested = adult.join("nested");
        let adult_similar = base.join("adult_safe");
        let tv_safe = base.join("tv_safe");
        let dl_safe = base.join("dl_safe");
        for dir in [&adult, &adult_nested, &adult_similar, &tv_safe, &dl_safe] {
            std::fs::create_dir_all(dir).expect("create tempdir fixtures");
        }

        #[cfg(unix)]
        let symlink_alias = {
            let link = base.join("alias_to_adult");
            std::os::unix::fs::symlink(&adult, &link).expect("create symlink alias");
            link
        };

        let mount = |host_path: PathBuf, container_path: &str| MountMapping {
            host_path,
            container_path: PathBuf::from(container_path),
            read_only: false,
        };
        let app_with_mounts = |id: &str,
                               kind: UpstreamAppKind,
                               mounts: Vec<MountMapping>,
                               roots: &[&str],
                               downloads: &[&str]| {
            let mut app = synthetic_app(id, kind, &[], roots, downloads);
            app.mounts = mounts;
            app
        };

        let whisparr = app_with_mounts(
            "whisparr-private",
            UpstreamAppKind::Whisparr,
            vec![mount(adult.clone(), "/adult")],
            &["/adult"],
            &[],
        );
        let sonarr = app_with_mounts(
            "sonarr-public",
            UpstreamAppKind::Sonarr,
            vec![
                mount(adult.clone(), "/tv_equal"),
                mount(adult_nested.clone(), "/tv_nested"),
                mount(base.to_path_buf(), "/data"),
                mount(tv_safe.clone(), "/tv_safe"),
            ],
            &["/tv_equal", "/tv_nested", "/data", "/tv_safe"],
            &[],
        );
        let radarr = app_with_mounts(
            "radarr-similar",
            UpstreamAppKind::Radarr,
            vec![mount(adult_similar.clone(), "/movies_similar")],
            &["/movies_similar"],
            &[],
        );
        #[cfg(unix)]
        let lidarr = app_with_mounts(
            "lidarr-symlink",
            UpstreamAppKind::Lidarr,
            vec![mount(symlink_alias.clone(), "/music_link")],
            &["/music_link/nonexistent_tail"],
            &[],
        );
        let qbit = app_with_mounts(
            "qbit-dl",
            UpstreamAppKind::Qbittorrent,
            vec![mount(dl_safe.clone(), "/dl_safe")],
            &[],
            &["/remote/dl/adult/incoming", "/dl_safe"],
        );

        let mut apps = vec![sonarr, radarr, qbit, whisparr];
        #[cfg(unix)]
        apps.push(lidarr);

        let mut ecosystem = HarvestedEcosystemData::default();
        ecosystem
            .remote_path_mappings
            .push(HarvestedRemotePathMapping {
                source_app_id: "sonarr-public".to_string(),
                host: "qbit-dl".to_string(),
                remote_path: PathBuf::from("/remote/dl"),
                local_path: PathBuf::from("/data"),
            });

        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps,
            ecosystem,
            secrets_sealed_count: 0,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };
        let report = analyze_topology(&discovery);

        assert_eq!(report.resolved_adult_roots, vec![adult.clone()]);
        assert_eq!(report.resolved_tv_roots, vec![tv_safe.clone()]);
        assert_eq!(report.resolved_movie_roots, vec![adult_similar.clone()]);
        assert!(report.resolved_music_roots.is_empty());
        assert_eq!(report.resolved_download_roots, vec![dl_safe.clone()]);

        for check in &report.hardlink_checks {
            assert_eq!(check.download_path, dl_safe);
            assert!(
                check.library_path == tv_safe || check.library_path == adult_similar,
                "unexpected hardlink check for conflicting root: {check:?}"
            );
        }

        let flag = |p: &Path, mode: &str| format!("{}:{}:{mode}", p.display(), p.display());
        assert!(report.docker_volume_flags.contains(&flag(&tv_safe, "rw")));
        assert!(report
            .docker_volume_flags
            .contains(&flag(&adult_similar, "rw")));
        assert!(report.docker_volume_flags.contains(&flag(&dl_safe, "rw")));
        for forbidden_flag_path in [&adult, &adult_nested, base] {
            assert!(
                !report
                    .docker_volume_flags
                    .iter()
                    .any(|f| f.starts_with(&format!("{}:", forbidden_flag_path.display()))),
                "forbidden path leaked into docker_volume_flags: {forbidden_flag_path:?}"
            );
        }

        let conflict_issues: Vec<&PathMappingIssue> = report
            .path_issues
            .iter()
            .filter(|i| i.issue.contains("conflicts with a restricted root"))
            .collect();
        // 3 from sonarr (/tv_equal, /tv_nested, /data), 1 from qbit (/remote/dl/adult/incoming),
        // plus 1 from lidarr (/music_link/nonexistent_tail) on unix.
        let expected_conflicts = if cfg!(unix) { 5 } else { 4 };
        assert_eq!(
            conflict_issues.len(),
            expected_conflicts,
            "{conflict_issues:?}"
        );
        for issue in conflict_issues {
            assert_eq!(issue.resolved_host_path, None);
            assert!(!issue.exists_on_host);
            assert!(!issue.fix_hint.contains(":rw"));
            let combined = format!(
                "{} {} {}",
                issue.container_path.display(),
                issue.issue,
                issue.fix_hint
            )
            .to_ascii_lowercase();
            assert!(!combined.contains("whisparr"));
            assert!(!combined.contains("adult"));
        }
    }

    #[test]
    fn whisparr_conflict_issues_redact_restricted_container_paths() {
        let tmp = tempfile::tempdir().expect("create inert tempdir");
        let base = tmp.path();
        let adult = base.join("adult");
        let tv_safe = base.join("tv_safe");
        std::fs::create_dir_all(&adult).expect("create adult dir");
        std::fs::create_dir_all(&tv_safe).expect("create tv_safe dir");

        let mut whisparr = synthetic_app(
            "whisparr-private",
            UpstreamAppKind::Whisparr,
            &[],
            &["/adult"],
            &[],
        );
        whisparr.mounts = vec![MountMapping {
            host_path: adult.clone(),
            container_path: PathBuf::from("/adult"),
            read_only: false,
        }];
        let mut sonarr = synthetic_app(
            "sonarr-public",
            UpstreamAppKind::Sonarr,
            &[],
            &["/media/adult", "/tv_safe"],
            &[],
        );
        sonarr.mounts = vec![
            MountMapping {
                host_path: adult,
                container_path: PathBuf::from("/media/adult"),
                read_only: false,
            },
            MountMapping {
                host_path: tv_safe.clone(),
                container_path: PathBuf::from("/tv_safe"),
                read_only: false,
            },
        ];

        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![whisparr, sonarr],
            ecosystem: HarvestedEcosystemData::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };
        let report = analyze_topology(&discovery);

        assert_eq!(report.resolved_tv_roots, vec![tv_safe]);
        let conflicts: Vec<&PathMappingIssue> = report
            .path_issues
            .iter()
            .filter(|i| i.issue.contains("conflicts with a restricted root"))
            .collect();
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        let issue = conflicts[0];
        assert_eq!(issue.container_path, PathBuf::new());
        assert_eq!(issue.resolved_host_path, None);
        let combined = format!("{} {}", issue.issue, issue.fix_hint).to_ascii_lowercase();
        assert!(!combined.contains("whisparr"));
        assert!(!combined.contains("adult"));
    }

    #[cfg(unix)]
    #[test]
    fn ownership_keys_retains_deepest_canonical_ancestor_for_symlink_tail() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let target = tmp.path().join("real_target");
        std::fs::create_dir_all(&target).expect("create target dir");
        let link = tmp.path().join("alias");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        let path_with_tail = link.join("missing/nested");
        let keys = ownership_keys(&path_with_tail);
        let canon_target = std::fs::canonicalize(&target).expect("canonicalize target");
        let expected_canonical = canon_target.join("missing/nested");

        assert!(
            keys.contains(&path_with_tail),
            "missing lexical key: {keys:?}"
        );
        assert!(
            keys.contains(&expected_canonical),
            "missing canonical ancestor tail key: {keys:?}"
        );
    }

    #[test]
    fn retired_usenet_downloaders_do_not_grant_mounts_or_download_roots_while_qbit_is_preserved() {
        let tmp = tempfile::tempdir().expect("create inert tempdir");
        let base = tmp.path();
        let tv_lib = base.join("tv_lib");
        let qbit_dl = base.join("qbit_dl");
        let sab_only = base.join("sab_only");
        let nzb_only = base.join("nzb_only");
        for dir in [&tv_lib, &qbit_dl, &sab_only, &nzb_only] {
            std::fs::create_dir_all(dir).expect("create tempdir fixtures");
        }

        let mount = |host_path: &Path, container_path: &str| MountMapping {
            host_path: host_path.to_path_buf(),
            container_path: PathBuf::from(container_path),
            read_only: false,
        };
        let app_with_mounts = |id: &str,
                               kind: UpstreamAppKind,
                               mounts: Vec<MountMapping>,
                               roots: &[&str],
                               downloads: &[&str]| {
            let mut app = synthetic_app(id, kind, &[], roots, downloads);
            app.mounts = mounts;
            app
        };

        let sabnzbd = app_with_mounts(
            "sabnzbd-legacy",
            UpstreamAppKind::Sabnzbd,
            vec![mount(&sab_only, "/sab/downloads")],
            &[],
            &["/sab/downloads/complete", "/sab/downloads/tv"],
        );
        let nzbget = app_with_mounts(
            "nzbget-legacy",
            UpstreamAppKind::Nzbget,
            vec![mount(&nzb_only, "/nzb/completed")],
            &[],
            &["/nzb/completed/movies"],
        );
        let sonarr = app_with_mounts(
            "sonarr-tv",
            UpstreamAppKind::Sonarr,
            vec![mount(&tv_lib, "/tv"), mount(&qbit_dl, "/data/torrents")],
            &["/tv"],
            &[],
        );
        let qbit = app_with_mounts(
            "qbit-dl",
            UpstreamAppKind::Qbittorrent,
            Vec::new(),
            &[],
            &["/remote/qbit/torrents"],
        );

        let mut ecosystem = HarvestedEcosystemData::default();
        let qbit_mapping = HarvestedRemotePathMapping {
            source_app_id: "sonarr-tv".to_string(),
            host: "qbit-dl".to_string(),
            remote_path: PathBuf::from("/remote/qbit/torrents"),
            local_path: PathBuf::from("/data/torrents"),
        };
        let sab_mapping = HarvestedRemotePathMapping {
            source_app_id: "sonarr-tv".to_string(),
            host: "sabnzbd-legacy".to_string(),
            remote_path: PathBuf::from("/sab/downloads"),
            local_path: PathBuf::from("/data/sab_mapped"),
        };
        let nzb_mapping = HarvestedRemotePathMapping {
            source_app_id: "sonarr-tv".to_string(),
            host: "nzbget-legacy".to_string(),
            remote_path: PathBuf::from("/nzb/completed"),
            local_path: PathBuf::from("/data/nzb_mapped"),
        };
        ecosystem.remote_path_mappings = vec![
            qbit_mapping.clone(),
            sab_mapping.clone(),
            nzb_mapping.clone(),
        ];

        let apps = vec![sabnzbd, nzbget, sonarr, qbit];
        assert!(!is_retired_downloader_remote_mapping(&qbit_mapping, &apps));
        assert!(is_retired_downloader_remote_mapping(&sab_mapping, &apps));
        assert!(is_retired_downloader_remote_mapping(&nzb_mapping, &apps));

        let discovery = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps,
            ecosystem,
            secrets_sealed_count: 0,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };
        let report = analyze_topology(&discovery);

        assert_eq!(report.resolved_tv_roots, vec![tv_lib.clone()]);
        assert_eq!(report.resolved_download_roots, vec![qbit_dl.clone()]);

        assert!(report.merged_mounts.iter().any(|m| m.host_path == tv_lib));
        assert!(report.merged_mounts.iter().any(|m| m.host_path == qbit_dl));
        assert!(!report
            .merged_mounts
            .iter()
            .any(|m| m.host_path == sab_only || m.host_path == nzb_only));

        let flag = |p: &Path, mode: &str| format!("{}:{}:{mode}", p.display(), p.display());
        assert!(report.docker_volume_flags.contains(&flag(&tv_lib, "rw")));
        assert!(report.docker_volume_flags.contains(&flag(&qbit_dl, "rw")));
        for retired_path in [&sab_only, &nzb_only] {
            assert!(
                !report
                    .docker_volume_flags
                    .iter()
                    .any(|f| f.starts_with(&format!("{}:", retired_path.display()))),
                "retired downloader path leaked into docker_volume_flags: {retired_path:?}"
            );
        }

        assert_eq!(report.hardlink_checks.len(), 1);
        assert_eq!(report.hardlink_checks[0].download_path, qbit_dl);
        assert_eq!(report.hardlink_checks[0].library_path, tv_lib);
        assert!(!report
            .path_issues
            .iter()
            .any(|i| i.app_id == "sabnzbd-legacy" || i.app_id == "nzbget-legacy"));
    }

    #[test]
    fn retired_downloader_remote_mapping_predicate_handles_collision_loopback_and_host_ambiguity() {
        let mut sab = synthetic_app("sabnzbd-legacy", UpstreamAppKind::Sabnzbd, &[], &[], &[]);
        sab.url = Some("http://shared-host.lan:8081".to_string());
        let mut qbit = synthetic_app("qbittorrent", UpstreamAppKind::Qbittorrent, &[], &[], &[]);
        qbit.url = Some("http://shared-host.lan:8080".to_string());
        let sonarr = synthetic_app("sonarr", UpstreamAppKind::Sonarr, &[], &[], &[]);
        let apps = vec![sab, qbit, sonarr];

        let mapping = |source_app_id: &str, host: &str| HarvestedRemotePathMapping {
            source_app_id: source_app_id.to_string(),
            host: host.to_string(),
            remote_path: PathBuf::from("/remote"),
            local_path: PathBuf::from("/local"),
        };

        // Explicit retired IDs are rejected regardless of host (empty, loopback, or spoofed qbit).
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sabnzbd-legacy", ""),
            &apps
        ));
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sabnzbd-legacy", "127.0.0.1"),
            &apps
        ));
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sabnzbd-legacy", "qbittorrent"),
            &apps
        ));
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sabnzbd", "127.0.0.1"),
            &apps
        ));
        assert!(is_retired_downloader_remote_mapping(
            &mapping("nzbget", ""),
            &apps
        ));

        // Retired host aliases and shared non-loopback hostnames are conservatively rejected.
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sonarr", "sabnzbd"),
            &apps
        ));
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sonarr", "nzbget"),
            &apps
        ));
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sonarr", "sabnzbd-legacy"),
            &apps
        ));
        assert!(is_retired_downloader_remote_mapping(
            &mapping("sonarr", "shared-host.lan"),
            &apps
        ));

        // Loopback and explicit qbit mappings from non-retired sources remain allowed.
        assert!(!is_retired_downloader_remote_mapping(
            &mapping("sonarr", "127.0.0.1"),
            &apps
        ));
        assert!(!is_retired_downloader_remote_mapping(
            &mapping("sonarr", "localhost"),
            &apps
        ));
        assert!(!is_retired_downloader_remote_mapping(
            &mapping("sonarr", "qbittorrent"),
            &apps
        ));
        assert!(!is_retired_downloader_remote_mapping(
            &mapping("qbittorrent", "qbittorrent"),
            &apps
        ));
    }

    #[test]
    fn wave_a_check_hardlink_pair_reports_path_unreachable_for_missing_paths() {
        let check = check_hardlink_pair(
            "tv",
            Path::new("/definitely/missing/downloads/a"),
            Path::new("/definitely/missing/library/tv"),
        );
        assert_eq!(check.status, HardlinkStatus::PathUnreachable);
    }
}
