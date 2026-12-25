use async_trait::async_trait;
use monarr_core::config::UsenetConfig;
use monarr_core::{
    validate_secret_key, MonarrConfig, MonarrError, Result, SecretString, SecretVault,
    TransferAttemptRef, TransferBackendKind, TransferFile, TransferFilePriority, TransferInfo,
    TransferState, Zeroizing,
};
use monarr_db::Database;
use monarr_kernel::{AdmissionKind, SharedAdmissionController};
use monarr_media::{inspect_archive_manifest, ArchiveManifestSelection, TorrentArchiveProcessor};
use owned::{
    open_or_extract_owned_archive_with_passwords, ArchivePasswords, OwnedArchiveEntry,
    OwnedArchiveOrigin, OwnedArchiveOutputFile, OwnedArchiveRequest,
};
use ring::digest::{Context, SHA256};
use std::collections::BTreeMap;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

mod owned;
pub(crate) mod watch;

const DIGEST_READ_CHUNK_BYTES: usize = 64 * 1024;
const ARCHIVE_PASSWORD_SLOT: &str = "archive_password";
const ARCHIVE_PASSWORDS_SLOT: &str = "archive.passwords";

/// Vault-backed [`ArchivePasswords`] lookup reading explicit `archive_password` /
/// `archive.passwords` vault slots into zeroizing memory without accepting plaintext
/// config values or logging secret material.
pub(super) struct VaultArchivePasswords {
    db: Database,
    vault: SecretVault,
    candidates: Vec<String>,
}

impl std::fmt::Debug for VaultArchivePasswords {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultArchivePasswords")
            .field("candidate_count", &self.candidates.len())
            .finish_non_exhaustive()
    }
}

impl VaultArchivePasswords {
    pub(super) fn new(db: Database, vault: SecretVault, candidates: Vec<String>) -> Self {
        Self {
            db,
            vault,
            candidates,
        }
    }

    fn ordered_candidates(&self, runtime_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut push_unique = |raw: &str| {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_owned());
            }
        };
        push_unique(runtime_id);
        if let Some(hex_part) = runtime_id.trim().strip_prefix("watch:") {
            push_unique(hex_part);
        }
        for cand in &self.candidates {
            push_unique(cand);
            if let Some(hex_part) = cand.trim().strip_prefix("watch:") {
                push_unique(hex_part);
            }
        }
        out
    }

    async fn read_decrypted_slot(&self, slot: &str) -> Result<Option<SecretString>> {
        let Some(blob) = self.db.get_vault_secret_blob(slot).await? else {
            return Ok(None);
        };
        self.vault
            .open(slot, &blob.ciphertext, &blob.nonce)
            .map(Some)
    }
}

fn sanitize_vault_password(secret: SecretString) -> Option<SecretString> {
    let raw = secret.expose_secret();
    let trimmed = raw.trim();
    if raw.is_empty()
        || raw.len() > 1024
        || trimmed.is_empty()
        || trimmed.starts_with("${secret:")
        || trimmed == "[REDACTED]"
    {
        return None;
    }
    Some(secret)
}

#[async_trait]
impl ArchivePasswords for VaultArchivePasswords {
    async fn for_native_job(&self, id: &str) -> Result<Option<SecretString>> {
        let ordered = self.ordered_candidates(id);

        // 1. Prefer explicit per-binding / per-attempt vault slots.
        for cand in &ordered {
            for prefix in ["archive.passwords.", "archive_password."] {
                let candidate_slot = format!("{prefix}{cand}");
                if let Ok(slot) = validate_secret_key(&candidate_slot) {
                    if let Some(secret) = self.read_decrypted_slot(&slot).await? {
                        let opened = Zeroizing::new(secret.expose_secret().to_owned());
                        if opened.trim().starts_with('{') {
                            return Err(policy(
                                "per-job archive password vault slot must not contain JSON",
                            ));
                        }
                        if let Some(valid) = sanitize_vault_password(secret) {
                            return Ok(Some(valid));
                        }
                    }
                }
            }
        }

        // 2. Check explicit `archive.passwords` / `archive_password` vault slots
        //    (supporting either a JSON lookup map keyed by explicit binding/hash
        //    or an explicit single-slot password string).
        for slot in [ARCHIVE_PASSWORDS_SLOT, ARCHIVE_PASSWORD_SLOT] {
            let Some(secret) = self.read_decrypted_slot(slot).await? else {
                continue;
            };
            let opened = Zeroizing::new(secret.expose_secret().to_owned());
            let trimmed = opened.trim();
            if trimmed.starts_with('{') {
                let map: BTreeMap<String, SecretString> = serde_json::from_str(trimmed)
                    .map_err(|_| policy("invalid JSON map in archive password vault slot"))?;
                for cand in &ordered {
                    if let Some(matched) = map.get(cand).or_else(|| {
                        map.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(cand))
                            .map(|(_, v)| v)
                    }) {
                        if let Some(valid) = sanitize_vault_password(matched.clone()) {
                            return Ok(Some(valid));
                        }
                    }
                }
                continue;
            }
            if let Some(valid) = sanitize_vault_password(secret) {
                return Ok(Some(valid));
            }
        }

        Ok(None)
    }
}

/// Runtime adapter bridging `monarr_media::TorrentArchiveProcessor` to
/// [`owned::open_or_extract_owned_archive_with_passwords`] (backed directly by
/// `monarr-archive`) under shared kernel admission, optional encrypted vault lookup,
/// and daemon cancellation without requiring `monarr-usenet`.
pub(super) struct RuntimeTorrentArchiveProcessor {
    usenet_cfg: UsenetConfig,
    scratch_root: Option<PathBuf>,
    download_roots: Vec<PathBuf>,
    media_roots: Vec<PathBuf>,
    staging_dir: PathBuf,
    admission: SharedAdmissionController,
    root_cancel: CancellationToken,
    vault_store: Option<(Database, SecretVault)>,
}

