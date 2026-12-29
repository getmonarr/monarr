use super::owned::{
    open_or_extract_owned_archive, open_or_extract_owned_archive_with_passwords, OwnedArchiveEntry,
    OwnedArchiveOrigin, OwnedArchiveOutputFile, OwnedArchiveRequest,
};
use super::{
    check_private_dir_permissions, compute_verified_entries_off_tokio, policy,
    resolve_and_validate_roots, validate_archive_set, validate_canonical_dir,
    RuntimeTorrentArchiveProcessor,
};
use crate::runtime::MonarrRuntime;
use monarr_core::{
    ModuleId, MonarrConfig, MonarrError, Result, TransferFile, TransferFilePriority,
};
use monarr_kernel::AdmissionKind;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const WATCH_POLL_INTERVAL: Duration = Duration::from_secs(3);
const MAX_ROOT_SCAN_ENTRIES: usize = 2048;
const MAX_WATCH_DIRS: usize = 256;
const MAX_CHILD_ENTRIES: usize = 1024;
const ROOT_PIN_KV_PREFIX: &str = "archive.watch.root.v1.";
const RECEIPT_KV_PREFIX: &str = "archive.watch.receipt.v1.";

const MEDIA_MODULES: [ModuleId; 6] = [
    ModuleId::MediaTv,
    ModuleId::MediaMovies,
    ModuleId::MediaFeeds,
    ModuleId::MediaMusic,
    ModuleId::MediaBooks,
    ModuleId::MediaIllustrated,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PinnedRootIdentity {
    dev: u64,
    ino: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    name: String,
    dev: u64,
    ino: u64,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: i64,
}

#[derive(Debug, Clone)]
struct ObservedChildSnapshot {
    watch_dev: u64,
    watch_ino: u64,
    child_dev: u64,
    child_ino: u64,
    entries: Vec<OwnedArchiveEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WatchReceipt {
    binding_id: String,
    watch_dev: u64,
    watch_ino: u64,
    child_dev: u64,
    child_ino: u64,
    output_count: usize,
    outputs_digest: String,
}

#[derive(Debug, Clone)]
struct CompletedChildSnapshot {
    watch_dev: u64,
    watch_ino: u64,
    child_dev: u64,
    child_ino: u64,
    files: Vec<FileFingerprint>,
    receipt_key: String,
    binding_id: String,
    entries: Vec<OwnedArchiveEntry>,
    outputs_digest: String,
    output_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchHoldRecord {
    watch_dev: u64,
    watch_ino: u64,
    child_dev: u64,
    child_ino: u64,
    files: Vec<FileFingerprint>,
    reason: &'static str,
}

#[derive(Default)]
struct WatchState {
    cursor: Option<String>,
    pending_first_scan: BTreeMap<(u64, u64), ObservedChildSnapshot>,
    completed_cache: BTreeMap<(u64, u64), CompletedChildSnapshot>,
    held_children: BTreeMap<(u64, u64), WatchHoldRecord>,
}

struct ValidatedWatchContext {
    watch_dir: PathBuf,
    watch_dev: u64,
    watch_ino: u64,
    scratch_root: PathBuf,
    scratch_dev: u64,
    scratch_ino: u64,
    proc: RuntimeTorrentArchiveProcessor,
}

#[derive(Debug, Clone)]
struct ChildScan {
    dir: PathBuf,
    dir_dev: u64,
    dir_ino: u64,
    files: Vec<TransferFile>,
    fingerprints: Vec<FileFingerprint>,
}

pub(crate) async fn run(rt: Arc<MonarrRuntime>) {
    let mut state = WatchState::default();
    loop {
        if rt.core_cancel.is_cancelled() {
            break;
        }

        if let Err(err) = poll_once(&rt, &mut state).await {
            tracing::debug!(error = %err, "archive watch poll skipped or failed");
        }

        tokio::select! {
            biased;
            _ = rt.core_cancel.cancelled() => break,
            _ = tokio::time::sleep(WATCH_POLL_INTERVAL) => {}
        }
    }
}

fn has_enabled_media_module(rt: &MonarrRuntime) -> bool {
    MEDIA_MODULES
        .iter()
        .any(|&id| rt.registry.is_enabled_sync(id))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(bytes);
    hex::encode(ctx.finish().as_ref())
}

fn check_watch_private_dir(path: &Path, label: &str) -> Result<std::fs::Metadata> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(policy(&format!("{label} must be a real directory")));
    }
    let uid = rustix::process::geteuid().as_raw();
    if meta.uid() != uid || (meta.mode() & 0o077) != 0 {
        return Err(policy(&format!(
            "{label} must be owned by current user with 0700 permissions"
        )));
    }
    Ok(meta)
}

fn validate_watch_policy_and_roots(
    cfg: &MonarrConfig,
    media_module_enabled: bool,
    admission: monarr_kernel::SharedAdmissionController,
    cancel: CancellationToken,
) -> Result<ValidatedWatchContext> {
    if cancel.is_cancelled() {
        return Err(policy("archive watch cancelled"));
    }
    if cfg.general.lock_runtime_mutations {
        return Err(policy(
            "archive watch blocked while runtime mutations are locked",
        ));
    }
    if !media_module_enabled {
        return Err(policy("archive watch requires an enabled media module"));
    }
    if !cfg.usenet.processing.enabled {
        return Err(policy("archive watch requires usenet.processing.enabled"));
    }
    if cfg.usenet.processing.archive_bin != "monarr-archive" {
        return Err(policy("archive watch requires native monarr-archive"));
    }

    let raw_watch = cfg
        .media
        .archive_watch_dir
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| policy("media.archive_watch_dir is not configured"))?;
    let raw_scratch = cfg
        .media
        .torrent_archive_root
        .as_deref()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| policy("media.torrent_archive_root is not configured"))?;

    let watch_dir = validate_canonical_dir(raw_watch, "archive_watch_dir")?;
    let watch_meta = check_watch_private_dir(&watch_dir, "archive_watch_dir")?;
    let scratch_root = validate_canonical_dir(raw_scratch, "scratch_root")?;
    check_private_dir_permissions(&scratch_root)?;
    let scratch_meta = check_watch_private_dir(&scratch_root, "scratch_root")?;

    if watch_dir == scratch_root
        || watch_dir.starts_with(&scratch_root)
        || scratch_root.starts_with(&watch_dir)
    {
        return Err(policy(
            "archive_watch_dir and torrent_archive_root must be disjoint",
        ));
    }

    let mut matched_watch_exact = false;
    let mut matched_scratch_exact = false;
    for root in &cfg.storage.download_roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        if let Ok(canon) = validate_canonical_dir(root, "download_root") {
            if canon == watch_dir {
                matched_watch_exact = true;
            } else if canon == scratch_root {
                matched_scratch_exact = true;
            }
        }
    }
    if !matched_watch_exact {
        return Err(policy(
            "archive_watch_dir must be a dedicated exact storage.download_roots entry",
        ));
    }
    if !matched_scratch_exact {
        return Err(policy(
            "torrent_archive_root must be a separate explicit storage.download_roots entry",
        ));
    }

    let proc = RuntimeTorrentArchiveProcessor::new(cfg, admission, cancel);
    Ok(ValidatedWatchContext {
        watch_dir,
        watch_dev: watch_meta.dev(),
        watch_ino: watch_meta.ino(),
        scratch_root,
        scratch_dev: scratch_meta.dev(),
        scratch_ino: scratch_meta.ino(),
        proc,
    })
}

