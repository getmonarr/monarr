//! Whole-transfer and file badges for historical downloads and cross-seeds.
//! Matching a library hardlink is display evidence only. There is deliberately
//! no job, writable manifest, receipt or tag operation on this path.
use super::*;
use std::sync::Arc;

type Identity = (u64, u64, u64);
type Stamp = (Identity, i64, i64, i64, i64);

#[cfg(unix)]
fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata().ok()?;
    if !m.is_file()
        || m.dev() == 0
        || m.ino() == 0
        || m.ctime_nsec() <= 0
        || path.canonicalize().ok()?.as_path() != path
    {
        return None;
    }
    Some((
        (m.dev(), m.ino(), m.len()),
        m.ctime(),
        m.ctime_nsec(),
        m.mtime(),
        m.mtime_nsec(),
    ))
}
#[cfg(not(unix))]
fn stamp(_: &Path) -> Option<Stamp> {
    None
}

fn companion(path: &Path) -> bool {
    // Unknown formats must never silently turn a partial match into a shield.
    path.extension().and_then(|s| s.to_str()).is_some_and(|s| {
        matches!(
            s.to_ascii_lowercase().as_str(),
            "nfo"
                | "txt"
                | "srt"
                | "sub"
                | "idx"
                | "ass"
                | "ssa"
                | "vtt"
                | "sup"
                | "smi"
                | "scc"
                | "sfv"
                | "md5"
                | "sha1"
                | "sha256"
                | "jpg"
                | "jpeg"
                | "webp"
                | "png"
                | "gif"
                | "bmp"
                | "xml"
                | "json"
                | "url"
                | "log"
                | "cue"
                | "par2"
                | "ds_store"
        )
    })
}

#[derive(Debug)]
struct Slot {
    index: usize,
    path: PathBuf,
    size: u64,
    observed: Option<Stamp>,
}

fn selected(qb: &QbittorrentBackend, row: &TransferInfo, roots: &[PathBuf]) -> Option<Vec<Slot>> {
    if row.backend != TransferBackendKind::Qbittorrent
        || !row.instance_id.eq_ignore_ascii_case(qb.instance_id())
        || row.tags.iter().any(|t| contains_ownership_tag(t))
        || !row.save_path.is_absolute()
        || !complete(row)
    {
        return None;
    }
    let root = qb.translate_remote_to_local(&row.save_path).ok()?;
    if !root.is_absolute() || !roots.iter().any(|p| root.starts_with(p)) {
        return None;
    }
    let mut indices = HashSet::new();
    let mut paths = HashSet::new();
    let mut media = Vec::new();
    for f in &row.files {
        let relative = f.path.strip_prefix(&row.save_path).ok()?;
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            || !indices.insert(f.index)
            || !paths.insert(&f.path)
        {
            return None;
        }
        if f.priority == TransferFilePriority::DoNotDownload || companion(&f.path) {
            continue;
        }
        let path = qb.translate_remote_to_local(&f.path).ok()?;
        if !path.starts_with(&root)
            || qb.translate_local_to_remote(&path).ok()? != f.path
            || f.size_bytes == 0
            || monarr_core::types::is_restricted_catalog_path(&path)
        {
            return None;
        }
        media.push(Slot {
            index: f.index,
            path,
            size: f.size_bytes,
            observed: None,
        });
    }
    (!media.is_empty()).then_some(media)
}

fn project_files(files: &[Slot], proofs: &HashSet<Identity>) -> Projection {
    let mut status = project(false, Vec::new(), &HashMap::new());
    let count = files.len();
    for slot in files {
        if let Some(observed) = slot.observed {
            if proofs.contains(&observed.0) && stamp(&slot.path) == Some(observed) {
                status.verified.insert(slot.index);
            }
        }
    }
    status.all = count > 0 && count == status.verified.len();
    status
}

// A missing ownership marker on an active job cannot opt it into this fallback.
async fn excluded(rt: &MonarrRuntime) -> Result<HashSet<String>> {
    let mut hashes = rt.restricted_transfer_hashes().await?;
    let reserved = rt.db.with_conn(|conn| {
        let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let mut stmt = conn.prepare_cached(
            "SELECT lower(info_hash) FROM torrent_attempts WHERE ended_at IS NULL AND info_hash IS NOT NULL
             UNION SELECT lower(info_hash) FROM transfer_bindings WHERE blocklisted=1
             UNION SELECT lower(info_hash) FROM release_blocklist WHERE active=1 AND info_hash IS NOT NULL
             UNION SELECT lower(info_hash) FROM blocklist_entries WHERE info_hash IS NOT NULL
             UNION SELECT lower(info_hash) FROM grab_history WHERE outcome='blocklisted' AND info_hash IS NOT NULL"
        ).map_err(err)?;
        let values = stmt.query_map([], |r|r.get::<_,String>(0)).map_err(err)?;
        values.collect::<std::result::Result<Vec<_>,_>>().map_err(err)
    }).await?;
    hashes.extend(reserved);
    Ok(hashes)
}

