//! Verification always precedes archive extraction. A failed helper never
//! changes raw download bytes, and only the parent can publish output files.
mod aliases;
mod native;

use super::{confined, part_file_path, yenc, FileState};
use monarr_archive::{stream, Par2Description, Par2Hasher};
use monarr_core::config::UsenetConfig;
use monarr_core::{MonarrError, Result, TransferFile};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

// Magic and final byte sit outside the per-entry metadata and payload caps.
pub(super) const STREAM_OVERHEAD: u64 = stream::MAGIC.len() as u64 + stream::MAX_METADATA + 1;

fn policy(reason: &str) -> MonarrError {
    MonarrError::Policy(reason.into())
}

pub(super) fn checked_name(name: &str) -> Result<()> {
    if yenc::sanitize_filename(name)? != name
        || name.starts_with(['.', '-', '@'])
        || name.chars().any(char::is_control)
        || name.contains([':', '*', '?', '[', ']'])
        || name.len() > 255
    {
        return Err(policy("unsafe or ambiguous Usenet filename"));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ZipSplit {
    Disk,
    Flat,
}

// Recognize malformed numeric suffixes too. They must be checked by
// volume() rather than silently dropped alongside otherwise valid inputs.
fn zip_split(name: &str) -> Option<ZipSplit> {
    let (stem, ext) = name.rsplit_once('.')?;
    if ext.starts_with(['z', 'Z']) && ext.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
        Some(ZipSplit::Disk)
    } else if ext.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && !ext.eq_ignore_ascii_case("7z")
        && stem
            .rsplit_once('.')
            .is_some_and(|(_, s)| s.eq_ignore_ascii_case("zip"))
    {
        Some(ZipSplit::Flat)
    } else {
        None
    }
}

pub(super) fn archive(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "rar" | "7z" | "zip" | "tar" | "gz" | "tgz" | "xz" | "bz2" | "zst"
    ) || stream::is_bzip_tar(name)
        || rar_continuation(&ext)
        || (ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()))
        || zip_split(name).is_some()
}

pub(super) fn parity(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".par2")
}

pub(super) fn available(cfg: &UsenetConfig, tool: &str) -> bool {
    match cfg.processing.worker_dir.as_deref() {
        #[cfg(unix)]
        Some(root) => {
            use std::os::unix::fs::{FileTypeExt, PermissionsExt};
            root.metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
                && root
                    .join("worker.sock")
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_socket())
        }
        #[cfg(not(unix))]
        Some(_) => false,
        None => confined::installed(tool),
    }
}

pub(super) fn unavailable(cfg: &UsenetConfig, states: &[FileState]) -> Option<&'static str> {
    let names = states
        .iter()
        .filter(|f| !cfg.verify_par2 || !f.parity_input(cfg.verify_par2))
        .filter_map(|f| f.sanitized_name.as_deref());
    if cfg.verify_par2
        && states.iter().any(|file| file.parity_input(cfg.verify_par2))
        && !available(cfg, &cfg.processing.par2_bin)
    {
        Some("PAR2 verifier or its sandbox is unavailable, inputs retained")
    } else if cfg.processing.archive_bin != "monarr-archive"
        && names.clone().any(|n| zip_split(n).is_some())
    {
        Some("split ZIP requires the native archive worker, inputs retained")
    } else if names
        .into_iter()
        .any(|n| archive(n) && !available(cfg, archive_tool(&cfg.processing.archive_bin, n)))
    {
        Some("archive helper or its sandbox is unavailable, inputs retained")
    } else {
        None
    }
}

pub(super) fn requires_work(states: &[FileState], verify: bool) -> bool {
    states.iter().any(|f| {
        !f.finalized
            || f.corrupt
            || (verify && f.parity_input(verify))
            || f.sanitized_name.as_deref().is_some_and(archive)
    })
}

pub(super) fn check_space(dir: &Path, bytes: u64) -> Result<()> {
    #[cfg(unix)]
    {
        let disk = rustix::fs::statvfs(dir).map_err(std::io::Error::from)?;
        let free = disk.f_bavail.saturating_mul(disk.f_frsize);
        if free < bytes.saturating_add(16 * 1024 * 1024) {
            return Err(policy("insufficient disk space for Usenet processing"));
        }
    }
    Ok(())
}

pub(super) fn sync_directory(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Some NAS filesystems reject RENAME_NOREPLACE even on a recent kernel.
/// Only unsupported operation errors permit a fallback, never EEXIST.
pub(super) fn rename_exclusive(from: &Path, to: &Path) -> Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{renameat_with, RenameFlags, CWD};
        use rustix::io::Errno;
        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(true),
            Err(err)
                if [Errno::INVAL, Errno::OPNOTSUPP, Errno::NOTSUP, Errno::NOSYS].contains(&err) =>
            {
                Ok(false)
            }
            Err(err) => Err(std::io::Error::from(err).into()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    Ok(false)
}

fn link_exclusive(from: &Path, to: &Path) -> Result<()> {
    if !from.symlink_metadata()?.is_file() {
        return Err(policy("expected a regular Usenet input"));
    }
    std::fs::hard_link(from, to)?;
    sync_directory(to.parent().unwrap_or(Path::new(".")))?;
    std::fs::remove_file(from)?;
    sync_directory(from.parent().unwrap_or(Path::new(".")))
}

pub(super) fn publish_unique(from: &Path, to: &Path) -> Result<()> {
    if !rename_exclusive(from, to)? {
        return link_exclusive(from, to);
    }
    sync_directory(to.parent().unwrap_or(Path::new(".")))
}

pub(super) fn entry(path: PathBuf, size: u64, index: usize) -> TransferFile {
    TransferFile {
        index,
        path,
        size_bytes: size,
        verified_bytes: size,
        progress: 1.0,
        ..Default::default()
    }
}

pub(super) async fn regular(path: &Path) -> Result<u64> {
    let m = fs::symlink_metadata(path).await?;
    if !m.is_file() || path != path.canonicalize()? {
        return Err(policy("non-regular or redirected Usenet file"));
    }
    if monarr_core::is_media_path(path)
        || path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(sidecar)
    {
        check_media_prefix(File::open(path).await?, m.len()).await?;
    }
    Ok(m.len())
}

// A misleading suffix must not bypass the nested archive policy, even
// for samples that we check and discard without creating a staged file.
async fn check_media_prefix(
    mut source: impl tokio::io::AsyncRead + Unpin,
    size: u64,
) -> Result<()> {
    let mut magic = [0u8; 262];
    let n = size.min(magic.len() as u64) as usize;
    source.read_exact(&mut magic[..n]).await?;
    if [
        &b"PK\x03\x04"[..],
        b"PK00PK\x03\x04",
        b"PK\x05\x06",
        b"PK\x07\x08",
        b"PK\x01\x02",
        b"PK\x06\x06",
        b"PK\x06\x07",
        b"Rar!\x1a\x07",
        b"7z\xbc\xaf\x27\x1c",
        b"PAR2\0PKT",
        b"\x1f\x8b",
        b"\xfd7zXZ\0",
        b"BZh",
        b"\x28\xb5\x2f\xfd",
    ]
    .iter()
    .any(|sig| magic[..n].starts_with(sig))
        || &magic[257..] == b"ustar"
    {
        return Err(policy("archive or parity data disguised as media"));
    }
    Ok(())
}

pub(super) async fn hashes(path: &Path, cancel: &CancellationToken) -> Result<(String, u32)> {
    let (digest, crc, _) = input_hashes(path, cancel).await?;
    Ok((digest, crc))
}

/// Recognize hidden PAR2 volumes without reopening the file. A short
/// read may split the signature, even for a regular file.
pub(super) async fn input_hashes(
    path: &Path,
    cancel: &CancellationToken,
) -> Result<(String, u32, bool)> {
    let mut file = File::open(path).await?;
    let mut prefix = [0u8; 8];
    let mut filled = 0;
    let mut sha = Sha256::new();
    let mut crc = 0;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = tokio::select! {
            _ = cancel.cancelled() => return Err(policy("verification cancelled")),
            res = file.read(&mut buf) => res?,
        };
        if n == 0 {
            break;
        }
        if filled < prefix.len() {
            let take = n.min(prefix.len() - filled);
            prefix[filled..filled + take].copy_from_slice(&buf[..take]);
            filled += take;
        }
        sha.update(&buf[..n]);
        crc = yenc::crc32_extend(crc, &buf[..n]);
    }
    Ok((hex::encode(sha.finalize()), crc, &prefix == b"PAR2\0PKT"))
}

