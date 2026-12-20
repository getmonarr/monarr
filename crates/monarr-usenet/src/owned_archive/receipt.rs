use super::{
    check_entry_identity, check_private_dir_permissions, extract_owned_archive_with_passwords,
    is_valid_sha256_hex, policy, processing, validate_request, ArchivePasswords,
    OwnedArchiveOutputFile, OwnedArchiveRequest, ValidatedEntry,
};
use monarr_core::config::UsenetConfig;
use monarr_core::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const RECEIPT_VERSION: u32 = 1;
const RECEIPT_FILENAME: &str = ".monarr-owned-archive-receipt.json";
const MAX_RECEIPT_BYTES: u64 = 1024 * 1024;
const MAX_WALK_DIRS: usize = 4096;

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

struct AdvisoryLock {
    _file: std::fs::File,
}

async fn acquire_advisory_lock(
    scratch_root: &Path,
    binding_hash: &str,
    cancel: &CancellationToken,
) -> Result<AdvisoryLock> {
    let lock_path = scratch_root.join(format!(".lock-{binding_hash}"));
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let file = opts.open(&lock_path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(policy("owned archive lock path is not a regular file"));
    }

    #[cfg(unix)]
    {
        use rustix::fs::{flock, FlockOperation};
        use rustix::io::Errno;
        loop {
            if cancel.is_cancelled() {
                return Err(policy("owned archive processing cancelled"));
            }
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(Errno::WOULDBLOCK | Errno::INTR) => {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Err(policy("owned archive processing cancelled"));
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                    }
                }
                Err(err) => return Err(std::io::Error::from(err).into()),
            }
        }
    }

    #[cfg(not(unix))]
    let _ = cancel;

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

fn check_single_link(meta: &std::fs::Metadata, label: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(policy(&format!(
                "owned archive {label} must not be hard-linked"
            )));
        }
    }
    #[cfg(not(unix))]
    let _ = (meta, label);
    Ok(())
}

async fn open_regular_nofollow(path: &Path) -> Result<(fs::File, std::fs::Metadata)> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let file = opts.open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(policy("owned archive path is not a regular file"));
    }
    Ok((file, meta))
}

async fn hash_verified_file(
    mut file: fs::File,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &CancellationToken,
    label: &str,
) -> Result<()> {
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; expected_size.clamp(1, 256 * 1024) as usize];
    let mut total = 0u64;
    loop {
        let n = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(policy("owned archive processing cancelled")),
            res = file.read(&mut buf) => res?,
        };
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
    if hex::encode(sha.finalize()) != expected_sha256 {
        return Err(policy(&format!("owned archive {label} SHA-256 mismatch")));
    }
    Ok(())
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
    let (receipt_file, receipt_meta) = open_regular_nofollow(&receipt_path).await?;
    check_single_link(&receipt_meta, "receipt")?;
    if receipt_meta.len() == 0 || receipt_meta.len() > MAX_RECEIPT_BYTES {
        return Err(policy("owned archive receipt size outside bounds"));
    }

    let mut receipt_bytes = Vec::with_capacity(receipt_meta.len() as usize);
    receipt_file
        .take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut receipt_bytes)
        .await?;
    if receipt_bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(policy("owned archive receipt size outside bounds"));
    }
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
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&cur)?;
                processing::sync_directory(cur.parent().unwrap_or(stage_dir))?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
fn maybe_crash_for_test(stage: &str) {
    if std::env::var_os("MONARR_TEST_OWNED_ARCHIVE_CRASH_STAGE").as_deref()
        == Some(std::ffi::OsStr::new(stage))
    {
        std::process::exit(86);
    }
}

/// Idempotently opens an existing verified output directory or atomically extracts
/// and commits selected archive entries into a stable private directory under `scratch_root`.
pub async fn open_or_extract_owned_archive(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    cancel: &CancellationToken,
) -> Result<Vec<OwnedArchiveOutputFile>> {
    open_or_extract_owned_archive_with_passwords(cfg, request, None, cancel).await
}

/// Variant of [`open_or_extract_owned_archive`] accepting an optional [`ArchivePasswords`] lookup.
pub async fn open_or_extract_owned_archive_with_passwords(
    cfg: &UsenetConfig,
    request: &OwnedArchiveRequest,
    passwords: Option<&dyn ArchivePasswords>,
    cancel: &CancellationToken,
) -> Result<Vec<OwnedArchiveOutputFile>> {
    let (scratch_root, validated) = validate_request(cfg, request, cancel).await?;
    let input_proof = build_input_proof(cfg, request, &validated)?;
    let binding_hash = hex::encode(Sha256::digest(request.binding_id.as_bytes()));
    let verified_dir = scratch_root.join(&binding_hash);

    let _lock = acquire_advisory_lock(&scratch_root, &binding_hash, cancel).await?;

    if fs::symlink_metadata(&verified_dir).await.is_ok() {
        return replay_verified_dir(cfg, &verified_dir, &input_proof, &validated, cancel).await;
    }

    let output = extract_owned_archive_with_passwords(cfg, request, passwords, cancel).await?;
    let mut stage_builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        stage_builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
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
            processing::sync_directory(parent)?;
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
    #[cfg(unix)]
    receipt_opts.mode(0o600);
    let mut receipt_file = receipt_opts.open(&receipt_path).await?;
    receipt_file.write_all(&receipt_bytes).await?;
    receipt_file.flush().await?;
    receipt_file.sync_all().await?;
    drop(receipt_file);

    processing::sync_directory(&stage_dir)?;

    #[cfg(test)]
    maybe_crash_for_test("before_rename");
    if !processing::rename_exclusive(&stage_dir, &verified_dir)? {
        if verified_dir.try_exists()? {
            return Err(policy("owned archive verified directory already exists"));
        }
        std::fs::rename(&stage_dir, &verified_dir)?;
    }
    #[cfg(test)]
    maybe_crash_for_test("after_rename");
    processing::sync_directory(&scratch_root)?;
    let _ = stage_temp.keep();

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
