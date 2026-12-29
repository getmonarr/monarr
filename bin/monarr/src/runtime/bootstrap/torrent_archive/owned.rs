//! Isolated torrent and watch-folder archive adapter backed directly by
//! `monarr-archive` without compiling or depending on `monarr-usenet`.

use async_trait::async_trait;
use monarr_archive::confinement::{
    aes, check_media_prefix_bytes, check_space, checked_leaf, checked_relative_output,
    classify_volume, confined_native_command, is_archive_name, is_supported_native_archive,
    order_volumes, private_worker_endpoint, rename_exclusive, sandbox_installed, sync_directory,
    validate_aes_request, zip_split, ZipSplit, JOB_TIMEOUT, STREAM_OVERHEAD,
};
use monarr_archive::stream as wire;
use monarr_core::config::UsenetConfig;
use monarr_core::{MonarrError, Result, SecretString, Zeroizing};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

const BUFFER: usize = 128 * 1024;
const WORKER_MAX_REQUEST: usize = 8192;
const WORKER_CHUNK: usize = 16 * 1024;
const RECEIPT_VERSION: u32 = 1;
const RECEIPT_FILENAME: &str = ".monarr-owned-archive-receipt.json";
const MAX_RECEIPT_BYTES: u64 = 1024 * 1024;
const MAX_WALK_DIRS: usize = 4096;