impl RuntimeTorrentArchiveProcessor {
    pub(super) fn new(
        cfg: &MonarrConfig,
        admission: SharedAdmissionController,
        root_cancel: CancellationToken,
    ) -> Self {
        let mut media_roots = Vec::new();
        for p in cfg
            .storage
            .media_roots
            .iter()
            .chain(cfg.media.discovery_roots.iter())
            .chain([
                &cfg.media.tv_root,
                &cfg.media.movie_root,
                &cfg.media.music_root,
                &cfg.media.book_root,
            ])
        {
            if !p.as_os_str().is_empty() && !media_roots.contains(p) {
                media_roots.push(p.clone());
            }
        }
        let mut usenet_cfg = cfg.usenet.clone();
        // MEDIUM-SYS-1: Decouple BitTorrent owned archive extraction from disabled Usenet
        // defaults (`usenet.processing.enabled = false`, `archive_bin = "bsdtar"`). When
        // `media.torrent_archive_root` is configured, enable native `monarr-archive`
        // extraction by default unless a non-default external binary was explicitly requested.
        if cfg.media.torrent_archive_root.is_some() {
            usenet_cfg.processing.enabled = true;
            let trimmed_bin = usenet_cfg.processing.archive_bin.trim();
            if trimmed_bin.is_empty() || trimmed_bin == "bsdtar" {
                usenet_cfg.processing.archive_bin = "monarr-archive".to_string();
            }
        }
        Self {
            usenet_cfg,
            scratch_root: cfg.media.torrent_archive_root.clone(),
            download_roots: cfg.storage.download_roots.clone(),
            media_roots,
            staging_dir: cfg.storage.staging_dir.clone(),
            admission,
            root_cancel,
            vault_store: None,
        }
    }

    pub(super) fn with_vault(mut self, db: Database, vault: SecretVault) -> Self {
        self.vault_store = Some((db, vault));
        self
    }

    fn vault_passwords(&self, candidates: Vec<String>) -> Option<Arc<dyn ArchivePasswords>> {
        self.vault_store.as_ref().map(|(db, vault)| {
            Arc::new(VaultArchivePasswords::new(
                db.clone(),
                vault.clone(),
                candidates,
            )) as Arc<dyn ArchivePasswords>
        })
    }
}

#[async_trait]
impl TorrentArchiveProcessor for RuntimeTorrentArchiveProcessor {
    async fn extract(
        &self,
        binding_id: &str,
        attempt: &TransferAttemptRef,
        info: &TransferInfo,
    ) -> Result<Vec<TransferFile>> {
        if self.root_cancel.is_cancelled() {
            return Err(policy("torrent archive processing cancelled"));
        }
        if !self.usenet_cfg.processing.enabled {
            return Err(policy("owned archive processing is disabled"));
        }
        if self.usenet_cfg.processing.archive_bin != "monarr-archive" {
            return Err(policy(
                "owned archive processing requires native monarr-archive without external fallback",
            ));
        }

        validate_attempt_and_info(binding_id, attempt, info)?;
        if info.save_path.as_os_str().is_empty() {
            return Err(policy("torrent save_path is empty"));
        }
        let (source_root, scratch_root) = resolve_and_validate_roots(
            &info.save_path,
            self.scratch_root.as_deref(),
            &self.download_roots,
            &self.media_roots,
            &self.staging_dir,
            &self.usenet_cfg,
        )?;

        let chosen_files = validate_archive_set(
            &info.files,
            self.usenet_cfg.processing.max_files,
            self.usenet_cfg.processing.max_output_bytes,
        )?;

        let _permit = tokio::select! {
            biased;
            _ = self.root_cancel.cancelled() => {
                return Err(policy("torrent archive processing cancelled"));
            }
            res = self.admission.acquire(AdmissionKind::UsenetProcessing) => res?,
        };

        let entries = compute_verified_entries_off_tokio(
            source_root.clone(),
            chosen_files,
            self.root_cancel.clone(),
        )
        .await?;

        let composite_id = composite_binding_id(binding_id, attempt);
        let passwords = self.vault_passwords(vec![
            composite_id.clone(),
            attempt.job_id.trim().to_owned(),
            attempt.info_hash.trim().to_ascii_lowercase(),
            binding_id.trim().to_owned(),
        ]);

        let request = OwnedArchiveRequest {
            binding_id: composite_id,
            origin: OwnedArchiveOrigin::Torrent {
                complete: true,
                owned: true,
            },
            source_root,
            scratch_root,
            entries,
        };

        let outputs = open_or_extract_owned_archive_with_passwords(
            &self.usenet_cfg,
            &request,
            passwords.as_deref(),
            &self.root_cancel,
        )
        .await?;
        convert_outputs_to_transfer_files(&info.files, outputs)
    }
}

fn policy(reason: &str) -> MonarrError {
    MonarrError::Policy(reason.into())
}

fn has_traversal_components(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}

