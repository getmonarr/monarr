//! Isolated archive extraction adapter for confirmed, owned, complete torrents.
//!
//! Only explicitly selected archive entries are copied exclusively into a `0700`
//! private operator scratch directory outside the download and seed roots.
//! Processing is strictly opt-in and restricted to the native `monarr-archive`
//! worker without external fallbacks or synthetic Usenet jobs.

use super::{processing, ArchivePasswords, FileState};
use monarr_core::config::UsenetConfig;
use monarr_core::{MonarrError, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

mod receipt;
pub use receipt::{open_or_extract_owned_archive, open_or_extract_owned_archive_with_passwords};

#[cfg(test)]
mod crash_tests;

/// An explicitly selected archive entry belonging to a confirmed owned, complete torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedArchiveEntry {
    pub name: String,
    pub path: PathBuf,
    pub expected_dev: u64,
    pub expected_ino: u64,
    pub expected_size: u64,
    pub expected_sha256: String,
    pub complete: bool,
}

/// Provenance of an owned archive extraction request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnedArchiveOrigin {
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

/// Request to extract explicitly selected archive entries from a confirmed owned source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedArchiveRequest {
    pub binding_id: String,
    pub origin: OwnedArchiveOrigin,
    pub source_root: PathBuf,
    pub scratch_root: PathBuf,
    pub entries: Vec<OwnedArchiveEntry>,
}

/// Verified media or sidecar output file produced by [`extract_owned_archive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedArchiveOutputFile {
    pub relative_path: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256: String,
}

/// RAII handle that keeps the private extracted output directory alive until dropped.
#[derive(Debug)]
pub struct OwnedArchiveOutput {
    _scratch: tempfile::TempDir,
    output_dir: PathBuf,
    files: Vec<OwnedArchiveOutputFile>,
}

impl OwnedArchiveOutput {
    /// Returns the verified output directory inside the private scratch handle.
    pub fn output_dir(&self) -> &Path {
        &self.output_dir
    }

    /// Returns the verified output manifest with exact SHA-256 digests.
    pub fn files(&self) -> &[OwnedArchiveOutputFile] {
        &self.files
    }

    /// Explicitly removes the private scratch directory and all extracted outputs.
    pub fn close(self) -> Result<()> {
        self._scratch.close().map_err(Into::into)
    }
}

fn policy(reason: &str) -> MonarrError {
    MonarrError::Policy(reason.into())
}

fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_native_monarr_archive(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if [".zip", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".rar", ".7z"]
        .iter()
        .any(|s| lower.ends_with(s))
        || monarr_archive::stream::is_bzip_tar(name)
    {
        return true;
    }
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    (ext.starts_with('z') && ext.len() >= 2 && ext[1..].bytes().all(|b| b.is_ascii_digit()))
        || (ext.len() == 3
            && ext.bytes().all(|b| b.is_ascii_digit())
            && (stem.ends_with(".zip") || stem.ends_with(".7z")))
        || (ext.len() == 3 && ext.starts_with('r') && ext[1..].bytes().all(|b| b.is_ascii_digit()))
}
fn has_traversal_components(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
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

fn paths_alias(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn check_private_dir_permissions_for(path: &Path, label: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path)?;
        let uid = rustix::process::geteuid().as_raw();
        if meta.uid() != uid || (meta.mode() & 0o077) != 0 {
            return Err(policy(&format!(
                "owned archive {label} must be owned by current user with 0700 permissions"
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = (path, label);
    Ok(())
}

fn check_private_dir_permissions(path: &Path) -> Result<()> {
    check_private_dir_permissions_for(path, "scratch root")
}

fn check_single_link(meta: &std::fs::Metadata, label: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(policy(&format!(
                "owned archive {label} must be single-linked"
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, label);
    Ok(())
}

fn check_entry_identity(meta: &std::fs::Metadata, entry: &OwnedArchiveEntry) -> Result<()> {
    if !meta.is_file() || meta.len() != entry.expected_size {
        return Err(policy("owned archive entry identity or size changed"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != entry.expected_dev || meta.ino() != entry.expected_ino {
            return Err(policy("owned archive entry dev/ino identity changed"));
        }
    }
    Ok(())
}

struct ValidatedEntry<'a> {
    entry: &'a OwnedArchiveEntry,
    source_path: PathBuf,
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
        #[cfg(not(unix))]
        {
            let _ = (directory_dev, directory_ino);
            return Err(policy("watch archive processing is only supported on unix"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            check_private_dir_permissions_for(&source_root, "source root")?;
            let src_meta = fs::symlink_metadata(&source_root).await?;
            if src_meta.dev() != *directory_dev || src_meta.ino() != *directory_ino {
                return Err(policy("watch archive source_root dev/ino identity changed"));
            }
        }
    }
    let scratch_root = validate_canonical_dir(&request.scratch_root, "scratch_root").await?;
    check_private_dir_permissions(&scratch_root)?;

    let download_root = super::normalize_with_existing_prefix(&cfg.download_dir);
    if paths_alias(&scratch_root, &download_root) || paths_alias(&scratch_root, &source_root) {
        return Err(policy(
            "owned archive scratch root must not alias download or source root",
        ));
    }
    if let Some(worker_dir) = cfg.processing.worker_dir.as_deref() {
        let worker_root = super::normalize_with_existing_prefix(worker_dir);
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
        processing::checked_name(&entry.name)?;
        if !processing::archive(&entry.name) {
            return Err(policy("selected entry is not a supported archive"));
        }
        if !is_native_monarr_archive(&entry.name) {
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
    processing::check_space(
        dst.parent()
            .ok_or_else(|| policy("missing owned archive staging directory"))?,
        entry.expected_size,
    )?;

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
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
    let mut sha = Sha256::new();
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
    if hex::encode(sha.finalize()) != entry.expected_sha256 {
        return Err(policy("owned archive entry SHA-256 digest mismatch"));
    }
    out.flush().await?;
    out.sync_all().await?;
    Ok(())
}

/// Validates, stages into private `0700` scratch, and extracts selected archive
/// entries from a confirmed owned, complete torrent using native `monarr-archive`.
pub async fn extract_owned_archive(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    cancel: &CancellationToken,
) -> Result<OwnedArchiveOutput> {
    extract_owned_archive_with_passwords(cfg, request, None, cancel).await
}

/// Variant of [`extract_owned_archive`] accepting an optional [`ArchivePasswords`] lookup.
pub async fn extract_owned_archive_with_passwords(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    passwords: Option<&dyn ArchivePasswords>,
    cancel: &CancellationToken,
) -> Result<OwnedArchiveOutput> {
    let (scratch_root, validated) = validate_request(cfg, request, cancel).await?;

    let mut scratch_builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch_builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let job_scratch = scratch_builder
        .prefix(".owned-archive-")
        .tempdir_in(&scratch_root)?;

    let raw_dir = job_scratch.path().join("raw");
    {
        let mut dir_builder = fs::DirBuilder::new();
        #[cfg(unix)]
        dir_builder.mode(0o700);
        dir_builder.create(&raw_dir).await?;
    }

    let require_single_link = matches!(request.origin, OwnedArchiveOrigin::Watch { .. });
    let mut states = Vec::with_capacity(validated.len());
    for item in validated {
        if cancel.is_cancelled() {
            return Err(policy("owned archive processing cancelled"));
        }
        let dst = raw_dir.join(&item.entry.name);
        copy_exclusive_verified(
            &item.source_path,
            &dst,
            item.entry,
            require_single_link,
            cancel,
        )
        .await?;
        states.push(FileState {
            sanitized_name: Some(item.entry.name.clone()),
            expected_size: item.entry.expected_size,
            downloaded_bytes: item.entry.expected_size,
            finalized: true,
            digest: Some(item.entry.expected_sha256.clone()),
            ..Default::default()
        });
    }

    let promotion = processing::prepare_with_passwords(
        cfg,
        &raw_dir,
        &request.binding_id,
        &states,
        cancel,
        passwords,
    )
    .await?;

    if !promotion.unpacked {
        return Err(policy(
            "owned archive processing did not unpack any archive",
        ));
    }

    let transfer_files = promotion.finish(&raw_dir, cancel).await?;
    let mut output_dir: Option<PathBuf> = None;
    let mut files = Vec::with_capacity(transfer_files.len());

    for (idx, tf) in transfer_files.into_iter().enumerate() {
        let rel = tf
            .path
            .strip_prefix(&raw_dir)
            .map_err(|_| policy("promoted output path escaped scratch root"))?;
        let rel_str = rel
            .to_str()
            .ok_or_else(|| policy("promoted output path is not valid UTF-8"))?;
        let sha256 = promotion
            .output_digest(idx, rel_str, tf.size_bytes)
            .ok_or_else(|| policy("missing verified SHA-256 in promoted media manifest"))?
            .to_owned();
        let (folder, relative_path) = rel_str
            .split_once('/')
            .ok_or_else(|| policy("promoted output missing manifest folder"))?;
        let folder_dir = raw_dir.join(folder);
        match &output_dir {
            Some(existing) if existing != &folder_dir => {
                return Err(policy("inconsistent promoted output directory"));
            }
            None => output_dir = Some(folder_dir),
            _ => {}
        }
        files.push(OwnedArchiveOutputFile {
            relative_path: relative_path.to_owned(),
            path: tf.path,
            size_bytes: tf.size_bytes,
            sha256,
        });
    }

    let output_dir =
        output_dir.ok_or_else(|| policy("owned archive produced no verified output files"))?;

    Ok(OwnedArchiveOutput {
        _scratch: job_scratch,
        output_dir,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as stdfs;

    pub(super) fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    pub(super) fn private_dir(parent: &Path, name: &str) -> PathBuf {
        let dir = parent.join(name);
        stdfs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            stdfs::set_permissions(&dir, stdfs::Permissions::from_mode(0o700)).unwrap();
        }
        dir.canonicalize().unwrap()
    }

    pub(super) fn make_entry(path: &Path, name: &str, bytes: &[u8]) -> OwnedArchiveEntry {
        let meta = stdfs::symlink_metadata(path).unwrap();
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let (dev, ino) = (0, 0);
        OwnedArchiveEntry {
            name: name.to_owned(),
            path: path.to_path_buf(),
            expected_dev: dev,
            expected_ino: ino,
            expected_size: bytes.len() as u64,
            expected_sha256: sha256_hex(bytes),
            complete: true,
        }
    }

    pub(super) fn enabled_cfg(download_dir: &Path) -> UsenetConfig {
        let mut cfg = UsenetConfig {
            download_dir: download_dir.to_path_buf(),
            ..Default::default()
        };
        cfg.processing.enabled = true;
        cfg.processing.archive_bin = "monarr-archive".into();
        cfg
    }

    fn build_ustar_tar(file_name: &str, payload: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        let name_bytes = file_name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", payload.len());
        header[124..136].copy_from_slice(size_oct.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let cksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let cksum_oct = format!("{cksum:06o}\0 ");
        header[148..156].copy_from_slice(cksum_oct.as_bytes());

        let mut tar = Vec::new();
        tar.extend_from_slice(&header);
        tar.extend_from_slice(payload);
        let rem = payload.len() % 512;
        if rem != 0 {
            tar.extend(vec![0u8; 512 - rem]);
        }
        tar.extend(vec![0u8; 1024]);
        tar
    }

    #[tokio::test]
    async fn owned_archive_rejects_invalid_inputs_and_policy_violations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let tar_bytes = build_ustar_tar("movie.mkv", b"not-empty-media");
        let tar_path = src_root.join("release.tar");
        stdfs::write(&tar_path, &tar_bytes).unwrap();
        let valid_entry = make_entry(&tar_path, "release.tar", &tar_bytes);

        let base_req = OwnedArchiveRequest {
            binding_id: "torrent-1".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![valid_entry.clone()],
        };
        let cfg = enabled_cfg(&dl_root);
        let cancel = CancellationToken::new();

        // Opt-in disabled
        let mut disabled_cfg = cfg.clone();
        disabled_cfg.processing.enabled = false;
        assert!(extract_owned_archive(&disabled_cfg, &base_req, &cancel)
            .await
            .is_err());

        // External archive_bin rejected
        let mut ext_cfg = cfg.clone();
        ext_cfg.processing.archive_bin = "bsdtar".into();
        assert!(extract_owned_archive(&ext_cfg, &base_req, &cancel)
            .await
            .is_err());

        // External-fallback extension rejected even when archive_bin is monarr-archive
        let bz2_path = src_root.join("release.bz2");
        stdfs::write(&bz2_path, b"BZh9").unwrap();
        let mut bz2_req = base_req.clone();
        bz2_req.entries = vec![make_entry(&bz2_path, "release.bz2", b"BZh9")];
        assert!(extract_owned_archive(&cfg, &bz2_req, &cancel)
            .await
            .is_err());

        // Incomplete / unconfirmed ownership / empty binding_id / incomplete entry
        for bad in [
            {
                let mut r = base_req.clone();
                r.origin = OwnedArchiveOrigin::Torrent {
                    complete: false,
                    owned: true,
                };
                r
            },
            {
                let mut r = base_req.clone();
                r.origin = OwnedArchiveOrigin::Torrent {
                    complete: true,
                    owned: false,
                };
                r
            },
            {
                let mut r = base_req.clone();
                r.binding_id = "   ".into();
                r
            },
            {
                let mut r = base_req.clone();
                r.entries[0].complete = false;
                r
            },
            {
                let mut r = base_req.clone();
                r.entries.clear();
                r
            },
        ] {
            assert!(extract_owned_archive(&cfg, &bad, &cancel).await.is_err());
        }

        // Duplicate entry names (case-insensitive)
        let mut dup_req = base_req.clone();
        let upper_entry = OwnedArchiveEntry {
            name: "RELEASE.TAR".into(),
            ..valid_entry.clone()
        };
        dup_req.entries.push(upper_entry);
        assert!(extract_owned_archive(&cfg, &dup_req, &cancel)
            .await
            .is_err());

        // Traversal in entry path and name
        let mut trav_req = base_req.clone();
        trav_req.entries[0].path = PathBuf::from("../release.tar");
        assert!(extract_owned_archive(&cfg, &trav_req, &cancel)
            .await
            .is_err());
        let mut trav_name_req = base_req.clone();
        trav_name_req.entries[0].name = "../release.tar".into();
        assert!(extract_owned_archive(&cfg, &trav_name_req, &cancel)
            .await
            .is_err());

        // Changed identity (size, dev/ino) and digest mismatch
        let mut bad_size = base_req.clone();
        bad_size.entries[0].expected_size += 1;
        assert!(extract_owned_archive(&cfg, &bad_size, &cancel)
            .await
            .is_err());

        #[cfg(unix)]
        {
            let mut bad_ino = base_req.clone();
            bad_ino.entries[0].expected_ino = bad_ino.entries[0].expected_ino.wrapping_add(1);
            assert!(extract_owned_archive(&cfg, &bad_ino, &cancel)
                .await
                .is_err());
        }

        let mut bad_digest = base_req.clone();
        bad_digest.entries[0].expected_sha256 = "0".repeat(64);
        assert!(extract_owned_archive(&cfg, &bad_digest, &cancel)
            .await
            .is_err());

        // Quota exceeded
        let mut quota_cfg = cfg.clone();
        quota_cfg.processing.max_output_bytes = 10;
        assert!(extract_owned_archive(&quota_cfg, &base_req, &cancel)
            .await
            .is_err());

        // Scratch aliases (inside download_dir or source_root)
        let nested_in_dl = private_dir(&dl_root, "nested_scratch");
        let mut alias_dl_req = base_req.clone();
        alias_dl_req.scratch_root = nested_in_dl;
        assert!(extract_owned_archive(&cfg, &alias_dl_req, &cancel)
            .await
            .is_err());

        let nested_in_src = private_dir(&src_root, "nested_scratch");
        let mut alias_src_req = base_req.clone();
        alias_src_req.scratch_root = nested_in_src;
        assert!(extract_owned_archive(&cfg, &alias_src_req, &cancel)
            .await
            .is_err());

        // Symlink entry & non-0700 scratch
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let link_path = src_root.join("link.tar");
            std::os::unix::fs::symlink(&tar_path, &link_path).unwrap();
            let mut link_req = base_req.clone();
            link_req.entries[0].path = link_path;
            assert!(extract_owned_archive(&cfg, &link_req, &cancel)
                .await
                .is_err());

            let open_scratch = root.join("open_scratch");
            stdfs::create_dir(&open_scratch).unwrap();
            stdfs::set_permissions(&open_scratch, stdfs::Permissions::from_mode(0o755)).unwrap();
            let mut open_req = base_req.clone();
            open_req.scratch_root = open_scratch;
            assert!(extract_owned_archive(&cfg, &open_req, &cancel)
                .await
                .is_err());
        }

        // Pre-cancelled token
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(extract_owned_archive(&cfg, &base_req, &cancelled)
            .await
            .is_err());

        // Seeds untouched and scratch clean
        assert_eq!(stdfs::read(&tar_path).unwrap(), tar_bytes);
        assert!(stdfs::read_dir(&scratch_root).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn owned_archive_missing_volume_or_real_child_behaves_safely() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        // Unselected sibling volume on disk is never discovered: selecting only .z01 fails.
        let z01 = src_root.join("pack.z01");
        let zip = src_root.join("pack.zip");
        stdfs::write(&z01, b"PK\x07\x08part1").unwrap();
        stdfs::write(&zip, b"PK\x05\x06part2").unwrap();
        let cfg = enabled_cfg(&dl_root);
        let cancel = CancellationToken::new();
        let missing_vol_req = OwnedArchiveRequest {
            binding_id: "torrent-split".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&z01, "pack.z01", b"PK\x07\x08part1")],
        };
        assert!(extract_owned_archive(&cfg, &missing_vol_req, &cancel)
            .await
            .is_err());

        // Real child extraction when MONARR_TEST_WORKER_BIN and platform sandbox are available;
        // otherwise verifies fail-closed rejection without external fallback.
        let payload = b"owned-torrent-media-payload";
        let tar_bytes = build_ustar_tar("Season 1/episode.mkv", payload);
        let tar_path = src_root.join("episode.tar");
        stdfs::write(&tar_path, &tar_bytes).unwrap();
        let req = OwnedArchiveRequest {
            binding_id: "torrent-tar".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&tar_path, "episode.tar", &tar_bytes)],
        };

        let result = extract_owned_archive(&cfg, &req, &cancel).await;
        if super::super::confined::installed("monarr-archive") {
            let output = result.unwrap();
            assert_eq!(output.files().len(), 1);
            let file = &output.files()[0];
            assert_eq!(file.relative_path, "Season 1/episode.mkv");
            assert_eq!(file.size_bytes, payload.len() as u64);
            assert_eq!(file.sha256, sha256_hex(payload));
            assert_eq!(stdfs::read(&file.path).unwrap(), payload);
            let output_dir = output.output_dir().to_path_buf();
            assert!(output_dir.exists());
            drop(output);
            assert!(!output_dir.exists());
        } else {
            assert!(result.is_err());
        }

        // Seed remains untouched and scratch is clean after completion or drop.
        assert_eq!(stdfs::read(&tar_path).unwrap(), tar_bytes);
        assert!(stdfs::read_dir(&scratch_root).unwrap().next().is_none());
    }

    pub(super) fn build_stored_zip(file_name: &str, payload: &[u8]) -> Vec<u8> {
        let name = file_name.as_bytes();
        let crc = crc32fast::hash(payload);
        let size = payload.len() as u32;
        let name_len = name.len() as u16;

        let mut out = Vec::new();
        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5421u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(payload);

        let cd_offset = out.len() as u32;
        // Central directory file header
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5421u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name);

        let cd_size = (out.len() as u32) - cd_offset;
        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[tokio::test]
    async fn open_or_extract_owned_archive_idempotent_replay_and_holds_on_corruption() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let sibling_src = src_root.join("unrelated.bin");
        stdfs::write(&sibling_src, b"unrelated-source").unwrap();
        let sibling_scratch = private_dir(&scratch_root, "unrelated-verified");
        stdfs::write(sibling_scratch.join("keep.txt"), b"keep").unwrap();

        let payload = b"idempotent-tar-media-payload";
        let tar_bytes = build_ustar_tar("Season 1/episode.mkv", payload);
        let tar_path = src_root.join("episode.tar");
        stdfs::write(&tar_path, &tar_bytes).unwrap();

        let req = OwnedArchiveRequest {
            binding_id: "torrent-idempotent-tar".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&tar_path, "episode.tar", &tar_bytes)],
        };
        let cfg = enabled_cfg(&dl_root);
        let cancel = CancellationToken::new();

        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        assert!(open_or_extract_owned_archive(&cfg, &req, &pre_cancelled)
            .await
            .is_err());

        let verified_dir = scratch_root.join(sha256_hex(req.binding_id.as_bytes()));
        let first = open_or_extract_owned_archive(&cfg, &req, &cancel).await;
        if super::super::confined::installed("monarr-archive") {
            let files1 = first.unwrap();
            assert_eq!(files1.len(), 1);
            assert_eq!(files1[0].relative_path, "Season 1/episode.mkv");
            assert!(files1[0].path.starts_with(&verified_dir));
            assert_eq!(stdfs::read(&files1[0].path).unwrap(), payload);

            // Second call with same inode replays without re-extracting and returns stable paths.
            let files2 = open_or_extract_owned_archive(&cfg, &req, &cancel)
                .await
                .unwrap();
            assert_eq!(files2, files1);

            // Cancelled call fails and preserves committed output.
            assert!(open_or_extract_owned_archive(&cfg, &req, &pre_cancelled)
                .await
                .is_err());
            assert_eq!(stdfs::read(&files1[0].path).unwrap(), payload);

            // Changed input (same inode, different bytes) is rejected and existing output is held.
            let alt_tar = build_ustar_tar("Season 1/episode.mkv", b"tampered-tar-media-payload");
            stdfs::write(&tar_path, &alt_tar).unwrap();
            let mut changed_req = req.clone();
            changed_req.entries = vec![make_entry(&tar_path, "episode.tar", &alt_tar)];
            assert!(open_or_extract_owned_archive(&cfg, &changed_req, &cancel)
                .await
                .is_err());
            assert!(open_or_extract_owned_archive(&cfg, &req, &cancel)
                .await
                .is_err());
            assert_eq!(stdfs::read(&files1[0].path).unwrap(), payload);

            // Restore original input, then corrupt output and verify it is held (not overwritten).
            stdfs::write(&tar_path, &tar_bytes).unwrap();
            let restored_req = OwnedArchiveRequest {
                entries: vec![make_entry(&tar_path, "episode.tar", &tar_bytes)],
                ..req.clone()
            };
            stdfs::write(&files1[0].path, b"corrupted-output").unwrap();
            assert!(open_or_extract_owned_archive(&cfg, &restored_req, &cancel)
                .await
                .is_err());
            assert_eq!(stdfs::read(&files1[0].path).unwrap(), b"corrupted-output");
        } else {
            assert!(first.is_err());
            assert!(!verified_dir.exists());
        }

        assert_eq!(stdfs::read(&sibling_src).unwrap(), b"unrelated-source");
        assert_eq!(
            stdfs::read(sibling_scratch.join("keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[tokio::test]
    async fn open_or_extract_owned_archive_native_split_zip_and_volume_set_binding() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let sibling_src = src_root.join("unrelated.txt");
        stdfs::write(&sibling_src, b"keep-src").unwrap();

        let payload = b"native-split-zip-media-payload-0123456789";
        let zip_bytes = build_stored_zip("Season 1/split.mkv", payload);
        let mid = zip_bytes.len() / 2;
        let part1 = &zip_bytes[..mid];
        let part2 = &zip_bytes[mid..];

        let p1_path = src_root.join("pack.zip.001");
        let p2_path = src_root.join("pack.zip.002");
        stdfs::write(&p1_path, part1).unwrap();
        stdfs::write(&p2_path, part2).unwrap();

        let e1 = make_entry(&p1_path, "pack.zip.001", part1);
        let e2 = make_entry(&p2_path, "pack.zip.002", part2);

        let req = OwnedArchiveRequest {
            binding_id: "torrent-split-zip".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![e1.clone(), e2.clone()],
        };
        let cfg = enabled_cfg(&dl_root);
        let cancel = CancellationToken::new();

        let result = open_or_extract_owned_archive(&cfg, &req, &cancel).await;
        if super::super::confined::installed("monarr-archive") {
            let files = result.unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].relative_path, "Season 1/split.mkv");
            assert_eq!(files[0].size_bytes, payload.len() as u64);
            assert_eq!(files[0].sha256, sha256_hex(payload));
            assert_eq!(stdfs::read(&files[0].path).unwrap(), payload);

            // Replay returns identical output files.
            let replay = open_or_extract_owned_archive(&cfg, &req, &cancel)
                .await
                .unwrap();
            assert_eq!(replay, files);

            // Different volume set or order is rejected while holding existing verified output.
            let mut single_vol_req = req.clone();
            single_vol_req.entries = vec![e1.clone()];
            assert!(
                open_or_extract_owned_archive(&cfg, &single_vol_req, &cancel)
                    .await
                    .is_err()
            );

            let mut reordered_req = req.clone();
            reordered_req.entries = vec![e2, e1];
            assert!(open_or_extract_owned_archive(&cfg, &reordered_req, &cancel)
                .await
                .is_err());
            assert_eq!(stdfs::read(&files[0].path).unwrap(), payload);
        } else {
            assert!(result.is_err());
        }

        assert_eq!(stdfs::read(&sibling_src).unwrap(), b"keep-src");
        assert_eq!(stdfs::read(&p1_path).unwrap(), part1);
        assert_eq!(stdfs::read(&p2_path).unwrap(), part2);
    }

    #[tokio::test]
    async fn open_or_extract_owned_archive_incomplete_split_zip_holds_until_final_part() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let sibling_src = src_root.join("unrelated.txt");
        stdfs::write(&sibling_src, b"keep-src").unwrap();
        let sibling_scratch = private_dir(&scratch_root, "unrelated-verified");
        stdfs::write(sibling_scratch.join("keep.txt"), b"keep").unwrap();

        let payload = b"incomplete-split-zip-recovery-payload-0123456789";
        let zip_bytes = build_stored_zip("Season 1/split.mkv", payload);
        let mid = zip_bytes.len() / 2;
        let part1 = &zip_bytes[..mid];
        let part2 = &zip_bytes[mid..];

        let p1_path = src_root.join("pack.zip.001");
        let p2_path = src_root.join("pack.zip.002");
        stdfs::write(&p1_path, part1).unwrap();
        let e1 = make_entry(&p1_path, "pack.zip.001", part1);

        let binding_id = "torrent-split-zip-incomplete";
        let binding_hash = sha256_hex(binding_id.as_bytes());
        let verified_dir = scratch_root.join(&binding_hash);
        let cfg = enabled_cfg(&dl_root);
        let cancel = CancellationToken::new();

        // 1. Prior to receiving the final part, incomplete torrent, incomplete entry, and
        //    partial-volume preparation attempts must all fail closed without publishing.
        let incomplete_origin_req = OwnedArchiveRequest {
            binding_id: binding_id.into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: false,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![e1.clone()],
        };
        assert!(
            open_or_extract_owned_archive(&cfg, &incomplete_origin_req, &cancel)
                .await
                .is_err()
        );

        let mut incomplete_entry = e1.clone();
        incomplete_entry.complete = false;
        let incomplete_entry_req = OwnedArchiveRequest {
            binding_id: binding_id.into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![incomplete_entry],
        };
        assert!(
            open_or_extract_owned_archive(&cfg, &incomplete_entry_req, &cancel)
                .await
                .is_err()
        );

        let partial_req = OwnedArchiveRequest {
            binding_id: binding_id.into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![e1.clone()],
        };
        assert!(open_or_extract_owned_archive(&cfg, &partial_req, &cancel)
            .await
            .is_err());
        assert!(extract_owned_archive(&cfg, &partial_req, &cancel)
            .await
            .is_err());

        assert!(!verified_dir.exists());
        assert!(!verified_dir
            .join(".monarr-owned-archive-receipt.json")
            .exists());
        for entry in stdfs::read_dir(&scratch_root).unwrap() {
            let name = entry.unwrap().file_name();
            let name = name.to_str().unwrap();
            assert!(
                name == "unrelated-verified" || name.starts_with(".lock-"),
                "unexpected entry in scratch_root before final part: {name}"
            );
        }
        assert_eq!(stdfs::read(&p1_path).unwrap(), part1);
        assert!(!p2_path.exists());
        assert_eq!(stdfs::read(&sibling_src).unwrap(), b"keep-src");
        assert_eq!(
            stdfs::read(sibling_scratch.join("keep.txt")).unwrap(),
            b"keep"
        );

        // 2. Supply the final authorized part and verify deterministic recovery with one valid manifest.
        stdfs::write(&p2_path, part2).unwrap();
        let e2 = make_entry(&p2_path, "pack.zip.002", part2);
        let complete_req = OwnedArchiveRequest {
            entries: vec![e1, e2],
            ..partial_req
        };

        let result = open_or_extract_owned_archive(&cfg, &complete_req, &cancel).await;
        if super::super::confined::installed("monarr-archive") {
            let files = result.unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].relative_path, "Season 1/split.mkv");
            assert_eq!(files[0].size_bytes, payload.len() as u64);
            assert_eq!(files[0].sha256, sha256_hex(payload));
            assert!(files[0].path.starts_with(&verified_dir));
            assert_eq!(stdfs::read(&files[0].path).unwrap(), payload);
            assert!(verified_dir
                .join(".monarr-owned-archive-receipt.json")
                .is_file());

            let replay = open_or_extract_owned_archive(&cfg, &complete_req, &cancel)
                .await
                .unwrap();
            assert_eq!(replay, files);

            for entry in stdfs::read_dir(&scratch_root).unwrap() {
                let name = entry.unwrap().file_name();
                let name = name.to_str().unwrap();
                assert!(
                    name == binding_hash
                        || name == "unrelated-verified"
                        || name.starts_with(".lock-"),
                    "unexpected entry in scratch_root after recovery: {name}"
                );
            }
        } else {
            assert!(result.is_err());
            assert!(!verified_dir.exists());
        }

        assert_eq!(stdfs::read(&p1_path).unwrap(), part1);
        assert_eq!(stdfs::read(&p2_path).unwrap(), part2);
        assert_eq!(stdfs::read(&sibling_src).unwrap(), b"keep-src");
        assert_eq!(
            stdfs::read(sibling_scratch.join("keep.txt")).unwrap(),
            b"keep"
        );
    }

    #[tokio::test]
    async fn owned_archive_watch_origin_enforces_boundary_identity_and_single_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let watch_release = private_dir(&root, "watch_release");
        let scratch_root = private_dir(&root, "scratch");

        let payload = b"watch-tar-media-payload";
        let tar_bytes = build_ustar_tar("Season 1/watch.mkv", payload);
        let tar_path = watch_release.join("release.tar");
        stdfs::write(&tar_path, &tar_bytes).unwrap();
        let entry = make_entry(&tar_path, "release.tar", &tar_bytes);

        #[cfg(unix)]
        let (dir_dev, dir_ino) = {
            use std::os::unix::fs::MetadataExt;
            let meta = stdfs::symlink_metadata(&watch_release).unwrap();
            (meta.dev(), meta.ino())
        };
        #[cfg(not(unix))]
        let (dir_dev, dir_ino) = (0, 0);

        let valid_watch_req = OwnedArchiveRequest {
            binding_id: "watch:release-1".into(),
            origin: OwnedArchiveOrigin::Watch {
                directory_dev: dir_dev,
                directory_ino: dir_ino,
                stable: true,
            },
            source_root: watch_release.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![entry],
        };
        let cfg = enabled_cfg(&dl_root);
        let cancel = CancellationToken::new();

        // Reject boundary confusion in both directions.
        let torrent_with_watch_id = OwnedArchiveRequest {
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            ..valid_watch_req.clone()
        };
        assert!(extract_owned_archive(&cfg, &torrent_with_watch_id, &cancel)
            .await
            .is_err());

        let mut watch_with_torrent_id = valid_watch_req.clone();
        watch_with_torrent_id.binding_id = "torrent-1".into();
        assert!(extract_owned_archive(&cfg, &watch_with_torrent_id, &cancel)
            .await
            .is_err());

        // Reject unstable watch directory.
        let mut unstable_req = valid_watch_req.clone();
        unstable_req.origin = OwnedArchiveOrigin::Watch {
            directory_dev: dir_dev,
            directory_ino: dir_ino,
            stable: false,
        };
        assert!(extract_owned_archive(&cfg, &unstable_req, &cancel)
            .await
            .is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Reject mismatched directory dev or ino.
            let mut bad_dev = valid_watch_req.clone();
            bad_dev.origin = OwnedArchiveOrigin::Watch {
                directory_dev: dir_dev.wrapping_add(1),
                directory_ino: dir_ino,
                stable: true,
            };
            assert!(extract_owned_archive(&cfg, &bad_dev, &cancel)
                .await
                .is_err());

            let mut bad_ino = valid_watch_req.clone();
            bad_ino.origin = OwnedArchiveOrigin::Watch {
                directory_dev: dir_dev,
                directory_ino: dir_ino.wrapping_add(1),
                stable: true,
            };
            assert!(extract_owned_archive(&cfg, &bad_ino, &cancel)
                .await
                .is_err());

            // Reject non-0700 watch directory.
            stdfs::set_permissions(&watch_release, stdfs::Permissions::from_mode(0o755)).unwrap();
            assert!(extract_owned_archive(&cfg, &valid_watch_req, &cancel)
                .await
                .is_err());
            stdfs::set_permissions(&watch_release, stdfs::Permissions::from_mode(0o700)).unwrap();

            // Reject hard-linked archive entry.
            let hardlink_path = root.join("hardlink.tar");
            stdfs::hard_link(&tar_path, &hardlink_path).unwrap();
            assert!(extract_owned_archive(&cfg, &valid_watch_req, &cancel)
                .await
                .is_err());
            stdfs::remove_file(&hardlink_path).unwrap();

            let result = open_or_extract_owned_archive(&cfg, &valid_watch_req, &cancel).await;
            if super::super::confined::installed("monarr-archive") {
                let files = result.unwrap();
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].relative_path, "Season 1/watch.mkv");
                assert_eq!(files[0].size_bytes, payload.len() as u64);
                assert_eq!(files[0].sha256, sha256_hex(payload));
                assert_eq!(stdfs::read(&files[0].path).unwrap(), payload);

                let replay = open_or_extract_owned_archive(&cfg, &valid_watch_req, &cancel)
                    .await
                    .unwrap();
                assert_eq!(replay, files);
            } else {
                assert!(result.is_err());
            }
        }

        assert_eq!(stdfs::read(&tar_path).unwrap(), tar_bytes);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_or_extract_owned_archive_worker_failure_leaves_clean_state_and_retries_once() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = private_dir(&root, "downloads");
        let src_root = private_dir(&root, "seeds");
        let scratch_root = private_dir(&root, "scratch");

        let sibling_src = src_root.join("unrelated.bin");
        stdfs::write(&sibling_src, b"unrelated-source").unwrap();
        let sibling_scratch = private_dir(&scratch_root, "unrelated-verified");
        stdfs::write(sibling_scratch.join("keep.txt"), b"keep").unwrap();

        let payload = b"worker-failure-retry-replay-payload";
        let tar_bytes = build_ustar_tar("Season 1/episode.mkv", payload);
        let tar_path = src_root.join("episode.tar");
        stdfs::write(&tar_path, &tar_bytes).unwrap();

        // Keep the socket path short enough for Darwin's sockaddr_un.
        let worker_dir = tempfile::tempdir_in("/tmp").unwrap();
        stdfs::set_permissions(worker_dir.path(), stdfs::Permissions::from_mode(0o700)).unwrap();
        let worker_root = worker_dir.path().canonicalize().unwrap();
        let sock_path = worker_root.join("worker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        stdfs::set_permissions(&sock_path, stdfs::Permissions::from_mode(0o600)).unwrap();

        let req = OwnedArchiveRequest {
            binding_id: "torrent-worker-failure".into(),
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root: src_root.clone(),
            scratch_root: scratch_root.clone(),
            entries: vec![make_entry(&tar_path, "episode.tar", &tar_bytes)],
        };
        let mut cfg = enabled_cfg(&dl_root);
        cfg.processing.worker_dir = Some(worker_root.clone());
        let cancel = CancellationToken::new();
        let verified_dir = scratch_root.join(sha256_hex(req.binding_id.as_bytes()));

        let member = b"Season 1/episode.mkv";
        let mut body = monarr_archive::stream::MAGIC.to_vec();
        body.push(monarr_archive::stream::FILE);
        body.extend((member.len() as u16).to_be_bytes());
        body.extend((payload.len() as u64).to_be_bytes());
        body.extend(member);
        body.extend(payload);
        body.push(monarr_archive::stream::END);

        let extractions = Arc::new(AtomicUsize::new(0));
        let extractions_worker = Arc::clone(&extractions);
        let serve = async {
            for code in [1u8, 0u8] {
                let (mut socket, _) = listener.accept().await.unwrap();
                extractions_worker.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = vec![0u8; 4096];
                let mut used = 0usize;
                let line_end = loop {
                    let n = socket.read(&mut req_buf[used..]).await.unwrap();
                    assert!(n > 0, "unexpected EOF reading worker request");
                    used += n;
                    if let Some(pos) = req_buf[..used].iter().position(|&b| b == b'\n') {
                        break pos;
                    }
                };
                let header: serde_json::Value =
                    serde_json::from_slice(&req_buf[..line_end]).unwrap();
                assert_eq!(header["tool"], "monarr-archive");
                assert_eq!(header["write"], false);
                assert_eq!(
                    header["args"],
                    serde_json::json!([monarr_archive::stream::OP, "episode.tar"])
                );
                for chunk in body.chunks(7) {
                    socket.write_u32(chunk.len() as u32).await.unwrap();
                    socket.write_all(chunk).await.unwrap();
                }
                socket.write_u32(0).await.unwrap();
                socket.write_u8(code).await.unwrap();
            }
        };

        let client = async {
            // 1. Valid MNAR0001 frames followed by non-zero exit must fail without publishing.
            assert!(open_or_extract_owned_archive(&cfg, &req, &cancel)
                .await
                .is_err());
            assert_eq!(extractions.load(Ordering::SeqCst), 1);
            assert!(!verified_dir.exists());
            assert!(!verified_dir
                .join(".monarr-owned-archive-receipt.json")
                .exists());
            for entry in stdfs::read_dir(&scratch_root).unwrap() {
                let name = entry.unwrap().file_name();
                let name = name.to_str().unwrap();
                assert!(
                    name == "unrelated-verified" || name.starts_with(".lock-"),
                    "unexpected entry in scratch_root after worker failure: {name}"
                );
            }
            for entry in stdfs::read_dir(&worker_root).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(
                    !name.to_string_lossy().starts_with(".processing-"),
                    "leftover .processing-* in worker_root"
                );
            }
            assert_eq!(stdfs::read(&tar_path).unwrap(), tar_bytes);
            assert_eq!(stdfs::read(&sibling_src).unwrap(), b"unrelated-source");
            assert_eq!(
                stdfs::read(sibling_scratch.join("keep.txt")).unwrap(),
                b"keep"
            );

            // 2. Retry same inputs with clean worker exit publishes once.
            let files1 = open_or_extract_owned_archive(&cfg, &req, &cancel)
                .await
                .unwrap();
            assert_eq!(extractions.load(Ordering::SeqCst), 2);
            assert_eq!(files1.len(), 1);
            assert_eq!(files1[0].relative_path, "Season 1/episode.mkv");
            assert!(files1[0].path.starts_with(&verified_dir));
            assert_eq!(files1[0].size_bytes, payload.len() as u64);
            assert_eq!(files1[0].sha256, sha256_hex(payload));
            assert_eq!(stdfs::read(&files1[0].path).unwrap(), payload);
            assert!(verified_dir
                .join(".monarr-owned-archive-receipt.json")
                .is_file());

            // 3. Replay causes zero worker extractions and returns identical outputs.
            let files2 = open_or_extract_owned_archive(&cfg, &req, &cancel)
                .await
                .unwrap();
            assert_eq!(files2, files1);
            assert_eq!(extractions.load(Ordering::SeqCst), 2);

            assert_eq!(stdfs::read(&tar_path).unwrap(), tar_bytes);
            assert_eq!(stdfs::read(&sibling_src).unwrap(), b"unrelated-source");
            assert_eq!(
                stdfs::read(sibling_scratch.join("keep.txt")).unwrap(),
                b"keep"
            );
        };

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, client);
        })
        .await
        .unwrap();
    }
}
