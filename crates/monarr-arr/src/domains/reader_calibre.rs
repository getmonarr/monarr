//! Explicit, opt-in local Calibre transport using `calibredb`.
//!
//! Satisfies [`ReaderDeliveryTransport`] for a single explicitly pinned
//! principal, instance, identity, trusted `calibredb` binary, canonical local
//! library directory (`metadata.db`), and isolated private Calibre config
//! directory. Performs no network I/O, no shell invocation, no background
//! activity, and no format mutations unless explicitly opted in.

use async_trait::async_trait;
use monarr_core::{MediaKind, MonarrError, Result};
use monarr_db::{Database, ReaderDeliveryAction};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::reader_delivery::{
    ReaderDeliveryTransport, ReaderProduct, ReaderReadback, ReaderTarget,
};
use super::reader_observation::{is_canonical_identifier, ReaderExpectation};

pub const DEFAULT_CALIBRE_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_CALIBRE_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_CALIBRE_STDOUT_BYTES: usize = 1024 * 1024;
pub const MAX_CALIBRE_STDERR_BYTES: usize = 16 * 1024;
pub const MAX_EPUB_STAGE_BYTES: u64 = 128 * 1024 * 1024;

/// Explicit configuration for a single pinned local Calibre library.
///
/// Intentionally has no `Default`: callers must pin principal, instance,
/// `calibredb` binary path, canonical local library path, and isolated private
/// Calibre config directory explicitly.
#[derive(Clone)]
pub struct ReaderCalibreConfig {
    pub principal: String,
    pub instance: String,
    pub calibredb_bin: PathBuf,
    pub library_dir: PathBuf,
    pub config_dir: PathBuf,
    pub allow_add_format: bool,
    pub pinned_identity: Option<String>,
    pub timeout: Duration,
}

impl ReaderCalibreConfig {
    pub fn new(
        principal: impl Into<String>,
        instance: impl Into<String>,
        calibredb_bin: impl Into<PathBuf>,
        library_dir: impl Into<PathBuf>,
        config_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            principal: principal.into(),
            instance: instance.into(),
            calibredb_bin: calibredb_bin.into(),
            library_dir: library_dir.into(),
            config_dir: config_dir.into(),
            allow_add_format: false,
            pinned_identity: None,
            timeout: DEFAULT_CALIBRE_TIMEOUT,
        }
    }

    pub fn with_add_format_opt_in(mut self, allow: bool) -> Self {
        self.allow_add_format = allow;
        self
    }

    pub fn with_pinned_identity(mut self, identity: impl Into<String>) -> Self {
        self.pinned_identity = Some(identity.into());
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl std::fmt::Debug for ReaderCalibreConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaderCalibreConfig")
            .field("principal", &self.principal)
            .field("instance", &self.instance)
            .field("allow_add_format", &self.allow_add_format)
            .field("has_pinned_identity", &self.pinned_identity.is_some())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Explicitly invoked local Calibre transport implementing
/// [`ReaderDeliveryTransport`] bound to a DB-verified active book media file.
#[derive(Clone)]
pub struct ReaderCalibreTransport {
    config: ReaderCalibreConfig,
    db: Database,
    media_file_id: String,
    expected_digest: Option<[u8; 32]>,
}

impl std::fmt::Debug for ReaderCalibreTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaderCalibreTransport")
            .field("config", &self.config)
            .field("media_file_id", &self.media_file_id)
            .finish()
    }
}

impl ReaderCalibreTransport {
    /// Construct a local Calibre transport handle bound to `media_file_id`.
    /// Validates configuration upfront and performs zero subprocess or DB activity.
    pub fn new(
        config: ReaderCalibreConfig,
        db: Database,
        media_file_id: impl Into<String>,
    ) -> Result<Self> {
        let media_file_id = media_file_id.into();
        if !is_canonical_identifier(&media_file_id) {
            return Err(MonarrError::Config(
                "media_file_id must be a canonical non-blank identifier".into(),
            ));
        }
        validate_config(&config)?;
        Ok(Self {
            config,
            db,
            media_file_id,
            expected_digest: None,
        })
    }

    /// Pin an exact expected SHA-256 media digest for `add_format` delivery.
    pub fn with_expected_digest(mut self, digest: [u8; 32]) -> Self {
        self.expected_digest = Some(digest);
        self
    }

    pub fn config(&self) -> &ReaderCalibreConfig {
        &self.config
    }

    fn verify_read_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<u64> {
        validate_config(&self.config)?;

        if !target.has_complete_identity() || !expectation.is_valid() {
            return Err(MonarrError::Policy(
                "reader target and expectation must have valid canonical identity".into(),
            ));
        }

        let ReaderExpectation::Calibre {
            book_id,
            identifier_key: _,
            identifier_value: _,
            format: _,
        } = expectation
        else {
            return Err(MonarrError::Policy(
                "reader_calibre transport only supports Calibre expectations".into(),
            ));
        };

        if target.product != ReaderProduct::Calibre {
            return Err(MonarrError::Policy(
                "reader target product must be Calibre".into(),
            ));
        }

        if target.principal != self.config.principal || target.instance != self.config.instance {
            return Err(MonarrError::Policy(
                "reader target does not match pinned principal or instance".into(),
            ));
        }

        let Some(ref pinned_id) = self.config.pinned_identity else {
            return Err(MonarrError::Policy(
                "calibre delivery requires an exact nonempty pinned identity".into(),
            ));
        };
        if !is_canonical_identifier(pinned_id) || target.identity != *pinned_id {
            return Err(MonarrError::Policy(
                "reader target identity does not match pinned identity".into(),
            ));
        }

        let expected_target = ReaderTarget::from_expectation(
            &target.principal,
            &target.instance,
            target.edition.clone(),
            &target.identity,
            expectation,
        );
        if target.remote_item != expected_target.remote_item {
            return Err(MonarrError::Policy(
                "reader target remote_item does not match expectation".into(),
            ));
        }

        Ok(*book_id)
    }