fn paths_alias(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn validate_canonical_dir(path: &Path, label: &str) -> Result<PathBuf> {
    if !path.is_absolute() || has_traversal_components(path) {
        return Err(policy(&format!(
            "torrent archive {label} must be a canonical absolute path"
        )));
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(policy(&format!(
            "torrent archive {label} must be a real directory"
        )));
    }
    let canon = path.canonicalize()?;
    if canon != path {
        return Err(policy(&format!(
            "torrent archive {label} must not traverse symlinks"
        )));
    }
    Ok(canon)
}

fn check_private_dir_permissions(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    let uid = rustix::process::geteuid().as_raw();
    if meta.uid() != uid || (meta.mode() & 0o077) != 0 {
        return Err(policy(
            "torrent archive scratch root must be owned by current user with 0700 permissions",
        ));
    }
    Ok(())
}

fn ensure_disjoint_from_archive_roots(
    source_root: &Path,
    scratch_root: &Path,
    other: &Path,
    label: &str,
) -> Result<()> {
    let norm = normalize_with_existing_prefix(other)?;
    if paths_alias(scratch_root, &norm) {
        return Err(policy(&format!(
            "torrent archive scratch_root must be disjoint from {label}"
        )));
    }
    if paths_alias(source_root, &norm) {
        return Err(policy(&format!(
            "torrent archive source_root must be disjoint from {label}"
        )));
    }
    Ok(())
}

fn resolve_and_validate_roots(
    mapped_save_path: &Path,
    configured_scratch_root: Option<&Path>,
    download_roots: &[PathBuf],
    media_roots: &[PathBuf],
    staging_dir: &Path,
    usenet_cfg: &UsenetConfig,
) -> Result<(PathBuf, PathBuf)> {
    let source_root = validate_canonical_dir(mapped_save_path, "source_root")?;
    let raw_scratch = configured_scratch_root
        .ok_or_else(|| policy("media.torrent_archive_root is not configured"))?;
    let scratch_root = validate_canonical_dir(raw_scratch, "scratch_root")?;
    check_private_dir_permissions(&scratch_root)?;

    let mut matched_scratch_root = false;
    let mut matched_source_root = false;
    for root in download_roots {
        if root.as_os_str().is_empty() {
            continue;
        }
        if let Ok(canon) = validate_canonical_dir(root, "download_root") {
            if canon == scratch_root {
                matched_scratch_root = true;
            } else if source_root.starts_with(&canon) {
                matched_source_root = true;
            }
        }
    }
    if !matched_scratch_root {
        return Err(policy(
            "torrent_archive_root must be an explicitly configured storage.download_roots entry",
        ));
    }
    if !matched_source_root {
        return Err(policy(
            "torrent archive source_root must be within a distinct explicitly configured storage.download_roots entry",
        ));
    }

    if paths_alias(&scratch_root, &source_root) {
        return Err(policy(
            "torrent archive scratch_root must be disjoint from source_root",
        ));
    }

    if !staging_dir.as_os_str().is_empty() {
        ensure_disjoint_from_archive_roots(
            &source_root,
            &scratch_root,
            staging_dir,
            "storage.staging_dir",
        )?;
    }

    if !usenet_cfg.download_dir.as_os_str().is_empty() {
        ensure_disjoint_from_archive_roots(
            &source_root,
            &scratch_root,
            &usenet_cfg.download_dir,
            "usenet.download_dir",
        )?;
    }

    if let Some(worker_dir) = usenet_cfg.processing.worker_dir.as_deref() {
        if !worker_dir.as_os_str().is_empty() {
            ensure_disjoint_from_archive_roots(
                &source_root,
                &scratch_root,
                worker_dir,
                "usenet worker_dir",
            )?;
        }
    }

    for media_root in media_roots {
        if media_root.as_os_str().is_empty() {
            continue;
        }
        ensure_disjoint_from_archive_roots(&source_root, &scratch_root, media_root, "media roots")?;
    }

    Ok((source_root, scratch_root))
}

fn normalize_with_existing_prefix(path: &Path) -> Result<PathBuf> {
    if has_traversal_components(path) {
        return Err(policy("configured root must not contain traversal"));
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut existing = abs.as_path();
    let mut suffix = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut resolved = if existing.exists() {
        existing.canonicalize()?
    } else {
        existing.to_path_buf()
    };
    for seg in suffix.into_iter().rev() {
        resolved.push(seg);
    }
    Ok(resolved)
}

fn is_supported_torrent_backend(kind: TransferBackendKind) -> bool {
    matches!(
        kind,
        TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
    )
}

fn validate_attempt_and_info(
    binding_id: &str,
    attempt: &TransferAttemptRef,
    info: &TransferInfo,
) -> Result<()> {
    if binding_id.trim().is_empty() {
        return Err(policy("torrent archive requires non-empty binding_id"));
    }
    if attempt.job_id.trim().is_empty()
        || attempt.instance_id.trim().is_empty()
        || attempt.info_hash.trim().is_empty()
    {
        return Err(policy("torrent archive requires complete attempt identity"));
    }
    if !is_supported_torrent_backend(attempt.driver) || info.backend != attempt.driver {
        return Err(policy("torrent archive requires matching torrent backend"));
    }
    if info.instance_id.trim().is_empty()
        || !info
            .instance_id
            .trim()
            .eq_ignore_ascii_case(attempt.instance_id.trim())
    {
        return Err(policy("torrent archive instance_id mismatch"));
    }
    if info.info_hash.trim().is_empty()
        || !info
            .info_hash
            .trim()
            .eq_ignore_ascii_case(attempt.info_hash.trim())
    {
        return Err(policy("torrent archive info_hash mismatch"));
    }

    let expected_marker = format!("monarr-{}", attempt.job_id.trim());
    let has_expected_marker = info.tags.iter().any(|t| t.trim() == expected_marker);
    if !has_expected_marker {
        return Err(policy("torrent missing accepted attempt ownership marker"));
    }
    let has_conflicting_marker = info.tags.iter().any(|t| {
        let trimmed = t.trim();
        trimmed
            .get(.."monarr-".len())
            .is_some_and(|p| p.eq_ignore_ascii_case("monarr-"))
            && trimmed != expected_marker
    });
    if has_conflicting_marker {
        return Err(policy("torrent has conflicting monarr ownership markers"));
    }

    if !matches!(
        info.state,
        TransferState::Completed | TransferState::Seeding
    ) {
        return Err(policy("torrent is not in a completed state"));
    }
    if !info.progress.is_finite() || info.progress < 1.0 - f64::EPSILON {
        return Err(policy("torrent progress is incomplete"));
    }
    if info.amount_left.is_some_and(|left| left > 0) {
        return Err(policy("torrent still has remaining bytes"));
    }
    if let (Some(have), Some(num)) = (info.pieces_have, info.pieces_num) {
        if num == 0 || have < num {
            return Err(policy("torrent pieces are incomplete or unverified"));
        }
    }

    Ok(())
}

fn validate_archive_set(
    files: &[TransferFile],
    max_files: usize,
    max_output_bytes: u64,
) -> Result<Vec<&TransferFile>> {
    if files.is_empty() {
        return Err(policy("torrent contains no files"));
    }

    let chosen = match inspect_archive_manifest(files) {
        ArchiveManifestSelection::Ready(chosen) => chosen,
        ArchiveManifestSelection::NotArchive => {
            return Err(policy("torrent contains no supported archive files"));
        }
        ArchiveManifestSelection::Refuse { reason } => {
            return Err(policy(reason));
        }
    };

    if chosen.is_empty() || chosen.len() > max_files {
        return Err(policy(
            "selected archive entry count outside processing limits",
        ));
    }

    let mut total_bytes = 0u64;
    for file in &chosen {
        total_bytes = total_bytes
            .checked_add(file.size_bytes)
            .ok_or_else(|| policy("selected archive byte size overflow"))?;
        if total_bytes > max_output_bytes {
            return Err(policy("selected archive input exceeds output byte limit"));
        }
    }

    Ok(chosen)
}

async fn compute_verified_entries_off_tokio(
    source_root: PathBuf,
    files: Vec<&TransferFile>,
    cancel: CancellationToken,
) -> Result<Vec<OwnedArchiveEntry>> {
    let specs: Vec<(String, PathBuf, u64)> = files
        .into_iter()
        .map(|f| {
            let name = f
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| policy("torrent file entry missing valid UTF-8 filename"))?
                .to_owned();
            Ok((name, f.path.clone(), f.size_bytes))
        })
        .collect::<Result<Vec<_>>>()?;

    tokio::task::spawn_blocking(move || -> Result<Vec<OwnedArchiveEntry>> {
        let mut entries = Vec::with_capacity(specs.len());
        let mut buf = vec![0u8; DIGEST_READ_CHUNK_BYTES];

        for (name, rel_or_abs, expected_size) in specs {
            if cancel.is_cancelled() {
                return Err(policy("torrent archive digest cancelled"));
            }
            if has_traversal_components(&rel_or_abs) {
                return Err(policy("torrent archive entry path contains traversal"));
            }
            let resolved = if rel_or_abs.is_relative() {
                source_root.join(&rel_or_abs)
            } else {
                rel_or_abs
            };
            if !resolved.starts_with(&source_root) || resolved == source_root {
                return Err(policy("torrent archive entry path escapes source_root"));
            }

            let link_meta = std::fs::symlink_metadata(&resolved)?;
            if !link_meta.is_file() {
                return Err(policy("torrent archive entry is not a regular file"));
            }
            let canon = resolved.canonicalize()?;
            if canon != resolved || !canon.starts_with(&source_root) {
                return Err(policy("torrent archive entry traverses a symlink"));
            }

            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(
                    (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
                )
                .open(&canon)?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.len() != expected_size {
                return Err(policy("torrent archive entry size or type changed"));
            }

            let expected_dev = meta.dev();
            let expected_ino = meta.ino();

            let mut limited = file.take(expected_size.saturating_add(1));
            let mut sha = Context::new(&SHA256);
            let mut total_read = 0u64;
            loop {
                if cancel.is_cancelled() {
                    return Err(policy("torrent archive digest cancelled"));
                }
                let n = limited.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                sha.update(&buf[..n]);
                total_read = total_read
                    .checked_add(n as u64)
                    .ok_or_else(|| policy("torrent archive digest size overflow"))?;
            }
            if total_read != expected_size {
                return Err(policy("torrent archive entry size changed during read"));
            }

            entries.push(OwnedArchiveEntry {
                name,
                path: canon,
                expected_dev,
                expected_ino,
                expected_size,
                expected_sha256: hex::encode(sha.finish().as_ref()),
                complete: true,
            });
        }

        Ok(entries)
    })
    .await
    .map_err(|err| MonarrError::Internal(format!("torrent archive digest task failed: {err}")))?
}

fn composite_binding_id(binding_id: &str, attempt: &TransferAttemptRef) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(b"monarr:owned_archive:binding:v1\0");
    let driver = attempt.driver.to_string();
    let instance = attempt.instance_id.trim().to_ascii_lowercase();
    let generation = attempt.generation.to_string();
    let info_hash = attempt.info_hash.trim().to_ascii_lowercase();
    for field in [
        binding_id.trim(),
        driver.as_str(),
        attempt.job_id.trim(),
        instance.as_str(),
        generation.as_str(),
        info_hash.as_str(),
    ] {
        let bytes = field.as_bytes();
        ctx.update(&(bytes.len() as u64).to_be_bytes());
        ctx.update(bytes);
    }
    format!("torrent-archive-{}", hex::encode(ctx.finish().as_ref()))
}

fn convert_outputs_to_transfer_files(
    raw_files: &[TransferFile],
    mut outputs: Vec<OwnedArchiveOutputFile>,
) -> Result<Vec<TransferFile>> {
    if outputs.is_empty() {
        return Err(policy("owned archive produced no verified output files"));
    }
    outputs.sort_by(|a, b| {
        a.relative_path
            .cmp(&b.relative_path)
            .then_with(|| a.path.cmp(&b.path))
    });
    let start_index = raw_files
        .iter()
        .map(|f| f.index)
        .max()
        .and_then(|m| m.checked_add(1))
        .ok_or_else(|| policy("transfer file index overflow"))?;

    let mut converted = Vec::with_capacity(outputs.len());
    for (offset, out) in outputs.into_iter().enumerate() {
        let index = start_index
            .checked_add(offset)
            .ok_or_else(|| policy("transfer file index overflow"))?;
        converted.push(TransferFile {
            index,
            path: out.path,
            size_bytes: out.size_bytes,
            verified_bytes: out.size_bytes,
            progress: 1.0,
            priority: TransferFilePriority::Normal,
        });
    }
    Ok(converted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_attempt() -> TransferAttemptRef {
        TransferAttemptRef {
            job_id: "job-123".into(),
            generation: 2,
            instance_id: "qbit-main".into(),
            driver: TransferBackendKind::Qbittorrent,
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
        }
    }

    fn make_info(attempt: &TransferAttemptRef) -> TransferInfo {
        TransferInfo {
            id: attempt.info_hash.clone(),
            info_hash: attempt.info_hash.clone(),
            name: "Release.Pack".into(),
            backend: attempt.driver,
            instance_id: attempt.instance_id.clone(),
            state: TransferState::Seeding,
            tags: vec![format!("monarr-{}", attempt.job_id)],
            save_path: PathBuf::from("/downloads/seeds"),
            total_bytes: 1024,
            downloaded_bytes: 1024,
            progress: 1.0,
            amount_left: Some(0),
            ..Default::default()
        }
    }

    fn tf(
        index: usize,
        name: &str,
        size_bytes: u64,
        priority: TransferFilePriority,
    ) -> TransferFile {
        TransferFile {
            index,
            path: PathBuf::from(name),
            size_bytes,
            verified_bytes: size_bytes,
            progress: 1.0,
            priority,
        }
    }

    #[test]
    fn attempt_and_info_validation_requires_exact_live_match_and_marker() {
        let attempt = make_attempt();
        let valid = make_info(&attempt);
        assert!(validate_attempt_and_info("binding-1", &attempt, &valid).is_ok());

        let mut wrong_backend = valid.clone();
        wrong_backend.backend = TransferBackendKind::Usenet;
        assert!(validate_attempt_and_info("binding-1", &attempt, &wrong_backend).is_err());

        let mut usenet_attempt = attempt.clone();
        usenet_attempt.driver = TransferBackendKind::Usenet;
        assert!(validate_attempt_and_info("binding-1", &usenet_attempt, &wrong_backend).is_err());

        let mut wrong_instance = valid.clone();
        wrong_instance.instance_id = "qbit-other".into();
        assert!(validate_attempt_and_info("binding-1", &attempt, &wrong_instance).is_err());

        let mut missing_marker = valid.clone();
        missing_marker.tags.clear();
        assert!(validate_attempt_and_info("binding-1", &attempt, &missing_marker).is_err());

        let mut conflicting_marker = valid.clone();
        conflicting_marker.tags.push("monarr-other-job".into());
        assert!(validate_attempt_and_info("binding-1", &attempt, &conflicting_marker).is_err());

        let mut incomplete = valid.clone();
        incomplete.progress = 0.99;
        assert!(validate_attempt_and_info("binding-1", &attempt, &incomplete).is_err());
    }

    #[test]
    fn archive_set_validation_rejects_mixed_raw_media_excluded_parts_and_missing_volumes() {
        let valid_split = vec![
            tf(0, "pack.z01", 100, TransferFilePriority::Normal),
            tf(1, "pack.zip", 100, TransferFilePriority::Normal),
        ];
        assert_eq!(
            validate_archive_set(&valid_split, 16, 10_000)
                .unwrap()
                .len(),
            2
        );

        let mixed_raw = vec![
            tf(0, "pack.zip", 100, TransferFilePriority::Normal),
            tf(1, "movie.mkv", 100, TransferFilePriority::Normal),
        ];
        assert!(validate_archive_set(&mixed_raw, 16, 10_000).is_err());

        let excluded_part = vec![
            tf(0, "pack.rar", 100, TransferFilePriority::Normal),
            tf(1, "pack.r00", 100, TransferFilePriority::DoNotDownload),
        ];
        assert!(validate_archive_set(&excluded_part, 16, 10_000).is_err());

        let excluded_z01 = vec![
            tf(0, "pack.zip", 100, TransferFilePriority::Normal),
            tf(1, "pack.z01", 100, TransferFilePriority::DoNotDownload),
        ];
        assert!(validate_archive_set(&excluded_z01, 16, 10_000).is_err());

        let unrelated_selected = vec![
            tf(0, "pack.zip", 100, TransferFilePriority::Normal),
            tf(1, "pack.nfo", 100, TransferFilePriority::Normal),
        ];
        assert!(validate_archive_set(&unrelated_selected, 16, 10_000).is_err());

        let missing_volume = vec![
            tf(0, "pack.part1.rar", 100, TransferFilePriority::Normal),
            tf(1, "pack.part3.rar", 100, TransferFilePriority::Normal),
        ];
        assert!(validate_archive_set(&missing_volume, 16, 10_000).is_err());

        assert!(validate_archive_set(&valid_split, 1, 10_000).is_err());
        assert!(validate_archive_set(&valid_split, 16, 150).is_err());
    }

    #[test]
    fn composite_binding_id_is_stable_and_unambiguous() {
        let a1 = make_attempt();
        let mut a2 = make_attempt();
        a2.generation = 3;
        assert_eq!(
            composite_binding_id("b1", &a1),
            composite_binding_id("b1", &a1)
        );
        assert_ne!(
            composite_binding_id("b1", &a1),
            composite_binding_id("b1", &a2)
        );
        assert_ne!(
            composite_binding_id("ab", &a1),
            composite_binding_id(
                "a",
                &TransferAttemptRef {
                    job_id: format!("b{}", a1.job_id),
                    ..a1.clone()
                }
            )
        );
    }

    #[test]
    fn root_validation_enforces_private_configured_disjoint_scratch_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let src = root.join("seeds");
        let src_child = src.join("release");
        let scratch = root.join("scratch");
        let media = root.join("media");
        let staging = root.join("staging");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&src_child).unwrap();
        std::fs::create_dir(&scratch).unwrap();
        std::fs::create_dir(&media).unwrap();
        std::fs::create_dir(&staging).unwrap();
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700)).unwrap();

        let usenet_cfg = UsenetConfig {
            download_dir: root.join("usenet"),
            ..Default::default()
        };

        // Positive: explicit valid source grant + scratch grant
        assert!(resolve_and_validate_roots(
            &src,
            Some(&scratch),
            &[src.clone(), scratch.clone()],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_ok());

        // Positive: strict descendant of explicit valid source grant
        assert!(resolve_and_validate_roots(
            &src_child,
            Some(&scratch),
            &[src.clone(), scratch.clone()],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_ok());

        // Denied control: scratch grant only (no source grant)
        assert!(resolve_and_validate_roots(
            &src,
            Some(&scratch),
            std::slice::from_ref(&scratch),
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Not in download_roots
        assert!(resolve_and_validate_roots(
            &src,
            Some(&scratch),
            &[root.join("other")],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Aliases media_root
        assert!(resolve_and_validate_roots(
            &src,
            Some(&scratch),
            &[src.clone(), scratch.clone()],
            std::slice::from_ref(&scratch),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Non-0700 permissions
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(resolve_and_validate_roots(
            &src,
            Some(&scratch),
            &[src.clone(), scratch.clone()],
            &[media],
            &staging,
            &usenet_cfg,
        )
        .is_err());
    }

    #[test]
    fn root_validation_rejects_overlapping_or_symlinked_source_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let src = root.join("seeds");
        let scratch = root.join("scratch");
        let media = root.join("media");
        let staging = root.join("staging");
        let worker = root.join("worker");
        let usenet_dl = root.join("usenet");
        let nested_in_scratch = scratch.join("nested_src");
        let symlink_src = root.join("symlink_src");

        for dir in [
            &src,
            &scratch,
            &media,
            &staging,
            &worker,
            &usenet_dl,
            &nested_in_scratch,
        ] {
            std::fs::create_dir(dir).unwrap();
        }
        std::os::unix::fs::symlink(&src, &symlink_src).unwrap();
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut usenet_cfg = UsenetConfig {
            download_dir: usenet_dl.clone(),
            ..Default::default()
        };
        usenet_cfg.processing.worker_dir = Some(worker.clone());

        // Source overlapping media_roots
        assert!(resolve_and_validate_roots(
            &media,
            Some(&scratch),
            &[media.clone(), scratch.clone()],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Source overlapping staging_dir
        assert!(resolve_and_validate_roots(
            &staging,
            Some(&scratch),
            &[staging.clone(), scratch.clone()],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Source overlapping usenet worker_dir
        assert!(resolve_and_validate_roots(
            &worker,
            Some(&scratch),
            &[worker.clone(), scratch.clone()],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Source overlapping usenet.download_dir
        assert!(resolve_and_validate_roots(
            &usenet_dl,
            Some(&scratch),
            &[usenet_dl.clone(), scratch.clone()],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Nested source inside scratch
        assert!(resolve_and_validate_roots(
            &nested_in_scratch,
            Some(&scratch),
            &[nested_in_scratch.clone(), scratch.clone()],
            std::slice::from_ref(&media),
            &staging,
            &usenet_cfg,
        )
        .is_err());

        // Symlinked source_root
        assert!(resolve_and_validate_roots(
            &symlink_src,
            Some(&scratch),
            &[src, scratch.clone()],
            &[media],
            &staging,
            &usenet_cfg,
        )
        .is_err());
    }

    #[test]
    fn output_conversion_assigns_distinct_indexes_above_max_raw_index() {
        let raw = vec![
            tf(0, "a.rar", 10, TransferFilePriority::Normal),
            tf(4, "a.r00", 10, TransferFilePriority::Normal),
        ];
        let outputs = vec![
            OwnedArchiveOutputFile {
                relative_path: "b.mkv".into(),
                path: PathBuf::from("/scratch/out/b.mkv"),
                size_bytes: 200,
                sha256: "a".repeat(64),
            },
            OwnedArchiveOutputFile {
                relative_path: "a.mkv".into(),
                path: PathBuf::from("/scratch/out/a.mkv"),
                size_bytes: 100,
                sha256: "b".repeat(64),
            },
        ];
        let converted = convert_outputs_to_transfer_files(&raw, outputs).unwrap();
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0].index, 5);
        assert_eq!(converted[0].size_bytes, 100);
        assert_eq!(converted[0].verified_bytes, 100);
        assert_eq!(converted[1].index, 6);
        assert_eq!(converted[1].size_bytes, 200);
        assert_eq!(converted[1].verified_bytes, 200);
    }

    #[tokio::test]
    async fn vault_archive_passwords_resolves_explicit_slots_and_rejects_placeholders() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let db = Database::open(&root.join("monarr.db")).unwrap();
        let vault = SecretVault::from_raw_key([0x42; 32]);

        let mut cfg = MonarrConfig::default();
        cfg.usenet.processing.enabled = true;
        cfg.usenet.processing.encrypted_zip = true;
        cfg.usenet.processing.archive_bin = "monarr-archive".into();
        let admission =
            SharedAdmissionController::new(&monarr_kernel::ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();

        // Without vault attached, lookup is None (fail-closed).
        let proc_no_vault =
            RuntimeTorrentArchiveProcessor::new(&cfg, admission.clone(), cancel.clone());
        assert!(proc_no_vault
            .vault_passwords(vec!["job-1".into()])
            .is_none());

        let proc = RuntimeTorrentArchiveProcessor::new(&cfg, admission, cancel)
            .with_vault(db.clone(), vault.clone());

        // Missing vault slot returns Ok(None).
        let lookup = proc
            .vault_passwords(vec![
                "job-1".into(),
                "0123456789abcdef0123456789abcdef01234567".into(),
            ])
            .unwrap();
        assert!(lookup.for_native_job("binding-1").await.unwrap().is_none());

        // Placeholder values inside vault are rejected fail-closed.
        let (ct_ph, n_ph) = vault
            .seal("archive_password", "${secret:other.slot}")
            .unwrap();
        db.upsert_vault_secret("archive_password", &ct_ph, &n_ph, "test", "••••")
            .await
            .unwrap();
        assert!(lookup.for_native_job("binding-1").await.unwrap().is_none());

        // Explicit archive_password fallback resolves with spaces intact.
        let (ct_fb, n_fb) = vault.seal("archive_password", " fallback pw ").unwrap();
        db.upsert_vault_secret("archive_password", &ct_fb, &n_fb, "test", "••••")
            .await
            .unwrap();
        let resolved_fb = lookup
            .for_native_job("binding-1")
            .await
            .unwrap()
            .expect("expected archive_password fallback");
        assert_eq!(resolved_fb.expose_secret(), " fallback pw ");
        assert!(!format!("{resolved_fb:?}").contains("fallback"));

        // Explicit JSON map in archive.passwords matches candidate key case-insensitively.
        let (ct_map, n_map) = vault
            .seal(
                "archive.passwords",
                r#"{"0123456789ABCDEF0123456789ABCDEF01234567":"map-pw"}"#,
            )
            .unwrap();
        db.upsert_vault_secret("archive.passwords", &ct_map, &n_map, "test", "••••")
            .await
            .unwrap();
        let resolved_map = lookup
            .for_native_job("binding-1")
            .await
            .unwrap()
            .expect("expected archive.passwords map match");
        assert_eq!(resolved_map.expose_secret(), "map-pw");

        // Per-job explicit slot takes precedence over archive.passwords map.
        let (ct_job, n_job) = vault
            .seal("archive.passwords.job-1", "job-specific-pw")
            .unwrap();
        db.upsert_vault_secret("archive.passwords.job-1", &ct_job, &n_job, "test", "••••")
            .await
            .unwrap();
        let resolved_job = lookup
            .for_native_job("binding-1")
            .await
            .unwrap()
            .expect("expected per-job slot");
        assert_eq!(resolved_job.expose_secret(), "job-specific-pw");
    }

    #[tokio::test]
    async fn torrent_archive_extracts_and_replays_receipt_without_usenet_compiled() {
        use std::io::Write;
        use std::os::unix::net::{UnixListener, UnixStream};

        const CHILD_ENV: &str = "MONARR_TEST_TORRENT_ARCHIVE_CHILD_SOCK";
        const CHILD_ARGS_ENV: &str = "MONARR_TEST_TORRENT_ARCHIVE_CHILD_ARGS";
        if let Ok(sock_path) = std::env::var(CHILD_ENV) {
            let args_json = std::env::var(CHILD_ARGS_ENV).expect("child args json");
            let args: Vec<String> = serde_json::from_str(&args_json).expect("decode child args");
            let mut stream = UnixStream::connect(&sock_path).expect("connect child pipe");
            let mut keys = Vec::new();
            std::io::Read::read_to_end(&mut stream, &mut keys).expect("read child keys");
            let cursor = std::io::Cursor::new(keys);
            if let Err(err) = monarr_archive::archive_worker_with_io(&args, cursor, &mut stream) {
                eprintln!("archive_worker_with_io failed: {err:#}");
                std::process::exit(1);
            }
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dl_root = root.join("downloads");
        let seed_dir = dl_root.join("release-w14-unique-pack");
        let scratch_root = root.join("torrent-archive-scratch");
        let worker_dir = root.join("archive-worker");
        let media_root = root.join("tv");
        let staging_dir = root.join("staging");
        for dir in [
            &dl_root,
            &seed_dir,
            &scratch_root,
            &worker_dir,
            &media_root,
            &staging_dir,
        ] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        // Distinct W14-only fixture bytes (never overlapping W12 media inputs).
        let payload = b"W14-DECOUPLED-ARCHIVE-VIDEO-STREAM-PAYLOAD-BYTES-0001";
        let tar_path = seed_dir.join("W14.Decoupled.Show.S01E03.tar");
        {
            let file_name = "W14.Decoupled.Show.S01E03.1080p.mkv";
            let mut header = [0u8; 512];
            header[..file_name.len()].copy_from_slice(file_name.as_bytes());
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

            let mut tar_bytes = Vec::new();
            tar_bytes.extend_from_slice(&header);
            tar_bytes.extend_from_slice(payload);
            let rem = payload.len() % 512;
            if rem != 0 {
                tar_bytes.extend(vec![0u8; 512 - rem]);
            }
            tar_bytes.extend(vec![0u8; 1024]);
            std::fs::write(&tar_path, tar_bytes).unwrap();
        }
        let seed_bytes_before = std::fs::read(&tar_path).unwrap();
        let seed_meta = std::fs::symlink_metadata(&tar_path).unwrap();

        // Real worker.sock spawning `current_exe()` into this test child mode inside `.processing-*`.
        let sock_path = worker_dir.join("worker.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let stop = CancellationToken::new();
        let stop_server = stop.clone();
        let worker_dir_srv = worker_dir.clone();
        let exe = std::env::current_exe().unwrap();
        let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let invocations_srv = Arc::clone(&invocations);

        let server_task = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
            loop {
                let (mut stream, _) = tokio::select! {
                    _ = stop_server.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok(pair) => pair,
                        Err(_) => break,
                    },
                };
                invocations_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let worker_dir_req = worker_dir_srv.clone();
                let exe_req = exe.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.split();
                    let mut reader = BufReader::new(read_half);
                    let mut header_line = String::new();
                    reader.read_line(&mut header_line).await.unwrap();
                    let req: serde_json::Value = serde_json::from_str(header_line.trim()).unwrap();
                    let dir_name = req["dir"].as_str().unwrap().to_owned();
                    let args: Vec<String> = req["args"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_owned())
                        .collect();
                    let key_len = req.get("key_len").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let mut keys = vec![0u8; key_len];
                    if key_len > 0 {
                        reader.read_exact(&mut keys).await.unwrap();
                    }

                    let pipe_dir = tempfile::tempdir_in(&worker_dir_req).unwrap();
                    let pipe_sock = pipe_dir.path().join("pipe.sock");
                    let pipe_listener = UnixListener::bind(&pipe_sock).unwrap();
                    let mut child = tokio::process::Command::new(&exe_req)
                        .args([
                            "--exact",
                            "runtime::bootstrap::torrent_archive::tests::torrent_archive_extracts_and_replays_receipt_without_usenet_compiled",
                            "--nocapture",
                        ])
                        .env(CHILD_ENV, &pipe_sock)
                        .env(CHILD_ARGS_ENV, serde_json::to_string(&args).unwrap())
                        .current_dir(worker_dir_req.join(dir_name))
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::piped())
                        .kill_on_drop(true)
                        .spawn()
                        .unwrap();

                    let (mut child_conn, _) =
                        tokio::task::spawn_blocking(move || pipe_listener.accept())
                            .await
                            .unwrap()
                            .unwrap();
                    tokio::task::spawn_blocking(move || {
                        if !keys.is_empty() {
                            child_conn.write_all(&keys).unwrap();
                        }
                        child_conn.shutdown(std::net::Shutdown::Write).unwrap();
                        let mut out_bytes = Vec::new();
                        std::io::Read::read_to_end(&mut child_conn, &mut out_bytes).unwrap();
                        out_bytes
                    })
                    .await
                    .map(|out_bytes| async move {
                        for chunk in out_bytes.chunks(16 * 1024) {
                            write_half
                                .write_all(&(chunk.len() as u32).to_be_bytes())
                                .await
                                .unwrap();
                            write_half.write_all(chunk).await.unwrap();
                        }
                        let status = child.wait().await.unwrap();
                        let code = status.code().unwrap_or(1) as u8;
                        write_half.write_all(&[0, 0, 0, 0, code]).await.unwrap();
                        write_half.flush().await.unwrap();
                    })
                    .unwrap()
                    .await;
                });
            }
        });

        let mut cfg = MonarrConfig::default();
        cfg.usenet.processing.enabled = true;
        cfg.usenet.processing.archive_bin = "monarr-archive".into();
        cfg.usenet.processing.worker_dir = Some(worker_dir.clone());
        cfg.usenet.download_dir = root.join("usenet-dl");
        cfg.media.tv_root = media_root.clone();
        cfg.media.movie_root = root.join("movies");
        cfg.media.music_root = root.join("music");
        cfg.media.book_root = root.join("books");
        cfg.media.torrent_archive_root = Some(scratch_root.clone());
        cfg.storage.download_roots = vec![dl_root.clone(), scratch_root.clone()];
        cfg.storage.media_roots = vec![media_root.clone()];
        cfg.storage.staging_dir = staging_dir.clone();

        let admission =
            SharedAdmissionController::new(&monarr_kernel::ContainerMemoryBudget::detect());
        let cancel = CancellationToken::new();
        let proc = RuntimeTorrentArchiveProcessor::new(&cfg, admission, cancel);

        let attempt = make_attempt();
        let mut info = make_info(&attempt);
        info.save_path = seed_dir.clone();
        info.files = vec![tf(
            3,
            "W14.Decoupled.Show.S01E03.tar",
            seed_bytes_before.len() as u64,
            TransferFilePriority::Normal,
        )];

        let extracted = proc
            .extract("binding-w14-1", &attempt, &info)
            .await
            .unwrap();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].index, 4);
        assert_eq!(extracted[0].size_bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&extracted[0].path).unwrap(), payload);
        assert_eq!(invocations.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Original torrent archive seed stays intact and single-linked.
        assert_eq!(std::fs::read(&tar_path).unwrap(), seed_bytes_before);
        assert_eq!(
            std::fs::symlink_metadata(&tar_path).unwrap().ino(),
            seed_meta.ino()
        );

        // Replay of the exact same binding + archive must use the receipt without re-invoking worker.
        let replayed = proc
            .extract("binding-w14-1", &attempt, &info)
            .await
            .unwrap();
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].path, extracted[0].path);
        assert_eq!(invocations.load(std::sync::atomic::Ordering::SeqCst), 1);

        stop.cancel();
        let _ = server_task.await;
    }
}