/// Helper and stage-timing provenance persisted on a verified [`Promotion`]
/// checkpoint for R11 auditability without storing private paths or secrets.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ProcessingProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) par2_helper: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) archive_helpers: Vec<String>,
    #[serde(default)]
    pub(super) repaired: bool,
    #[serde(default)]
    pub(super) verify_ms: u64,
    #[serde(default)]
    pub(super) repair_ms: u64,
    #[serde(default)]
    pub(super) extract_ms: u64,
}

/// Save this before publishing the directory. On restart either the staged
/// directory or the final one must match the exact recorded output hashes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Promotion {
    staging: String,
    output: String,
    files: Vec<(String, u64, String)>,
    // Report only work completed by this promotion. Legacy checkpoints
    // lack evidence, so a resume cannot infer success from current options.
    #[serde(default)]
    pub(super) parity_checked: bool,
    #[serde(default)]
    pub(super) unpacked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) provenance: Option<ProcessingProvenance>,
}

fn dir_exists_nofollow(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(_) => Err(policy("redirected or non-directory Usenet output")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

impl Promotion {
    /// Returns the candidate staging and final verified directory paths under `root`.
    pub(super) fn output_dirs(&self, root: &Path) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        for name in [&self.staging, &self.output] {
            if let Ok(clean) = yenc::sanitize_filename(name) {
                dirs.push(root.join(clean));
            }
        }
        dirs
    }

    /// Only the published file at this exact manifest position owns the hash.
    pub(super) fn output_digest(&self, index: usize, relative: &str, size: u64) -> Option<&str> {
        let (folder, path) = relative.split_once('/')?;
        let (name, bytes, digest) = self.files.get(index)?;
        ((folder == self.output || folder == self.staging) && path == name && size == *bytes)
            .then_some(digest)
    }

    pub(super) async fn finish(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<TransferFile>> {
        if !self.staging.starts_with(".stage-") || !self.output.starts_with("verified-") {
            return Err(policy("invalid staged Usenet directory"));
        }
        let from = root.join(yenc::sanitize_filename(&self.staging)?);
        let to = root.join(yenc::sanitize_filename(&self.output)?);
        let has_from = dir_exists_nofollow(&from)?;
        let has_to = dir_exists_nofollow(&to)?;
        let current = match (has_from, has_to) {
            (true, false) => &from,
            (false, true) => &to,
            (true, true) => return Err(policy("ambiguous staged and verified Usenet directories")),
            (false, false) => return Err(policy("invalid staged Usenet output")),
        };
        if current.canonicalize()? != *current
            || self.files.is_empty()
            || !self.files.iter().any(|(n, _, _)| media(n))
        {
            return Err(policy("invalid staged Usenet output"));
        }
        let mut seen = BTreeSet::new();
        for (name, size, hash) in &self.files {
            check_relative(name)?;
            if *size == 0 || !seen.insert(name.to_lowercase()) {
                return Err(policy("invalid staged Usenet manifest entry"));
            }
            let source = current.join(name);
            if regular(&source).await? != *size || &hashes(&source, cancel).await?.0 != hash {
                return Err(policy("staged Usenet output failed integrity check"));
            }
        }
        sync_directory(current)?;
        // On filesystems without exclusive directory rename, the private,
        // checkpointed directory itself becomes the final manifest root.
        // Publication is still atomic through the database transaction.
        let published = if current == &from && !rename_exclusive(&from, &to)? {
            &from
        } else {
            &to
        };
        sync_directory(root)?;
        Ok(self
            .files
            .iter()
            .enumerate()
            .map(|(i, (name, size, _))| entry(published.join(name), *size, i))
            .collect())
    }
}

#[derive(Default)]
struct Inputs {
    sets: BTreeMap<[u8; 16], RecoverySet>,
    sizes: BTreeMap<String, u64>,
    aliases: BTreeMap<String, String>,
    names: BTreeSet<String>,
    damaged: BTreeSet<String>,
    parity: Vec<String>,
    missing: usize,
}

async fn stage_inputs(
    cfg: &UsenetConfig,
    raw: &Path,
    work: &Path,
    id: &str,
    files: &[FileState],
    cancel: &CancellationToken,
) -> Result<Inputs> {
    let mut inputs = Inputs::default();
    let mut payloads = Vec::new();
    let mut hidden_parity = false;
    let mut total = 0u64;
    for (idx, state) in files.iter().enumerate() {
        let Some(name) = &state.sanitized_name else {
            inputs.missing += 1;
            continue;
        };
        checked_name(name)?;
        let src = if state.finalized {
            raw.join(name)
        } else {
            part_file_path(raw, id, idx, name)
        };
        let bytes = regular(&src).await?;
        if (state.finalized && bytes != state.expected_size) || bytes > state.expected_size {
            return Err(policy("changed Usenet input size"));
        }
        total = total.saturating_add(bytes);
        if total > cfg.processing.max_output_bytes {
            return Err(policy("Usenet working set exceeds byte limit"));
        }
        // Stage the index first, regardless of NZB order. Bind every
        // finalized input (even a corrupt one) to its download checkpoint.
        let digest = if state.finalized {
            state.digest.as_deref()
        } else {
            None
        };
        if state.parity_input(cfg.verify_par2) {
            let named = parity(name);
            if !state.finalized || state.corrupt {
                // A signature on damaged bytes cannot identify an optional
                // recovery volume. Never discard a possible missing payload.
                if !named {
                    return Err(policy("corrupt input with an unverified PAR2 signature"));
                }
                continue;
            }
            // Only the scratch name gains a suffix for the verifier's
            // volume scan. Exclusive creation protects other staged files.
            let staged = if named {
                name.clone()
            } else {
                hidden_parity = true;
                format!("monarr-{:016x}.par2", rand::random::<u64>())
            };
            stage_file(&src, &work.join(&staged), bytes, digest, None, cancel).await?;
            inputs.parity.push(staged);
        } else {
            inputs.names.insert(name.clone());
            if !state.finalized || state.corrupt {
                inputs.damaged.insert(name.clone());
            }
            payloads.push((name, src, bytes, digest));
        }
    }
    // Redundant damaged volumes may be omitted, but never turn a job
    // with only unusable parity into a successful unverified download.
    if cfg.verify_par2
        && inputs.parity.is_empty()
        && files.iter().any(|file| file.parity_input(cfg.verify_par2))
    {
        return Err(policy("no intact PAR2 volume available for verification"));
    }
    let mut plan = if cfg.verify_par2 && !inputs.parity.is_empty() {
        inputs.sets = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(policy("Usenet processing cancelled")),
            sets = recovery_sets(work, &inputs, cfg.processing.max_files) => sets?,
        };
        Some(aliases::Plan::new(cfg, &inputs)?)
    } else {
        None
    };
    for (name, src, bytes, digest) in payloads {
        let candidate = plan.as_mut().filter(|p| p.candidate(name, bytes));
        let mut fingerprint = candidate.as_ref().map(|_| Par2Hasher::default());
        stage_file(
            &src,
            &work.join(name),
            bytes,
            digest,
            fingerprint.as_mut(),
            cancel,
        )
        .await?;
        if let (Some(p), Some(hash)) = (candidate, fingerprint) {
            p.observe(name, bytes, hash.finish())?;
        }
    }
    if let Some(plan) = plan {
        let group_volumes = hidden_parity && cfg.processing.par2_bin != "monarr-par2";
        plan.apply(work, &mut inputs, group_volumes, cancel).await?;
    }
    Ok(inputs)
}

async fn stage_file(
    src: &Path,
    dst: &Path,
    bytes: u64,
    digest: Option<&str>,
    fingerprint: Option<&mut Par2Hasher>,
    cancel: &CancellationToken,
) -> Result<()> {
    check_space(
        dst.parent()
            .ok_or_else(|| policy("missing staging directory"))?,
        bytes,
    )?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .await?;
    copy_input(src, &mut out, bytes, digest, fingerprint, cancel).await?;
    out.flush().await?;
    Ok(())
}

/// All potentially large copies must stop promptly on pause or shutdown.
async fn copy_input(
    path: &Path,
    out: &mut File,
    size: u64,
    expected_digest: Option<&str>,
    mut fingerprint: Option<&mut Par2Hasher>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    let input = options.open(path).await?;
    let meta = input.metadata().await?;
    if !meta.is_file() || meta.len() != size {
        return Err(policy("changed Usenet input"));
    }
    let mut source = input.take(size.saturating_add(1));
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(policy("Usenet processing cancelled")),
        copied = async {
            if expected_digest.is_none() && fingerprint.is_none() {
                return Ok(tokio::io::copy(&mut source, out).await?);
            }
            let mut sha = Sha256::new();
            let mut buf = vec![0u8; size.clamp(1, 256 * 1024) as usize];
            let mut copied = 0u64;
            loop {
                let n = source.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                if expected_digest.is_some() {
                    sha.update(&buf[..n]);
                }
                if let Some(hash) = &mut fingerprint {
                    hash.update(&buf[..n]);
                }
                out.write_all(&buf[..n]).await?;
                copied += n as u64;
            }
            if expected_digest.is_some_and(|expected| hex::encode(sha.finalize()) != expected) {
                return Err(policy("finalized Usenet input digest changed"));
            }
            Ok(copied)
        } => {
            if copied? != size {
                return Err(policy("Usenet input changed during copy"));
            }
            Ok(())
        }
    }
}