    fn verify_write_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<(u64, String, String, String)> {
        let book_id = self.verify_read_delivery(target, expectation)?;
        if !self.config.allow_add_format {
            return Err(MonarrError::Policy(
                "calibre add_format refresh requires explicit opt-in".into(),
            ));
        }
        let ReaderExpectation::Calibre {
            identifier_key,
            identifier_value,
            format,
            ..
        } = expectation
        else {
            return Err(MonarrError::Policy(
                "reader_calibre transport only supports Calibre expectations".into(),
            ));
        };
        if !format.eq_ignore_ascii_case("epub") {
            return Err(MonarrError::Policy(
                "calibre refresh only permits approved EPUB format".into(),
            ));
        }
        Ok((
            book_id,
            identifier_key.clone(),
            identifier_value.clone(),
            format.clone(),
        ))
    }

    async fn fetch_book_list(&self, book_id: u64) -> Result<Value> {
        let args = vec![
            OsString::from("list"),
            OsString::from("--with-library"),
            self.config.library_dir.as_os_str().to_os_string(),
            OsString::from("--for-machine"),
            OsString::from("--fields"),
            OsString::from("id,identifiers,formats"),
            OsString::from("--search"),
            OsString::from(format!("id:{book_id}")),
        ];
        let stdout = self.run_calibredb(&args).await?;
        let parsed: Value = serde_json::from_slice(&stdout)
            .map_err(|_| MonarrError::Parse("calibredb list returned invalid JSON".into()))?;
        if !parsed.is_array() {
            return Err(MonarrError::Parse(
                "calibredb list returned non-array JSON payload".into(),
            ));
        }
        Ok(parsed)
    }

    async fn run_calibredb(&self, args: &[OsString]) -> Result<Vec<u8>> {
        let mut cmd = Command::new(&self.config.calibredb_bin);
        cmd.args(args)
            .env("CALIBRE_CONFIG_DIRECTORY", &self.config.config_dir)
            .env("HOME", &self.config.config_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|_| MonarrError::Internal("failed to spawn calibredb".into()))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| MonarrError::Internal("calibredb stdout pipe unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| MonarrError::Internal("calibredb stderr pipe unavailable".into()))?;

        let mut stdout_task = tokio::spawn(read_bounded_pipe(stdout, MAX_CALIBRE_STDOUT_BYTES));
        let mut stderr_task = tokio::spawn(read_bounded_pipe(stderr, MAX_CALIBRE_STDERR_BYTES));
        let mut stdout_done = false;
        let mut stderr_done = false;

        let wait_res = tokio::time::timeout(self.config.timeout, async {
            let status = child.wait().await;
            let out = (&mut stdout_task).await;
            stdout_done = true;
            let err = (&mut stderr_task).await;
            stderr_done = true;
            (status, out, err)
        })
        .await;

        let (status, out_res, err_res) = match wait_res {
            Ok(tuple) => tuple,
            Err(_) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                if !stdout_done {
                    stdout_task.abort();
                    let _ = stdout_task.await;
                }
                if !stderr_done {
                    stderr_task.abort();
                    let _ = stderr_task.await;
                }
                return Err(MonarrError::Internal("calibredb command timed out".into()));
            }
        };

        let status = status.map_err(|_| MonarrError::Internal("calibredb wait failed".into()))?;
        let stdout_bytes = out_res
            .map_err(|_| MonarrError::Internal("calibredb stdout task failed".into()))?
            .map_err(|_| MonarrError::Internal("calibredb stdout exceeded output limit".into()))?;
        let _stderr_bytes = err_res
            .map_err(|_| MonarrError::Internal("calibredb stderr task failed".into()))?
            .map_err(|_| MonarrError::Internal("calibredb stderr exceeded output limit".into()))?;

        if !status.success() {
            return Err(MonarrError::Internal(match status.code() {
                Some(code) => format!("calibredb exited with status {code}"),
                None => "calibredb terminated by signal".to_string(),
            }));
        }

        Ok(stdout_bytes)
    }
}

#[async_trait]
impl ReaderDeliveryTransport for ReaderCalibreTransport {
    fn authorize_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.verify_write_delivery(target, expectation).map(|_| ())
    }

    fn authorize_readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.verify_read_delivery(target, expectation).map(|_| ())
    }

    async fn refresh(&self, target: &ReaderTarget, expectation: &ReaderExpectation) -> Result<()> {
        let (book_id, identifier_key, identifier_value, format) =
            self.verify_write_delivery(target, expectation)?;

        // Bind to DB-verified active media revision at use; drop if not a book.
        let Some((media_file, verified_handle)) = self
            .db
            .open_verified_media_file(&self.media_file_id)
            .await?
        else {
            return Err(MonarrError::Policy(
                "active verified media file revision unavailable".into(),
            ));
        };
        if media_file.id != self.media_file_id {
            return Err(MonarrError::Policy(
                "verified media file id does not match requested calibre target".into(),
            ));
        }
        let Some(item) = self
            .db
            .get_catalog_item(&media_file.catalog_item_id)
            .await?
        else {
            return Err(MonarrError::Policy(
                "catalog item for media file unavailable".into(),
            ));
        };
        if item.kind != MediaKind::Book {
            return Err(MonarrError::Policy(
                "calibre transport only permits book catalog items".into(),
            ));
        }
        if item.status.eq_ignore_ascii_case("retired") {
            return Err(MonarrError::Policy(
                "retired catalog item cannot be delivered to calibre".into(),
            ));
        }
        let is_epub_ext = media_file
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("epub"));
        if !is_epub_ext {
            return Err(MonarrError::Policy(
                "calibre refresh requires an approved .epub media file".into(),
            ));
        }
        if let Some(expected_digest) = self.expected_digest {
            if expected_digest == [0u8; 32] {
                return Err(MonarrError::Policy(
                    "calibre refresh requires a non-zero expected media digest".into(),
                ));
            }
            if !matches!(
                self.db
                    .reader_delivery_status(&self.media_file_id, target.digest(), expected_digest)
                    .await?,
                Some(ReaderDeliveryAction::ReadBack)
            ) {
                return Err(MonarrError::Policy(
                    "calibre add_format requires an active claimed delivery receipt for the exact media file and digest".into(),
                ));
            }
        }

        // Before any external mutation, require exact confirmed book + identifier
        // and missing target format.
        let pre_list = self.fetch_book_list(book_id).await?;
        verify_pre_add_state(
            &pre_list,
            book_id,
            &identifier_key,
            &identifier_value,
            &format,
        )?;

        let config_dir = self.config.config_dir.clone();
        let staged =
            tokio::task::spawn_blocking(move || stage_immutable_epub(&config_dir, verified_handle))
                .await
                .map_err(|_| MonarrError::Internal("epub staging task failed".into()))??;

        if let Some(expected_digest) = self.expected_digest {
            if staged.digest != expected_digest {
                return Err(MonarrError::Policy(
                    "staged epub digest does not match requested media digest".into(),
                ));
            }
        }
        if !matches!(
            self.db
                .reader_delivery_status(&self.media_file_id, target.digest(), staged.digest)
                .await?,
            Some(ReaderDeliveryAction::ReadBack)
        ) {
            return Err(MonarrError::Policy(
                "calibre add_format requires an active claimed delivery receipt for the exact media file and digest".into(),
            ));
        }

        let args = vec![
            OsString::from("add_format"),
            OsString::from("--dont-replace"),
            OsString::from("--with-library"),
            self.config.library_dir.as_os_str().to_os_string(),
            OsString::from(book_id.to_string()),
            staged.file.as_os_str().to_os_string(),
        ];
        self.run_calibredb(&args).await?;
        drop(staged);

        let post = self.readback(target, expectation).await?;
        if !expectation.matches_readback(&post.primary, post.progress.as_ref()) {
            return Err(MonarrError::Parse(
                "calibre readback did not confirm added format".into(),
            ));
        }
        Ok(())
    }

    async fn readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<ReaderReadback> {
        let book_id = self.verify_read_delivery(target, expectation)?;
        let primary = self.fetch_book_list(book_id).await?;
        Ok(ReaderReadback {
            primary,
            progress: None,
        })
    }
}

