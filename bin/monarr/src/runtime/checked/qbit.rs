//! qBittorrent exposes tags per torrent, never per file. File badges come
//! from the active binding and filesystem even when the native tag is absent.
use super::super::MonarrRuntime;
use monarr_clients::QbittorrentBackend;
use monarr_core::{
    contains_ownership_tag, is_media_path, ModuleId, MonarrError, QbitBatchTransferAction, Result,
    TransferBackend, TransferBackendKind, TransferBindingState, TransferFile, TransferFileBinding,
    TransferFilePriority, TransferInfo, TransferState,
};
use monarr_db::{MediaFileEntry, TorrentAttempt};
use ring::digest::{digest, SHA256};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const TAG: &str = "✓ Monarr Verified";
const OP: &str = "sync_verified_qbit_tag";

fn held() -> MonarrError {
    MonarrError::Policy("cannot prove the current qBittorrent transfer and file ownership".into())
}

fn exact_owner(job: &TorrentAttempt, info: &TransferInfo) -> bool {
    info.backend == TransferBackendKind::Qbittorrent
        && !job.instance_id.trim().is_empty()
        && !job.job_id.trim().is_empty()
        && job.owns_live_row(info)
        && info
            .tags
            .iter()
            .filter(|tag| contains_ownership_tag(tag))
            .count()
            == 1
}

fn same_file(a: &MediaFileEntry, b: &MediaFileEntry) -> bool {
    a.id == b.id
        && a.catalog_item_id == b.catalog_item_id
        && a.path == b.path
        && a.size_bytes == b.size_bytes
        && a.dev == b.dev
        && a.ino == b.ino
        && a.source_info_hash == b.source_info_hash
}

fn matches_slot(
    info: &TransferInfo,
    f: &TransferFile,
    slot: &TransferFileBinding,
    media: &MediaFileEntry,
) -> bool {
    let Ok(rel) = f.path.strip_prefix(&info.save_path) else {
        return false;
    };
    // Older imports record just the basename. Always inspect the complete
    // translated path and require the same physical file, even for those.
    let expected = Path::new(&slot.relative_path);
    (expected == rel || rel.file_name() == Some(expected.as_os_str()))
        && f.priority != TransferFilePriority::DoNotDownload
        && f.progress == 1.0
        && f.verified_bytes == f.size_bytes
        && f.size_bytes > 0
        && f.size_bytes == slot.size_bytes
        && f.size_bytes == media.size_bytes
        && slot.file_index == f.index
        && slot.info_hash.eq_ignore_ascii_case(&info.info_hash)
        && media
            .source_info_hash
            .as_deref()
            .is_some_and(|h| h.eq_ignore_ascii_case(&info.info_hash))
        && slot.catalog_item_id == media.catalog_item_id
        && slot.media_file_id.as_deref() == Some(media.id.as_str())
        && media.ino != 0
        && slot.ino == Some(media.ino)
        && slot.dev == Some(media.dev)
}

fn current_inode(path: &Path, media: &MediaFileEntry) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.is_absolute()
            && path.canonicalize().is_ok_and(|real| real == path)
            && path.symlink_metadata().is_ok_and(|m| m.is_file())
            && std::fs::File::open(path)
                .and_then(|file| file.metadata())
                .is_ok_and(|m| {
                    m.is_file()
                        && m.len() == media.size_bytes
                        && m.dev() == media.dev
                        && m.ino() == media.ino
                })
    }
    #[cfg(not(unix))]
    {
        let _ = (path, media);
        false
    }
}

fn complete(info: &TransferInfo) -> bool {
    info.progress == 1.0
        && info.amount_left.is_none_or(|n| n == 0)
        && info.has_metadata != Some(false)
        && info.total_bytes > 0
        && (matches!(
            info.state,
            TransferState::Seeding | TransferState::Completed | TransferState::Paused
        ) || info.client_state.as_deref() == Some("queuedUP"))
        && !info
            .client_state
            .as_deref()
            .is_some_and(|s| s.ends_with("DL"))
        && info
            .files
            .iter()
            .filter(|f| f.priority != TransferFilePriority::DoNotDownload)
            .try_fold(0_u64, |sum, f| {
                if f.progress == 1.0 && f.size_bytes == f.verified_bytes {
                    sum.checked_add(f.size_bytes)
                } else {
                    None
                }
            })
            == Some(info.total_bytes)
}

type Manifest = Vec<(usize, PathBuf, MediaFileEntry)>;