#[derive(Default)]
struct RecoverySet {
    seed: String,
    volumes: Vec<String>,
    members: BTreeMap<[u8; 16], Par2Description>,
    protected: BTreeSet<[u8; 16]>,
    recovery_blocks: BTreeSet<u32>,
}

/// Read bounded headers and validate the descriptors used for scratch names.
/// The isolated worker independently verifies packets, slices and repairs.
async fn recovery_sets(
    dir: &Path,
    inputs: &Inputs,
    mut remaining_files: usize,
) -> Result<BTreeMap<[u8; 16], RecoverySet>> {
    let mut sets: BTreeMap<[u8; 16], RecoverySet> = BTreeMap::new();
    let mut count = 0;
    for file in &inputs.parity {
        let path = dir.join(file);
        let size = regular(&path).await?;
        if size < 64 {
            return Err(policy("short PAR2 volume"));
        }
        let mut f = File::open(&path).await?;
        let mut pos = 0;
        let mut volume_id = None;
        while pos < size {
            if size - pos < 64 {
                return Err(policy("short PAR2 packet"));
            }
            count += 1;
            if count > 250_000 {
                return Err(policy("too many PAR2 packets"));
            }
            let mut header = [0u8; 64];
            f.read_exact(&mut header).await?;
            let len = u64::from_le_bytes(header[8..16].try_into().unwrap());
            if &header[..8] != b"PAR2\0PKT" || len < 64 || len > size - pos || len % 4 != 0 {
                return Err(policy("malformed PAR2 packet"));
            }
            let id: [u8; 16] = header[32..48].try_into().unwrap();
            // A command identifies the set by seed filename alone. Never
            // allow one seed to stand in for multiple independent sets.
            if *volume_id.get_or_insert(id) != id {
                return Err(policy("mixed PAR2 sets in a volume"));
            }
            let set = sets.entry(id).or_default();
            if pos == 0 {
                set.volumes.push(file.clone());
                if set.seed.is_empty() || file.len() < set.seed.len() {
                    set.seed.clone_from(file);
                }
            }
            match &header[48..] {
                b"PAR 2.0\0FileDesc" => {
                    if !(121..=380).contains(&len) {
                        return Err(policy("invalid PAR2 file description"));
                    }
                    let mut body = vec![0u8; (len - 64) as usize];
                    f.read_exact(&mut body).await?;
                    let descriptor = Par2Description::from_packet(&header, &body)
                        .map_err(|_| policy("invalid PAR2 file description"))?;
                    checked_name(&descriptor.name)?;
                    let file_id = descriptor.id;
                    if set
                        .members
                        .insert(file_id, descriptor.clone())
                        .is_some_and(|old| old != descriptor)
                    {
                        return Err(policy("conflicting PAR2 file descriptions"));
                    }
                }
                b"PAR 2.0\0Main\0\0\0\0" => {
                    if len < 76 {
                        return Err(policy("short PAR2 Main packet"));
                    }
                    let mut main = [0u8; 12];
                    f.read_exact(&mut main).await?;
                    let n = u32::from_le_bytes(main[8..].try_into().unwrap());
                    if n == 0 || n > 10_000 || u64::from(n) * 16 + 76 > len {
                        return Err(policy("invalid PAR2 input count"));
                    }
                    let n = n as usize;
                    // Every volume may repeat its set's Main packet. Charge
                    // each set once, before allocating its list of file IDs.
                    if set.protected.is_empty() {
                        remaining_files = remaining_files
                            .checked_sub(n)
                            .ok_or_else(|| policy("PAR2 recovery size exceeds configured limit"))?;
                    } else if set.protected.len() != n {
                        return Err(policy("conflicting PAR2 Main packets"));
                    }
                    let mut ids = vec![0u8; n * 16];
                    f.read_exact(&mut ids).await?;
                    let protected: BTreeSet<[u8; 16]> = ids
                        .chunks_exact(16)
                        .map(|id| id.try_into().unwrap())
                        .collect();
                    if protected.len() != n {
                        return Err(policy("duplicate PAR2 protected file"));
                    }
                    if !set.protected.is_empty() && set.protected != protected {
                        return Err(policy("conflicting PAR2 Main packets"));
                    }
                    set.protected = protected;
                }
                b"PAR 2.0\0RecvSlic" if len >= 68 => {
                    set.recovery_blocks.insert(f.read_u32_le().await?);
                }
                b"PAR 2.0\0UniFileN" => return Err(policy("alternate PAR2 paths are unsupported")),
                _ => {}
            }
            pos += len;
            f.seek(SeekFrom::Start(pos)).await?;
        }
    }
    Ok(sets)
}

