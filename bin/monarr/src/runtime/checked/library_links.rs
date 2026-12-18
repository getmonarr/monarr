//! Read-only links. Only the normal proof evaluator may grant a shield.
//! An inode match is a way to navigate, never authority to control a torrent.
use super::super::MonarrRuntime;
use monarr_core::{contains_ownership_tag, TransferBackend, TransferBackendKind, TransferInfo};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub(in crate::runtime) async fn annotate_rows(rt: &MonarrRuntime, rows: &mut [TransferInfo]) {
    for row in rows.iter_mut() {
        row.monarr_verified = None;
        row.monarr_import_pending = false;
        row.monarr_verify_progress = None;
    }
    // Only real manifests can establish selected slots. Historical file
    // checks have independent capacity and never enter the managed-tag path.
    let mut fetches = tokio::task::JoinSet::new();
    for qb in rt.transfers.qbit_backends().await {
        let mut hashes = Vec::new();
        let mut historical = Vec::new();
        for r in rows.iter().filter(|r| {
            r.backend == TransferBackendKind::Qbittorrent
                && r.instance_id.eq_ignore_ascii_case(qb.instance_id())
                && r.progress == 1.0
        }) {
            if r.tags.iter().any(|t| contains_ownership_tag(t)) {
                hashes.push(r.info_hash.clone());
            } else {
                historical.push(r.info_hash.clone());
            }
        }
        if !historical.is_empty() {
            let qb = qb.clone();
            fetches.spawn(async move {
                let manifests = qb.historical_manifests(&historical).await;
                (qb, manifests, true)
            });
        }
        // Evaluate each page as it arrives so a slow later page cannot
        // expire the fresh manifests from an earlier one.
        for page in hashes.chunks(64) {
            let qb = qb.clone();
            let hashes = page.to_vec();
            fetches.spawn(async move {
                let manifests = qb.badge_manifests(&hashes).await;
                (qb, manifests, false)
            });
        }
    }
    while let Some(result) = fetches.join_next().await {
        if let Ok((qb, manifests, historical)) = result {
            // Unknown evidence stays unset. Never carry forward a previous shield.
            if historical {
                let _ = super::qbit::historical::annotate(rt, &qb, rows, manifests).await;
            } else {
                let _ = super::qbit::annotate_batch(rt, &qb, rows, manifests).await;
            }
        }
    }
}

#[cfg(unix)]
fn identity(path: &Path) -> Option<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    if !path.is_absolute() || path.canonicalize().ok()?.as_path() != path {
        return None;
    }
    let m = path.symlink_metadata().ok()?;
    (m.is_file() && m.ino() != 0 && m.len() > 0).then(|| (m.dev(), m.ino(), m.len()))
}
#[cfg(not(unix))]
fn identity(_: &Path) -> Option<(u64, u64, u64)> {
    None
}

pub(in crate::runtime) async fn link_episode_torrents(rt: &MonarrRuntime, val: &mut Value) {
    let Some(files) = val["files"].as_array_mut() else {
        return;
    };
    let pending = find_matches(rt, files).await.is_none();
    val["torrent_links_pending"] = json!(pending);
}