#[async_trait]
pub(super) trait ArchivePasswords: Send + Sync {
    async fn for_native_job(&self, id: &str) -> Result<Option<SecretString>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwnedArchiveEntry {
    pub(super) name: String,
    pub(super) path: PathBuf,
    pub(super) expected_dev: u64,
    pub(super) expected_ino: u64,
    pub(super) expected_size: u64,
    pub(super) expected_sha256: String,
    pub(super) complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OwnedArchiveOrigin {
    Torrent {
        complete: bool,
        owned: bool,
    },
    Watch {
        directory_dev: u64,
        directory_ino: u64,
        stable: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwnedArchiveRequest {
    pub(super) binding_id: String,
    pub(super) origin: OwnedArchiveOrigin,
    pub(super) source_root: PathBuf,
    pub(super) scratch_root: PathBuf,
    pub(super) entries: Vec<OwnedArchiveEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwnedArchiveOutputFile {
    pub(super) relative_path: String,
    pub(super) path: PathBuf,
    pub(super) size_bytes: u64,
    pub(super) sha256: String,
}

#[derive(Debug)]
pub(super) struct OwnedArchiveOutput {
    _scratch: tempfile::TempDir,
    files: Vec<OwnedArchiveOutputFile>,
}

impl OwnedArchiveOutput {
    pub(super) fn close(self) -> Result<()> {
        self._scratch.close().map_err(Into::into)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InputEntryProof {
    name: String,
    path: String,
    dev: u64,
    ino: u64,
    size: u64,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PolicyLimitsProof {
    max_files: usize,
    max_output_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InputProof {
    binding_id: String,
    source_root: String,
    entries: Vec<InputEntryProof>,
    limits: PolicyLimitsProof,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OutputEntryReceipt {
    relative_path: String,
    size_bytes: u64,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OwnedArchiveReceipt {
    version: u32,
    input: InputProof,
    outputs: Vec<OutputEntryReceipt>,
}

struct ValidatedEntry<'a> {
    entry: &'a OwnedArchiveEntry,
    source_path: PathBuf,
}

struct AdvisoryLock {
    _file: std::fs::File,
}

#[derive(Default)]
struct ExtractedInventory {
    names: BTreeSet<String>,
    files: Vec<OwnedArchiveOutputFile>,
    used: u64,
}

impl ExtractedInventory {
    fn claim(&mut self, name: &str, max_files: usize) -> Result<()> {
        checked_relative_output(name).map_err(|e| policy(&e.to_string()))?;
        if self.names.len() >= max_files || !self.names.insert(name.to_lowercase()) {
            return Err(policy("duplicate archive entry or file count exceeded"));
        }
        Ok(())
    }

    async fn target(&mut self, root: &Path, name: &str, max_files: usize) -> Result<PathBuf> {
        self.claim(name, max_files)?;
        let dest = root.join(name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).await?;
            if parent.canonicalize()? != parent {
                return Err(policy("redirected archive parent"));
            }
        }
        Ok(dest)
    }

    fn record_verified(
        &mut self,
        name: &str,
        path: PathBuf,
        size: u64,
        digest: String,
    ) -> Result<()> {
        self.used = self
            .used
            .checked_add(size)
            .ok_or_else(|| policy("archive size overflow"))?;
        self.files.push(OwnedArchiveOutputFile {
            relative_path: name.to_owned(),
            path,
            size_bytes: size,
            sha256: digest,
        });
        Ok(())
    }
}

fn policy(reason: &str) -> MonarrError {
    MonarrError::Policy(reason.into())
}

fn map_confinement_err(err: anyhow::Error) -> MonarrError {
    policy(&err.to_string())
}

fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn has_traversal_components(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

fn paths_alias(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn is_media_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    !low.contains("sample") && monarr_core::is_media_path(Path::new(&low))
}

fn is_sidecar_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().rsplit('.').next(),
        Some("vtt" | "srt" | "ass" | "ssa" | "sub" | "idx")
    )
}

fn test_worker_bin_override() -> Option<PathBuf> {
    #[cfg(test)]
    {
        std::env::var_os("MONARR_TEST_WORKER_BIN")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    }
    #[cfg(not(test))]
    {
        None
    }
}

fn worker_available(cfg: &UsenetConfig, tool: &str) -> bool {
    match cfg.processing.worker_dir.as_deref() {
        Some(root) => private_worker_endpoint(root).is_ok(),
        None => sandbox_installed(tool, test_worker_bin_override().as_deref()),
    }
}

fn check_private_dir_permissions_for(path: &Path, label: &str) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    let uid = rustix::process::geteuid().as_raw();
    if meta.uid() != uid || (meta.mode() & 0o077) != 0 {
        return Err(policy(&format!(
            "owned archive {label} must be owned by current user with 0700 permissions"
        )));
    }
    Ok(())
}

fn check_private_dir_permissions(path: &Path) -> Result<()> {
    check_private_dir_permissions_for(path, "scratch root")
}

fn check_single_link(meta: &std::fs::Metadata, label: &str) -> Result<()> {
    if meta.nlink() != 1 {
        return Err(policy(&format!(
            "owned archive {label} must be single-linked"
        )));
    }
    Ok(())
}

fn check_entry_identity(meta: &std::fs::Metadata, entry: &OwnedArchiveEntry) -> Result<()> {
    if !meta.is_file() || meta.len() != entry.expected_size {
        return Err(policy("owned archive entry identity or size changed"));
    }
    if meta.dev() != entry.expected_dev || meta.ino() != entry.expected_ino {
        return Err(policy("owned archive entry dev/ino identity changed"));
    }
    Ok(())
}

async fn validate_canonical_dir(path: &Path, label: &str) -> Result<PathBuf> {
    if !path.is_absolute() || has_traversal_components(path) {
        return Err(policy(&format!(
            "owned archive {label} must be a canonical absolute path"
        )));
    }
    let meta = fs::symlink_metadata(path).await?;
    if !meta.is_dir() {
        return Err(policy(&format!(
            "owned archive {label} must be a real directory"
        )));
    }
    let canon = path.canonicalize()?;
    if canon != path {
        return Err(policy(&format!(
            "owned archive {label} must not traverse symlinks"
        )));
    }
    Ok(canon)
}

fn regular_file_size_sync(path: &Path) -> Result<u64> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || path != path.canonicalize()? {
        return Err(policy("non-regular or redirected archive file"));
    }
    if monarr_core::is_media_path(path)
        || path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_sidecar_name)
    {
        let mut f = std::fs::File::open(path)?;
        let n = meta.len().min(262) as usize;
        let mut prefix = vec![0u8; n];
        f.read_exact(&mut prefix)?;
        check_media_prefix_bytes(&prefix).map_err(map_confinement_err)?;
    }
    Ok(meta.len())
}

async fn regular_file_size(path: &Path) -> Result<u64> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || regular_file_size_sync(&path))
        .await
        .map_err(|_| policy("archive file inspection task failed"))?
}

async fn validate_request<'a>(
    cfg: &UsenetConfig,
    request: &'a OwnedArchiveRequest,
    cancel: &CancellationToken,
) -> Result<(PathBuf, Vec<ValidatedEntry<'a>>)> {
    if cancel.is_cancelled() {
        return Err(policy("owned archive processing cancelled"));
    }
    if !cfg.processing.enabled {
        return Err(policy("owned archive processing is disabled"));
    }
    if cfg.processing.archive_bin != "monarr-archive" {
        return Err(policy(
            "owned archive processing requires native monarr-archive without external fallback",
        ));
    }
    if request.binding_id.trim().is_empty() {
        return Err(policy("owned archive request requires a binding id"));
    }
    let is_watch = match &request.origin {
        OwnedArchiveOrigin::Torrent { complete, owned } => {
            if request.binding_id.starts_with("watch:") {
                return Err(policy(
                    "torrent archive request must not use a watch: binding id",
                ));
            }
            if !*owned {
                return Err(policy("torrent ownership is unconfirmed or mixed"));
            }
            if !*complete {
                return Err(policy("torrent is incomplete"));
            }
            false
        }
        OwnedArchiveOrigin::Watch { stable, .. } => {
            if !request.binding_id.starts_with("watch:") {
                return Err(policy("watch archive request requires a watch: binding id"));
            }
            if !*stable {
                return Err(policy("watch archive directory is not stable"));
            }
            true
        }
    };
    if request.entries.is_empty() || request.entries.len() > cfg.processing.max_files {
        return Err(policy(
            "owned archive entry count outside processing limits",
        ));
    }

    let source_root = validate_canonical_dir(&request.source_root, "source_root").await?;
    if let OwnedArchiveOrigin::Watch {
        directory_dev,
        directory_ino,
        ..
    } = &request.origin
    {
        check_private_dir_permissions_for(&source_root, "source root")?;
        let src_meta = fs::symlink_metadata(&source_root).await?;
        if src_meta.dev() != *directory_dev || src_meta.ino() != *directory_ino {
            return Err(policy("watch archive source_root dev/ino identity changed"));
        }
    }

    let scratch_root = validate_canonical_dir(&request.scratch_root, "scratch_root").await?;
    check_private_dir_permissions(&scratch_root)?;

    let download_root = super::normalize_with_existing_prefix(&cfg.download_dir)?;
    if paths_alias(&scratch_root, &download_root) || paths_alias(&scratch_root, &source_root) {
        return Err(policy(
            "owned archive scratch root must not alias download or source root",
        ));
    }
    if let Some(worker_dir) = cfg.processing.worker_dir.as_deref() {
        let worker_root = super::normalize_with_existing_prefix(worker_dir)?;
        if paths_alias(&scratch_root, &worker_root) {
            return Err(policy(
                "owned archive scratch root must not alias isolated worker root",
            ));
        }
    }

    let mut seen_names = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();
    let mut total_bytes = 0u64;
    let mut validated = Vec::with_capacity(request.entries.len());

    for entry in &request.entries {
        if !entry.complete {
            return Err(policy("selected archive entry is incomplete"));
        }
        checked_leaf(&entry.name).map_err(map_confinement_err)?;
        if !is_archive_name(&entry.name) {
            return Err(policy("selected entry is not a supported archive"));
        }
        if !is_supported_native_archive(&entry.name) {
            return Err(policy(
                "selected archive format is not supported by native monarr-archive",
            ));
        }
        if !seen_names.insert(entry.name.to_ascii_lowercase()) {
            return Err(policy("duplicate selected archive entry name"));
        }
        if !is_valid_sha256_hex(&entry.expected_sha256) {
            return Err(policy("invalid expected SHA-256 digest"));
        }
        if entry.expected_size == 0 {
            return Err(policy("empty archive entry is not permitted"));
        }
        total_bytes = total_bytes
            .checked_add(entry.expected_size)
            .ok_or_else(|| policy("owned archive input size overflow"))?;
        if total_bytes > cfg.processing.max_output_bytes {
            return Err(policy("owned archive input exceeds output byte limit"));
        }

        if has_traversal_components(&entry.path) {
            return Err(policy("owned archive entry path contains traversal"));
        }
        let resolved = if entry.path.is_relative() {
            source_root.join(&entry.path)
        } else {
            entry.path.clone()
        };
        if !resolved.starts_with(&source_root) || resolved == source_root {
            return Err(policy("owned archive entry path escapes source_root"));
        }
        let meta = fs::symlink_metadata(&resolved).await?;
        if !meta.is_file() {
            return Err(policy("owned archive entry is not a regular file"));
        }
        let canon = resolved.canonicalize()?;
        if canon != resolved || !canon.starts_with(&source_root) {
            return Err(policy("owned archive entry traverses a symlink"));
        }
        if !seen_paths.insert(canon.clone()) {
            return Err(policy("duplicate selected archive source path"));
        }
        check_entry_identity(&meta, entry)?;
        if is_watch {
            check_single_link(&meta, "entry")?;
        }
        validated.push(ValidatedEntry {
            entry,
            source_path: canon,
        });
    }

    Ok((scratch_root, validated))
}

async fn copy_exclusive_verified(
    src: &Path,
    dst: &Path,
    entry: &OwnedArchiveEntry,
    require_single_link: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let parent = dst
        .parent()
        .ok_or_else(|| policy("missing owned archive staging directory"))?;
    check_space(parent, entry.expected_size).map_err(map_confinement_err)?;

    let mut options = fs::OpenOptions::new();
    options.read(true);
    options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let input = options.open(src).await?;
    let meta = input.metadata().await?;
    check_entry_identity(&meta, entry)?;
    if require_single_link {
        check_single_link(&meta, "entry")?;
    }

    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .await?;

    let mut source = input.take(entry.expected_size.saturating_add(1));
    let mut sha = Context::new(&SHA256);
    let mut buf = vec![0u8; entry.expected_size.clamp(1, 256 * 1024) as usize];
    let mut copied = 0u64;

    loop {
        let n = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(policy("owned archive copy cancelled")),
            res = source.read(&mut buf) => res?,
        };
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        out.write_all(&buf[..n]).await?;
        copied = copied
            .checked_add(n as u64)
            .ok_or_else(|| policy("owned archive copy size overflow"))?;
    }

    if copied != entry.expected_size {
        return Err(policy("owned archive entry changed size during copy"));
    }
    if hex::encode(sha.finish().as_ref()) != entry.expected_sha256 {
        return Err(policy("owned archive entry SHA-256 digest mismatch"));
    }
    out.flush().await?;
    out.sync_all().await?;
    Ok(())
}

fn lock_worker_dir(root: &Path, scratch_root: &Path) -> Result<std::fs::File> {
    use rustix::fs::{flock, FlockOperation};
    if scratch_root.starts_with(root) || root.starts_with(scratch_root) {
        return Err(policy("isolated worker must use a separate scratch root"));
    }
    private_worker_endpoint(root)?;
    let file = std::fs::File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW).bits() as i32)
        .open(root)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| policy("archive worker directory is busy or cannot be locked"))?;
    for item in std::fs::read_dir(root)? {
        if item?
            .file_name()
            .to_string_lossy()
            .starts_with(".processing-")
        {
            return Err(policy(
                "worker has unclaimed scratch, inspect before retrying",
            ));
        }
    }
    Ok(file)
}