// The single-threaded Tokio fixture stops exactly between the real repair
// and its mandatory recheck. No timing assumption about the helper process.
#[cfg(test)]
thread_local! {
    pub(super) static REPAIRED: std::cell::Cell<Option<tokio::sync::oneshot::Sender<std::path::PathBuf>>> =
        const { std::cell::Cell::new(None) };
    pub(super) static BEFORE_EXTRACT: std::cell::Cell<Option<tokio::sync::oneshot::Sender<std::path::PathBuf>>> =
        const { std::cell::Cell::new(None) };
}

fn helper_label(tool: &str) -> String {
    Path::new(tool)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tool)
        .to_owned()
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis().min(u64::MAX as u128) as u64
}

async fn verify_sets(
    cfg: &UsenetConfig,
    dir: &Path,
    inputs: &Inputs,
    cancel: &CancellationToken,
) -> Result<(bool, u64, u64)> {
    let damaged = !inputs.damaged.is_empty() || inputs.missing > 0;
    if inputs.parity.is_empty() || !cfg.verify_par2 {
        return if damaged {
            Err(policy(
                "payload damaged and no usable PAR2 verification available",
            ))
        } else {
            Ok((false, 0, 0))
        };
    }
    let total = inputs.sizes.values().sum();
    let mut repaired = false;
    let mut verify_ms = 0u64;
    let mut repair_ms = 0u64;
    for set in inputs.sets.values() {
        let status = |op: &'static str| async move {
            let (s, _) = confined::run(
                cfg.processing.worker_dir.as_deref(),
                &cfg.processing.par2_bin,
                dir,
                op == "repair",
                &[op, "-q", "-m256", &set.seed],
                &mut tokio::io::sink(),
                1024 * 1024,
                cancel,
            )
            .await?;
            #[cfg(test)]
            if op == "repair" && s.success() {
                if let Some(signal) = REPAIRED.take() {
                    signal.send(dir.to_owned()).unwrap();
                    cancel.cancelled().await;
                    return Err(policy("interrupted before PAR2 recheck"));
                }
            }
            Ok::<_, MonarrError>(s.code())
        };
        let verify_start = std::time::Instant::now();
        let initial_code = status("verify").await?;
        verify_ms = verify_ms.saturating_add(elapsed_ms(verify_start));
        match initial_code {
            Some(0) => {}
            // The Rust verifier can also prove that misplaced source slices
            // are sufficient to restore a set with no recovery rows.
            Some(1)
                if cfg.processing.repair
                    && (!set.recovery_blocks.is_empty()
                        || cfg.processing.par2_bin == "monarr-par2") =>
            {
                check_space(dir, total)?;
                let repair_start = std::time::Instant::now();
                let repair_code = status("repair").await?;
                repair_ms = repair_ms.saturating_add(elapsed_ms(repair_start));
                if repair_code != Some(0) {
                    return Err(policy("PAR2 repair or post-repair verification failed"));
                }
                let recheck_start = std::time::Instant::now();
                let recheck_code = status("verify").await?;
                verify_ms = verify_ms.saturating_add(elapsed_ms(recheck_start));
                if recheck_code != Some(0) {
                    return Err(policy("PAR2 repair or post-repair verification failed"));
                }
                repaired = true;
            }
            Some(1) => {
                return Err(policy(
                    "repairable PAR2 damage, repair disabled or recovery data missing",
                ))
            }
            Some(2) if cfg.processing.repair && !set.recovery_blocks.is_empty() => {
                return Err(MonarrError::InsufficientPar2Recovery);
            }
            Some(2) => return Err(policy("insufficient independent PAR2 recovery blocks")),
            _ => {
                return Err(policy(
                    "PAR2 verification failed, check helper and input set",
                ))
            }
        }
    }
    for (name, size) in &inputs.sizes {
        if regular(&dir.join(name)).await? != *size {
            return Err(policy("PAR2 verified file size mismatch"));
        }
    }
    Ok((repaired, verify_ms, repair_ms))
}

pub(super) fn check_relative(name: &str) -> Result<()> {
    if name.len() > 2048 || name.split('/').count() > 16 {
        return Err(policy("archive entry path too deep"));
    }
    for part in name.split('/') {
        checked_name(part)?;
    }
    if archive(name) || parity(name) {
        return Err(policy("nested archive or parity file held for review"));
    }
    Ok(())
}

fn media(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    !super::handoff::is_sample_path(name) && monarr_core::is_media_path(Path::new(&low))
}

fn sidecar(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().rsplit('.').next(),
        Some("vtt" | "srt" | "ass" | "ssa" | "sub" | "idx")
    )
}

#[derive(Default)]
struct Inventory {
    names: BTreeSet<String>,
    files: Vec<(String, u64, String)>,
    used: u64,
}