async fn pin_watch_root_identity(
    db: &monarr_db::Database,
    watch_dir: &Path,
    dev: u64,
    ino: u64,
) -> Result<()> {
    let path_str = watch_dir
        .to_str()
        .ok_or_else(|| policy("archive_watch_dir must be valid UTF-8"))?;
    let key = format!("{ROOT_PIN_KV_PREFIX}{}", sha256_hex(path_str.as_bytes()));
    if let Some(existing) = db.get_kv(&key).await? {
        let pinned: PinnedRootIdentity = serde_json::from_value(existing)
            .map_err(|_| policy("invalid pinned archive_watch_dir identity"))?;
        if pinned.dev != dev || pinned.ino != ino {
            return Err(policy("archive_watch_dir device/inode pin mismatch"));
        }
        return Ok(());
    }
    let val = serde_json::to_value(PinnedRootIdentity { dev, ino })
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    db.set_kv(&key, &val).await
}

fn list_watch_children(watch_dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut children = Vec::new();
    for entry_res in std::fs::read_dir(watch_dir)?.take(MAX_ROOT_SCAN_ENTRIES) {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if name.is_empty() || name.starts_with('.') {
            continue;
        }
        let path = watch_dir.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        children.push((name.to_owned(), path));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    children.truncate(MAX_WATCH_DIRS);
    Ok(children)
}

fn verify_child_containment_and_perms(
    watch_dir: &Path,
    child_path: &Path,
    expected_identity: Option<(u64, u64)>,
) -> Result<(PathBuf, u64, u64)> {
    let canon_watch = validate_canonical_dir(watch_dir, "archive_watch_dir")?;
    let canon_child = validate_canonical_dir(child_path, "archive_watch_child")?;
    if canon_child == canon_watch
        || canon_child.parent() != Some(canon_watch.as_path())
        || !canon_child.starts_with(&canon_watch)
    {
        return Err(policy("archive watch child escapes watch root"));
    }
    let meta = check_watch_private_dir(&canon_child, "archive_watch_child")?;
    let identity = (meta.dev(), meta.ino());
    if let Some(expected) = expected_identity {
        if identity != expected {
            return Err(policy("archive watch child directory identity changed"));
        }
    }
    Ok((canon_child, identity.0, identity.1))
}

fn scan_watch_child(ctx: &ValidatedWatchContext, child_path: &Path) -> Result<ChildScan> {
    let (canon_child, dir_dev, dir_ino) =
        verify_child_containment_and_perms(&ctx.watch_dir, child_path, None)?;

    let (resolved_source, resolved_scratch) = resolve_and_validate_roots(
        &canon_child,
        ctx.proc.scratch_root.as_deref(),
        &ctx.proc.download_roots,
        &ctx.proc.media_roots,
        &ctx.proc.staging_dir,
        &ctx.proc.usenet_cfg,
    )?;
    if resolved_source != canon_child || resolved_scratch != ctx.scratch_root {
        return Err(policy("archive watch child root resolution mismatch"));
    }

    let mut raw_files = Vec::new();
    for entry_res in std::fs::read_dir(&canon_child)? {
        if raw_files.len() >= MAX_CHILD_ENTRIES {
            return Err(policy("archive watch child exceeds entry scan limit"));
        }
        let entry = entry_res?;
        let os_name = entry.file_name();
        let name = os_name
            .to_str()
            .ok_or_else(|| policy("archive watch entry name is not valid UTF-8"))?;
        if name.is_empty() || name.starts_with('.') {
            return Err(policy("archive watch child contains hidden entry"));
        }
        let full_path = canon_child.join(name);
        let meta = std::fs::symlink_metadata(&full_path)?;
        if !meta.is_file() {
            return Err(policy(
                "archive watch child contains non-regular or nested entry",
            ));
        }
        if meta.nlink() != 1 {
            return Err(policy("archive watch child contains hardlinked file"));
        }
        let canon_file = full_path.canonicalize()?;
        if canon_file != full_path || canon_file.parent() != Some(canon_child.as_path()) {
            return Err(policy("archive watch child entry traverses symlink"));
        }
        raw_files.push((
            name.to_owned(),
            FileFingerprint {
                name: name.to_owned(),
                dev: meta.dev(),
                ino: meta.ino(),
                size: meta.len(),
                mtime_secs: meta.mtime(),
                mtime_nanos: meta.mtime_nsec(),
            },
        ));
    }

    raw_files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut transfer_files = Vec::with_capacity(raw_files.len());
    let mut fingerprints = Vec::with_capacity(raw_files.len());
    for (index, (name, fp)) in raw_files.into_iter().enumerate() {
        transfer_files.push(TransferFile {
            index,
            path: PathBuf::from(name),
            size_bytes: fp.size,
            verified_bytes: fp.size,
            progress: 1.0,
            priority: TransferFilePriority::Normal,
        });
        fingerprints.push(fp);
    }

    Ok(ChildScan {
        dir: canon_child,
        dir_dev,
        dir_ino,
        files: transfer_files,
        fingerprints,
    })
}

fn watch_binding_hex(
    watch_dev: u64,
    watch_ino: u64,
    child_dev: u64,
    child_ino: u64,
    entries: &[OwnedArchiveEntry],
) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(b"monarr:archive_watch:binding:v1\0");
    ctx.update(&watch_dev.to_be_bytes());
    ctx.update(&watch_ino.to_be_bytes());
    ctx.update(&child_dev.to_be_bytes());
    ctx.update(&child_ino.to_be_bytes());

    let mut sorted: Vec<&OwnedArchiveEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    ctx.update(&(sorted.len() as u64).to_be_bytes());
    for entry in sorted {
        let name_bytes = entry.name.as_bytes();
        ctx.update(&(name_bytes.len() as u64).to_be_bytes());
        ctx.update(name_bytes);
        ctx.update(&entry.expected_size.to_be_bytes());
        ctx.update(&entry.expected_dev.to_be_bytes());
        ctx.update(&entry.expected_ino.to_be_bytes());
        let digest_bytes = entry.expected_sha256.as_bytes();
        ctx.update(&(digest_bytes.len() as u64).to_be_bytes());
        ctx.update(digest_bytes);
    }
    hex::encode(ctx.finish().as_ref())
}

fn entries_match(a: &[OwnedArchiveEntry], b: &[OwnedArchiveEntry]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        x.name == y.name
            && x.path == y.path
            && x.expected_dev == y.expected_dev
            && x.expected_ino == y.expected_ino
            && x.expected_size == y.expected_size
            && x.expected_sha256 == y.expected_sha256
    })
}

fn entries_match_file_stats(entries: &[OwnedArchiveEntry], files: &[&TransferFile]) -> bool {
    if entries.len() != files.len() {
        return false;
    }
    entries.iter().zip(files.iter()).all(|(e, f)| {
        f.path.file_name().and_then(|s| s.to_str()) == Some(e.name.as_str())
            && f.size_bytes == e.expected_size
    })
}