struct Projection {
    verified: HashSet<usize>,
    // None means unknown ownership, missing files, or incomplete inventory.
    // Only an intact manifest with a stale proof can lose a managed tag.
    manifest: Option<Manifest>,
    all: bool,
}

fn project(intact: bool, files: Manifest, proofs: &HashMap<String, MediaFileEntry>) -> Projection {
    let intact = intact && !files.is_empty();
    let verified = files
        .iter()
        .filter_map(|(index, _, m)| {
            proofs
                .get(&m.id)
                .filter(|proof| same_file(proof, m))
                .map(|_| *index)
        })
        .collect::<HashSet<_>>();
    let all = intact && verified.len() == files.len();
    Projection {
        verified,
        all,
        manifest: intact.then_some(files),
    }
}

async fn evaluate(
    rt: &MonarrRuntime,
    qb: &QbittorrentBackend,
    info: &TransferInfo,
    job: &TorrentAttempt,
    display_only: bool,
) -> Result<Projection> {
    let hash = &info.info_hash;
    if !exact_owner(job, info)
        || !qb.owns_attempt(&job.reference()?)
        || !info.save_path.is_absolute()
    {
        return Err(held());
    }
    let bindings = rt.db.bindings_for_attempt(hash, Some(&job.job_id)).await?;
    let [binding] = bindings.as_slice() else {
        return Err(held());
    };
    if binding.id != job.job_id
        || binding.blocklisted
        || !binding.info_hash.eq_ignore_ascii_case(hash)
        || !matches!(
            binding.state,
            TransferBindingState::Seeding | TransferBindingState::Imported
        )
        || rt
            .db
            .is_release_blocklisted(Some(hash), &binding.release_title)
            .await?
    {
        return Err(held());
    }
    let id = job.job_id.clone();
    let category = info.category.clone();
    let accepted: bool = rt.db.with_conn(move |conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE job_id=?1 AND ended_at IS NULL
             AND submission_state='accepted' AND remote_id IS NOT NULL AND coalesce(category,'')=coalesce(?2,''))",
            monarr_db::rusqlite::params![id,category], |r| r.get(0)
        ).map_err(|e| MonarrError::Database(e.to_string()))
    }).await?;
    if !accepted {
        return Err(held());
    }
    let slots = rt.db.target_slots(hash, Some(&binding.id)).await?;
    let media = rt
        .db
        .list_media_files(Some(binding.catalog_item_id.clone()))
        .await?
        .into_iter()
        .map(|m| (m.id.clone(), m))
        .collect::<HashMap<_, _>>();
    let root = qb.translate_remote_to_local(&info.save_path)?;
    if !rt
        .config
        .read()
        .await
        .storage
        .download_roots
        .iter()
        .any(|p| root.starts_with(p))
    {
        return Err(held());
    }
    let mut by_index = HashMap::new();
    for slot in &slots {
        if slot.catalog_item_id != binding.catalog_item_id
            || by_index.insert(slot.file_index, slot).is_some()
        {
            return Err(held());
        }
    }
    let mut seen = HashSet::new();
    let mut paths = HashSet::new();
    let mut ids = HashSet::new();
    let mut candidates = Vec::new();
    let mut intact = complete(info);
    for f in &info.files {
        if !seen.insert(f.index) || !paths.insert(&f.path) {
            return Err(held());
        }
        let slot = by_index.remove(&f.index);
        let id = slot.and_then(|s| s.media_file_id.as_ref());
        if f.priority == TransferFilePriority::DoNotDownload
            || (!is_media_path(&f.path) && id.is_none())
        {
            intact &= id.is_none();
            continue;
        }
        let (Some(slot), Some(m)) = (slot, id.and_then(|i| media.get(i))) else {
            intact = false;
            continue;
        };
        let path = qb.translate_remote_to_local(&f.path)?;
        if !matches_slot(info, f, slot, m)
            || !path.starts_with(&root)
            || qb.translate_local_to_remote(&path)? != f.path
            || !ids.insert(m.id.clone())
        {
            intact = false;
            continue;
        }
        candidates.push((f.index, path, m.clone()));
    }
    intact &= by_index.is_empty();
    let physical = candidates
        .iter()
        .flat_map(|(_, path, m)| [path.as_path(), m.path.as_path()])
        .collect::<Vec<_>>();
    rt.storage.ensure_public_paths(&physical).await?;
    let files = tokio::task::spawn_blocking(move || {
        candidates
            .into_iter()
            .filter(|(_, path, m)| current_inode(path, m) && current_inode(&m.path, m))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| held())?;
    intact &= files.len() == ids.len();
    let ids = ids.into_iter().collect::<Vec<_>>();
    let proofs = if display_only {
        rt.db.monarr_verified_files(&ids).await?
    } else {
        rt.db.monarr_revision_badges(&ids).await?
    };
    Ok(project(intact, files, &proofs))
}