async fn evaluate_files(
    rt: &MonarrRuntime,
    qb: &Arc<QbittorrentBackend>,
    candidates: Vec<(usize, &TransferInfo)>,
) -> Result<HashMap<usize, Projection>> {
    if candidates.is_empty() {
        return Ok(HashMap::new());
    }
    let roots = rt.config.read().await.storage.download_roots.clone();
    let excluded = excluded(rt).await?;
    let mut groups = Vec::new();
    for (idx, row) in &candidates {
        if excluded.contains(&row.info_hash.to_ascii_lowercase())
            || row
                .info_hash_v2
                .as_ref()
                .is_some_and(|v| excluded.contains(&v.to_ascii_lowercase()))
        {
            continue;
        }
        if let Some(files) = selected(qb, row, &roots) {
            groups.push((*idx, files));
        }
    }
    // Split only failing groups, so a protected alias cannot hide neighboring badges.
    let mut batches = vec![groups];
    let mut allowed = Vec::new();
    while let Some(mut batch) = batches.pop() {
        let paths = batch
            .iter()
            .flat_map(|(_, files)| files.iter().map(|f| f.path.as_path()))
            .collect::<Vec<_>>();
        match rt.storage.ensure_public_paths(&paths).await {
            Ok(()) => allowed.append(&mut batch),
            Err(MonarrError::Policy(_)) if batch.len() > 1 => {
                batches.push(batch.split_off(batch.len() / 2));
                batches.push(batch);
            }
            Err(MonarrError::Policy(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let (groups, identities) = tokio::task::spawn_blocking(move || {
        let mut keys = HashSet::new();
        for (_, files) in &mut allowed {
            for slot in files {
                slot.observed = stamp(&slot.path).filter(|s| s.0 .2 == slot.size);
                if let Some(s) = slot.observed {
                    keys.insert(s.0);
                }
            }
        }
        (allowed, keys.into_iter().collect::<Vec<_>>())
    })
    .await
    .map_err(|_| held())?;
    let proofs = rt.db.verified_transfer_identities(&identities).await?;
    let mut result = tokio::task::spawn_blocking(move || {
        groups
            .into_iter()
            .map(|(idx, files)| (idx, (project_files(&files, &proofs), files)))
            .collect::<HashMap<_, _>>()
    })
    .await
    .map_err(|_| held())?;
    let _routes = rt.bt_external_backends.read().await;
    let current = rt.transfers.qbit_backend(Some(qb.instance_id())).await?;
    if !Arc::ptr_eq(&current, qb) || roots != rt.config.read().await.storage.download_roots {
        return Err(held());
    }
    // A mapping can change on the same client during a large lookup.
    Ok(candidates
        .into_iter()
        .filter_map(|(idx, row)| {
            let (status, files) = result.remove(&idx)?;
            let now = selected(qb, row, &roots)?;
            now.iter()
                .map(|s| &s.path)
                .eq(files.iter().map(|s| &s.path))
                .then_some((idx, status))
        })
        .collect())
}

pub(super) async fn detail(rt: &MonarrRuntime, row: &TransferInfo) -> Result<Option<Projection>> {
    let qb = rt.transfers.qbit_backend(Some(&row.instance_id)).await?;
    Ok(evaluate_files(rt, &qb, vec![(0, row)]).await?.remove(&0))
}

pub(in crate::runtime::checked) async fn annotate(
    rt: &MonarrRuntime,
    qb: &Arc<QbittorrentBackend>,
    rows: &mut [TransferInfo],
    manifests: Vec<TransferInfo>,
) -> Result<()> {
    let mut map = HashMap::new();
    for m in &manifests {
        map.entry(m.info_hash.to_ascii_lowercase())
            .and_modify(|m| *m = None)
            .or_insert(Some(m));
    }
    let candidates = rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let m = map.get(&row.info_hash.to_ascii_lowercase())?.as_ref()?;
            same_snapshot(row, m).then_some((idx, *m))
        })
        .collect();
    for (idx, status) in evaluate_files(rt, qb, candidates).await? {
        rows[idx].monarr_verified = Some(status.all);
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[test]
fn historical_badges_require_every_selected_video_and_never_grant_a_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let qb = QbittorrentBackend::new(monarr_core::config::QbittorrentConfig {
        url: "http://127.0.0.1:8085".into(),
        ..Default::default()
    })
    .unwrap();
    let mut info = TransferInfo {
        instance_id: qb.instance_id().to_string(),
        backend: TransferBackendKind::Qbittorrent,
        tags: vec![TAG.into()],
        save_path: root.clone(),
        state: TransferState::Seeding,
        progress: 1.0,
        total_bytes: 12,
        ..Default::default()
    };
    for (index, name) in ["one.mkv", "two.mp4", "info.nfo"].iter().enumerate() {
        let path = root.join(name);
        std::fs::write(&path, b"data").unwrap();
        info.files.push(TransferFile {
            index,
            path,
            size_bytes: 4,
            progress: 1.0,
            verified_bytes: 4,
            priority: TransferFilePriority::Normal,
            ..Default::default()
        });
    }
    let roots = std::slice::from_ref(&root);
    let mut slots = selected(&qb, &info, roots).unwrap();
    assert_eq!(slots.len(), 2);
    for s in &mut slots {
        s.observed = stamp(&s.path);
    }
    let mut proofs = HashSet::new();
    assert!(!project_files(&slots, &proofs).all);
    proofs.insert(slots[0].observed.unwrap().0);
    let partial = project_files(&slots, &proofs);
    assert_eq!(partial.verified, HashSet::from([0]));
    assert!(!partial.all);
    proofs.insert(slots[1].observed.unwrap().0);
    let full = project_files(&slots, &proofs);
    assert!(full.all && full.manifest.is_none());
    std::fs::rename(&slots[1].path, root.join("old")).unwrap();
    std::fs::write(&slots[1].path, b"data").unwrap();
    assert!(!project_files(&slots, &proofs).all);
    info.tags.clear();
    assert!(selected(&qb, &info, roots).is_some());
    info.tags.push("monarr-lost".into());
    assert!(selected(&qb, &info, roots).is_none());
    info.tags.clear();
    info.files[1].index = 0;
    assert!(selected(&qb, &info, roots).is_none());
    info.files[1].index = 1;
    info.files[1].path = root.join("../escape.mkv");
    assert!(selected(&qb, &info, roots).is_none());
}