fn move_volume_exclusive(from: &Path, to: &Path) -> Result<()> {
    if !rename_exclusive(from, to).map_err(map_confinement_err)? {
        if !from.symlink_metadata()?.is_file() {
            return Err(policy("expected a regular archive input"));
        }
        std::fs::hard_link(from, to)?;
        sync_directory(to.parent().unwrap_or(Path::new("."))).map_err(map_confinement_err)?;
        std::fs::remove_file(from)?;
        sync_directory(from.parent().unwrap_or(Path::new("."))).map_err(map_confinement_err)?;
    } else {
        sync_directory(to.parent().unwrap_or(Path::new("."))).map_err(map_confinement_err)?;
    }
    Ok(())
}

fn private_channel(root: &Path, stream: &UnixStream) -> io::Result<()> {
    private_worker_endpoint(root)?;
    if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private archive worker required",
        ));
    }
    Ok(())
}

async fn run_worker_socket<W: AsyncWrite + Unpin>(
    root: &Path,
    dir: &Path,
    args: &[&str],
    keys: Option<&[u8]>,
    sink: &mut W,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    validate_aes_request("monarr-archive", false, args, keys.map(<[u8]>::len), limit)?;
    let invalid = || policy("invalid archive worker directory or response");
    let root = root.canonicalize()?;
    let dir = dir.canonicalize()?;
    let socket = root.join("worker.sock");
    if !root.is_absolute()
        || root.parent().is_none()
        || root.metadata()?.mode() & 0o077 != 0
        || !socket.symlink_metadata()?.file_type().is_socket()
        || dir.parent() != Some(root.as_path())
    {
        return Err(invalid());
    }
    let name = dir
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or_else(invalid)?;
    let mut header = serde_json::json!({
        "dir": name,
        "tool": "monarr-archive",
        "args": args,
        "write": false,
        "limit": limit,
    });
    if let Some(keys) = keys {
        header["key_len"] = keys.len().into();
    }
    let req = serde_json::to_vec(&header).map_err(|_| invalid())?;
    if req.len() > WORKER_MAX_REQUEST {
        return Err(invalid());
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(policy("archive worker cancelled")),
        _ = tokio::time::sleep(JOB_TIMEOUT) => Err(policy("archive worker timed out")),
        result = async {
            let mut stream = UnixStream::connect(socket).await?;
            private_channel(&root, &stream)?;
            stream.write_all(&req).await?;
            stream.write_all(b"\n").await?;
            if let Some(keys) = keys {
                stream.write_all(keys).await?;
            }
            let mut buf = [0u8; WORKER_CHUNK];
            let mut written = 0u64;
            loop {
                let size = stream.read_u32().await? as usize;
                if size == 0 {
                    let code = stream.read_u8().await?;
                    sink.flush().await?;
                    return Ok((ExitStatus::from_raw(i32::from(code) << 8), written));
                }
                if size > buf.len() || size as u64 > limit.saturating_sub(written) {
                    return Err(invalid());
                }
                stream.read_exact(&mut buf[..size]).await?;
                sink.write_all(&buf[..size]).await?;
                written += size as u64;
            }
        } => result,
    }
}

async fn run_confined_helper<W: AsyncWrite + Unpin>(
    worker_dir: Option<&Path>,
    dir: &Path,
    args: &[&str],
    keys: Option<&[u8]>,
    sink: &mut W,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    if let Some(root) = worker_dir {
        return run_worker_socket(root, dir, args, keys, sink, limit, cancel).await;
    }
    validate_aes_request("monarr-archive", false, args, keys.map(<[u8]>::len), limit)?;
    let test_bin = test_worker_bin_override();
    if !sandbox_installed("monarr-archive", test_bin.as_deref()) {
        return Err(policy("archive helper or its sandbox is unavailable"));
    }
    let mut std_cmd = confined_native_command("monarr-archive", test_bin.as_deref(), dir, false)
        .map_err(map_confinement_err)?;
    std_cmd
        .args(args)
        .stdin(if keys.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Internal("helper stdout unavailable".into()))?;
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(policy("archive processing cancelled")),
        _ = tokio::time::sleep(JOB_TIMEOUT) => Err(policy("archive helper timed out")),
        r = async {
            if let Some(keys) = keys {
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("missing helper stdin"))?;
                stdin.write_all(keys).await?;
            }
            let n = tokio::io::copy(&mut stdout.take(limit.saturating_add(1)), sink).await?;
            if n > limit {
                return Err(policy("archive helper output limit exceeded"));
            }
            sink.flush().await?;
            Ok((child.wait().await?, n))
        } => r,
    };
    if res.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    res
}