pub(super) async fn annotate(rt: &MonarrRuntime, info: &mut Value) -> Result<()> {
    let row: TransferInfo = serde_json::from_value(info.clone()).map_err(|_| held())?;
    if row.backend != TransferBackendKind::Qbittorrent {
        return Ok(());
    }
    let projection = async {
        let job = rt
            .db
            .torrent_attempt(&row.info_hash)
            .await?
            .ok_or_else(held)?;
        if !exact_owner(&job, &row) {
            return Err(held());
        }
        let _routes = rt.bt_external_backends.read().await;
        let qb = rt.transfers.qbit_backend(Some(&job.instance_id)).await?;
        evaluate(rt, &qb, &row, &job, true).await
    }
    .await;
    let projection = match projection {
        Ok(status) => Some(status),
        Err(MonarrError::NotFound(_) | MonarrError::ModuleDisabled(_) | MonarrError::Policy(_)) => {
            None
        }
        Err(e) => return Err(e),
    };
    annotate_status(info, &row, projection.as_ref());
    Ok(())
}

fn annotate_status(info: &mut Value, row: &TransferInfo, projection: Option<&Projection>) {
    info["monarr_verified"] = json!(projection.is_some_and(|p| p.all));
    if let Some(files) = info["files"].as_array_mut() {
        for (value, file) in files.iter_mut().zip(&row.files) {
            value["monarr_verified"] =
                json!(projection.is_some_and(|p| p.verified.contains(&file.index)));
        }
    }
}

fn plan(present: bool, verified: bool, managed: bool) -> Option<QbitBatchTransferAction> {
    let tags = vec![TAG.to_owned()];
    match (present, verified, managed) {
        (false, true, _) => Some(QbitBatchTransferAction::AddTags { tags }),
        (true, false, true) => Some(QbitBatchTransferAction::RemoveTags { tags }),
        _ => None,
    }
}

// A receipt is scoped to one client, generation and set of physical files.
// Store only a digest. No library or download paths go into the settings API.
fn receipt(
    job: &TorrentAttempt,
    info: &TransferInfo,
    route: [u8; 32],
    status: &Projection,
) -> Result<Value> {
    let files = status.manifest.as_ref().ok_or_else(held)?;
    let identities = files
        .iter()
        .map(|(index, path, m)| {
            (
                index,
                path,
                &m.id,
                &m.catalog_item_id,
                &m.path,
                m.dev,
                m.ino,
                m.size_bytes,
            )
        })
        .collect::<Vec<_>>();
    let encoded = serde_json::to_vec(&(
        TAG,
        job.reference()?,
        route,
        info.added_at,
        &info.category,
        &info.save_path,
        identities,
    ))
    .map_err(|_| held())?;
    Ok(Value::String(hex::encode(digest(&SHA256, &encoded))))
}