impl Inventory {
    fn claim(&mut self, name: &str, max_files: usize) -> Result<()> {
        check_relative(name)?;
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

    async fn record(
        &mut self,
        name: &str,
        file: File,
        path: &Path,
        streamed: Option<(u64, String)>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        file.sync_all().await?;
        let size = regular(path).await?;
        self.used = self
            .used
            .checked_add(size)
            .ok_or_else(|| policy("archive size overflow"))?;
        if media(name) || sidecar(name) {
            if size == 0 {
                return Err(policy("empty media file"));
            }
            // Streamed content was hashed while writing. Promotion::finish
            // independently reopens and hashes every retained file on disk.
            let digest = match streamed {
                Some((expected, sha)) if expected == size => sha,
                Some(_) => return Err(policy("changed streamed Usenet output size")),
                None => hashes(path, cancel).await?.0,
            };
            self.files.push((name.to_owned(), size, digest));
        } else {
            fs::remove_file(path).await?;
        }
        Ok(())
    }
}

// Decide before decoding. A failed native integrity check must never
// cause a second, more permissive decoder to retry the same input.
fn archive_tool<'a>(configured: &'a str, name: &str) -> &'a str {
    if configured != "monarr-archive" {
        return configured;
    }
    let lower = name.to_ascii_lowercase();
    if [".zip", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".rar", ".7z"]
        .iter()
        .any(|s| lower.ends_with(s))
        || stream::is_bzip_tar(name)
        || zip_split(name).is_some()
        || lower.rsplit_once('.').is_some_and(|(stem, ext)| {
            rar_continuation(ext)
                || (stem.ends_with(".7z")
                    && ext.len() == 3
                    && ext.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        configured
    } else {
        "bsdtar"
    }
}

async fn listing(
    cfg: &UsenetConfig,
    tool: &str,
    dir: &Path,
    args: &[&str],
    cancel: &CancellationToken,
) -> Result<String> {
    let mut bytes = Vec::new();
    let (status, _) = confined::run(
        cfg.processing.worker_dir.as_deref(),
        tool,
        dir,
        false,
        args,
        &mut bytes,
        4 * 1024 * 1024,
        cancel,
    )
    .await?;
    if !status.success() {
        return Err(policy(
            "cannot list archive, unsupported, encrypted or incomplete set",
        ));
    }
    String::from_utf8(bytes).map_err(|_| policy("archive contains non-UTF-8 names"))
}

fn parse_bsdtar_size(detail: &str, name: &str) -> Option<u64> {
    let prefix = detail.strip_suffix(name)?.trim_end();
    let tokens: Vec<&str> = prefix.split_ascii_whitespace().collect();
    if tokens.len() < 4 {
        return None;
    }
    let last = tokens[tokens.len() - 1];
    let second = tokens[tokens.len() - 2];
    let is_time_or_year = (last.contains(':')
        && last.bytes().all(|b| b.is_ascii_digit() || b == b':'))
        || (last.len() == 4 && last.bytes().all(|b| b.is_ascii_digit()));
    if is_time_or_year
        && second.contains('-')
        && second.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        // ISO timestamp: "... <size> YYYY-MM-DD HH:MM <name>"
        return tokens.get(tokens.len() - 3)?.parse::<u64>().ok();
    }
    if is_time_or_year && tokens.len() >= 5 {
        // BSD/POSIX ls timestamp: "... <size> Mon DD HH:MM|YYYY <name>" or "... <size> DD Mon HH:MM|YYYY <name>"
        let third = tokens[tokens.len() - 3];
        let is_day_or_month = |s: &str| {
            ((1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
                || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()))
        };
        if is_day_or_month(second) && is_day_or_month(third) {
            return tokens.get(tokens.len() - 4)?.parse::<u64>().ok();
        }
    }
    tokens.get(4)?.parse::<u64>().ok()
}

async fn extract_external(
    cfg: &UsenetConfig,
    tool: &str,
    dir: &Path,
    archive_name: &str,
    root: &Path,
    inventory: &mut Inventory,
    cancel: &CancellationToken,
) -> Result<()> {
    let names = listing(cfg, tool, dir, &["-tf", archive_name], cancel).await?;
    let metadata = listing(cfg, tool, dir, &["-tvf", archive_name], cancel).await?;
    if names.lines().count() != metadata.lines().count()
        || names.lines().count() > cfg.processing.max_files
    {
        return Err(policy(
            "inconsistent archive listing or file count exceeded",
        ));
    }
    let mut count = 0;
    let limit = cfg
        .processing
        .max_output_bytes
        .min(regular(&dir.join(archive_name)).await?.saturating_mul(1000));
    let before = inventory.used;
    for (name, detail) in names.lines().zip(metadata.lines()) {
        if detail.starts_with('d') {
            check_relative(name.trim_end_matches('/'))?;
            continue;
        }
        if !detail.starts_with('-') || !detail.ends_with(name) {
            return Err(policy(
                "archive contains a link, special file or ambiguous path",
            ));
        }
        let path = inventory
            .target(root, name, cfg.processing.max_files)
            .await?;
        let budget = limit.saturating_sub(inventory.used - before).min(
            cfg.processing
                .max_output_bytes
                .saturating_sub(inventory.used),
        );
        let size =
            parse_bsdtar_size(detail, name).ok_or_else(|| policy("missing archive length"))?;
        if size > budget {
            return Err(policy("archive expansion limit exceeded"));
        }
        check_space(root, size)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await?;
        let (status, written) = confined::run(
            cfg.processing.worker_dir.as_deref(),
            tool,
            dir,
            false,
            &["-xOf", archive_name, "--", name],
            &mut output,
            size,
            cancel,
        )
        .await?;
        if !status.success() || written != size {
            return Err(policy(
                "archive extraction failed, encrypted, damaged or incomplete set",
            ));
        }
        inventory.record(name, output, &path, None, cancel).await?;
        count += 1;
    }
    if count == 0 {
        return Err(policy("archive contains no files"));
    }
    Ok(())
}

/// Returns `true` for old-style RAR continuation volume extensions `.r00`..`.y99`
/// (excluding `.zNN`, which belong to spanning ZIP archives).
pub(super) fn rar_continuation(ext: &str) -> bool {
    let bytes = ext.as_bytes();
    bytes.len() == 3
        && matches!(bytes[0], b'r'..=b'y')
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
}

/// A plain .zip is the last disk of a spanning ZIP, or the entire archive.
/// Reserve zero until all filenames are known, then move it to the end.
const ZIP_LAST: usize = 0;

fn volume(name: &str) -> Result<(String, usize)> {
    let low = name.to_ascii_lowercase();
    let (stem, ext) = low
        .rsplit_once('.')
        .ok_or_else(|| policy("missing archive extension"))?;
    if ext == "zip" {
        return Ok((low, ZIP_LAST));
    }
    if let Some(split) = zip_split(name) {
        let digits = match split {
            ZipSplit::Disk => &ext[1..],
            ZipSplit::Flat => ext,
        };
        let index: usize = digits
            .parse()
            .map_err(|_| policy("invalid split ZIP part"))?;
        // The final .zip consumes one additional disk. Width is a minimum
        // of two for .z01 through .z127 and exactly three for .zip.001.
        return match split {
            ZipSplit::Disk
                if (1..stream::MAX_VOLUMES).contains(&index)
                    && digits.len() == if index < 100 { 2 } else { 3 } =>
            {
                Ok((format!("{stem}.zip"), index))
            }
            ZipSplit::Flat if (1..=stream::MAX_VOLUMES).contains(&index) && digits.len() == 3 => {
                Ok((stem.to_owned(), index))
            }
            _ => Err(policy("invalid split ZIP numbering")),
        };
    }
    if ext == "rar" {
        if let Some((base, part)) = stem.rsplit_once(".part") {
            if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
                return Ok((
                    format!("{base}.part.rar"),
                    part.parse().map_err(|_| policy("invalid RAR part"))?,
                ));
            }
        }
    } else if rar_continuation(ext) {
        let letter_offset = usize::from(ext.as_bytes()[0] - b'r');
        let digits = ext[1..].parse::<usize>().unwrap();
        return Ok((format!("{stem}.rar"), 2 + letter_offset * 100 + digits));
    } else if ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()) {
        if !stem.ends_with(".7z") {
            return Err(policy("unknown split archive format"));
        }
        return Ok((stem.to_owned(), ext.parse().unwrap()));
    }
    Ok((low, 1))
}