async fn resolve_zip_keys(
    id: &str,
    worker_dir: Option<&Path>,
    dir: &Path,
    args: &[&str],
    passwords: Option<&dyn ArchivePasswords>,
    salts: &mut BTreeSet<Vec<u8>>,
    cancel: &CancellationToken,
) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let invalid = || policy("invalid or excessive ZIP encryption metadata");
    let missing = || policy("encrypted ZIP requires a password in the job's vault entry");
    let inspect = [&[wire::AES_PLAN][..], args].concat();
    let mut metadata = Vec::new();
    let (status, _) = run_confined_helper(
        worker_dir,
        dir,
        &inspect,
        None,
        &mut metadata,
        wire::AES_MAX_PLAN_BYTES as u64,
        cancel,
    )
    .await?;
    if !status.success() {
        return Err(invalid());
    }
    let entries = aes::parse_plan(&metadata, salts).map_err(|_| invalid())?;
    if entries.is_empty() {
        return Ok(None);
    }
    let secret = passwords
        .ok_or_else(missing)?
        .for_native_job(id)
        .await
        .map_err(|_| missing())?
        .filter(|s| (1..=1024).contains(&s.expose_secret().len()))
        .ok_or_else(missing)?;

    let flag = Arc::new(AtomicBool::new(false));
    let flag_task = Arc::clone(&flag);
    let token = cancel.child_token();
    let _cancel_bridge = tokio::spawn({
        let tok = token.clone();
        async move {
            tok.cancelled().await;
            flag.store(true, Ordering::Relaxed);
        }
    });
    let _drop_guard = token.drop_guard();
    let keys = tokio::task::spawn_blocking(move || {
        aes::derive_keys(&entries, secret.expose_secret().as_bytes(), || {
            flag_task.load(Ordering::Relaxed)
        })
    })
    .await
    .map_err(|_| invalid())?
    .map_err(|e| match e {
        aes::AesError::Cancelled => policy("archive processing cancelled"),
        aes::AesError::IncorrectPassword => {
            policy("ZIP password verification failed, check the job's vault entry")
        }
        aes::AesError::InvalidPlan => invalid(),
    })?;
    Ok(Some(keys))
}

async fn drain_discarded_payload(
    reader: &mut (impl AsyncRead + Unpin),
    name: &str,
    size: u64,
    invalid: fn() -> MonarrError,
) -> Result<()> {
    let mut left = size;
    let mut buf = [0u8; 64 * 1024];
    let mut prefix = Vec::with_capacity(262);
    let need_prefix = monarr_core::is_media_path(Path::new(name));
    while left > 0 {
        let take = left.min(buf.len() as u64) as usize;
        reader
            .read_exact(&mut buf[..take])
            .await
            .map_err(|_| invalid())?;
        if need_prefix && prefix.len() < 262 {
            let need = (262 - prefix.len()).min(take);
            prefix.extend_from_slice(&buf[..need]);
            if prefix.len() == 262 || left == take as u64 {
                check_media_prefix_bytes(&prefix).map_err(map_confinement_err)?;
            }
        }
        left -= take as u64;
    }
    Ok(())
}

async fn consume_stream(
    mut reader: impl AsyncRead + Unpin,
    output_root: &Path,
    inventory: &mut ExtractedInventory,
    mut remaining: u64,
    max_files: usize,
    cancel: &CancellationToken,
) -> Result<()> {
    let invalid = || policy("invalid or incomplete native archive stream");
    let mut magic = [0u8; wire::MAGIC.len()];
    reader.read_exact(&mut magic).await.map_err(|_| invalid())?;
    if &magic != wire::MAGIC {
        return Err(invalid());
    }
    let mut buffer = vec![0u8; BUFFER];
    let mut metadata = wire::MAX_METADATA;
    let mut entries = BTreeSet::new();
    let mut found = false;
    loop {
        let kind = reader.read_u8().await.map_err(|_| invalid())?;
        if kind == wire::END {
            if !found || reader.read(&mut buffer[..1]).await? != 0 {
                return Err(invalid());
            }
            return Ok(());
        }
        if !matches!(kind, wire::FILE | wire::DIR) || entries.len() >= max_files {
            return Err(invalid());
        }
        let len = usize::from(reader.read_u16().await.map_err(|_| invalid())?);
        let size = reader.read_u64().await.map_err(|_| invalid())?;
        if !(1..=2048).contains(&len) || (kind == wire::DIR && size != 0) {
            return Err(invalid());
        }
        metadata = metadata.checked_sub(11 + len as u64).ok_or_else(invalid)?;
        remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| policy("archive expansion limit exceeded"))?;
        let mut raw_name = vec![0u8; len];
        reader
            .read_exact(&mut raw_name)
            .await
            .map_err(|_| invalid())?;
        let name = std::str::from_utf8(&raw_name).map_err(|_| invalid())?;
        if !entries.insert(name.to_lowercase()) {
            return Err(policy("duplicate archive entry"));
        }
        if kind == wire::DIR {
            checked_relative_output(name).map_err(map_confinement_err)?;
            continue;
        }
        found = true;
        if !is_media_name(name) && !is_sidecar_name(name) {
            inventory.claim(name, max_files)?;
            drain_discarded_payload(&mut reader, name, size, invalid).await?;
            inventory.used = inventory
                .used
                .checked_add(size)
                .ok_or_else(|| policy("archive size overflow"))?;
            continue;
        }
        inventory.claim(name, max_files)?;
        let root_for_task = output_root.to_path_buf();
        let name_for_task = name.to_owned();
        let cancel_for_task = cancel.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let (recycle_tx, mut recycle_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
        let writer_handle =
            tokio::task::spawn_blocking(move || -> Result<(PathBuf, u64, String)> {
                let dest = root_for_task.join(&name_for_task);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                    if parent.canonicalize()? != parent {
                        return Err(policy("redirected archive parent"));
                    }
                }
                check_space(&root_for_task, size).map_err(map_confinement_err)?;
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dest)?;
                let mut output = BufWriter::with_capacity(BUFFER, file);
                let mut sha = Context::new(&SHA256);
                let mut prefix = Vec::with_capacity(262);
                let mut checked_prefix = false;
                let mut written = 0u64;
                while let Some(mut chunk) = rx.blocking_recv() {
                    if cancel_for_task.is_cancelled() {
                        return Err(policy("archive processing cancelled"));
                    }
                    if prefix.len() < 262 {
                        let take = (262 - prefix.len()).min(chunk.len());
                        prefix.extend_from_slice(&chunk[..take]);
                        if prefix.len() == 262 {
                            check_media_prefix_bytes(&prefix).map_err(map_confinement_err)?;
                            checked_prefix = true;
                        }
                    }
                    sha.update(&chunk);
                    output.write_all(&chunk)?;
                    written = written
                        .checked_add(chunk.len() as u64)
                        .ok_or_else(|| policy("archive size overflow"))?;
                    chunk.clear();
                    let _ = recycle_tx.try_send(chunk);
                }
                if cancel_for_task.is_cancelled() {
                    return Err(policy("archive processing cancelled"));
                }
                if !checked_prefix {
                    check_media_prefix_bytes(&prefix).map_err(map_confinement_err)?;
                }
                output.flush()?;
                let file = output
                    .into_inner()
                    .map_err(|e| MonarrError::Io(e.into_error()))?;
                file.sync_all()?;
                let actual = regular_file_size_sync(&dest)?;
                if actual == 0 {
                    return Err(policy("empty media file"));
                }
                if actual != size || written != size {
                    return Err(policy("changed streamed archive output size"));
                }
                Ok((dest, actual, hex::encode(sha.finish().as_ref())))
            });

        let mut left = size;
        let mut read_err: Option<MonarrError> = None;
        while left > 0 {
            let n = left.min(BUFFER as u64) as usize;
            let mut chunk = recycle_rx
                .try_recv()
                .unwrap_or_else(|_| Vec::with_capacity(BUFFER));
            chunk.resize(n, 0);
            let read_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    read_err = Some(policy("archive processing cancelled"));
                    break;
                }
                res = reader.read_exact(&mut chunk) => res,
            };
            if read_res.is_err() {
                read_err = Some(invalid());
                break;
            }
            if tx.send(chunk).await.is_err() {
                break;
            }
            left -= n as u64;
        }
        drop(tx);
        let write_res = writer_handle
            .await
            .map_err(|_| policy("archive writer task failed"))?;
        if let Some(err) = read_err {
            return Err(err);
        }
        let (path, actual_size, digest) = write_res?;
        inventory.record_verified(name, path, actual_size, digest)?;
    }
}