fn verify_entries_unchanged_on_disk(entries: &[OwnedArchiveEntry]) -> Result<()> {
    for entry in entries {
        let meta = std::fs::symlink_metadata(&entry.path)?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.dev() != entry.expected_dev
            || meta.ino() != entry.expected_ino
            || meta.len() != entry.expected_size
        {
            return Err(policy("archive watch input changed before publication"));
        }
    }
    Ok(())
}

fn rotate_children_by_cursor(
    mut children: Vec<(String, PathBuf)>,
    cursor: Option<&str>,
) -> Vec<(String, PathBuf)> {
    if let Some(last) = cursor {
        if let Some(pos) = children.iter().position(|(name, _)| name.as_str() > last) {
            children.rotate_left(pos);
        }
    }
    children
}

fn insert_bounded<K: Ord, V>(map: &mut BTreeMap<K, V>, key: K, value: V, limit: usize) {
    if !map.contains_key(&key) && map.len() >= limit {
        map.pop_first();
    }
    map.insert(key, value);
}

async fn validate_live_context(rt: &MonarrRuntime) -> Result<ValidatedWatchContext> {
    let cfg = rt.config.read().await.clone();
    let media_enabled = has_enabled_media_module(rt);
    let mut ctx = validate_watch_policy_and_roots(
        &cfg,
        media_enabled,
        rt.admission.clone(),
        rt.core_cancel.clone(),
    )?;
    ctx.proc = ctx.proc.with_vault(rt.db.clone(), rt.vault.clone());
    pin_watch_root_identity(&rt.db, &ctx.watch_dir, ctx.watch_dev, ctx.watch_ino).await?;
    Ok(ctx)
}

fn outputs_digest_hex(outputs: &[OwnedArchiveOutputFile]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(b"monarr:archive_watch:outputs:v1\0");
    let mut sorted: Vec<&OwnedArchiveOutputFile> = outputs.iter().collect();
    sorted.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    ctx.update(&(sorted.len() as u64).to_be_bytes());
    for out in sorted {
        let rel_bytes = out.relative_path.as_bytes();
        ctx.update(&(rel_bytes.len() as u64).to_be_bytes());
        ctx.update(rel_bytes);
        ctx.update(&out.size_bytes.to_be_bytes());
        let sha_bytes = out.sha256.as_bytes();
        ctx.update(&(sha_bytes.len() as u64).to_be_bytes());
        ctx.update(sha_bytes);
    }
    hex::encode(ctx.finish().as_ref())
}

fn verified_output_dir(scratch_root: &Path, binding_id: &str) -> PathBuf {
    scratch_root.join(sha256_hex(binding_id.as_bytes()))
}

fn ensure_same_watch_context(
    expected: &ValidatedWatchContext,
    actual: &ValidatedWatchContext,
) -> Result<()> {
    if actual.watch_dir != expected.watch_dir
        || actual.watch_dev != expected.watch_dev
        || actual.watch_ino != expected.watch_ino
    {
        return Err(policy("archive_watch_dir identity changed"));
    }
    if actual.scratch_root != expected.scratch_root
        || actual.scratch_dev != expected.scratch_dev
        || actual.scratch_ino != expected.scratch_ino
    {
        return Err(policy("torrent_archive_root identity changed"));
    }
    let exp_proc = &expected.proc;
    let act_proc = &actual.proc;
    if act_proc.usenet_cfg.processing.enabled != exp_proc.usenet_cfg.processing.enabled
        || act_proc.usenet_cfg.processing.archive_bin != exp_proc.usenet_cfg.processing.archive_bin
        || act_proc.usenet_cfg.processing.max_files != exp_proc.usenet_cfg.processing.max_files
        || act_proc.usenet_cfg.processing.max_output_bytes
            != exp_proc.usenet_cfg.processing.max_output_bytes
        || act_proc.usenet_cfg.processing.worker_dir != exp_proc.usenet_cfg.processing.worker_dir
        || act_proc.usenet_cfg.download_dir != exp_proc.usenet_cfg.download_dir
        || act_proc.download_roots != exp_proc.download_roots
        || act_proc.media_roots != exp_proc.media_roots
        || act_proc.staging_dir != exp_proc.staging_dir
    {
        return Err(policy("archive watch config changed during processing"));
    }
    Ok(())
}

fn collect_live_child_keys(raw_children: &[(String, PathBuf)]) -> BTreeSet<(u64, u64)> {
    let mut live_keys = BTreeSet::new();
    for (_, path) in raw_children {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.is_dir() {
                live_keys.insert((meta.dev(), meta.ino()));
            }
        }
    }
    live_keys
}

fn prune_disappeared_children_with_live_keys(
    state: &mut WatchState,
    live_keys: &BTreeSet<(u64, u64)>,
    watch_dev: u64,
    watch_ino: u64,
) {
    state.pending_first_scan.retain(|key, snap| {
        snap.watch_dev == watch_dev && snap.watch_ino == watch_ino && live_keys.contains(key)
    });
    state.completed_cache.retain(|key, snap| {
        snap.watch_dev == watch_dev && snap.watch_ino == watch_ino && live_keys.contains(key)
    });
    state.held_children.retain(|key, snap| {
        snap.watch_dev == watch_dev && snap.watch_ino == watch_ino && live_keys.contains(key)
    });
}

#[cfg(test)]
fn prune_disappeared_children(
    state: &mut WatchState,
    raw_children: &[(String, PathBuf)],
    watch_dev: u64,
    watch_ino: u64,
) {
    let live_keys = collect_live_child_keys(raw_children);
    prune_disappeared_children_with_live_keys(state, &live_keys, watch_dev, watch_ino);
}

fn watch_hold_reason_from_error(err: &MonarrError) -> &'static str {
    let msg = err.to_string().to_ascii_lowercase();
    if msg.contains("disc image") || msg.contains("cue-sheet") {
        "disc image or cue-sheet format unsupported; holding for review"
    } else if msg.contains("missing native monarr-archive capability")
        || msg.contains("unsupported archive format")
    {
        "unsupported archive format; missing native monarr-archive capability"
    } else if msg.contains("nested archive or parity") {
        "nested archive or parity file held for review"
    } else if msg.contains("non-regular or nested entry") {
        "watch folder child contains nested directory or non-regular entry"
    } else if msg.contains("hardlinked") || msg.contains("single-linked") {
        "watch folder child contains hardlinked entry"
    } else if msg.contains("symlink") {
        "watch folder child contains symlink"
    } else if msg.contains("requires a password") || msg.contains("password verification failed") {
        "encrypted archive requires valid vault password reference"
    } else if msg.contains("worker") || msg.contains("sandbox") || msg.contains("unavailable") {
        "archive helper or private worker unavailable; holding source"
    } else if msg.contains("contains no supported archive files") {
        "watch folder child contains no supported archive files"
    } else if msg.contains("mixed media") {
        "watch folder child mixes media and archive files"
    } else if msg.contains("non-archive or unsupported files") {
        "watch folder child mixes non-archive or unsupported files"
    } else if msg.contains("volume gap")
        || msg.contains("missing main")
        || msg.contains("missing final")
    {
        "incomplete multipart archive set; holding source"
    } else {
        "archive failed qualification or extraction policy; holding source"
    }
}

fn is_deterministic_content_hold(reason: &'static str) -> bool {
    !matches!(
        reason,
        "encrypted archive requires valid vault password reference"
            | "archive helper or private worker unavailable; holding source"
    )
}