pub(super) async fn sync(
    rt: &MonarrRuntime,
    file: &MediaFileEntry,
    dry_run: bool,
) -> Result<Value> {
    let Some(hash) = file.source_info_hash.as_deref() else {
        return Ok(json!({"action":"unbound"}));
    };
    rt.gate(ModuleId::BtExternal)?;
    let _publication = rt.media.lock_transfer_publication().await;
    rt.ensure_transfer_visible(hash).await?;
    let Some(job) = rt.db.legacy_transfer_write(hash).await? else {
        return Ok(json!({"action":"unbound"}));
    };
    if job.driver != "qbittorrent" || job.instance_id.trim().is_empty() || job.remote_id.is_none() {
        return Ok(json!({"action":"unbound"}));
    }
    let _routes = rt.bt_external_backends.read().await;
    let qb = rt.transfers.qbit_backend(Some(&job.instance_id)).await?;
    rt.ensure_qbit_backend_writable(&qb, OP).await?;
    let info = qb.current_tag_inventory(hash).await?;
    if monarr_core::movie_owner::current()?.is_some_and(|o| {
        o.item_id == file.catalog_item_id
            || o.overlaps(&info.save_path)
            || info.category.as_deref().is_some_and(|c| o.reserved(c))
    }) {
        return Err(monarr_core::movie_owner::denied());
    }
    let status = evaluate(rt, &qb, &info, &job, false).await?;
    let manifest = status.manifest.as_ref().ok_or_else(held)?;
    if !manifest.iter().any(|(_, _, m)| same_file(m, file)) {
        return Err(held());
    }
    let key = format!("checked.qbit.v1.{}", job.job_id);
    let (route, true) = qb
        .handoff_route(info.category.as_deref())
        .ok_or_else(held)?
    else {
        return Err(held());
    };
    let expected = receipt(&job, &info, route, &status)?;
    let managed = rt.db.get_kv(&key).await?.as_ref() == Some(&expected);
    if info
        .tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case(TAG) && t != TAG)
    {
        return Err(held());
    }
    let present = info.tags.iter().any(|t| t == TAG);
    let action = plan(present, status.all, managed);
    let name = match &action {
        Some(QbitBatchTransferAction::AddTags { .. }) => "add",
        Some(QbitBatchTransferAction::RemoveTags { .. }) => "remove",
        _ if present && !managed => "external",
        _ => "unchanged",
    };
    if !dry_run && managed && !present {
        // An external removal ends our claim. A same-named tag added by the
        // user later must never inherit that old receipt.
        rt.ensure_item_mutations_allowed(&file.catalog_item_id, OP)
            .await?;
        rt.db.delete_kv(&key).await?;
    }
    if let Some(action) = action.filter(|_| !dry_run) {
        // The initial proof and the HTTP call are not atomic. Refuse to
        // adopt a tag that appeared while we were checking the local files.
        let latest = qb.current_tag_inventory(hash).await?;
        let fresh = evaluate(rt, &qb, &latest, &job, false).await?;
        if latest.tags != info.tags
            || fresh.all != status.all
            || receipt(&job, &latest, route, &fresh)? != expected
        {
            return Err(held());
        }
        rt.ensure_item_mutations_allowed(&file.catalog_item_id, OP)
            .await?;
        rt.ensure_transfer_visible(hash).await?;
        if rt
            .db
            .legacy_transfer_write(hash)
            .await?
            .ok_or_else(held)?
            .reference()?
            != job.reference()?
        {
            return Err(held());
        }
        qb.batch_control_impl(std::slice::from_ref(&job.info_hash), &action)
            .await?;
        let after = qb.current_tag_inventory(hash).await?;
        let confirmed = evaluate(rt, &qb, &after, &job, false).await?;
        if after.tags.iter().any(|t| t == TAG) != status.all
            || info
                .tags
                .iter()
                .any(|tag| tag != TAG && !after.tags.contains(tag))
            || confirmed.all != status.all
            || receipt(&job, &after, route, &confirmed)? != expected
        {
            return Err(held());
        }
        if status.all {
            rt.db.set_kv(&key, &expected).await?;
        } else {
            rt.db.delete_kv(&key).await?;
        }
    }
    Ok(json!({"action":name, "dry_run":dry_run, "monarr_verified":status.all}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        TorrentAttempt,
        TransferInfo,
        TransferFileBinding,
        MediaFileEntry,
    ) {
        let hash = "a".repeat(40);
        let job = TorrentAttempt {
            job_id: "grab-1".into(),
            driver: "qbittorrent".into(),
            instance_id: "origin".into(),
            info_hash: hash.clone(),
            remote_id: Some(hash.clone()),
            generation: 1,
            explicit_owner: true,
            v2_hash: None,
        };
        let info = TransferInfo {
            id: hash.clone(),
            instance_id: job.instance_id.clone(),
            info_hash: hash.clone(),
            tags: vec!["Family".into(), job.marker()],
            save_path: "/jobs".into(),
            state: TransferState::Seeding,
            progress: 1.0,
            total_bytes: 7,
            files: vec![TransferFile {
                index: 2,
                path: "/jobs/pack/one.mkv".into(),
                size_bytes: 7,
                progress: 1.0,
                verified_bytes: 7,
                ..Default::default()
            }],
            ..Default::default()
        };
        let media = MediaFileEntry {
            id: "file1".into(),
            catalog_item_id: "movie".into(),
            path: "/library/one.mkv".into(),
            size_bytes: 7,
            dev: 11,
            ino: 13,
            quality_label: String::new(),
            score: 0,
            source_info_hash: Some(hash.clone()),
            imported_at: chrono::Utc::now(),
        };
        let slot = TransferFileBinding {
            info_hash: hash,
            file_index: 2,
            relative_path: "one.mkv".into(),
            size_bytes: media.size_bytes,
            catalog_item_id: media.catalog_item_id.clone(),
            catalog_node_id: None,
            media_file_id: Some(media.id.clone()),
            dev: Some(media.dev),
            ino: Some(media.ino),
            match_source: Default::default(),
            confidence: 1.0,
            imported_at: Some(media.imported_at),
            updated_at: media.imported_at,
        };
        (job, info, slot, media)
    }

    #[test]
    fn monarr_verified_qbit_requires_owner_instance_slot_and_completed_selection() {
        assert_eq!(TAG, "\u{2713} Monarr Verified");
        assert!(!contains_ownership_tag(TAG));
        let (job, mut info, mut slot, media) = fixture();
        assert!(exact_owner(&job, &info) && complete(&info));
        assert!(matches_slot(&info, &info.files[0], &slot, &media));
        info.tags.push(TAG.into());
        assert!(exact_owner(&job, &info));
        info.tags.push("monarr-second-job".into());
        assert!(!exact_owner(&job, &info));
        info.tags = vec![TAG.into()];
        assert!(!exact_owner(&job, &info));
        let mut display = json!(info);
        display["monarr_verified"] = json!(true);
        display["files"][0]["monarr_verified"] = json!(true);
        annotate_status(&mut display, &info, None);
        assert_eq!(display["monarr_verified"], false);
        assert_eq!(display["files"][0]["monarr_verified"], false);
        info.tags = vec![job.marker()];
        info.instance_id = "other".into();
        assert!(!exact_owner(&job, &info));
        info.files[0].progress = 0.99;
        assert!(!complete(&info));
        info.files[0].progress = 1.0;
        info.files[0].priority = TransferFilePriority::DoNotDownload;
        assert!(!matches_slot(&info, &info.files[0], &slot, &media));
        info.files[0].priority = TransferFilePriority::Normal;
        slot.file_index += 1;
        assert!(!matches_slot(&info, &info.files[0], &slot, &media));
        slot.file_index -= 1;
        slot.ino = Some(media.ino + 1);
        assert!(!matches_slot(&info, &info.files[0], &slot, &media));
        slot.ino = Some(media.ino);
        slot.relative_path = "another/one.mkv".into();
        assert!(!matches_slot(&info, &info.files[0], &slot, &media));
    }

    #[test]
    fn monarr_verified_qbit_keeps_per_file_proofs_and_only_removes_owned_tag() {
        let (mut job, info, _, one) = fixture();
        let two = MediaFileEntry {
            id: "file2".into(),
            path: "/library/two.mkv".into(),
            ino: 14,
            ..one.clone()
        };
        let files = vec![
            (2, info.files[0].path.clone(), one.clone()),
            (3, "/jobs/pack/two.mkv".into(), two.clone()),
        ];
        let mut proofs = HashMap::from([(one.id.clone(), one)]);
        let partial = project(true, files.clone(), &proofs);
        assert!(!partial.all);
        assert_eq!(partial.verified, HashSet::from([2]));
        assert!(plan(false, partial.all, false).is_none());
        assert!(plan(true, partial.all, false).is_none());
        assert!(
            matches!(plan(true, partial.all, true), Some(QbitBatchTransferAction::RemoveTags { tags }) if tags == [TAG])
        );
        proofs.insert(two.id.clone(), two);
        assert!(!project(true, vec![], &proofs).all);
        assert!(project(false, files.clone(), &proofs).manifest.is_none());
        let valid = project(true, files, &proofs);
        assert!(valid.all);
        assert!(
            matches!(plan(false, valid.all, false), Some(QbitBatchTransferAction::AddTags { tags }) if tags == [TAG])
        );
        assert!(plan(true, valid.all, true).is_none());
        let first = receipt(&job, &info, [1; 32], &valid).unwrap();
        assert_eq!(first, receipt(&job, &info, [1; 32], &partial).unwrap());
        assert_ne!(first, receipt(&job, &info, [2; 32], &valid).unwrap());
        job.generation += 1;
        assert_ne!(first, receipt(&job, &info, [1; 32], &valid).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn monarr_verified_qbit_rejects_copies_replacements_and_symlinks() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().canonicalize().unwrap();
        let (_, _, _, mut media) = fixture();
        media.path = dir_path.join("library.mkv");
        let src = dir_path.join("download.mkv");
        std::fs::write(&media.path, b"example").unwrap();
        let metadata = media.path.metadata().unwrap();
        (media.dev, media.ino) = (metadata.dev(), metadata.ino());
        std::fs::hard_link(&media.path, &src).unwrap();
        assert!(current_inode(&src, &media));
        std::fs::remove_file(&src).unwrap();
        std::fs::copy(&media.path, &src).unwrap();
        assert!(!current_inode(&src, &media));
        std::fs::remove_file(&src).unwrap();
        symlink(&media.path, &src).unwrap();
        assert!(!current_inode(&src, &media));
    }
}