#[allow(clippy::too_many_arguments)]
async fn extract_native_set(
    cfg: &UsenetConfig,
    binding_id: &str,
    proc_dir: &Path,
    output_root: &Path,
    parts: &BTreeMap<usize, String>,
    inventory: &mut ExtractedInventory,
    passwords: Option<&dyn ArchivePasswords>,
    salts: &mut BTreeSet<Vec<u8>>,
    cancel: &CancellationToken,
) -> Result<()> {
    let count = parts.len();
    if !(1..=wire::MAX_VOLUMES).contains(&count) {
        return Err(policy("native archive volume count exceeded"));
    }
    let mut input_bytes = 0u64;
    let seed = u64::from_le_bytes(
        uuid::Uuid::new_v4().as_bytes()[..8]
            .try_into()
            .expect("uuid 8-byte prefix"),
    );
    let split_seven = parts[&1].to_ascii_lowercase().ends_with(".7z.001");
    let split_zip = zip_split(&parts[&1]);
    let (operation, volume_name): (&str, fn(u64, usize) -> String) = match split_zip {
        Some(ZipSplit::Disk) => (wire::ZIP_OP, wire::zip_volume_name),
        Some(ZipSplit::Flat) => (wire::FLAT_ZIP_OP, wire::flat_zip_volume_name),
        None if split_seven => (wire::SEVEN_OP, wire::seven_volume_name),
        None => (wire::RAR_OP, wire::volume_name),
    };
    let rename = count > 1 || split_seven || split_zip.is_some();
    for (&index, name) in parts {
        if cancel.is_cancelled() {
            return Err(policy("archive processing cancelled"));
        }
        let path = proc_dir.join(name);
        let bytes = regular_file_size(&path).await?;
        if bytes == 0 || bytes > wire::MAX_BYTES - input_bytes {
            return Err(policy("native archive input outside limits"));
        }
        input_bytes += bytes;
        if rename {
            move_volume_exclusive(&path, &proc_dir.join(volume_name(seed, index)))?;
        }
    }
    let first = volume_name(seed, 1);
    let number = count.to_string();
    let args: &[&str] = if count > 1 {
        &[operation, &first, &number]
    } else if rename {
        &[wire::OP, &first]
    } else {
        &[wire::OP, &parts[&1]]
    };

    let payload = cfg
        .processing
        .max_output_bytes
        .min(wire::MAX_BYTES)
        .saturating_sub(inventory.used)
        .min(input_bytes.saturating_mul(1000));
    let max_files = cfg.processing.max_files.min(wire::MAX_ENTRIES);
    let wire_limit = payload + STREAM_OVERHEAD;
    let token = cancel.child_token();
    let worker = cfg.processing.worker_dir.as_deref();
    let keys = if cfg.processing.encrypted_zip && args[1].to_ascii_lowercase().ends_with(".zip") {
        resolve_zip_keys(binding_id, worker, proc_dir, args, passwords, salts, &token).await?
    } else {
        None
    };
    let encrypted = keys.is_some();
    let (mut writer, reader) = tokio::io::duplex(BUFFER * 2);
    let producer = async {
        let result = if let Some(ref keys) = keys {
            let open = [&[wire::AES_OPEN][..], args].concat();
            run_confined_helper(
                worker,
                proc_dir,
                &open,
                Some(keys),
                &mut writer,
                wire_limit,
                &token,
            )
            .await
        } else {
            run_confined_helper(
                worker,
                proc_dir,
                args,
                None,
                &mut writer,
                wire_limit,
                &token,
            )
            .await
        };
        drop(writer);
        result
    };
    let consumer = async {
        let res = tokio::select! {
            biased;
            _ = token.cancelled() => Err(policy("archive processing cancelled")),
            r = consume_stream(reader, output_root, inventory, payload, max_files, &token) => r,
        };
        if res.is_err() {
            token.cancel();
        }
        res
    };
    let (status, parsed) = tokio::join!(producer, consumer);
    if encrypted && status.as_ref().is_ok_and(|(exit, _)| !exit.success()) {
        return Err(policy(
            "encrypted ZIP authentication or decoding failed, inputs retained",
        ));
    }
    parsed?;
    if !status?.0.success() {
        return Err(policy("native archive verification failed"));
    }
    Ok(())
}