fn validate_receipt_for_replay(
    receipt_val: serde_json::Value,
    binding_id: &str,
    watch_dev: u64,
    watch_ino: u64,
    child_dev: u64,
    child_ino: u64,
    scratch_root: &Path,
) -> Result<WatchReceipt> {
    let receipt: WatchReceipt =
        serde_json::from_value(receipt_val).map_err(|_| policy("invalid archive watch receipt"))?;
    if receipt.binding_id != binding_id
        || receipt.watch_dev != watch_dev
        || receipt.watch_ino != watch_ino
        || receipt.child_dev != child_dev
        || receipt.child_ino != child_ino
        || receipt.output_count == 0
        || receipt.outputs_digest.is_empty()
    {
        return Err(policy("archive watch receipt metadata mismatch"));
    }
    let verified_dir = verified_output_dir(scratch_root, binding_id);
    match std::fs::symlink_metadata(&verified_dir) {
        Ok(meta) if meta.is_dir() => Ok(receipt),
        Ok(_) => Err(policy("archive watch verified output is not a directory")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(policy("archive watch verified output missing for receipt"))
        }
        Err(err) => Err(err.into()),
    }
}

async fn verify_replayed_receipt(
    rt: &MonarrRuntime,
    ctx: &ValidatedWatchContext,
    scan_dir: &Path,
    (child_dev, child_ino): (u64, u64),
    binding_id: &str,
    entries: &[OwnedArchiveEntry],
    receipt_val: serde_json::Value,
) -> Result<(ValidatedWatchContext, WatchReceipt)> {
    let receipt = validate_receipt_for_replay(
        receipt_val,
        binding_id,
        ctx.watch_dev,
        ctx.watch_ino,
        child_dev,
        child_ino,
        &ctx.scratch_root,
    )?;

    let request = OwnedArchiveRequest {
        binding_id: binding_id.to_owned(),
        origin: OwnedArchiveOrigin::Watch {
            directory_dev: child_dev,
            directory_ino: child_ino,
            stable: true,
        },
        source_root: scan_dir.to_path_buf(),
        scratch_root: ctx.scratch_root.clone(),
        entries: entries.to_vec(),
    };
    let outputs =
        open_or_extract_owned_archive(&ctx.proc.usenet_cfg, &request, &rt.core_cancel).await?;

    let post_ctx = validate_live_context(rt).await?;
    ensure_same_watch_context(ctx, &post_ctx)?;
    verify_child_containment_and_perms(
        &post_ctx.watch_dir,
        scan_dir,
        Some((child_dev, child_ino)),
    )?;
    verify_entries_unchanged_on_disk(entries)?;

    if outputs.len() != receipt.output_count
        || outputs_digest_hex(&outputs) != receipt.outputs_digest
    {
        return Err(policy("archive watch replay output digest mismatch"));
    }

    Ok((post_ctx, receipt))
}

fn validate_cached_completion_metadata(
    cached: &CompletedChildSnapshot,
    watch_dev: u64,
    watch_ino: u64,
    child_dev: u64,
    child_ino: u64,
    scratch_root: &Path,
    receipt_val: serde_json::Value,
) -> Result<()> {
    let receipt = validate_receipt_for_replay(
        receipt_val,
        &cached.binding_id,
        watch_dev,
        watch_ino,
        child_dev,
        child_ino,
        scratch_root,
    )?;
    if receipt.outputs_digest != cached.outputs_digest
        || receipt.output_count != cached.output_count
    {
        return Err(policy("archive watch cached receipt digest mismatch"));
    }
    Ok(())
}