// Only a complete fleet inventory can establish that a torrent is absent.
// None tells the frontend to update the open drawer when the scan finishes.
async fn find_matches(rt: &MonarrRuntime, files: &mut [Value]) -> Option<()> {
    let mut targets = Vec::new();
    for (index, f) in files.iter_mut().enumerate() {
        f["torrent_matches"] = json!([]);
        let Some(path) = f["path"].as_str() else {
            continue;
        };
        let size = f["size_bytes"].as_u64().unwrap_or(0);
        if size == 0 {
            continue;
        }
        let key = (
            f["dev"].as_u64().unwrap_or(0),
            f["ino"].as_u64().unwrap_or(0),
            size,
        );
        targets.push((
            index,
            PathBuf::from(path),
            key,
            f["source_info_hash"].as_str().map(str::to_ascii_lowercase),
        ));
    }
    if targets.is_empty() {
        return Some(());
    }
    let clients = rt.transfers.qbit_backends().await;
    let roots = {
        let config = rt.config.read().await;
        let expected = config.clients.qbittorrent_instances.len()
            + usize::from(config.clients.qbittorrent.is_some());
        if clients.len() < expected {
            return None;
        }
        config.storage.download_roots.clone()
    };
    if clients.is_empty() {
        return Some(());
    }

    let (restricted, batch) = tokio::join!(
        rt.restricted_transfer_hashes(),
        tokio::time::timeout(
            Duration::from_millis(950),
            monarr_clients::QbittorrentBackend::library_inventories(&clients),
        )
    );
    let restricted = restricted.ok()?;
    let inventories = batch.ok()??;
    let sizes = targets.iter().map(|t| t.2 .2).collect::<HashSet<_>>();
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let mut duplicate = HashSet::new();
    for (qb, inventory) in clients.iter().zip(&inventories) {
        for t in inventory.iter() {
            let hash = t.info_hash.to_ascii_lowercase();
            if !seen.insert(hash.clone()) {
                duplicate.insert(hash);
                continue;
            }
            if hash.is_empty()
                || restricted.contains(&hash)
                || t.info_hash_v2
                    .as_ref()
                    .is_some_and(|h| restricted.contains(&h.to_ascii_lowercase()))
            {
                continue;
            }
            for (index, name, size) in t.completed_files() {
                if !sizes.contains(&size) {
                    continue;
                }
                let remote = t.save_path.join(name);
                let Ok(path) = qb.translate_remote_to_local(&remote) else {
                    continue;
                };
                if !roots.iter().any(|root| path.starts_with(root))
                    || qb.translate_local_to_remote(&path).ok().as_ref() != Some(&remote)
                {
                    continue;
                }
                paths.push((
                    path,
                    size,
                    hash.clone(),
                    qb.instance_id().to_owned(),
                    t.name.clone(),
                    index,
                ));
            }
        }
    }
    let Ok(links) = tokio::task::spawn_blocking(move || {
        let mut by_inode = HashMap::new();
        let candidates = paths.iter().map(|p| p.1).collect::<HashSet<_>>();
        for (idx, path, key, src) in targets {
            if candidates.contains(&key.2) && identity(&path) == Some(key) {
                by_inode
                    .entry(key)
                    .or_insert_with(Vec::new)
                    .push((idx, src));
            }
        }
        let mut links = Vec::new();
        for (path, size, hash, client, name, slot) in paths {
            if duplicate.contains(&hash) {
                continue;
            }
            let Some(key) = identity(&path).filter(|k| k.2 == size) else {
                continue;
            };
            if let Some(matches) = by_inode.get(&key) {
                for (idx, src) in matches {
                    links.push((
                        *idx,
                        json!({"info_hash":hash,"instance_id":client,"name":name,
                        "file_index":slot,"source":src.as_ref()==Some(&hash)}),
                    ));
                }
            }
        }
        links
    })
    .await
    else {
        return None;
    };
    // A mapping change, instance replacement or invalidation during stat
    // cancels this read. Never emit a match against a superseded listing.
    let current = rt.transfers.qbit_backends().await;
    if current.len() != clients.len()
        || current
            .iter()
            .zip(&clients)
            .zip(&inventories)
            .any(|((now, qb), inventory)| {
                !Arc::ptr_eq(now, qb) || !qb.library_inventory_current(inventory)
            })
    {
        return None;
    }
    for (idx, m) in links {
        if let Some(arr) = files[idx]["torrent_matches"].as_array_mut() {
            arr.push(m);
        }
    }
    Some(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn hardlinks_share_identity_copies_and_symlinks_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("show.mkv");
        std::fs::write(&file, b"show").unwrap();
        let hard = root.join("hard");
        std::fs::hard_link(&file, &hard).unwrap();
        let copy = root.join("copy");
        std::fs::copy(&file, &copy).unwrap();
        let symbolic = root.join("symbolic");
        std::os::unix::fs::symlink(&file, &symbolic).unwrap();
        assert!(identity(&file).is_some());
        assert_eq!(identity(&file), identity(&hard));
        assert_ne!(identity(&file), identity(&copy));
        assert!(identity(&symbolic).is_none());
    }
}
