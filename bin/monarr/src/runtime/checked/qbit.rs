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

pub(super) mod historical;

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

fn current_inode_display(path: &Path, media: &MediaFileEntry) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        path.is_absolute()
            && path.canonicalize().is_ok_and(|real| real == path)
            && path.symlink_metadata().is_ok_and(|m| {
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

fn complete_state(info: &TransferInfo) -> bool {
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
}

fn complete(info: &TransferInfo) -> bool {
    complete_state(info)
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
    import_pending: bool,
    verify_progress: Option<monarr_core::ByteVerifyProgress>,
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
        import_pending: false,
        verify_progress: None,
        all,
        manifest: intact.then_some(files),
    }
}

// Completion in the client precedes checksum verification and catalog commit.
// A pending import can explain a missing shield, but never authorize a tag edit.
fn pending_import(state: TransferBindingState, info: &TransferInfo) -> bool {
    matches!(
        state,
        TransferBindingState::Snatched
            | TransferBindingState::Downloading
            | TransferBindingState::PendingUnpack
            | TransferBindingState::ReadyToImport
    ) && complete(info)
}

async fn pending_verify_progress(
    rt: &MonarrRuntime,
    qb: &QbittorrentBackend,
    hash: &str,
    info: &TransferInfo,
) -> Option<monarr_core::ByteVerifyProgress> {
    let progress = monarr_core::lookup_byte_verify_for_transfer(hash, &[])?;
    let save = qb.translate_remote_to_local(&info.save_path).ok()?;
    let mut local_paths = Vec::with_capacity(1 + info.files.len());
    local_paths.push(save);
    for f in &info.files {
        if f.priority == TransferFilePriority::DoNotDownload {
            continue;
        }
        local_paths.push(qb.translate_remote_to_local(&f.path).ok()?);
    }
    let refs: Vec<&Path> = local_paths.iter().map(PathBuf::as_path).collect();
    rt.storage.ensure_public_paths(&refs).await.ok()?;
    Some(progress)
}

// Shared by transfer details, bulk display and the strictly live mutation path.
fn select_manifest(
    qb: &QbittorrentBackend,
    info: &TransferInfo,
    owner: &str,
    slots: &[TransferFileBinding],
    media: &HashMap<String, MediaFileEntry>,
    roots: &[PathBuf],
) -> Result<(bool, Manifest)> {
    let root = qb.translate_remote_to_local(&info.save_path)?;
    if !roots.iter().any(|p| root.starts_with(p)) {
        return Err(held());
    }
    let mut by_index = HashMap::new();
    for slot in slots {
        if slot.catalog_item_id != owner || by_index.insert(slot.file_index, slot).is_some() {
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
    Ok((intact, candidates))
}

fn physical_paths(files: &Manifest) -> Vec<&Path> {
    files
        .iter()
        .flat_map(|(_, path, m)| [path.as_path(), m.path.as_path()])
        .collect()
}

fn current_files(files: Manifest, display_only: bool) -> Manifest {
    let check = if display_only {
        current_inode_display
    } else {
        current_inode
    };
    files
        .into_iter()
        .filter(|(_, path, m)| check(path, m) && check(&m.path, m))
        .collect()
}

// File lists can be shared briefly, never the decision. Reject a changed
// generation, owner, selection or incomplete state even on a cache hit.
fn same_snapshot(row: &TransferInfo, manifest: &TransferInfo) -> bool {
    let tags = |info: &TransferInfo| {
        let mut v = info.tags.clone();
        v.sort_unstable();
        v
    };
    row.backend == TransferBackendKind::Qbittorrent
        && row.id == manifest.id
        && row.instance_id.eq_ignore_ascii_case(&manifest.instance_id)
        && row.info_hash.eq_ignore_ascii_case(&manifest.info_hash)
        && row.info_hash_v2 == manifest.info_hash_v2
        && row.save_path == manifest.save_path
        && row.content_path == manifest.content_path
        && row.total_bytes == manifest.total_bytes
        && row.added_at == manifest.added_at
        && row.category == manifest.category
        && tags(row) == tags(manifest)
        && complete_state(row)
        && complete(manifest)
}

pub(super) async fn annotate_batch(
    rt: &MonarrRuntime,
    qb: &std::sync::Arc<QbittorrentBackend>,
    rows: &mut [TransferInfo],
    manifests: Vec<TransferInfo>,
) -> Result<()> {
    if manifests.is_empty() {
        return Ok(());
    }
    let _routes = rt.bt_external_backends.read().await;
    let active = rt.transfers.qbit_backend(Some(qb.instance_id())).await?;
    if !std::sync::Arc::ptr_eq(qb, &active) {
        return Err(held());
    }
    let mut manifests_by_hash = HashMap::new();
    for manifest in manifests {
        let key = manifest.info_hash.to_ascii_lowercase();
        manifests_by_hash
            .entry(key)
            .and_modify(|m| *m = None)
            .or_insert(Some(manifest));
    }
    let mut targets = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let key = row.info_hash.to_ascii_lowercase();
        if let Some(Some(info)) = manifests_by_hash.get(&key) {
            if same_snapshot(row, info) {
                targets.push((idx, key, info));
            }
        }
    }
    let keys = targets
        .iter()
        .map(|(_, key, m)| (key.clone(), m.category.clone()))
        .collect::<Vec<_>>();
    let inputs = rt.db.transfer_badge_inputs(&keys).await?;
    let owners = inputs
        .values()
        .filter(|(_, binding, _)| {
            matches!(
                binding.state,
                TransferBindingState::Imported | TransferBindingState::Seeding
            )
        })
        .map(|(_, binding, _)| binding.catalog_item_id.clone())
        .collect::<HashSet<_>>();
    let media = rt
        .db
        .list_media_files_for_items(&owners.into_iter().collect::<Vec<_>>())
        .await?
        .into_iter()
        .map(|m| (m.id.clone(), m))
        .collect::<HashMap<_, _>>();
    let roots = rt.config.read().await.storage.download_roots.clone();
    let mut groups = Vec::new();
    for (idx, hash, info) in targets {
        let Some((job, binding, slots)) = inputs.get(&hash) else {
            continue;
        };
        if !exact_owner(job, info)
            || !info.save_path.is_absolute()
            || !job
                .reference()
                .is_ok_and(|reference| qb.owns_attempt(&reference))
        {
            continue;
        }
        if pending_import(binding.state, info) {
            rows[idx].monarr_verified = Some(false);
            rows[idx].monarr_import_pending = true;
            rows[idx].monarr_verify_progress = pending_verify_progress(rt, qb, &hash, info).await;
        } else if matches!(
            binding.state,
            TransferBindingState::Imported | TransferBindingState::Seeding
        ) {
            if let Ok((intact, files)) =
                select_manifest(qb, info, &binding.catalog_item_id, slots, &media, &roots)
            {
                groups.push((idx, intact, files));
            }
        }
    }
    if groups.is_empty() {
        return Ok(());
    }

    // Load the restriction scope once in the common case. If a single target
    // is restricted, isolate it without dropping unrelated valid badges.
    let paths = groups
        .iter()
        .flat_map(|(_, _, files)| physical_paths(files))
        .collect::<Vec<_>>();
    match rt.storage.ensure_public_paths(&paths).await {
        Ok(()) => {}
        Err(MonarrError::Policy(_)) => {
            let mut allowed = Vec::new();
            for group in groups {
                if rt
                    .storage
                    .ensure_public_paths(&physical_paths(&group.2))
                    .await
                    .is_ok()
                {
                    allowed.push(group);
                }
            }
            groups = allowed;
        }
        Err(e) => return Err(e),
    }
    let checked = tokio::task::spawn_blocking(move || {
        groups
            .into_iter()
            .map(|(idx, intact, files)| {
                let count = files.len();
                let files = current_files(files, true);
                (idx, intact && files.len() == count, files)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| held())?;
    let ids = checked
        .iter()
        .flat_map(|(_, _, files)| files.iter().map(|(_, _, m)| m.id.clone()))
        .collect::<Vec<_>>();
    let proofs = rt.db.monarr_verified_files(&ids).await?;
    for (idx, intact, files) in checked {
        let inodes = files
            .iter()
            .map(|(_, _, m)| (m.dev, m.ino))
            .collect::<Vec<_>>();
        rows[idx].monarr_verify_progress =
            monarr_core::lookup_byte_verify_for_transfer(&rows[idx].info_hash, &inodes);
        rows[idx].monarr_verified = Some(project(intact, files, &proofs).all);
    }
    Ok(())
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
        || rt
            .db
            .is_release_blocklisted(Some(hash), &binding.release_title)
            .await?
    {
        return Err(held());
    }
    let id = job.job_id.clone();
    let category = info.category.clone();
    let catalog_item_id = binding.catalog_item_id.clone();
    let accepted: bool = rt.db.with_conn(move |conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE job_id=?1 AND ended_at IS NULL
             AND submission_state='accepted' AND remote_id IS NOT NULL AND coalesce(category,'')=coalesce(?2,'')
             AND EXISTS(SELECT 1 FROM catalog_items c WHERE c.id=?3 AND NOT monarr_restricted_kind(c.kind)))",
            monarr_db::rusqlite::params![id, category, catalog_item_id], |r| r.get(0)
        ).map_err(|e| MonarrError::Database(e.to_string()))
    }).await?;
    if !accepted {
        return Err(held());
    }
    if !matches!(
        binding.state,
        TransferBindingState::Seeding | TransferBindingState::Imported
    ) {
        if display_only && pending_import(binding.state, info) {
            return Ok(Projection {
                import_pending: true,
                verify_progress: pending_verify_progress(rt, qb, hash, info).await,
                verified: HashSet::new(),
                manifest: None,
                all: false,
            });
        }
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
    let (mut intact, candidates) = select_manifest(
        qb,
        info,
        &binding.catalog_item_id,
        &slots,
        &media,
        &rt.config.read().await.storage.download_roots,
    )?;
    rt.storage
        .ensure_public_paths(&physical_paths(&candidates))
        .await?;
    let count = candidates.len();
    let files = tokio::task::spawn_blocking(move || current_files(candidates, display_only))
        .await
        .map_err(|_| held())?;
    intact &= files.len() == count;
    let ids = files
        .iter()
        .map(|(_, _, m)| m.id.clone())
        .collect::<Vec<_>>();
    let proofs = if display_only {
        rt.db.monarr_verified_files(&ids).await?
    } else {
        rt.db.monarr_revision_badges(&ids).await?
    };
    let inodes = if display_only {
        files
            .iter()
            .map(|(_, _, m)| (m.dev, m.ino))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut proj = project(intact, files, &proofs);
    if display_only {
        proj.verify_progress = monarr_core::lookup_byte_verify_for_transfer(hash, &inodes);
    }
    Ok(proj)
}

pub(super) async fn annotate(rt: &MonarrRuntime, info: &mut Value) -> Result<()> {
    let row: TransferInfo = serde_json::from_value(info.clone()).map_err(|_| held())?;
    if row.backend != TransferBackendKind::Qbittorrent {
        return Ok(());
    }
    if !row.tags.iter().any(|t| contains_ownership_tag(t)) {
        // Detail uses the validated /files response, never a synthetic list row.
        // A missing lookup must leave transfer inspection available.
        let display = historical::detail(rt, &row).await.unwrap_or(None);
        annotate_status(info, &row, display.as_ref());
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
    info["monarr_import_pending"] = json!(projection.is_some_and(|p| p.import_pending));
    info["monarr_verified"] = json!(projection.is_some_and(|p| p.all));
    if let Some(vp) = projection.and_then(|p| p.verify_progress.as_ref()) {
        info["monarr_verify_progress"] = json!(vp);
    } else if let Some(obj) = info.as_object_mut() {
        obj.remove("monarr_verify_progress");
    }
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
    fn monarr_verified_qbit_bulk_requires_current_complete_snapshot() {
        let (_, manifest, _, _) = fixture();
        let mut row = manifest.clone();
        // List rows may have synthetic files. Only the real manifest supplies slots.
        row.files.clear();
        row.tags.reverse();
        assert!(same_snapshot(&row, &manifest));
        row.amount_left = Some(1);
        assert!(!same_snapshot(&row, &manifest));
        row.amount_left = Some(0);
        row.added_at += chrono::Duration::seconds(1);
        assert!(!same_snapshot(&row, &manifest));
        row.added_at = manifest.added_at;
        row.tags.push("other".into());
        assert!(!same_snapshot(&row, &manifest));
        row.tags = manifest.tags.clone();
        row.instance_id.push('x');
        assert!(!same_snapshot(&row, &manifest));
        let mut changed = manifest.clone();
        changed.files[0].verified_bytes -= 1;
        assert!(!same_snapshot(&manifest, &changed));
    }

    #[test]
    fn monarr_verified_qbit_pending_import_is_display_only() {
        let (_, mut row, _, _) = fixture();
        assert!(pending_import(TransferBindingState::Snatched, &row));
        assert!(!pending_import(TransferBindingState::Held, &row));
        assert!(!pending_import(TransferBindingState::Seeding, &row));
        row.amount_left = Some(1);
        assert!(!pending_import(TransferBindingState::Snatched, &row));
        let mut input = json!(row);
        input["monarr_import_pending"] = json!(true);
        input["monarr_verify_progress"] = json!({
            "phase": "staging_hash",
            "bytes_verified": 1024,
            "total_bytes": 4096,
            "mib_per_sec": 500.0,
            "updated_at": "2026-12-17T23:00:00Z"
        });
        let restored: TransferInfo = serde_json::from_value(input.clone()).unwrap();
        assert!(!restored.monarr_import_pending);
        assert!(restored.monarr_verify_progress.is_none());
        annotate_status(&mut input, &restored, None);
        assert_eq!(input["monarr_import_pending"], false);
        assert_eq!(input["monarr_verified"], false);
        assert!(input.get("monarr_verify_progress").is_none());
        let active = Projection {
            verified: HashSet::new(),
            import_pending: true,
            verify_progress: Some(monarr_core::ByteVerifyProgress {
                phase: "installed_verify".into(),
                bytes_verified: 2048,
                total_bytes: 4096,
                mib_per_sec: 907.4,
                updated_at: chrono::Utc::now(),
            }),
            manifest: None,
            all: false,
        };
        annotate_status(&mut input, &restored, Some(&active));
        assert_eq!(input["monarr_import_pending"], true);
        assert_eq!(input["monarr_verify_progress"]["phase"], "installed_verify");
        assert_eq!(input["monarr_verify_progress"]["bytes_verified"], 2048);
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
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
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
        assert!(current_inode_display(&src, &media));

        // Display-only checks rely strictly on lstat + canonicalize (zero File::open), whereas
        // mutating tag-write checks require an openable file descriptor.
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(current_inode_display(&src, &media));
        if std::fs::File::open(&src).is_err() {
            assert!(!current_inode(&src, &media));
        }
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(current_inode(&src, &media));

        std::fs::remove_file(&src).unwrap();
        std::fs::copy(&media.path, &src).unwrap();
        assert!(!current_inode(&src, &media));
        assert!(!current_inode_display(&src, &media));
        std::fs::remove_file(&src).unwrap();
        symlink(&media.path, &src).unwrap();
        assert!(!current_inode(&src, &media));
        assert!(!current_inode_display(&src, &media));

        // Symlinked parent directory alias must also be rejected by both checks.
        let real_sub = dir_path.join("real_sub");
        std::fs::create_dir_all(&real_sub).unwrap();
        let real_dl = real_sub.join("movie.mkv");
        std::fs::hard_link(&media.path, &real_dl).unwrap();
        let sym_sub = dir_path.join("sym_sub");
        symlink(&real_sub, &sym_sub).unwrap();
        let via_sym_parent = sym_sub.join("movie.mkv");
        assert!(current_inode_display(&real_dl, &media));
        assert!(!current_inode_display(&via_sym_parent, &media));
        assert!(!current_inode(&via_sym_parent, &media));
    }
}