struct StagedEpubGuard {
    dir: PathBuf,
    file: PathBuf,
    digest: [u8; 32],
}

impl Drop for StagedEpubGuard {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(&self.file) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    perms.set_mode(0o600);
                }
                #[cfg(not(unix))]
                {
                    perms.set_readonly(false);
                }
                let _ = fs::set_permissions(&self.file, perms);
            }
            let _ = fs::remove_file(&self.file);
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

fn stage_immutable_epub(config_dir: &Path, mut source: File) -> Result<StagedEpubGuard> {
    validate_canonical_dir(config_dir, "calibre config directory")?;

    let meta = source
        .metadata()
        .map_err(|_| MonarrError::Io(std::io::Error::other("staged epub metadata failed")))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_EPUB_STAGE_BYTES {
        return Err(MonarrError::Policy(
            "verified epub file size is invalid for staging".into(),
        ));
    }

    let stage_dir = config_dir.join(format!(".monarr-stage-{}", uuid::Uuid::new_v4()));
    let mut dir_builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir_builder.mode(0o700);
    }
    dir_builder.create(&stage_dir)?;

    let staged_path = stage_dir.join("staged.epub");
    let mut guard = StagedEpubGuard {
        dir: stage_dir,
        file: staged_path.clone(),
        digest: [0u8; 32],
    };

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let mut dest = open_opts.open(&staged_path)?;

    source.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut remaining = meta.len();
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        source.read_exact(&mut buf[..to_read])?;
        hasher.update(&buf[..to_read]);
        dest.write_all(&buf[..to_read])?;
        remaining -= to_read as u64;
    }
    dest.sync_all()?;

    let mut perms = dest.metadata()?.permissions();
    perms.set_readonly(true);
    dest.set_permissions(perms)?;
    drop(dest);

    let canonical_file = fs::canonicalize(&staged_path)?;
    guard.file = canonical_file;
    guard.digest = hasher.finalize().into();
    Ok(guard)
}

fn verify_pre_add_state(
    primary: &Value,
    book_id: u64,
    identifier_key: &str,
    identifier_value: &str,
    expected_format: &str,
) -> Result<()> {
    let Some(records) = primary.as_array() else {
        return Err(MonarrError::Parse(
            "calibredb list returned non-array payload".into(),
        ));
    };
    let mut matched = None;
    for record in records {
        let Some(obj) = record.as_object() else {
            return Err(MonarrError::Parse(
                "calibredb list record is not an object".into(),
            ));
        };
        if obj.get("id").and_then(Value::as_u64) == Some(book_id) {
            if matched.is_some() {
                return Err(MonarrError::Policy(
                    "ambiguous duplicate calibre book id".into(),
                ));
            }
            matched = Some(obj);
        }
    }
    let Some(obj) = matched else {
        return Err(MonarrError::NotFound(
            "target calibre book_id does not exist".into(),
        ));
    };
    let Some(identifiers) = obj.get("identifiers").and_then(Value::as_object) else {
        return Err(MonarrError::Policy(
            "calibre book is missing identifiers".into(),
        ));
    };
    let actual_ident = identifiers
        .get(identifier_key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.trim() == *s);
    if actual_ident != Some(identifier_value) {
        return Err(MonarrError::Policy(
            "calibre book identifier does not match expectation".into(),
        ));
    }
    let Some(formats) = obj.get("formats").and_then(Value::as_array) else {
        return Err(MonarrError::Policy(
            "calibre book is missing formats".into(),
        ));
    };
    for entry in formats {
        let Some(s) = entry.as_str() else {
            return Err(MonarrError::Parse(
                "calibre format entry is not a string".into(),
            ));
        };
        if format_matches(s, expected_format) {
            return Err(MonarrError::Policy(
                "calibre book already has target format".into(),
            ));
        }
    }
    Ok(())
}

fn format_matches(entry: &str, expected_format: &str) -> bool {
    if entry.eq_ignore_ascii_case(expected_format) {
        return true;
    }
    let filename = entry.rsplit(['/', '\\']).next().unwrap_or(entry);
    match filename.rsplit_once('.') {
        Some((_, ext)) => !ext.is_empty() && ext.eq_ignore_ascii_case(expected_format),
        None => false,
    }
}