fn order_volumes(key: &str, parts: &mut BTreeMap<usize, String>) -> Result<()> {
    if key.ends_with(".zip") {
        let last = parts.remove(&ZIP_LAST);
        let expected = if last.is_some() {
            ZipSplit::Disk
        } else {
            ZipSplit::Flat
        };
        if parts.values().any(|name| zip_split(name) != Some(expected)) {
            return Err(policy("missing last ZIP disk or mixed ZIP layouts"));
        }
        if let Some(last) = last {
            if parts.insert(parts.len() + 1, last).is_some() {
                return Err(policy("missing ZIP disk"));
            }
        }
    }
    if parts.is_empty() || !parts.keys().copied().eq(1..=parts.len()) {
        return Err(policy("missing archive volume"));
    }
    if parts.len() > 1 && parts[&1].to_ascii_lowercase().ends_with(".7z") {
        return Err(policy("mixed standalone and split 7z inputs"));
    }
    Ok(())
}

// An isolated worker sees one temporary input tree, never the download
// volume. Hold the lock until TempDir has finished removing all scratch data.
#[cfg(unix)]
fn lock_worker(root: &Path, raw: &Path) -> Result<std::fs::File> {
    use rustix::fs::{flock, FlockOperation};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if raw.starts_with(root) || root.starts_with(raw) {
        return Err(policy("isolated worker must use a separate scratch root"));
    }
    let file = std::fs::File::open(root)?;
    if file.metadata()?.permissions().mode() & 0o077 != 0
        || !root
            .join("worker.sock")
            .symlink_metadata()?
            .file_type()
            .is_socket()
    {
        return Err(policy("worker requires a private root and Unix socket"));
    }
    flock(&file, FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| policy("Usenet worker directory is busy or cannot be locked"))?;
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

#[cfg(test)]
pub(super) async fn prepare(
    cfg: &UsenetConfig,
    raw: &Path,
    id: &str,
    states: &[FileState],
    cancel: &CancellationToken,
) -> Result<Promotion> {
    prepare_with_passwords(cfg, raw, id, states, cancel, None).await
}

pub(super) async fn prepare_with_passwords(
    cfg: &UsenetConfig,
    raw: &Path,
    id: &str,
    states: &[FileState],
    cancel: &CancellationToken,
    passwords: Option<&dyn super::ArchivePasswords>,
) -> Result<Promotion> {
    if states.is_empty() || states.len() > cfg.processing.max_files {
        return Err(policy("Usenet input file count outside processing limits"));
    }
    let isolated_root = cfg
        .processing
        .worker_dir
        .as_deref()
        .map(Path::canonicalize)
        .transpose()?;
    #[cfg(unix)]
    let _lock = isolated_root
        .as_deref()
        .map(|root| lock_worker(root, raw))
        .transpose()?;
    #[cfg(not(unix))]
    if isolated_root.is_some() {
        return Err(policy(
            "Unix socket worker is not supported on this platform",
        ));
    }
    // Private even when the host daemon inherited a permissive umask.
    // The native subprocess independently enforces this before parsing.
    let mut scratch_builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch_builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let scratch = scratch_builder
        .prefix(".processing-")
        .tempdir_in(isolated_root.as_deref().unwrap_or(raw))?;
    let dir = scratch.path();
    let inputs = stage_inputs(cfg, raw, dir, id, states, cancel).await?;
    let (repaired, verify_ms, repair_ms) = verify_sets(cfg, dir, &inputs, cancel).await?;
    let output = tempfile::Builder::new().prefix(".stage-").tempdir_in(raw)?;
    let mut inventory = Inventory::default();
    let mut volumes: BTreeMap<String, BTreeMap<usize, String>> = BTreeMap::new();
    for state in states {
        if let (Some(name), Some(expected)) = (&state.sanitized_name, state.expected_crc) {
            let name = inputs.aliases.get(name).unwrap_or(name);
            if !state.parity_input(cfg.verify_par2)
                && hashes(&dir.join(name), cancel).await?.1 != expected
            {
                return Err(policy("full yEnc CRC mismatch after verification"));
            }
        }
    }
    for name in &inputs.names {
        if archive(name) {
            let (key, n) = volume(name)?;
            if volumes
                .entry(key)
                .or_default()
                .insert(n, name.clone())
                .is_some()
            {
                return Err(policy("duplicate archive volume"));
            }
        } else if media(name) || sidecar(name) {
            let path = inventory
                .target(output.path(), name, cfg.processing.max_files)
                .await?;
            let source = dir.join(name);
            if regular(&source).await?
                > cfg
                    .processing
                    .max_output_bytes
                    .saturating_sub(inventory.used)
            {
                return Err(policy("verified files exceed output byte limit"));
            }
            let output_file = if isolated_root.is_some() {
                let size = regular(&source).await?;
                check_space(output.path(), size)?;
                let mut dest = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .await?;
                copy_input(&source, &mut dest, size, None, None, cancel).await?;
                dest.flush().await?;
                dest
            } else {
                publish_unique(&source, &path)?;
                File::open(&path).await?
            };
            inventory
                .record(name, output_file, &path, None, cancel)
                .await?;
        }
    }
    let mut protection = super::encrypted_zip::Job::new(id, passwords);
    let unpacked = !volumes.is_empty();
    #[cfg(test)]
    if unpacked {
        if let Some(signal) = BEFORE_EXTRACT.take() {
            signal.send(dir.to_owned()).unwrap();
            cancel.cancelled().await;
            return Err(policy("interrupted before archive extraction"));
        }
    }
    let mut archive_helpers = BTreeSet::new();
    let extract_start = std::time::Instant::now();
    for (key, mut parts) in volumes {
        order_volumes(&key, &mut parts)?;
        let tool = archive_tool(&cfg.processing.archive_bin, &parts[&1]);
        archive_helpers.insert(helper_label(tool));
        if tool == "monarr-archive" {
            native::extract(
                cfg,
                dir,
                &parts,
                output.path(),
                &mut inventory,
                cancel,
                &mut protection,
            )
            .await?;
            continue;
        }
        // PAR2 can restore an initially absent part after unavailable().
        // Disk-relative ZIP offsets cannot be decoded as a concatenation.
        if zip_split(&parts[&1]).is_some() {
            return Err(policy("split ZIP requires the native archive worker"));
        }
        if parts.len() > 1 && key.ends_with(".rar") {
            return Err(policy("multipart RAR requires the native archive worker"));
        }
        let archive_name = if parts.len() == 1 {
            parts[&1].clone()
        } else {
            let short_ext = key
                .rsplit('.')
                .next()
                .filter(|e| {
                    !e.is_empty() && e.len() <= 16 && e.bytes().all(|b| b.is_ascii_alphanumeric())
                })
                .unwrap_or("bin");
            let joined = format!(".combined-{:016x}.{short_ext}", rand::random::<u64>());
            let mut dest = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(dir.join(&joined))
                .await?;
            for part in parts.values() {
                let path = dir.join(part);
                let size = regular(&path).await?;
                check_space(dir, size)?;
                copy_input(&path, &mut dest, size, None, None, cancel).await?;
            }
            dest.flush().await?;
            joined
        };
        extract_external(
            cfg,
            tool,
            dir,
            &archive_name,
            output.path(),
            &mut inventory,
            cancel,
        )
        .await?;
    }
    let extract_ms = if unpacked {
        elapsed_ms(extract_start)
    } else {
        0
    };
    if !inventory.files.iter().any(|(n, _, _)| media(n)) {
        return Err(policy("no eligible media after Usenet processing"));
    }
    let staging = output
        .keep()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let parity_checked = !inputs.sets.is_empty();
    let provenance = ProcessingProvenance {
        par2_helper: parity_checked.then(|| helper_label(&cfg.processing.par2_bin)),
        archive_helpers: archive_helpers.into_iter().collect(),
        repaired,
        verify_ms,
        repair_ms,
        extract_ms,
    };
    Ok(Promotion {
        parity_checked,
        unpacked,
        provenance: Some(provenance),
        staging,
        output: format!("verified-{:016x}", rand::random::<u64>()),
        files: inventory.files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn worker_lock_excludes_other_jobs_and_orphaned_input() {
        use std::os::unix::{fs::PermissionsExt, net::UnixListener};
        let dir = tempfile::tempdir().unwrap();
        let raw = tempfile::tempdir().unwrap();
        let _listener = UnixListener::bind(dir.path().join("worker.sock")).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(lock_worker(dir.path(), raw.path()).is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let lease = lock_worker(dir.path(), raw.path()).unwrap();
        assert!(lock_worker(dir.path(), raw.path()).is_err());
        drop(lease);
        std::fs::create_dir(dir.path().join(".processing-old")).unwrap();
        assert!(lock_worker(dir.path(), raw.path()).is_err());
        assert!(lock_worker(raw.path(), raw.path()).is_err());
    }

    #[test]
    fn unsafe_members_and_colliding_volumes_are_ineligible() {
        for p in [
            "../episode.mkv",
            "a/../../b",
            "/abs",
            "x\\file",
            "C:/payload",
            "file*",
            "nested.zip",
            "folder/nested.tar.bz2",
            "folder/nested.TBZ",
            "nested.tb2",
            "nested.tbz2",
            "folder/nested.Z100",
            "folder/nested.ZIP.001",
            ".hidden/clip.mkv",
            "folder//clip.mkv",
            "clip\nname.mkv",
        ] {
            assert!(check_relative(p).is_err(), "{p}");
        }
        assert!(check_relative("Series 1/clip.S01E01.mkv").is_ok());
        assert_eq!(volume("A.part01.rar").unwrap(), ("a.part.rar".into(), 1));
        assert_eq!(volume("A.part02.rar").unwrap(), ("a.part.rar".into(), 2));
        assert_eq!(volume("A.r00").unwrap(), ("a.rar".into(), 2));
        assert_eq!(volume("A.7z.001").unwrap(), ("a.7z".into(), 1));
        for name in [
            "A.7Z",
            "A.7z.001",
            "A.7z.002",
            "A.TAR.XZ",
            "A.Tar.Bz2",
            "A.tbz",
            "A.tb2",
            "A.TBZ2",
            "A.Z01",
            "A.ZIP.002",
        ] {
            assert!(archive(name));
            assert_eq!(archive_tool("monarr-archive", name), "monarr-archive");
            assert_eq!(archive_tool("bsdtar", name), "bsdtar");
        }
    }

    #[test]
    fn split_zip_numbering_rejects_aliases_and_unrepresentable_disks() {
        for name in [
            "a.z0",
            "a.z00",
            "a.z001",
            "a.z01x",
            "a.z128",
            "a.zip.01",
            "a.zip.000",
            "a.zip.0001",
            "a.zip.129",
            "a.zip.12x",
        ] {
            assert!(archive(name) && volume(name).is_err(), "{name}");
        }
        let mut parts = BTreeMap::new();
        for i in (1..stream::MAX_VOLUMES).rev() {
            let name = format!("A.z{i:02}");
            let (key, n) = volume(&name).unwrap();
            assert_eq!(key, "a.zip");
            parts.insert(n, name);
        }
        parts.insert(volume("a.ZIP").unwrap().1, "a.ZIP".into());
        order_volumes("a.zip", &mut parts).unwrap();
        assert_eq!(parts[&100], "A.z100");
        assert_eq!(parts[&stream::MAX_VOLUMES], "a.ZIP");
        assert_eq!(volume("A.zip.128").unwrap(), ("a.zip".into(), 128));
    }

    #[tokio::test]
    async fn split_zip_holds_incomplete_sets_and_never_invokes_a_joining_reader() {
        let mut cfg = UsenetConfig::default();
        cfg.processing.archive_bin = "bsdtar".into();
        let cancel = CancellationToken::new();
        for (names, reason) in [
            (&["a.Z01", "a.zip"][..], "native archive worker"),
            (&["a.zip.001"], "native archive worker"),
            (&["a.z01", "a.zip.002"], "mixed ZIP"),
            (&["a.zip", "a.ZIP.001"], "mixed ZIP"),
            (&["a.zip.001", "a.z01"], "duplicate archive volume"),
            (&["a.zip.001", "a.zip.003"], "missing archive volume"),
            (&["a.z01", "a.z03", "a.zip"], "missing ZIP disk"),
            (&["a.z01", "b.zip"], "missing last ZIP disk"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let mut states = Vec::new();
            for &name in names {
                fs::write(root.join(name), b"raw").await.unwrap();
                states.push(FileState {
                    sanitized_name: Some(name.into()),
                    finalized: true,
                    expected_size: 3,
                    ..Default::default()
                });
            }
            assert!(unavailable(&cfg, &states).unwrap().contains("split ZIP"));
            let err = prepare(&cfg, &root, "test", &states, &cancel)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{names:?}: {err}");
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), names.len());
            for name in names {
                assert_eq!(fs::read(root.join(name)).await.unwrap(), b"raw");
            }
        }
    }

    #[tokio::test]
    async fn usenet_history_staging_rejects_same_size_substitution() {
        let temp = tempfile::tempdir().unwrap();
        let raw = temp.path().canonicalize().unwrap();
        let work = tempfile::tempdir_in(&raw).unwrap();
        let cfg = UsenetConfig::default();
        let state = FileState {
            sanitized_name: Some("part.zip".into()),
            finalized: true,
            expected_size: 4,
            digest: Some(hex::encode(Sha256::digest(b"orig"))),
            ..Default::default()
        };
        fs::write(raw.join("part.zip"), b"swap").await.unwrap();
        let err = stage_inputs(
            &cfg,
            &raw,
            work.path(),
            "test",
            &[state],
            &CancellationToken::new(),
        )
        .await
        .err()
        .expect("replaced raw file must not reach archive processing");
        assert!(err.to_string().contains("digest changed"), "{err}");
    }

    #[tokio::test]
    async fn rejects_disguised_archives_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap().join("clip.mkv");
        for data in [&b"PK\x03\x04archive"[..], b"PK00PK\x03\x04archive"] {
            fs::write(&path, data).await.unwrap();
            let err = regular(&path).await.unwrap_err();
            assert!(err.to_string().contains("disguised"));
        }
        let subtitle = path.with_file_name("clip.en.SRT");
        fs::write(&subtitle, b"7z\xbc\xaf\x27\x1c").await.unwrap();
        assert!(regular(&subtitle)
            .await
            .unwrap_err()
            .to_string()
            .contains("disguised"));
    }

    #[test]
    fn hardlink_publication_keeps_conflicting_file_and_never_clobbers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("raw.part");
        let dest = root.join("raw.zip");
        std::fs::write(&source, b"raw").unwrap();
        std::fs::write(&dest, b"existing").unwrap();
        assert!(link_exclusive(&source, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"existing");
        assert_eq!(std::fs::read(&source).unwrap(), b"raw");
        std::fs::remove_file(&dest).unwrap();
        link_exclusive(&source, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"raw");
        assert!(!source.exists());
    }

    #[tokio::test]
    async fn interrupted_publication_only_accepts_original_verified_contents() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let stage = root.join(".stage-123");
        fs::create_dir(&stage).await.unwrap();
        let file = stage.join("clip.mkv");
        fs::write(&file, b"good").await.unwrap();
        let cancel = CancellationToken::new();
        let promotion = Promotion {
            parity_checked: false,
            unpacked: false,
            provenance: None,
            staging: ".stage-123".into(),
            output: "verified-abc".into(),
            files: vec![(
                "clip.mkv".into(),
                4,
                hashes(&file, &cancel).await.unwrap().0,
            )],
        };
        // A legacy publication still replays its exact output proof. It
        // cannot assert that verification or extraction was performed.
        let mut legacy = serde_json::to_value(&promotion).unwrap();
        legacy.as_object_mut().unwrap().remove("parity_checked");
        legacy.as_object_mut().unwrap().remove("unpacked");
        let promotion: Promotion = serde_json::from_value(legacy).unwrap();
        assert!(!promotion.parity_checked && !promotion.unpacked && promotion.provenance.is_none());
        let files = promotion.finish(&root, &cancel).await.unwrap();
        let retried = promotion.finish(&root, &cancel).await.unwrap();
        assert_eq!(files[0].path, retried[0].path);
        fs::write(&files[0].path, b"evil").await.unwrap();
        assert!(promotion.finish(&root, &cancel).await.is_err());
    }

    #[tokio::test]
    async fn promotion_finish_rejects_symlink_dual_dir_and_tampered_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let stage = root.join(".stage-dual");
        let verified = root.join("verified-0123456789abcdef");
        fs::create_dir(&stage).await.unwrap();
        let file = stage.join("clip.mkv");
        fs::write(&file, b"good").await.unwrap();
        let cancel = CancellationToken::new();
        let digest = hashes(&file, &cancel).await.unwrap().0;

        // Dual existence of both staging and verified directories must fail closed.
        fs::create_dir(&verified).await.unwrap();
        let promotion = Promotion {
            parity_checked: true,
            unpacked: true,
            provenance: Some(ProcessingProvenance {
                par2_helper: Some("monarr-par2".into()),
                archive_helpers: vec!["monarr-archive".into()],
                repaired: false,
                verify_ms: 5,
                repair_ms: 0,
                extract_ms: 12,
            }),
            staging: ".stage-dual".into(),
            output: "verified-0123456789abcdef".into(),
            files: vec![("clip.mkv".into(), 4, digest.clone())],
        };
        let dual_err = promotion.finish(&root, &cancel).await.unwrap_err();
        assert!(dual_err.to_string().contains("ambiguous"), "{dual_err}");
        fs::remove_dir(&verified).await.unwrap();

        // Duplicate case-insensitive entries, zero-byte entries, and non-media-only manifests fail closed.
        let mut dup = promotion.clone();
        dup.files.push(("CLIP.MKV".into(), 4, digest.clone()));
        assert!(dup.finish(&root, &cancel).await.is_err());

        let mut zero = promotion.clone();
        zero.files = vec![("clip.mkv".into(), 0, digest.clone())];
        assert!(zero.finish(&root, &cancel).await.is_err());

        let sub = stage.join("clip.srt");
        fs::write(&sub, b"sub!").await.unwrap();
        let sub_digest = hashes(&sub, &cancel).await.unwrap().0;
        let mut non_media = promotion.clone();
        non_media.files = vec![("clip.srt".into(), 4, sub_digest)];
        assert!(non_media.finish(&root, &cancel).await.is_err());

        // Symlinked staging directory must fail closed.
        #[cfg(unix)]
        {
            let target = root.join("real-target");
            fs::create_dir(&target).await.unwrap();
            let link_stage = root.join(".stage-link");
            std::os::unix::fs::symlink(&target, &link_stage).unwrap();
            let mut linked = promotion.clone();
            linked.staging = ".stage-link".into();
            assert!(linked.finish(&root, &cancel).await.is_err());
        }

        // Valid provenance round-trips through JSON and legacy JSON defaults provenance to None.
        let encoded = serde_json::to_value(&promotion).unwrap();
        let decoded: Promotion = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.provenance, promotion.provenance);
        let published = decoded.finish(&root, &cancel).await.unwrap();
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].size_bytes, 4);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires bsdtar and platform process isolation"]
    async fn real_archive_rejects_links_quota_and_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("clip.mkv"), vec![b'x'; 16384])
            .await
            .unwrap();
        std::os::unix::fs::symlink("clip.mkv", root.join("link.mkv")).unwrap();
        let mut cfg = UsenetConfig::default();
        for (file, limit, reason) in [("link.mkv", 1_000_000, "link"), ("clip.mkv", 1024, "limit")]
        {
            assert!(std::process::Command::new("bsdtar")
                .args(["-cf", "release.zip", "--format", "zip", file])
                .current_dir(&root)
                .status()
                .unwrap()
                .success());
            let size = regular(&root.join("release.zip")).await.unwrap();
            cfg.processing.max_output_bytes = limit;
            let states = [FileState {
                sanitized_name: Some("release.zip".into()),
                expected_size: size,
                finalized: true,
                ..Default::default()
            }];
            let err = prepare(&cfg, &root, "job", &states, &CancellationToken::new())
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
            let cancel = CancellationToken::new();
            cancel.cancel();
            assert!(prepare(&cfg, &root, "job", &states, &cancel).await.is_err());
            assert!(!std::fs::read_dir(&root)
                .unwrap()
                .flatten()
                .any(|e| e.path().is_dir()));
            assert_eq!(
                std::fs::read(root.join("clip.mkv")).unwrap(),
                vec![b'x'; 16384]
            );
        }
    }

    #[test]
    fn usn10_usn19_usn20_volumes_sample_filter_and_bsdtar_sizes() {
        assert_eq!(volume("Movie.s00").unwrap(), ("movie.rar".into(), 102));
        assert_eq!(volume("Movie.y99").unwrap(), ("movie.rar".into(), 801));
        assert_eq!(volume("Movie.z01").unwrap(), ("movie.zip".into(), 1));
        assert_eq!(
            volume("Movie.part.rar").unwrap(),
            ("movie.part.rar".into(), 1)
        );
        assert_eq!(
            volume("Movie.part02.rar").unwrap(),
            ("movie.part.rar".into(), 2)
        );

        assert!(media("Sample.People.2000.mkv"));
        assert!(media("Unsampled.2021.mkv"));
        assert!(!media("Sample/movie-sample.mkv"));
        assert!(!media("movie.sample.mkv"));

        assert_eq!(
            parse_bsdtar_size(
                "-rw-r--r-- 0 alice Domain Users 12345 Dec 20 01:08 movie.mkv",
                "movie.mkv"
            ),
            Some(12345)
        );
        assert_eq!(
            parse_bsdtar_size(
                "-rw-r--r-- 0 0 0 9876 2026-12-20 01:08 my file.mkv",
                "my file.mkv"
            ),
            Some(9876)
        );
    }
}