pub(super) async fn extract_owned_archive_with_passwords(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    passwords: Option<&dyn ArchivePasswords>,
    cancel: &CancellationToken,
) -> Result<OwnedArchiveOutput> {
    let (scratch_root, validated) = validate_request(cfg, request, cancel).await?;
    if !worker_available(cfg, &cfg.processing.archive_bin) {
        return Err(policy(
            "archive helper or its sandbox is unavailable, inputs retained",
        ));
    }

    let isolated_root = cfg
        .processing
        .worker_dir
        .as_deref()
        .map(Path::canonicalize)
        .transpose()?;
    let _worker_lock = isolated_root
        .as_deref()
        .map(|root| lock_worker_dir(root, &scratch_root))
        .transpose()?;

    let mut scratch_builder = tempfile::Builder::new();
    scratch_builder.permissions(std::fs::Permissions::from_mode(0o700));
    let job_scratch = scratch_builder
        .prefix(".owned-archive-")
        .tempdir_in(&scratch_root)?;

    let stage_root = job_scratch.path().join("stage");
    let mut stage_dir_builder = fs::DirBuilder::new();
    stage_dir_builder.mode(0o700);
    stage_dir_builder.create(&stage_root).await?;

    let mut proc_builder = tempfile::Builder::new();
    proc_builder.permissions(std::fs::Permissions::from_mode(0o700));
    let proc_temp = proc_builder
        .prefix(".processing-")
        .tempdir_in(isolated_root.as_deref().unwrap_or(job_scratch.path()))?;
    let proc_dir = proc_temp.path().to_path_buf();

    let require_single_link = matches!(request.origin, OwnedArchiveOrigin::Watch { .. });
    let mut volumes: BTreeMap<String, BTreeMap<usize, String>> = BTreeMap::new();
    for item in validated {
        if cancel.is_cancelled() {
            return Err(policy("owned archive processing cancelled"));
        }
        let dst = proc_dir.join(&item.entry.name);
        copy_exclusive_verified(
            &item.source_path,
            &dst,
            item.entry,
            require_single_link,
            cancel,
        )
        .await?;
        let (key, part_idx) = classify_volume(&item.entry.name).map_err(map_confinement_err)?;
        if volumes
            .entry(key)
            .or_default()
            .insert(part_idx, item.entry.name.clone())
            .is_some()
        {
            return Err(policy("duplicate archive volume"));
        }
    }

    let mut inventory = ExtractedInventory::default();
    let mut salts = BTreeSet::new();
    for (key, mut parts) in volumes {
        order_volumes(&key, &mut parts).map_err(map_confinement_err)?;
        extract_native_set(
            cfg,
            &request.binding_id,
            &proc_dir,
            &stage_root,
            &parts,
            &mut inventory,
            passwords,
            &mut salts,
            cancel,
        )
        .await?;
    }

    if inventory.files.is_empty()
        || !inventory
            .files
            .iter()
            .any(|f| is_media_name(&f.relative_path))
    {
        return Err(policy("owned archive produced no verified output files"));
    }

    Ok(OwnedArchiveOutput {
        _scratch: job_scratch,
        files: inventory.files,
    })
}

fn lock_backoff_delay(attempt: u32, jitter_seed: u64) -> std::time::Duration {
    let shift = attempt.min(5);
    let base_ms = 25u64.saturating_mul(1u64 << shift).min(500);
    let jitter_max = (base_ms / 4).max(1);
    let jitter_ms = jitter_seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(u64::from(attempt))
        % (jitter_max + 1);
    std::time::Duration::from_millis(base_ms + jitter_ms)
}

async fn acquire_advisory_lock(
    scratch_root: &Path,
    binding_hash: &str,
    cancel: &CancellationToken,
) -> Result<AdvisoryLock> {
    use rustix::fs::{flock, FlockOperation};
    use rustix::io::Errno;
    let lock_path = scratch_root.join(format!(".lock-{binding_hash}"));
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    opts.mode(0o600);
    opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let file = opts.open(&lock_path)?;
    if !file.metadata()?.is_file() {
        return Err(policy("owned archive lock path is not a regular file"));
    }
    let jitter_seed = binding_hash.bytes().fold(0u64, |acc, b| {
        acc.wrapping_mul(131).wrapping_add(u64::from(b))
    });
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(policy("owned archive processing cancelled"));
        }
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => break,
            Err(Errno::WOULDBLOCK | Errno::INTR) => {
                let delay = lock_backoff_delay(attempt, jitter_seed);
                attempt = attempt.saturating_add(1);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(policy("owned archive processing cancelled")),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
    Ok(AdvisoryLock { _file: file })
}

fn path_to_utf8(path: &Path, label: &str) -> Result<String> {
    path.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| policy(&format!("owned archive {label} is not valid UTF-8")))
}

fn build_input_proof(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    validated: &[ValidatedEntry<'_>],
) -> Result<InputProof> {
    let source_root = request.source_root.canonicalize()?;
    let source_root_str = path_to_utf8(&source_root, "source_root")?;
    let mut entries = Vec::with_capacity(validated.len());
    for item in validated {
        entries.push(InputEntryProof {
            name: item.entry.name.clone(),
            path: path_to_utf8(&item.source_path, "entry path")?,
            dev: item.entry.expected_dev,
            ino: item.entry.expected_ino,
            size: item.entry.expected_size,
            sha256: item.entry.expected_sha256.clone(),
        });
    }
    Ok(InputProof {
        binding_id: request.binding_id.clone(),
        source_root: source_root_str,
        entries,
        limits: PolicyLimitsProof {
            max_files: cfg.processing.max_files,
            max_output_bytes: cfg.processing.max_output_bytes,
        },
    })
}

fn validate_relative_path(rel: &str) -> Result<PathBuf> {
    if rel.is_empty() || rel.contains(['\0', '\\']) || rel.starts_with('/') || rel.ends_with('/') {
        return Err(policy("invalid owned archive output relative path"));
    }
    let mut normalized = Vec::new();
    let mut out = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| policy("owned archive output path is not valid UTF-8"))?;
                if s.is_empty() || s == RECEIPT_FILENAME {
                    return Err(policy(
                        "reserved or empty owned archive output path component",
                    ));
                }
                normalized.push(s);
                out.push(part);
            }
            _ => return Err(policy("owned archive output path contains traversal")),
        }
    }
    if normalized.is_empty() || normalized.join("/") != rel {
        return Err(policy("unnormalized owned archive output relative path"));
    }
    Ok(out)
}

async fn open_regular_nofollow(path: &Path) -> Result<(fs::File, std::fs::Metadata)> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let file = opts.open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(policy("owned archive path is not a regular file"));
    }
    Ok((file, meta))
}

async fn hash_verified_file(
    file: fs::File,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &CancellationToken,
    label: &str,
) -> Result<()> {
    let std_file = file.into_std().await;
    let expected_sha256 = expected_sha256.to_owned();
    let cancel = cancel.clone();
    let label = label.to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut reader = std_file;
        let mut sha = Context::new(&SHA256);
        let mut buf = vec![0u8; expected_size.clamp(1, 256 * 1024) as usize];
        let mut total = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(policy("owned archive processing cancelled"));
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
            total = total
                .checked_add(n as u64)
                .ok_or_else(|| policy("owned archive file size overflow"))?;
            if total > expected_size {
                return Err(policy(&format!("owned archive {label} size mismatch")));
            }
        }
        if total != expected_size {
            return Err(policy(&format!("owned archive {label} size mismatch")));
        }
        if hex::encode(sha.finish().as_ref()) != expected_sha256 {
            return Err(policy(&format!("owned archive {label} SHA-256 mismatch")));
        }
        Ok(())
    })
    .await
    .map_err(|_| policy("owned archive verification task failed"))?
}