async fn read_bounded_pipe<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|_| MonarrError::Internal("calibredb pipe read failed".into()))?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > limit {
            return Err(MonarrError::Policy(
                "calibredb output exceeded limit".into(),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

fn validate_config(config: &ReaderCalibreConfig) -> Result<()> {
    if !is_canonical_identifier(&config.principal) || !is_canonical_identifier(&config.instance) {
        return Err(MonarrError::Config(
            "pinned principal and instance must be canonical non-blank identifiers".into(),
        ));
    }
    if config.timeout.is_zero() || config.timeout > MAX_CALIBRE_TIMEOUT {
        return Err(MonarrError::Config(format!(
            "calibre timeout must be between 1ns and {}s",
            MAX_CALIBRE_TIMEOUT.as_secs()
        )));
    }
    if let Some(ref pinned_id) = config.pinned_identity {
        if !is_canonical_identifier(pinned_id) {
            return Err(MonarrError::Config(
                "pinned_identity must be canonical and non-blank when set".into(),
            ));
        }
    }

    validate_trusted_binary(&config.calibredb_bin)?;
    validate_canonical_dir(&config.library_dir, "calibre library directory")?;
    let metadata_db = config.library_dir.join("metadata.db");
    validate_regular_non_symlink_file(&metadata_db, "calibre metadata.db")?;
    validate_canonical_dir(&config.config_dir, "calibre config directory")?;

    Ok(())
}

fn validate_local_path_shape(path: &Path, label: &str) -> Result<()> {
    let raw = path
        .to_str()
        .ok_or_else(|| MonarrError::Policy(format!("{label} must be valid UTF-8")))?;
    if raw.trim().is_empty()
        || raw.chars().any(char::is_control)
        || raw.contains("://")
        || !path.is_absolute()
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err(MonarrError::Policy(format!(
            "{label} must be an absolute local path without URLs or traversal"
        )));
    }
    Ok(())
}

fn validate_trusted_binary(path: &Path) -> Result<()> {
    validate_local_path_shape(path, "calibredb binary path")?;
    validate_regular_non_symlink_file(path, "calibredb binary path")?;
    let canon = fs::canonicalize(path).map_err(|_| {
        MonarrError::Policy("calibredb binary path could not be canonicalized".into())
    })?;
    if canon != path {
        return Err(MonarrError::Policy(
            "calibredb binary path must be canonical without symlink components".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(&canon)
            .map_err(|_| MonarrError::Policy("calibredb binary metadata unavailable".into()))?;
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(MonarrError::Policy(
                "calibredb binary must not be group- or world-writable".into(),
            ));
        }
    }
    Ok(())
}

fn validate_regular_non_symlink_file(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .map_err(|_| MonarrError::Policy(format!("{label} is unavailable")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "{label} must be a regular non-symlink file"
        )));
    }
    Ok(())
}

fn validate_canonical_dir(path: &Path, label: &str) -> Result<()> {
    validate_local_path_shape(path, label)?;
    let meta = fs::symlink_metadata(path)
        .map_err(|_| MonarrError::Policy(format!("{label} is unavailable")))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(MonarrError::Policy(format!(
            "{label} must be a non-symlink directory"
        )));
    }
    let canonical = fs::canonicalize(path)
        .map_err(|_| MonarrError::Policy(format!("{label} could not be canonicalized")))?;
    if canonical != path {
        return Err(MonarrError::Policy(format!(
            "{label} must be canonical without symlink components"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(MonarrError::Policy(format!(
                "{label} must not be group- or world-writable"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domains::reader_delivery::{
        ReaderDelivery, ReaderDeliveryOutcome, ReaderDeliveryRequest,
    };
    use chrono::Utc;
    use monarr_core::{CatalogItem, MediaKind, MonarrEvent};
    use monarr_db::MediaFileEntry;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn build_synthetic_epub_bytes(title: &str) -> Vec<u8> {
        let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
        let opf_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="BookId" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>{title}</dc:title>
    <dc:language>en</dc:language>
    <dc:identifier id="BookId">urn:uuid:11111111-1111-1111-1111-111111111111</dc:identifier>
  </metadata>
  <manifest>
    <item id="ch1" href="chapter1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
  </spine>
</package>"#
        );
        let chapter_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><title>Chapter 1</title></head>
  <body><p>Synthetic EPUB payload.</p></body>
</html>"#;

        let entries: [(&str, &[u8]); 4] = [
            ("mimetype", b"application/epub+zip"),
            ("META-INF/container.xml", container_xml),
            ("OEBPS/content.opf", opf_xml.as_bytes()),
            ("OEBPS/chapter1.xhtml", chapter_xhtml),
        ];

        let mut archive = Vec::new();
        let mut central_dir = Vec::new();

        for (name, data) in entries {
            let local_offset = archive.len() as u32;
            let name_bytes = name.as_bytes();
            let crc = crc32_ieee(data);
            let size = data.len() as u32;

            // Local file header
            archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            archive.extend_from_slice(&20u16.to_le_bytes()); // version needed
            archive.extend_from_slice(&0u16.to_le_bytes()); // flags
            archive.extend_from_slice(&0u16.to_le_bytes()); // compression: stored
            archive.extend_from_slice(&0u16.to_le_bytes()); // mod time
            archive.extend_from_slice(&0u16.to_le_bytes()); // mod date
            archive.extend_from_slice(&crc.to_le_bytes());
            archive.extend_from_slice(&size.to_le_bytes());
            archive.extend_from_slice(&size.to_le_bytes());
            archive.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            archive.extend_from_slice(&0u16.to_le_bytes()); // extra len
            archive.extend_from_slice(name_bytes);
            archive.extend_from_slice(data);

            // Central directory header
            central_dir.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // flags
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // compression: stored
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod date
            central_dir.extend_from_slice(&crc.to_le_bytes());
            central_dir.extend_from_slice(&size.to_le_bytes());
            central_dir.extend_from_slice(&size.to_le_bytes());
            central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk number
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            central_dir.extend_from_slice(&local_offset.to_le_bytes());
            central_dir.extend_from_slice(name_bytes);
        }

        let cd_offset = archive.len() as u32;
        let cd_size = central_dir.len() as u32;
        archive.extend_from_slice(&central_dir);

        // End of central directory
        archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // disk
        archive.extend_from_slice(&0u16.to_le_bytes()); // cd disk
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        archive.extend_from_slice(&cd_size.to_le_bytes());
        archive.extend_from_slice(&cd_offset.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // comment len

        archive
    }

    async fn publish_committed_media(
        db: &Database,
        root: &Path,
        item_id: &str,
        kind: MediaKind,
        filename: &str,
        payload: &[u8],
    ) -> Result<(String, [u8; 32], PathBuf)> {
        let now = Utc::now();
        let item = CatalogItem {
            id: item_id.into(),
            kind,
            title: format!("Title {item_id}"),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;

        let file_path = root.join(filename);
        fs::write(&file_path, payload)?;
        let meta = fs::metadata(&file_path)?;
        let file = MediaFileEntry::discovered(&item.id, file_path.clone(), &meta);
        let media_file_id = db.insert_media_file(&file).await?;
        let rev = Database::capture_media_revision(&file).await?;
        let rev_bytes = hex::decode(rev.sha256())
            .map_err(|e| MonarrError::Internal(format!("invalid revision hex: {e}")))?;
        let revision: [u8; 32] = rev_bytes
            .try_into()
            .map_err(|_| MonarrError::Internal("revision digest must be 32 bytes".into()))?;

        let fid = media_file_id.clone();
        db.with_conn(move |conn| Database::reserve_import_effect(conn, &fid))
            .await?;
        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id,
            kind: item.kind,
            source_path: root.join("downloads").join(filename),
            dest_path: file.path,
            hardlinked: false,
            media_file_id: Some(media_file_id.clone()),
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: file.imported_at,
        };
        db.record_import_event(&event).await?;
        assert!(
            db.finish_import_effect(&media_file_id, "done", None)
                .await?
        );

        Ok((media_file_id, revision, file_path))
    }

    struct LocalFixtureDirs {
        _temp: tempfile::TempDir,
        bin_path: PathBuf,
        library_dir: PathBuf,
        config_dir: PathBuf,
        work_dir: PathBuf,
    }

    fn setup_local_fixture() -> Result<LocalFixtureDirs> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let bin_path = root.join("calibredb");
        fs::write(&bin_path, b"not-executed-in-unit-tests")?;

        let library_dir = root.join("calibre-lib");
        fs::create_dir_all(&library_dir)?;
        fs::write(library_dir.join("metadata.db"), b"sqlite-placeholder")?;

        let config_dir = root.join("calibre-cfg");
        fs::create_dir_all(&config_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&library_dir, fs::Permissions::from_mode(0o700))?;
        }

        let work_dir = root.join("work");
        fs::create_dir_all(&work_dir)?;

        Ok(LocalFixtureDirs {
            _temp: temp,
            bin_path,
            library_dir,
            config_dir,
            work_dir,
        })
    }

    #[test]
    fn rejects_url_libraries_relative_paths_and_symlinks() -> Result<()> {
        let fx = setup_local_fixture()?;
        let db = Database::open_in_memory()?;

        for bad_lib in [
            "http://127.0.0.1:8080/#library",
            "https://calibre.example.com/lib",
            "calibre://local/lib",
            "file:///tmp/calibre",
            "relative/calibre-lib",
        ] {
            let cfg = ReaderCalibreConfig::new(
                "user-a",
                "calibre-main",
                &fx.bin_path,
                bad_lib,
                &fx.config_dir,
            )
            .with_pinned_identity("isbn:9780143127550");
            assert!(
                ReaderCalibreTransport::new(cfg, db.clone(), "mf-1").is_err(),
                "expected rejection for library '{bad_lib}'"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs as unix_fs;

            let sym_lib = fx.work_dir.join("sym-lib");
            unix_fs::symlink(&fx.library_dir, &sym_lib)?;
            let cfg_sym_lib = ReaderCalibreConfig::new(
                "user-a",
                "calibre-main",
                &fx.bin_path,
                &sym_lib,
                &fx.config_dir,
            );
            assert!(ReaderCalibreTransport::new(cfg_sym_lib, db.clone(), "mf-1").is_err());

            let sym_bin = fx.work_dir.join("sym-calibredb");
            unix_fs::symlink(&fx.bin_path, &sym_bin)?;
            let cfg_sym_bin = ReaderCalibreConfig::new(
                "user-a",
                "calibre-main",
                &sym_bin,
                &fx.library_dir,
                &fx.config_dir,
            );
            assert!(ReaderCalibreTransport::new(cfg_sym_bin, db.clone(), "mf-1").is_err());

            let sym_cfg = fx.work_dir.join("sym-cfg");
            unix_fs::symlink(&fx.config_dir, &sym_cfg)?;
            let cfg_sym_dir = ReaderCalibreConfig::new(
                "user-a",
                "calibre-main",
                &fx.bin_path,
                &fx.library_dir,
                &sym_cfg,
            );
            assert!(ReaderCalibreTransport::new(cfg_sym_dir, db, "mf-1").is_err());
        }

        Ok(())
    }

    #[tokio::test]
    async fn rejects_non_book_kind_tampered_file_and_unopted_refresh() -> Result<()> {
        let fx = setup_local_fixture()?;
        let db = Database::open(&fx.work_dir.join("calibre.db"))?;

        let (audio_id, audio_rev, _) = publish_committed_media(
            &db,
            &fx.work_dir,
            "audio-1",
            MediaKind::Audiobook,
            "audio.epub",
            &build_synthetic_epub_bytes("Audio"),
        )
        .await?;

        let exp = ReaderExpectation::Calibre {
            book_id: 42,
            identifier_key: "isbn".into(),
            identifier_value: "9780143127550".into(),
            format: "epub".into(),
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "calibre-main",
            Some("epub".into()),
            "isbn:9780143127550",
            &exp,
        );

        let ro_cfg = ReaderCalibreConfig::new(
            "user-a",
            "calibre-main",
            &fx.bin_path,
            &fx.library_dir,
            &fx.config_dir,
        )
        .with_pinned_identity("isbn:9780143127550");
        let ro_transport = ReaderCalibreTransport::new(ro_cfg, db.clone(), &audio_id)?;
        assert!(matches!(
            ro_transport.authorize_delivery(&target, &exp),
            Err(MonarrError::Policy(_))
        ));
        assert!(ro_transport.authorize_readback(&target, &exp).is_ok());

        let opt_in_cfg = ReaderCalibreConfig::new(
            "user-a",
            "calibre-main",
            &fx.bin_path,
            &fx.library_dir,
            &fx.config_dir,
        )
        .with_pinned_identity("isbn:9780143127550")
        .with_add_format_opt_in(true);
        let audio_delivery = ReaderDelivery::new(
            db.clone(),
            ReaderCalibreTransport::new(opt_in_cfg.clone(), db.clone(), &audio_id)?,
        );
        let audio_req = ReaderDeliveryRequest {
            media_file_id: audio_id,
            revision: Some(audio_rev),
            target: target.clone(),
            expectation: exp.clone(),
        };
        assert!(matches!(
            audio_delivery.deliver(&audio_req).await,
            Err(MonarrError::Policy(_))
        ));

        let (book_id, book_rev, book_path) = publish_committed_media(
            &db,
            &fx.work_dir,
            "book-1",
            MediaKind::Book,
            "book.epub",
            &build_synthetic_epub_bytes("Tampered"),
        )
        .await?;
        // Tamper with the committed book bytes on disk; DB revision verification must reject.
        fs::write(&book_path, b"tampered-bytes")?;

        let book_delivery = ReaderDelivery::new(
            db.clone(),
            ReaderCalibreTransport::new(opt_in_cfg, db, &book_id)?,
        );
        let book_req = ReaderDeliveryRequest {
            media_file_id: book_id,
            revision: Some(book_rev),
            target,
            expectation: exp,
        };
        assert!(matches!(
            book_delivery.deliver(&book_req).await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    #[test]
    fn pre_add_state_requires_exact_book_identifier_and_missing_format() {
        let valid = serde_json::json!([{
            "id": 7,
            "identifiers": { "isbn": "9780143127550" },
            "formats": []
        }]);
        assert!(verify_pre_add_state(&valid, 7, "isbn", "9780143127550", "epub").is_ok());

        let already_has_epub = serde_json::json!([{
            "id": 7,
            "identifiers": { "isbn": "9780143127550" },
            "formats": ["/lib/Author/Book (7)/Book - Author.epub"]
        }]);
        assert!(matches!(
            verify_pre_add_state(&already_has_epub, 7, "isbn", "9780143127550", "epub"),
            Err(MonarrError::Policy(_))
        ));

        let wrong_ident = serde_json::json!([{
            "id": 7,
            "identifiers": { "isbn": "9780000000000" },
            "formats": []
        }]);
        assert!(matches!(
            verify_pre_add_state(&wrong_ident, 7, "isbn", "9780143127550", "epub"),
            Err(MonarrError::Policy(_))
        ));

        let wrong_id = serde_json::json!([{
            "id": 8,
            "identifiers": { "isbn": "9780143127550" },
            "formats": []
        }]);
        assert!(matches!(
            verify_pre_add_state(&wrong_id, 7, "isbn", "9780143127550", "epub"),
            Err(MonarrError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn rejects_unclaimed_mismatched_media_file_and_mismatched_digest() -> Result<()> {
        let fx = setup_local_fixture()?;
        let db = Database::open(&fx.work_dir.join("calibre_claim.db"))?;

        let (mf1_id, rev1, _) = publish_committed_media(
            &db,
            &fx.work_dir,
            "book-claim-1",
            MediaKind::Book,
            "book1.epub",
            &build_synthetic_epub_bytes("Book One"),
        )
        .await?;
        let (mf2_id, rev2, _) = publish_committed_media(
            &db,
            &fx.work_dir,
            "book-claim-2",
            MediaKind::Book,
            "book2.epub",
            &build_synthetic_epub_bytes("Book Two"),
        )
        .await?;

        let exp = ReaderExpectation::Calibre {
            book_id: 42,
            identifier_key: "isbn".into(),
            identifier_value: "9780143127550".into(),
            format: "epub".into(),
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "calibre-main",
            Some("epub".into()),
            "isbn:9780143127550",
            &exp,
        );
        let opt_in_cfg = ReaderCalibreConfig::new(
            "user-a",
            "calibre-main",
            &fx.bin_path,
            &fx.library_dir,
            &fx.config_dir,
        )
        .with_pinned_identity("isbn:9780143127550")
        .with_add_format_opt_in(true);

        // Unclaimed direct refresh must be rejected before invoking calibredb.
        let unclaimed = ReaderCalibreTransport::new(opt_in_cfg.clone(), db.clone(), &mf1_id)?
            .with_expected_digest(rev1);
        assert!(matches!(
            unclaimed.refresh(&target, &exp).await,
            Err(MonarrError::Policy(_))
        ));

        // Request claiming mf2 must not allow a transport bound to mf1 to refresh.
        let mf1_delivery = ReaderDelivery::new(
            db.clone(),
            ReaderCalibreTransport::new(opt_in_cfg.clone(), db.clone(), &mf1_id)?
                .with_expected_digest(rev1),
        );
        let req_mf2 = ReaderDeliveryRequest {
            media_file_id: mf2_id,
            revision: Some(rev2),
            target: target.clone(),
            expectation: exp.clone(),
        };
        assert!(matches!(
            mf1_delivery.deliver(&req_mf2).await,
            Err(MonarrError::Policy(_))
        ));

        // Transport pinned to a different digest than the requested/verified file must be rejected.
        let wrong_digest_delivery = ReaderDelivery::new(
            db.clone(),
            ReaderCalibreTransport::new(opt_in_cfg, db, &mf1_id)?.with_expected_digest(rev2),
        );
        let req_mf1 = ReaderDeliveryRequest {
            media_file_id: mf1_id,
            revision: Some(rev1),
            target,
            expectation: exp,
        };
        assert!(matches!(
            wrong_digest_delivery.deliver(&req_mf1).await,
            Err(MonarrError::Policy(_))
        ));

        Ok(())
    }

    struct LostReplyCalibreTransport {
        inner: ReaderCalibreTransport,
        refresh_attempts: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ReaderDeliveryTransport for LostReplyCalibreTransport {
        fn authorize_delivery(
            &self,
            target: &ReaderTarget,
            expectation: &ReaderExpectation,
        ) -> Result<()> {
            self.inner.authorize_delivery(target, expectation)
        }

        fn authorize_readback(
            &self,
            target: &ReaderTarget,
            expectation: &ReaderExpectation,
        ) -> Result<()> {
            self.inner.authorize_readback(target, expectation)
        }

        async fn refresh(
            &self,
            target: &ReaderTarget,
            expectation: &ReaderExpectation,
        ) -> Result<()> {
            self.refresh_attempts.fetch_add(1, Ordering::SeqCst);
            self.inner.refresh(target, expectation).await?;
            Err(MonarrError::Internal(
                "simulated lost reply after calibre add_format".into(),
            ))
        }

        async fn readback(
            &self,
            target: &ReaderTarget,
            expectation: &ReaderExpectation,
        ) -> Result<ReaderReadback> {
            self.inner.readback(target, expectation).await
        }
    }

    #[ignore = "requires real calibredb binary via MONARR_TEST_CALIBREDB_BIN"]
    #[tokio::test]
    async fn real_calibre_lost_reply_reconciles_by_book_and_format() -> Result<()> {
        let bin_raw = std::env::var("MONARR_TEST_CALIBREDB_BIN")
            .expect("MONARR_TEST_CALIBREDB_BIN must be set to an absolute calibredb path");
        let calibredb_bin = PathBuf::from(&bin_raw);
        validate_trusted_binary(&calibredb_bin)?;

        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let library_dir = root.join("calibre-library");
        let config_dir = root.join("calibre-config");
        let work_dir = root.join("monarr-work");
        fs::create_dir_all(&library_dir)?;
        fs::create_dir_all(&config_dir)?;
        fs::create_dir_all(&work_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&library_dir, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))?;
        }

        let book_title = "Monarr Disposable Calibre Test Book";
        let isbn_value = "9780143127550";

        let add_out = std::process::Command::new(&calibredb_bin)
            .args([
                OsString::from("add"),
                OsString::from("--empty"),
                OsString::from("--with-library"),
                library_dir.as_os_str().to_os_string(),
                OsString::from("--title"),
                OsString::from(book_title),
                OsString::from("--identifier"),
                OsString::from(format!("isbn:{isbn_value}")),
            ])
            .env("CALIBRE_CONFIG_DIRECTORY", &config_dir)
            .env("HOME", &config_dir)
            .output()?;
        assert!(
            add_out.status.success(),
            "calibredb add --empty failed: {}",
            String::from_utf8_lossy(&add_out.stderr)
        );

        let list_out = std::process::Command::new(&calibredb_bin)
            .args([
                OsString::from("list"),
                OsString::from("--with-library"),
                library_dir.as_os_str().to_os_string(),
                OsString::from("--for-machine"),
                OsString::from("--fields"),
                OsString::from("id,title,identifiers,formats"),
            ])
            .env("CALIBRE_CONFIG_DIRECTORY", &config_dir)
            .env("HOME", &config_dir)
            .output()?;
        assert!(list_out.status.success());
        let initial_records: Vec<Value> = serde_json::from_slice(&list_out.stdout)
            .map_err(|_| MonarrError::Parse("calibredb list returned invalid JSON".into()))?;
        assert_eq!(initial_records.len(), 1);
        let calibre_book_id = initial_records[0]["id"]
            .as_u64()
            .expect("calibredb book id should be u64");
        assert!(calibre_book_id > 0);

        let db_path = work_dir.join("reader_calibre.db");
        let db = Database::open(&db_path)?;
        let epub_bytes = build_synthetic_epub_bytes(book_title);
        let (media_file_id, revision, _) = publish_committed_media(
            &db,
            &work_dir,
            "book-calibre-real-1",
            MediaKind::Book,
            "disposable.epub",
            &epub_bytes,
        )
        .await?;

        let expectation = ReaderExpectation::Calibre {
            book_id: calibre_book_id,
            identifier_key: "isbn".into(),
            identifier_value: isbn_value.into(),
            format: "epub".into(),
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "calibre-local",
            Some("epub".into()),
            format!("isbn:{isbn_value}"),
            &expectation,
        );
        let req = ReaderDeliveryRequest {
            media_file_id: media_file_id.clone(),
            revision: Some(revision),
            target: target.clone(),
            expectation: expectation.clone(),
        };

        let opt_in_cfg = ReaderCalibreConfig::new(
            "user-a",
            "calibre-local",
            &calibredb_bin,
            &library_dir,
            &config_dir,
        )
        .with_pinned_identity(format!("isbn:{isbn_value}"))
        .with_add_format_opt_in(true);
        let refresh_attempts = Arc::new(AtomicUsize::new(0));
        let first_transport = LostReplyCalibreTransport {
            inner: ReaderCalibreTransport::new(opt_in_cfg, db.clone(), &media_file_id)?,
            refresh_attempts: refresh_attempts.clone(),
        };
        let first_delivery = ReaderDelivery::new(db, first_transport);
        assert!(first_delivery.deliver(&req).await.is_err());
        assert_eq!(refresh_attempts.load(Ordering::SeqCst), 1);
        drop(first_delivery);

        // Reopen DB with read-only Calibre transport (opt-in disabled) and reconcile.
        let reopened_db = Database::open(&db_path)?;
        let ro_cfg = ReaderCalibreConfig::new(
            "user-a",
            "calibre-local",
            &calibredb_bin,
            &library_dir,
            &config_dir,
        )
        .with_pinned_identity(format!("isbn:{isbn_value}"));
        let ro_transport =
            ReaderCalibreTransport::new(ro_cfg, reopened_db.clone(), &media_file_id)?;
        let ro_delivery = ReaderDelivery::new(reopened_db, ro_transport);
        assert_eq!(
            ro_delivery.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );

        let verify_out = std::process::Command::new(&calibredb_bin)
            .args([
                OsString::from("list"),
                OsString::from("--with-library"),
                library_dir.as_os_str().to_os_string(),
                OsString::from("--for-machine"),
                OsString::from("--fields"),
                OsString::from("id,title,identifiers,formats"),
            ])
            .env("CALIBRE_CONFIG_DIRECTORY", &config_dir)
            .env("HOME", &config_dir)
            .output()?;
        assert!(verify_out.status.success());
        let final_records: Vec<Value> = serde_json::from_slice(&verify_out.stdout)
            .map_err(|_| MonarrError::Parse("calibredb list returned invalid JSON".into()))?;
        assert_eq!(final_records.len(), 1, "must not create duplicate book");
        assert_eq!(final_records[0]["id"].as_u64(), Some(calibre_book_id));
        assert_eq!(final_records[0]["title"].as_str(), Some(book_title));
        assert!(expectation.matches_readback(&final_records[0], None));

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_calibre_lost_reply_restart_readback_confirms_without_mutating_external_library_files(
    ) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let library_dir = root.join("calibre-library");
        let config_dir = root.join("calibre-config");
        let work_dir = root.join("monarr-work");
        fs::create_dir_all(&library_dir)?;
        fs::create_dir_all(&config_dir)?;
        fs::create_dir_all(&work_dir)?;
        fs::set_permissions(&library_dir, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700))?;

        // Externally managed Calibre library files (including metadata.db) that Monarr MUST NEVER edit.
        let metadata_db_file = library_dir.join("metadata.db");
        let external_bytes = b"externally-managed-calibre-metadata-immutable";
        fs::write(&metadata_db_file, external_bytes)?;
        let external_before_hash: [u8; 32] = Sha256::digest(external_bytes).into();

        let state_file = root.join("mock-calibre-added.flag");
        let add_count_file = root.join("mock-calibre-add-count.log");
        let mock_bin = root.join("mock-calibredb.sh");
        let script = format!(
            r#"#!/bin/sh
set -eu
cmd="$1"
shift
if [ "$cmd" = "list" ]; then
  if [ -f "{state}" ]; then
    printf '[{{"id":42,"title":"Local Restart Book","identifiers":{{"isbn":"9780143127550"}},"formats":["/external/book.epub"]}}]\n'
  else
    printf '[{{"id":42,"title":"Local Restart Book","identifiers":{{"isbn":"9780143127550"}},"formats":[]}}]\n'
  fi
  exit 0
fi
if [ "$cmd" = "add_format" ]; then
  echo "add_format" >> "{add_log}"
  touch "{state}"
  exit 0
fi
echo "unsupported mock calibredb command: $cmd" >&2
exit 2
"#,
            state = state_file.display(),
            add_log = add_count_file.display(),
        );
        fs::write(&mock_bin, script)?;
        fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o700))?;

        let db_path = work_dir.join("local_calibre_restart.db");
        let db = Database::open(&db_path)?;
        let epub_bytes = build_synthetic_epub_bytes("Local Restart Book");
        let (media_file_id, revision, _) = publish_committed_media(
            &db,
            &work_dir,
            "book-calibre-local-1",
            MediaKind::Book,
            "local-restart.epub",
            &epub_bytes,
        )
        .await?;

        let expectation = ReaderExpectation::Calibre {
            book_id: 42,
            identifier_key: "isbn".into(),
            identifier_value: "9780143127550".into(),
            format: "epub".into(),
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "calibre-local",
            Some("epub".into()),
            "isbn:9780143127550",
            &expectation,
        );
        let req = ReaderDeliveryRequest {
            media_file_id: media_file_id.clone(),
            revision: Some(revision),
            target,
            expectation,
        };

        // Phase 1: write succeeds in calibredb, reply is lost before confirmation.
        let opt_in_cfg = ReaderCalibreConfig::new(
            "user-a",
            "calibre-local",
            &mock_bin,
            &library_dir,
            &config_dir,
        )
        .with_pinned_identity("isbn:9780143127550")
        .with_add_format_opt_in(true);
        let refresh_attempts = Arc::new(AtomicUsize::new(0));
        let first_transport = LostReplyCalibreTransport {
            inner: ReaderCalibreTransport::new(opt_in_cfg, db.clone(), &media_file_id)?,
            refresh_attempts: refresh_attempts.clone(),
        };
        let first_delivery = ReaderDelivery::new(db, first_transport);
        assert!(first_delivery.deliver(&req).await.is_err());
        assert_eq!(refresh_attempts.load(Ordering::SeqCst), 1);
        drop(first_delivery);

        // Phase 2: simulate restart (reopen DB) in read-only mode (add_format disabled).
        // Readback confirms the existing claim without reissuing add_format or touching external files.
        let reopened_db = Database::open(&db_path)?;
        let ro_cfg = ReaderCalibreConfig::new(
            "user-a",
            "calibre-local",
            &mock_bin,
            &library_dir,
            &config_dir,
        )
        .with_pinned_identity("isbn:9780143127550");
        let ro_transport =
            ReaderCalibreTransport::new(ro_cfg, reopened_db.clone(), &media_file_id)?;
        let ro_delivery = ReaderDelivery::new(reopened_db, ro_transport);
        assert_eq!(
            ro_delivery.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        // Repeated readback after confirmation is a zero-write no-op.
        assert_eq!(
            ro_delivery.deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );

        let add_lines = fs::read_to_string(&add_count_file)?;
        assert_eq!(
            add_lines.lines().count(),
            1,
            "add_format must never be reissued after lost reply and restart"
        );
        let external_after_bytes = fs::read(&metadata_db_file)?;
        let external_after_hash: [u8; 32] = Sha256::digest(&external_after_bytes).into();
        assert_eq!(
            external_after_hash, external_before_hash,
            "externally managed Calibre metadata.db file must remain untouched"
        );
        Ok(())
    }
}