async fn poll_once(rt: &MonarrRuntime, state: &mut WatchState) -> Result<()> {
    rt.enforce_production_writer_fence("archive_watch_inbox", None)
        .await?;
    let ctx = Arc::new(validate_live_context(rt).await?);
    let watch_dir_for_list = ctx.watch_dir.clone();
    let (raw_children, live_keys) = tokio::task::spawn_blocking(move || -> Result<_> {
        let children = list_watch_children(&watch_dir_for_list)?;
        let live_keys = collect_live_child_keys(&children);
        Ok((children, live_keys))
    })
    .await
    .map_err(|_| policy("archive watch directory listing task failed"))??;
    prune_disappeared_children_with_live_keys(state, &live_keys, ctx.watch_dev, ctx.watch_ino);
    let children = rotate_children_by_cursor(raw_children, state.cursor.as_deref());

    for (child_name, child_path) in children {
        if rt.core_cancel.is_cancelled() {
            break;
        }
        let ctx_for_scan = Arc::clone(&ctx);
        let child_for_scan = child_path.clone();
        let scan_res =
            tokio::task::spawn_blocking(move || scan_watch_child(&ctx_for_scan, &child_for_scan))
                .await
                .map_err(|_| policy("archive watch child scan task failed"))?;
        let scan = match scan_res {
            Ok(s) => s,
            Err(err) => {
                let reason = watch_hold_reason_from_error(&err);
                tracing::warn!(
                    watch_dev = ctx.watch_dev,
                    watch_ino = ctx.watch_ino,
                    hold_reason = reason,
                    "holding watch archive directory; source preserved"
                );
                continue;
            }
        };
        let key = (scan.dir_dev, scan.dir_ino);
        if scan.files.is_empty() {
            state.pending_first_scan.remove(&key);
            state.held_children.remove(&key);
            continue;
        }
        let chosen = match validate_archive_set(
            &scan.files,
            ctx.proc.usenet_cfg.processing.max_files,
            ctx.proc.usenet_cfg.processing.max_output_bytes,
        ) {
            Ok(c) => c,
            Err(err) => {
                state.pending_first_scan.remove(&key);
                let reason = watch_hold_reason_from_error(&err);
                let already_held = state.held_children.get(&key).is_some_and(|prev| {
                    prev.watch_dev == ctx.watch_dev
                        && prev.watch_ino == ctx.watch_ino
                        && prev.child_dev == scan.dir_dev
                        && prev.child_ino == scan.dir_ino
                        && prev.files == scan.fingerprints
                        && prev.reason == reason
                });
                if !already_held {
                    tracing::warn!(
                        child_dev = scan.dir_dev,
                        child_ino = scan.dir_ino,
                        hold_reason = reason,
                        "holding watch archive child; source preserved"
                    );
                    insert_bounded(
                        &mut state.held_children,
                        key,
                        WatchHoldRecord {
                            watch_dev: ctx.watch_dev,
                            watch_ino: ctx.watch_ino,
                            child_dev: scan.dir_dev,
                            child_ino: scan.dir_ino,
                            files: scan.fingerprints,
                            reason,
                        },
                        MAX_WATCH_DIRS,
                    );
                }
                continue;
            }
        };

        if let Some(held) = state.held_children.get(&key) {
            if held.watch_dev == ctx.watch_dev
                && held.watch_ino == ctx.watch_ino
                && held.child_dev == scan.dir_dev
                && held.child_ino == scan.dir_ino
                && held.files == scan.fingerprints
            {
                continue;
            }
            state.held_children.remove(&key);
        }

        if let Some(cached) = state.completed_cache.get(&key).cloned() {
            if cached.watch_dev == ctx.watch_dev
                && cached.watch_ino == ctx.watch_ino
                && cached.child_dev == scan.dir_dev
                && cached.child_ino == scan.dir_ino
                && cached.files == scan.fingerprints
            {
                if let Some(receipt_val) = rt.db.get_kv(&cached.receipt_key).await? {
                    let scratch_root = ctx.scratch_root.clone();
                    let watch_dev = ctx.watch_dev;
                    let watch_ino = ctx.watch_ino;
                    let child_dev = scan.dir_dev;
                    let child_ino = scan.dir_ino;
                    tokio::task::spawn_blocking(move || {
                        validate_cached_completion_metadata(
                            &cached,
                            watch_dev,
                            watch_ino,
                            child_dev,
                            child_ino,
                            &scratch_root,
                            receipt_val,
                        )
                    })
                    .await
                    .map_err(|_| policy("archive watch receipt validation task failed"))??;
                    continue;
                }
                state.completed_cache.remove(&key);
            }
        }

        let first_scan_ready = state.pending_first_scan.get(&key).is_some_and(|prev| {
            prev.watch_dev == ctx.watch_dev
                && prev.watch_ino == ctx.watch_ino
                && prev.child_dev == scan.dir_dev
                && prev.child_ino == scan.dir_ino
                && entries_match_file_stats(&prev.entries, &chosen)
        });

        if !first_scan_ready {
            let entries = compute_verified_entries_off_tokio(
                scan.dir.clone(),
                chosen,
                rt.core_cancel.clone(),
            )
            .await?;
            let post_first_ctx = validate_live_context(rt).await?;
            ensure_same_watch_context(&ctx, &post_first_ctx)?;
            verify_child_containment_and_perms(
                &post_first_ctx.watch_dir,
                &scan.dir,
                Some((scan.dir_dev, scan.dir_ino)),
            )?;
            insert_bounded(
                &mut state.pending_first_scan,
                key,
                ObservedChildSnapshot {
                    watch_dev: post_first_ctx.watch_dev,
                    watch_ino: post_first_ctx.watch_ino,
                    child_dev: scan.dir_dev,
                    child_ino: scan.dir_ino,
                    entries,
                },
                MAX_WATCH_DIRS,
            );
            continue;
        }

        // Second independent observation: acquire admission and extract at most one release per cycle.
        state.cursor = Some(child_name);
        let _permit = tokio::select! {
            biased;
            _ = rt.core_cancel.cancelled() => return Err(policy("archive watch cancelled")),
            res = ctx.proc.admission.acquire(AdmissionKind::UsenetProcessing) => res?,
        };

        let live_ctx = validate_live_context(rt).await?;
        ensure_same_watch_context(&ctx, &live_ctx)?;
        verify_child_containment_and_perms(
            &live_ctx.watch_dir,
            &scan.dir,
            Some((scan.dir_dev, scan.dir_ino)),
        )?;

        let second_entries =
            compute_verified_entries_off_tokio(scan.dir.clone(), chosen, rt.core_cancel.clone())
                .await?;
        let live_ctx = validate_live_context(rt).await?;
        ensure_same_watch_context(&ctx, &live_ctx)?;
        verify_child_containment_and_perms(
            &live_ctx.watch_dir,
            &scan.dir,
            Some((scan.dir_dev, scan.dir_ino)),
        )?;

        let Some(first_obs) = state.pending_first_scan.get(&key) else {
            continue;
        };
        if !entries_match(&first_obs.entries, &second_entries) {
            insert_bounded(
                &mut state.pending_first_scan,
                key,
                ObservedChildSnapshot {
                    watch_dev: live_ctx.watch_dev,
                    watch_ino: live_ctx.watch_ino,
                    child_dev: scan.dir_dev,
                    child_ino: scan.dir_ino,
                    entries: second_entries,
                },
                MAX_WATCH_DIRS,
            );
            break;
        }

        let binding_hex = watch_binding_hex(
            live_ctx.watch_dev,
            live_ctx.watch_ino,
            scan.dir_dev,
            scan.dir_ino,
            &second_entries,
        );
        let binding_id = format!("watch:{binding_hex}");
        let receipt_key = format!("{RECEIPT_KV_PREFIX}{binding_hex}");

        if let Some(existing_val) = rt.db.get_kv(&receipt_key).await? {
            let (post_ctx, receipt) = verify_replayed_receipt(
                rt,
                &live_ctx,
                &scan.dir,
                (scan.dir_dev, scan.dir_ino),
                &binding_id,
                &second_entries,
                existing_val,
            )
            .await?;
            state.pending_first_scan.remove(&key);
            insert_bounded(
                &mut state.completed_cache,
                key,
                CompletedChildSnapshot {
                    watch_dev: post_ctx.watch_dev,
                    watch_ino: post_ctx.watch_ino,
                    child_dev: scan.dir_dev,
                    child_ino: scan.dir_ino,
                    files: scan.fingerprints,
                    receipt_key,
                    binding_id,
                    entries: second_entries,
                    outputs_digest: receipt.outputs_digest,
                    output_count: receipt.output_count,
                },
                MAX_WATCH_DIRS,
            );
            continue;
        }

        let request = OwnedArchiveRequest {
            binding_id: binding_id.clone(),
            origin: OwnedArchiveOrigin::Watch {
                directory_dev: scan.dir_dev,
                directory_ino: scan.dir_ino,
                stable: true,
            },
            source_root: scan.dir.clone(),
            scratch_root: live_ctx.scratch_root.clone(),
            entries: second_entries.clone(),
        };

        rt.enforce_production_writer_fence("archive_watch_inbox", None)
            .await?;
        let vault_passwords = live_ctx
            .proc
            .vault_passwords(vec![binding_hex.clone(), binding_id.clone()]);
        let outputs = match open_or_extract_owned_archive_with_passwords(
            &live_ctx.proc.usenet_cfg,
            &request,
            vault_passwords.as_deref(),
            &rt.core_cancel,
        )
        .await
        {
            Ok(outputs) => outputs,
            Err(err) => {
                if rt.core_cancel.is_cancelled() {
                    return Err(err);
                }
                state.pending_first_scan.remove(&key);
                let reason = watch_hold_reason_from_error(&err);
                tracing::warn!(
                    binding_id = %binding_id,
                    hold_reason = reason,
                    "holding watch archive child after extraction check; source preserved"
                );
                if is_deterministic_content_hold(reason) {
                    insert_bounded(
                        &mut state.held_children,
                        key,
                        WatchHoldRecord {
                            watch_dev: live_ctx.watch_dev,
                            watch_ino: live_ctx.watch_ino,
                            child_dev: scan.dir_dev,
                            child_ino: scan.dir_ino,
                            files: scan.fingerprints,
                            reason,
                        },
                        MAX_WATCH_DIRS,
                    );
                }
                continue;
            }
        };

        // Fail closed on stale ownership or cancellation before persisting durable receipt.
        rt.enforce_production_writer_fence("archive_watch_inbox", None)
            .await?;
        let post_ctx = validate_live_context(rt).await?;
        ensure_same_watch_context(&live_ctx, &post_ctx)?;
        verify_child_containment_and_perms(
            &post_ctx.watch_dir,
            &scan.dir,
            Some((scan.dir_dev, scan.dir_ino)),
        )?;
        verify_entries_unchanged_on_disk(&second_entries)?;

        let outputs_digest = outputs_digest_hex(&outputs);
        let output_count = outputs.len();
        let receipt = WatchReceipt {
            binding_id: binding_id.clone(),
            watch_dev: post_ctx.watch_dev,
            watch_ino: post_ctx.watch_ino,
            child_dev: scan.dir_dev,
            child_ino: scan.dir_ino,
            output_count,
            outputs_digest: outputs_digest.clone(),
        };
        let receipt_val =
            serde_json::to_value(&receipt).map_err(|e| MonarrError::Internal(e.to_string()))?;
        rt.db.set_kv(&receipt_key, &receipt_val).await?;

        state.pending_first_scan.remove(&key);
        insert_bounded(
            &mut state.completed_cache,
            key,
            CompletedChildSnapshot {
                watch_dev: post_ctx.watch_dev,
                watch_ino: post_ctx.watch_ino,
                child_dev: scan.dir_dev,
                child_ino: scan.dir_ino,
                files: scan.fingerprints,
                receipt_key,
                binding_id,
                entries: second_entries,
                outputs_digest,
                output_count,
            },
            MAX_WATCH_DIRS,
        );
        break;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_kernel::{ContainerMemoryBudget, SharedAdmissionController};
    use std::os::unix::fs::PermissionsExt;

    fn make_valid_cfg(root: &Path) -> (MonarrConfig, PathBuf, PathBuf) {
        let watch_dir = root.join("watch");
        let scratch_dir = root.join("scratch");
        let media_dir = root.join("media");
        let staging_dir = root.join("staging");
        let usenet_dir = root.join("usenet");
        let worker_dir = root.join("worker");
        std::fs::create_dir(&watch_dir).unwrap();
        std::fs::create_dir(&scratch_dir).unwrap();
        std::fs::create_dir(&media_dir).unwrap();
        std::fs::create_dir(&staging_dir).unwrap();
        std::fs::create_dir(&usenet_dir).unwrap();
        std::fs::create_dir(&worker_dir).unwrap();
        std::fs::set_permissions(&watch_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&scratch_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.lock_runtime_mutations = false;
        cfg.usenet.processing.enabled = true;
        cfg.usenet.processing.archive_bin = "monarr-archive".into();
        cfg.usenet.download_dir = usenet_dir;
        cfg.usenet.processing.worker_dir = Some(worker_dir);
        cfg.media.archive_watch_dir = Some(watch_dir.clone());
        cfg.media.torrent_archive_root = Some(scratch_dir.clone());
        cfg.media.discovery_roots.clear();
        cfg.media.tv_root = media_dir.join("tv");
        cfg.media.movie_root = media_dir.join("movies");
        cfg.media.music_root = media_dir.join("music");
        cfg.media.book_root = media_dir.join("books");
        cfg.storage.download_roots = vec![watch_dir.clone(), scratch_dir.clone()];
        cfg.storage.media_roots = vec![media_dir];
        cfg.storage.staging_dir = staging_dir;
        (cfg, watch_dir, scratch_dir)
    }

    #[test]
    fn policy_and_root_gates_enforce_opt_in_exact_roots_and_0700() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (cfg, watch_dir, scratch_dir) = make_valid_cfg(&root);
        let admission = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();

        assert!(
            validate_watch_policy_and_roots(&cfg, true, admission.clone(), cancel.clone()).is_ok()
        );

        let mut locked = cfg.clone();
        locked.general.lock_runtime_mutations = true;
        assert!(
            validate_watch_policy_and_roots(&locked, true, admission.clone(), cancel.clone())
                .is_err()
        );

        let mut disabled_proc = cfg.clone();
        disabled_proc.usenet.processing.enabled = false;
        assert!(validate_watch_policy_and_roots(
            &disabled_proc,
            true,
            admission.clone(),
            cancel.clone()
        )
        .is_err());

        let mut wrong_bin = cfg.clone();
        wrong_bin.usenet.processing.archive_bin = "unrar".into();
        assert!(validate_watch_policy_and_roots(
            &wrong_bin,
            true,
            admission.clone(),
            cancel.clone()
        )
        .is_err());

        assert!(
            validate_watch_policy_and_roots(&cfg, false, admission.clone(), cancel.clone())
                .is_err()
        );

        let mut non_exact_root = cfg.clone();
        non_exact_root.storage.download_roots = vec![root.clone(), scratch_dir.clone()];
        assert!(validate_watch_policy_and_roots(
            &non_exact_root,
            true,
            admission.clone(),
            cancel.clone()
        )
        .is_err());

        std::fs::set_permissions(&watch_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(validate_watch_policy_and_roots(&cfg, true, admission, cancel).is_err());
    }

    #[tokio::test]
    async fn root_pinning_rejects_device_or_inode_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let db = monarr_db::Database::open(&root.join("monarr.db")).unwrap();
        let watch_dir = root.join("watch");
        std::fs::create_dir(&watch_dir).unwrap();

        pin_watch_root_identity(&db, &watch_dir, 10, 200)
            .await
            .unwrap();
        assert!(pin_watch_root_identity(&db, &watch_dir, 10, 200)
            .await
            .is_ok());
        assert!(pin_watch_root_identity(&db, &watch_dir, 10, 201)
            .await
            .is_err());
    }

    #[test]
    fn child_scan_rejects_symlinks_hardlinks_nested_dirs_and_hidden_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (cfg, watch_dir, _) = make_valid_cfg(&root);
        let admission = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();
        let ctx = validate_watch_policy_and_roots(&cfg, true, admission, cancel).unwrap();

        // Unrelated root file and hidden root dir are ignored by list_watch_children.
        std::fs::write(watch_dir.join("notes.txt"), b"ignore").unwrap();
        std::fs::create_dir(watch_dir.join(".hidden")).unwrap();

        let child = watch_dir.join("release-1");
        std::fs::create_dir(&child).unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(child.join("pack.zip"), b"archive-bytes").unwrap();
        assert_eq!(list_watch_children(&watch_dir).unwrap().len(), 1);
        assert_eq!(scan_watch_child(&ctx, &child).unwrap().files.len(), 1);

        // Hardlink inside child must be rejected.
        let outside = root.join("outside.zip");
        std::fs::write(&outside, b"archive-bytes").unwrap();
        std::fs::hard_link(&outside, child.join("linked.zip")).unwrap();
        assert!(scan_watch_child(&ctx, &child).is_err());
        std::fs::remove_file(child.join("linked.zip")).unwrap();

        // Nested dir inside child must be rejected.
        std::fs::create_dir(child.join("nested")).unwrap();
        assert!(scan_watch_child(&ctx, &child).is_err());
        std::fs::remove_dir(child.join("nested")).unwrap();

        // Symlink inside child must be rejected.
        std::os::unix::fs::symlink(&outside, child.join("sym.zip")).unwrap();
        assert!(scan_watch_child(&ctx, &child).is_err());
        std::fs::remove_file(child.join("sym.zip")).unwrap();

        // Hidden entry inside child must be rejected.
        std::fs::write(child.join(".hidden.zip"), b"archive-bytes").unwrap();
        assert!(scan_watch_child(&ctx, &child).is_err());
    }

    #[test]
    fn child_scan_rejects_traversal_and_overlapping_unrelated_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (cfg, watch_dir, _) = make_valid_cfg(&root);
        let admission = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();

        let child = watch_dir.join("release-1");
        std::fs::create_dir(&child).unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(child.join("pack.zip"), b"archive-bytes").unwrap();

        let mut traversal_staging = cfg.clone();
        traversal_staging.storage.staging_dir = PathBuf::from("./monarr-data/staging");
        let ctx_traversal = validate_watch_policy_and_roots(
            &traversal_staging,
            true,
            admission.clone(),
            cancel.clone(),
        )
        .unwrap();
        assert!(scan_watch_child(&ctx_traversal, &child).is_err());

        let mut overlapping_usenet = cfg;
        overlapping_usenet.usenet.download_dir = watch_dir;
        let ctx_overlap =
            validate_watch_policy_and_roots(&overlapping_usenet, true, admission, cancel).unwrap();
        assert!(scan_watch_child(&ctx_overlap, &child).is_err());
    }

    #[test]
    fn deterministic_binding_and_tamper_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("pack.zip");
        std::fs::write(&p, b"abc").unwrap();
        let meta = std::fs::symlink_metadata(&p).unwrap();
        let entries = vec![OwnedArchiveEntry {
            name: "pack.zip".into(),
            path: p.clone(),
            expected_dev: meta.dev(),
            expected_ino: meta.ino(),
            expected_size: meta.len(),
            expected_sha256: sha256_hex(b"abc"),
            complete: true,
        }];
        let b1 = watch_binding_hex(1, 2, 3, 4, &entries);
        let b2 = watch_binding_hex(1, 2, 3, 4, &entries);
        assert_eq!(b1, b2);
        assert!(verify_entries_unchanged_on_disk(&entries).is_ok());

        // Tamper input size after verification -> fails closed before publication.
        std::fs::write(&p, b"abcd").unwrap();
        assert!(verify_entries_unchanged_on_disk(&entries).is_err());
    }

    #[test]
    fn context_consistency_rejects_scratch_or_config_redirection() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (cfg, watch_dir, _) = make_valid_cfg(&root);
        let admission = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();

        let ctx1 =
            validate_watch_policy_and_roots(&cfg, true, admission.clone(), cancel.clone()).unwrap();
        let ctx2 =
            validate_watch_policy_and_roots(&cfg, true, admission.clone(), cancel.clone()).unwrap();
        assert!(ensure_same_watch_context(&ctx1, &ctx2).is_ok());

        // Redirected scratch_root (different directory/inode) must fail.
        let scratch2 = root.join("scratch2");
        std::fs::create_dir(&scratch2).unwrap();
        std::fs::set_permissions(&scratch2, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut cfg_redirect = cfg.clone();
        cfg_redirect.media.torrent_archive_root = Some(scratch2.clone());
        cfg_redirect.storage.download_roots = vec![watch_dir.clone(), scratch2];
        let ctx_redirect =
            validate_watch_policy_and_roots(&cfg_redirect, true, admission.clone(), cancel.clone())
                .unwrap();
        assert!(ensure_same_watch_context(&ctx1, &ctx_redirect).is_err());

        // Changed policy limits must fail.
        let mut cfg_limits = cfg;
        cfg_limits.usenet.processing.max_files += 1;
        let ctx_limits =
            validate_watch_policy_and_roots(&cfg_limits, true, admission, cancel).unwrap();
        assert!(ensure_same_watch_context(&ctx1, &ctx_limits).is_err());
    }

    #[test]
    fn prune_disappeared_children_evicts_stale_pending_and_completed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (cfg, watch_dir, _) = make_valid_cfg(&root);
        let admission = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();
        let ctx = validate_watch_policy_and_roots(&cfg, true, admission, cancel).unwrap();

        let child_a = watch_dir.join("release-a");
        let child_b = watch_dir.join("release-b");
        std::fs::create_dir(&child_a).unwrap();
        std::fs::create_dir(&child_b).unwrap();
        let meta_a = std::fs::symlink_metadata(&child_a).unwrap();
        let meta_b = std::fs::symlink_metadata(&child_b).unwrap();
        let key_a = (meta_a.dev(), meta_a.ino());
        let key_b = (meta_b.dev(), meta_b.ino());

        let mut state = WatchState::default();
        state.pending_first_scan.insert(
            key_a,
            ObservedChildSnapshot {
                watch_dev: ctx.watch_dev,
                watch_ino: ctx.watch_ino,
                child_dev: key_a.0,
                child_ino: key_a.1,
                entries: Vec::new(),
            },
        );
        state.completed_cache.insert(
            key_b,
            CompletedChildSnapshot {
                watch_dev: ctx.watch_dev,
                watch_ino: ctx.watch_ino,
                child_dev: key_b.0,
                child_ino: key_b.1,
                files: Vec::new(),
                receipt_key: "k".into(),
                binding_id: "watch:123".into(),
                entries: Vec::new(),
                outputs_digest: "abc".into(),
                output_count: 1,
            },
        );

        std::fs::remove_dir(&child_b).unwrap();
        let raw_children = list_watch_children(&ctx.watch_dir).unwrap();
        prune_disappeared_children(&mut state, &raw_children, ctx.watch_dev, ctx.watch_ino);

        assert!(state.pending_first_scan.contains_key(&key_a));
        assert!(!state.completed_cache.contains_key(&key_b));

        std::fs::remove_dir(&child_a).unwrap();
        let raw_children = list_watch_children(&ctx.watch_dir).unwrap();
        prune_disappeared_children(&mut state, &raw_children, ctx.watch_dev, ctx.watch_ino);
        assert!(state.pending_first_scan.is_empty());
    }

    #[test]
    fn receipt_redaction_and_replay_hold_when_output_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (_, _, scratch_dir) = make_valid_cfg(&root);

        let out_a = OwnedArchiveOutputFile {
            relative_path: "Secret Show/episode.mkv".into(),
            path: root.join("Secret Show/episode.mkv"),
            size_bytes: 42,
            sha256: sha256_hex(b"video"),
        };
        let out_b = OwnedArchiveOutputFile {
            relative_path: "Secret Show/subs.srt".into(),
            path: root.join("Secret Show/subs.srt"),
            size_bytes: 10,
            sha256: sha256_hex(b"subs"),
        };
        let d1 = outputs_digest_hex(&[out_a.clone(), out_b.clone()]);
        let d2 = outputs_digest_hex(&[out_b, out_a]);
        assert_eq!(d1, d2);

        let binding_id = format!("watch:{}", sha256_hex(b"binding"));
        let receipt = WatchReceipt {
            binding_id: binding_id.clone(),
            watch_dev: 1,
            watch_ino: 2,
            child_dev: 3,
            child_ino: 4,
            output_count: 2,
            outputs_digest: d1,
        };
        let receipt_val = serde_json::to_value(&receipt).unwrap();
        let serialized = receipt_val.to_string();
        assert!(!serialized.contains("Secret Show"));
        assert!(!serialized.contains("episode.mkv"));

        // Missing verified output directory in scratch_root must safely hold.
        assert!(validate_receipt_for_replay(
            receipt_val.clone(),
            &binding_id,
            1,
            2,
            3,
            4,
            &scratch_dir,
        )
        .is_err());

        // Present verified output directory passes pre-replay receipt validation.
        let verified_dir = verified_output_dir(&scratch_dir, &binding_id);
        std::fs::create_dir(&verified_dir).unwrap();
        assert!(validate_receipt_for_replay(
            receipt_val.clone(),
            &binding_id,
            1,
            2,
            3,
            4,
            &scratch_dir,
        )
        .is_ok());

        // Mismatched child identity must fail.
        assert!(
            validate_receipt_for_replay(receipt_val, &binding_id, 1, 2, 3, 999, &scratch_dir,)
                .is_err()
        );
    }

    #[test]
    fn watch_hold_reason_classifies_unsupported_nested_and_encrypted_without_vault() {
        assert_eq!(
            watch_hold_reason_from_error(&policy(
                "disc image or cue-sheet format unsupported; holding for review"
            )),
            "disc image or cue-sheet format unsupported; holding for review"
        );
        assert_eq!(
            watch_hold_reason_from_error(&policy(
                "unsupported archive format; missing native monarr-archive capability"
            )),
            "unsupported archive format; missing native monarr-archive capability"
        );
        assert_eq!(
            watch_hold_reason_from_error(&policy("nested archive or parity file held for review")),
            "nested archive or parity file held for review"
        );
        assert_eq!(
            watch_hold_reason_from_error(&policy(
                "encrypted ZIP requires a password in the job's vault entry"
            )),
            "encrypted archive requires valid vault password reference"
        );
        assert!(!is_deterministic_content_hold(
            "encrypted archive requires valid vault password reference"
        ));
        assert!(is_deterministic_content_hold(
            "nested archive or parity file held for review"
        ));
    }

    #[tokio::test]
    async fn watch_encrypted_archive_requires_vault_and_never_infers_catalog_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (mut cfg, watch_dir, _) = make_valid_cfg(&root);
        cfg.usenet.processing.encrypted_zip = true;

        let db = monarr_db::Database::open(&root.join("monarr.db")).unwrap();
        let vault = monarr_core::SecretVault::from_raw_key([0x33; 32]);
        let admission = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();

        // Directory name resembles a TV show title; watch binding must remain watch:<hex>
        // and never create any catalog items or media files.
        let child = watch_dir.join("Night.Ferry.S01.2024");
        std::fs::create_dir(&child).unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o700)).unwrap();
        let zip_path = child.join("release.zip");
        std::fs::write(&zip_path, b"PK\x03\x04dummy").unwrap();

        let ctx = validate_watch_policy_and_roots(&cfg, true, admission, cancel).unwrap();
        let scan = scan_watch_child(&ctx, &child).unwrap();
        let watch_dev = ctx.watch_dev;
        let watch_ino = ctx.watch_ino;
        let proc = ctx.proc.with_vault(db.clone(), vault.clone());
        let entry_meta = std::fs::symlink_metadata(&zip_path).unwrap();
        let entries = vec![OwnedArchiveEntry {
            name: "release.zip".into(),
            path: zip_path.clone(),
            expected_dev: entry_meta.dev(),
            expected_ino: entry_meta.ino(),
            expected_size: entry_meta.len(),
            expected_sha256: sha256_hex(b"PK\x03\x04dummy"),
            complete: true,
        }];
        let binding_hex =
            watch_binding_hex(watch_dev, watch_ino, scan.dir_dev, scan.dir_ino, &entries);
        let binding_id = format!("watch:{binding_hex}");
        assert!(!binding_id.contains("Night.Ferry"));

        let lookup = proc
            .vault_passwords(vec![binding_hex.clone(), binding_id.clone()])
            .unwrap();
        assert!(lookup.for_native_job(&binding_id).await.unwrap().is_none());

        let slot = format!("archive.passwords.{binding_hex}");
        let (ct, nonce) = vault.seal(&slot, "watch-vault-pw").unwrap();
        db.upsert_vault_secret(&slot, &ct, &nonce, "watch", "••••")
            .await
            .unwrap();
        let resolved = lookup
            .for_native_job(&binding_id)
            .await
            .unwrap()
            .expect("expected watch vault password");
        assert_eq!(resolved.expose_secret(), "watch-vault-pw");
    }

    #[tokio::test]
    async fn watch_poll_once_enforces_live_writer_fence_and_holds_when_unfenced() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (mut cfg, watch_dir, _) = make_valid_cfg(&root);
        cfg.general.data_dir = root.join("data");
        cfg.general.db_path = Some(cfg.general.data_dir.join("monarr.db"));
        std::fs::create_dir_all(&cfg.general.data_dir).unwrap();
        let child = watch_dir.join("Watched.Release.2025");
        std::fs::create_dir(&child).unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o700)).unwrap();
        let archive_file = child.join("release.zip");
        std::fs::write(&archive_file, b"PK\x03\x04dummy").unwrap();

        let rt = MonarrRuntime::build(cfg).await.unwrap();
        rt.db
            .upsert_transition_session(&monarr_db::TransitionSessionRow {
                id: "sess-watch-unfenced".into(),
                phase: "shadow_ready".into(),
                discovery_json: serde_json::json!({"apps": []}),
                topology_json: serde_json::json!({}),
                plan_json: serde_json::json!({}),
                parity_json: serde_json::json!({}),
                cutover_domains: vec!["tv".into()],
                last_error: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();

        let mut state = WatchState::default();
        let err = poll_once(&rt, &mut state).await.unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected Policy hold when writer fence is missing, got: {err:?}"
        );
        assert!(state.pending_first_scan.is_empty());
        assert!(archive_file.exists());

        rt.shutdown(Duration::from_secs(2)).await;
    }

    #[test]
    fn completed_cache_fast_path_validates_without_hashing_and_detects_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (_, _, scratch_dir) = make_valid_cfg(&root);
        let binding_id = format!("watch:{}", sha256_hex(b"fast-path"));
        let verified_dir = verified_output_dir(&scratch_dir, &binding_id);
        std::fs::create_dir(&verified_dir).unwrap();

        let cached = CompletedChildSnapshot {
            watch_dev: 1,
            watch_ino: 2,
            child_dev: 3,
            child_ino: 4,
            files: Vec::new(),
            receipt_key: "k".into(),
            binding_id: binding_id.clone(),
            entries: Vec::new(),
            outputs_digest: "digest-ok".into(),
            output_count: 1,
        };
        let receipt_ok = serde_json::to_value(WatchReceipt {
            binding_id: binding_id.clone(),
            watch_dev: 1,
            watch_ino: 2,
            child_dev: 3,
            child_ino: 4,
            output_count: 1,
            outputs_digest: "digest-ok".into(),
        })
        .unwrap();
        assert!(validate_cached_completion_metadata(
            &cached,
            1,
            2,
            3,
            4,
            &scratch_dir,
            receipt_ok.clone()
        )
        .is_ok());

        let receipt_bad_digest = serde_json::to_value(WatchReceipt {
            binding_id: binding_id.clone(),
            watch_dev: 1,
            watch_ino: 2,
            child_dev: 3,
            child_ino: 4,
            output_count: 1,
            outputs_digest: "digest-drift".into(),
        })
        .unwrap();
        assert!(validate_cached_completion_metadata(
            &cached,
            1,
            2,
            3,
            4,
            &scratch_dir,
            receipt_bad_digest,
        )
        .is_err());

        std::fs::remove_dir(&verified_dir).unwrap();
        assert!(
            validate_cached_completion_metadata(&cached, 1, 2, 3, 4, &scratch_dir, receipt_ok)
                .is_err()
        );
    }
}