async fn verify_sources_on_disk(
    validated: &[ValidatedEntry<'_>],
    cancel: &CancellationToken,
) -> Result<()> {
    for item in validated {
        let (file, meta) = open_regular_nofollow(&item.source_path).await?;
        check_entry_identity(&meta, item.entry)?;
        hash_verified_file(
            file,
            item.entry.expected_size,
            &item.entry.expected_sha256,
            cancel,
            "source entry",
        )
        .await?;
    }
    Ok(())
}

fn verify_and_collect_disk_tree(
    verified_dir: &Path,
    expected_outputs: &[OutputEntryReceipt],
) -> Result<BTreeSet<String>> {
    let expected_set: BTreeSet<&str> = expected_outputs
        .iter()
        .map(|o| o.relative_path.as_str())
        .collect();
    let mut expected_dirs: HashSet<String> = HashSet::new();
    for rel in &expected_set {
        let mut cur = String::new();
        let parts: Vec<&str> = rel.split('/').collect();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(part);
            expected_dirs.insert(cur.clone());
        }
    }

    let mut disk_files = BTreeSet::new();
    let mut stack = vec![(verified_dir.to_path_buf(), String::new())];
    let mut visited_dirs = 0usize;

    while let Some((dir_path, rel_prefix)) = stack.pop() {
        visited_dirs += 1;
        if visited_dirs > MAX_WALK_DIRS {
            return Err(policy("owned archive directory count exceeded"));
        }
        for entry_res in std::fs::read_dir(&dir_path)? {
            let entry = entry_res?;
            let name_os = entry.file_name();
            let name = name_os
                .to_str()
                .ok_or_else(|| policy("owned archive filename is not valid UTF-8"))?;
            let entry_path = entry.path();
            let meta = std::fs::symlink_metadata(&entry_path)?;
            if meta.file_type().is_symlink() {
                return Err(policy("owned archive verified directory contains symlink"));
            }
            let rel = if rel_prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{rel_prefix}/{name}")
            };
            if meta.is_dir() {
                check_private_dir_permissions(&entry_path)?;
                if !expected_dirs.contains(&rel) {
                    return Err(policy("owned archive contains unexpected directory"));
                }
                stack.push((entry_path, rel));
            } else if meta.is_file() {
                if rel_prefix.is_empty() && name == RECEIPT_FILENAME {
                    continue;
                }
                check_single_link(&meta, "output file")?;
                if !expected_set.contains(rel.as_str()) {
                    return Err(policy("owned archive contains unknown output file"));
                }
                if !disk_files.insert(rel) {
                    return Err(policy("duplicate owned archive output file on disk"));
                }
            } else {
                return Err(policy("owned archive contains unsupported file type"));
            }
        }
    }

    if disk_files.len() != expected_outputs.len() {
        return Err(policy(
            "owned archive verified directory is missing outputs",
        ));
    }
    Ok(disk_files)
}

async fn replay_verified_dir(
    cfg: &UsenetConfig,
    verified_dir: &Path,
    expected_input: &InputProof,
    validated: &[ValidatedEntry<'_>],
    cancel: &CancellationToken,
) -> Result<Vec<OwnedArchiveOutputFile>> {
    let dir_meta = fs::symlink_metadata(verified_dir).await?;
    if !dir_meta.is_dir() {
        return Err(policy(
            "owned archive verified path is not a real directory",
        ));
    }
    check_private_dir_permissions(verified_dir)?;
    if verified_dir.canonicalize()? != verified_dir {
        return Err(policy(
            "owned archive verified directory must not traverse symlinks",
        ));
    }

    let receipt_path = verified_dir.join(RECEIPT_FILENAME);
    let (mut receipt_file, receipt_meta) = open_regular_nofollow(&receipt_path).await?;
    check_single_link(&receipt_meta, "receipt")?;
    if receipt_meta.len() == 0 || receipt_meta.len() > MAX_RECEIPT_BYTES {
        return Err(policy("owned archive receipt size outside bounds"));
    }

    let mut receipt_bytes = Vec::with_capacity(receipt_meta.len() as usize);
    receipt_file.read_to_end(&mut receipt_bytes).await?;
    let receipt: OwnedArchiveReceipt = serde_json::from_slice(&receipt_bytes)
        .map_err(|_| policy("malformed owned archive receipt"))?;

    if receipt.version != RECEIPT_VERSION {
        return Err(policy("unsupported owned archive receipt version"));
    }
    if &receipt.input != expected_input {
        return Err(policy(
            "owned archive request does not match committed receipt input proof",
        ));
    }
    if receipt.outputs.is_empty() || receipt.outputs.len() > cfg.processing.max_files {
        return Err(policy("owned archive receipt output count outside limits"));
    }

    let mut total_output_bytes = 0u64;
    for (idx, out) in receipt.outputs.iter().enumerate() {
        validate_relative_path(&out.relative_path)?;
        if !is_valid_sha256_hex(&out.sha256) {
            return Err(policy("invalid SHA-256 in owned archive receipt"));
        }
        total_output_bytes = total_output_bytes
            .checked_add(out.size_bytes)
            .ok_or_else(|| policy("owned archive receipt output size overflow"))?;
        if total_output_bytes > cfg.processing.max_output_bytes {
            return Err(policy("owned archive receipt outputs exceed byte limit"));
        }
        if idx > 0 && receipt.outputs[idx - 1].relative_path >= out.relative_path {
            return Err(policy("owned archive receipt outputs are not normalized"));
        }
    }

    verify_sources_on_disk(validated, cancel).await?;
    let _disk_files = verify_and_collect_disk_tree(verified_dir, &receipt.outputs)?;

    let mut results = Vec::with_capacity(receipt.outputs.len());
    for out in &receipt.outputs {
        let rel_path = validate_relative_path(&out.relative_path)?;
        let full_path = verified_dir.join(rel_path);
        let (file, meta) = open_regular_nofollow(&full_path).await?;
        check_single_link(&meta, "output file")?;
        hash_verified_file(file, out.size_bytes, &out.sha256, cancel, "output file").await?;
        results.push(OwnedArchiveOutputFile {
            relative_path: out.relative_path.clone(),
            path: full_path,
            size_bytes: out.size_bytes,
            sha256: out.sha256.clone(),
        });
    }

    Ok(results)
}

fn create_private_parent_dirs(stage_dir: &Path, rel_path: &Path) -> Result<()> {
    let Some(parent) = rel_path.parent() else {
        return Ok(());
    };
    let mut cur = stage_dir.to_path_buf();
    for comp in parent.components() {
        let Component::Normal(part) = comp else {
            return Err(policy("invalid parent component in owned archive output"));
        };
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(policy("owned archive staging parent is not a directory"));
                }
                check_private_dir_permissions(&cur)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(0o700);
                builder.create(&cur)?;
                sync_directory(cur.parent().unwrap_or(stage_dir)).map_err(map_confinement_err)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

pub(super) async fn open_or_extract_owned_archive(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    cancel: &CancellationToken,
) -> Result<Vec<OwnedArchiveOutputFile>> {
    open_or_extract_owned_archive_with_passwords(cfg, request, None, cancel).await
}

pub(super) async fn open_or_extract_owned_archive_with_passwords(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    passwords: Option<&dyn ArchivePasswords>,
    cancel: &CancellationToken,
) -> Result<Vec<OwnedArchiveOutputFile>> {
    let (scratch_root, validated) = validate_request(cfg, request, cancel).await?;
    let input_proof = build_input_proof(cfg, request, &validated)?;
    let mut binding_ctx = Context::new(&SHA256);
    binding_ctx.update(request.binding_id.as_bytes());
    let binding_hash = hex::encode(binding_ctx.finish().as_ref());
    let verified_dir = scratch_root.join(&binding_hash);

    let _lock = acquire_advisory_lock(&scratch_root, &binding_hash, cancel).await?;

    if fs::symlink_metadata(&verified_dir).await.is_ok() {
        return replay_verified_dir(cfg, &verified_dir, &input_proof, &validated, cancel).await;
    }

    let output = extract_owned_archive_with_passwords(cfg, request, passwords, cancel).await?;
    let mut stage_builder = tempfile::Builder::new();
    stage_builder.permissions(std::fs::Permissions::from_mode(0o700));
    let stage_temp = stage_builder
        .prefix(&format!(".stage-{binding_hash}-"))
        .tempdir_in(&scratch_root)?;
    let stage_dir = stage_temp.path().to_path_buf();

    if output.files.is_empty() || output.files.len() > cfg.processing.max_files {
        return Err(policy("owned archive output count outside limits"));
    }

    let mut total_bytes = 0u64;
    let mut receipt_outputs = Vec::with_capacity(output.files.len());
    let mut sorted_files = output.files.clone();
    sorted_files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    for (idx, file) in sorted_files.iter().enumerate() {
        if idx > 0 && sorted_files[idx - 1].relative_path == file.relative_path {
            return Err(policy("duplicate owned archive output relative path"));
        }
        let rel_path = validate_relative_path(&file.relative_path)?;
        if !is_valid_sha256_hex(&file.sha256) {
            return Err(policy("invalid SHA-256 in owned archive output"));
        }
        total_bytes = total_bytes
            .checked_add(file.size_bytes)
            .ok_or_else(|| policy("owned archive output byte count overflow"))?;
        if total_bytes > cfg.processing.max_output_bytes {
            return Err(policy("owned archive output exceeds byte limit"));
        }

        let src_meta = std::fs::symlink_metadata(&file.path)?;
        if !src_meta.is_file() || src_meta.len() != file.size_bytes {
            return Err(policy("owned archive staged output metadata mismatch"));
        }
        check_single_link(&src_meta, "staged output")?;

        create_private_parent_dirs(&stage_dir, &rel_path)?;
        let dst = stage_dir.join(&rel_path);
        std::fs::rename(&file.path, &dst)?;
        if let Some(parent) = dst.parent() {
            sync_directory(parent).map_err(map_confinement_err)?;
        }

        receipt_outputs.push(OutputEntryReceipt {
            relative_path: file.relative_path.clone(),
            size_bytes: file.size_bytes,
            sha256: file.sha256.clone(),
        });
    }

    let receipt = OwnedArchiveReceipt {
        version: RECEIPT_VERSION,
        input: input_proof,
        outputs: receipt_outputs,
    };
    let receipt_bytes = serde_json::to_vec(&receipt)
        .map_err(|_| policy("failed to serialize owned archive receipt"))?;
    if receipt_bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(policy("owned archive receipt exceeds size cap"));
    }

    let receipt_path = stage_dir.join(RECEIPT_FILENAME);
    let mut receipt_opts = fs::OpenOptions::new();
    receipt_opts.write(true).create_new(true);
    receipt_opts.mode(0o600);
    let mut receipt_file = receipt_opts.open(&receipt_path).await?;
    receipt_file.write_all(&receipt_bytes).await?;
    receipt_file.flush().await?;
    receipt_file.sync_all().await?;
    drop(receipt_file);

    sync_directory(&stage_dir).map_err(map_confinement_err)?;

    if !rename_exclusive(&stage_dir, &verified_dir).map_err(map_confinement_err)? {
        if verified_dir.try_exists()? {
            return Err(policy("owned archive verified directory already exists"));
        }
        std::fs::rename(&stage_dir, &verified_dir)?;
    }
    sync_directory(&scratch_root).map_err(map_confinement_err)?;
    std::mem::forget(stage_temp);

    let _ = output.close();

    Ok(sorted_files
        .into_iter()
        .map(|f| OwnedArchiveOutputFile {
            path: verified_dir.join(&f.relative_path),
            relative_path: f.relative_path,
            size_bytes: f.size_bytes,
            sha256: f.sha256,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_backoff_delay_caps_with_jitter() {
        let d0 = lock_backoff_delay(0, 7);
        let d2 = lock_backoff_delay(2, 7);
        let d5 = lock_backoff_delay(5, 7);
        let d20 = lock_backoff_delay(20, 999);
        assert!(d0.as_millis() >= 25 && d0.as_millis() <= 32);
        assert!(d2.as_millis() >= 100 && d2.as_millis() <= 126);
        assert!(d5.as_millis() >= 500 && d5.as_millis() <= 626);
        assert!(d20.as_millis() >= 500 && d20.as_millis() <= 626);
    }

    #[tokio::test]
    async fn hash_verified_file_matches_digest_and_rejects_mismatch_or_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sample.bin");
        let payload = b"monarr-archive-verify-payload";
        std::fs::write(&path, payload).unwrap();
        let expected = hex::encode(ring::digest::digest(&SHA256, payload).as_ref());

        let (file, _) = open_regular_nofollow(&path).await.unwrap();
        assert!(hash_verified_file(
            file,
            payload.len() as u64,
            &expected,
            &CancellationToken::new(),
            "test",
        )
        .await
        .is_ok());

        let (file, _) = open_regular_nofollow(&path).await.unwrap();
        assert!(hash_verified_file(
            file,
            payload.len() as u64,
            &"0".repeat(64),
            &CancellationToken::new(),
            "test",
        )
        .await
        .is_err());

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let (file, _) = open_regular_nofollow(&path).await.unwrap();
        assert!(
            hash_verified_file(file, payload.len() as u64, &expected, &cancelled, "test",)
                .await
                .is_err()
        );
    }
}
