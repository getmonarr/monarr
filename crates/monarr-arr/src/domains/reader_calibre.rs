//! Rust Calibre Content Server delivery and read-only local SQLite snapshots.
//!
//! Satisfies [`ReaderDeliveryTransport`] for a single explicitly pinned
//! principal, instance, identity and library. Writes require explicit opt-in
//! and stay under the control of Calibre. All requests are foreground only.

mod native;
mod server;
use async_trait::async_trait;
use monarr_core::{MediaKind, MonarrError, Result};
use monarr_db::{Database, ReaderDeliveryAction};
pub use native::inspect as inspect_local_book;
use serde_json::Value;
pub use server::ReaderCalibreContentServer;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::reader_delivery::{
    ReaderDeliveryTransport, ReaderProduct, ReaderReadback, ReaderTarget,
};
use super::reader_observation::{is_canonical_identifier, ReaderExpectation};

pub const DEFAULT_CALIBRE_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_CALIBRE_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_CALIBRE_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_EPUB_STAGE_BYTES: u64 = 128 * 1024 * 1024;

/// Explicit configuration for a single pinned local Calibre library.
///
/// Local access only reads existing records. A receipt issued by the former
/// local adapter can be recovered against the same pinned library and instance.
/// New deliveries require [`ReaderCalibreContentServer`].
#[derive(Clone)]
pub struct ReaderCalibreConfig {
    pub principal: String,
    pub instance: String,
    /// Legacy selector. Only `native` is accepted. No executable is opened.
    pub calibredb_bin: PathBuf,
    pub library_dir: PathBuf,
    /// Retained for source compatibility. No CLI configuration is read.
    pub config_dir: PathBuf,
    pub allow_add_format: bool,
    pub pinned_identity: Option<String>,
    pub timeout: Duration,
}

impl ReaderCalibreConfig {
    pub fn native(
        principal: impl Into<String>,
        instance: impl Into<String>,
        library_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::new(principal, instance, "native", library_dir, PathBuf::new())
    }

    /// Compatibility constructor. Existing native configurations still work.
    /// Executable-based configurations fail before any receipt or file is touched.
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

    /// Legacy opt-in is rejected. Configure upload on the Content Server instead.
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

/// Read-only local adapter, including recovery of pending local receipts.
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

    /// Require the pending local receipt to match this exact media revision.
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
}

fn local_write_error() -> MonarrError {
    MonarrError::Policy(
        "Local Calibre access is read-only. Use reader-delivery calibre with a Content Server library and explicit --allow-add-format for new uploads.".into(),
    )
}

#[async_trait]
impl ReaderDeliveryTransport for ReaderCalibreTransport {
    fn authorize_delivery(
        &self,
        _target: &ReaderTarget,
        _expectation: &ReaderExpectation,
    ) -> Result<()> {
        Err(local_write_error())
    }

    fn authorize_readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.verify_read_delivery(target, expectation).map(|_| ())
    }

    async fn refresh(
        &self,
        _target: &ReaderTarget,
        _expectation: &ReaderExpectation,
    ) -> Result<()> {
        Err(local_write_error())
    }

    async fn readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<ReaderReadback> {
        let book_id = self.verify_read_delivery(target, expectation)?;
        if let Some(revision) = self.expected_digest {
            approved_source(&self.db, &self.media_file_id, target, revision).await?;
        }
        let root = self.config.library_dir.clone();
        let primary = tokio::time::timeout(
            self.config.timeout,
            tokio::task::spawn_blocking(move || native::inspect(&root, book_id)),
        )
        .await
        .map_err(|_| MonarrError::Policy("Calibre snapshot timed out".into()))?
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
        Ok(ReaderReadback {
            primary,
            progress: None,
        })
    }
}

// Only read the verified media handle for an already claimed delivery.
async fn approved_source(
    db: &Database,
    media_file_id: &str,
    target: &ReaderTarget,
    expected_digest: [u8; 32],
) -> Result<(String, File)> {
    // Bind to DB-verified active media revision at use; drop if not a book.
    let Some((media_file, verified_handle)) = db.open_verified_media_file(media_file_id).await?
    else {
        return Err(MonarrError::Policy(
            "active verified media file revision unavailable".into(),
        ));
    };
    if media_file.id != media_file_id {
        return Err(MonarrError::Policy(
            "verified media file id does not match requested calibre target".into(),
        ));
    }
    let Some(item) = db.get_catalog_item(&media_file.catalog_item_id).await? else {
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
    if expected_digest == [0u8; 32] {
        return Err(MonarrError::Policy(
            "calibre refresh requires a non-zero expected media digest".into(),
        ));
    }
    if !matches!(
        db.reader_delivery_status(media_file_id, target.digest(), expected_digest)
            .await?,
        Some(ReaderDeliveryAction::ReadBack)
    ) {
        return Err(MonarrError::Policy(
                    "calibre add_format requires an active claimed delivery receipt for the exact media file and digest".into(),
                ));
    }

    Ok((item.id, verified_handle))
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
            "Calibre list returned non-array payload".into(),
        ));
    };
    let mut matched = None;
    for record in records {
        let Some(obj) = record.as_object() else {
            return Err(MonarrError::Parse(
                "Calibre list record is not an object".into(),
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

    if config.calibredb_bin != Path::new("native") {
        return Err(MonarrError::Config(
            "The calibredb executable is retired. Use ReaderCalibreConfig::native for local readback or ReaderCalibreContentServer for approved EPUB uploads.".into(),
        ));
    }
    if config.allow_add_format {
        return Err(local_write_error());
    }
    validate_canonical_dir(&config.library_dir, "calibre library directory")?;
    let metadata_db = config.library_dir.join("metadata.db");
    validate_regular_non_symlink_file(&metadata_db, "calibre metadata.db")?;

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
        library_dir: PathBuf,
        work_dir: PathBuf,
    }

    fn setup_local_fixture() -> Result<LocalFixtureDirs> {
        let temp = tempfile::tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let library_dir = root.join("calibre-lib");
        fs::create_dir_all(&library_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&library_dir, fs::Permissions::from_mode(0o700))?;
        }
        let catalog = monarr_db::rusqlite::Connection::open(library_dir.join("metadata.db"))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        catalog
            .execute_batch(
                "CREATE TABLE books(id INTEGER PRIMARY KEY);
             CREATE TABLE identifiers(book INTEGER,type TEXT,val TEXT);
             CREATE TABLE data(book INTEGER,format TEXT);
             INSERT INTO books VALUES(42);
             INSERT INTO identifiers VALUES(42,'isbn','123');
             INSERT INTO data VALUES(42,'EPUB');",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        let work_dir = root.join("work");
        fs::create_dir_all(&work_dir)?;
        Ok(LocalFixtureDirs {
            _temp: temp,
            library_dir,
            work_dir,
        })
    }

    #[test]
    fn native_calibre_refuses_legacy_executables_writes_and_unsafe_paths() -> Result<()> {
        let fx = setup_local_fixture()?;
        let db = Database::open_in_memory()?;
        let legacy = ReaderCalibreConfig::new(
            "user",
            "main",
            "/secret/former-helper",
            &fx.library_dir,
            "unused",
        );
        let err = ReaderCalibreTransport::new(legacy, db.clone(), "mf-1")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ReaderCalibreConfig::native") && !err.contains("secret"));
        let local = ReaderCalibreConfig::native("user", "main", &fx.library_dir);
        assert!(ReaderCalibreTransport::new(
            local.with_add_format_opt_in(true),
            db.clone(),
            "mf-1"
        )
        .is_err());
        for lib in [
            "http://127.0.0.1:8080/#library",
            "https://calibre.example.com/lib",
            "calibre://local/lib",
            "file:///tmp/calibre",
            "relative/calibre-lib",
        ] {
            let config = ReaderCalibreConfig::native("user", "main", lib);
            assert!(ReaderCalibreTransport::new(config, db.clone(), "mf-1").is_err());
        }
        #[cfg(unix)]
        {
            let link = fx.work_dir.join("linked-lib");
            std::os::unix::fs::symlink(&fx.library_dir, &link)?;
            let config = ReaderCalibreConfig::native("user", "main", &link);
            assert!(ReaderCalibreTransport::new(config, db, "mf-1").is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_calibre_reconciles_old_claim_without_writing_the_library() -> Result<()> {
        let fx = setup_local_fixture()?;
        let db_path = fx.work_dir.join("receipts.db");
        let db = Database::open(&db_path)?;
        let (file_id, revision, _) = publish_committed_media(
            &db,
            &fx.work_dir,
            "book-1",
            MediaKind::Book,
            "book.epub",
            &build_synthetic_epub_bytes("Local"),
        )
        .await?;
        let expectation = ReaderExpectation::Calibre {
            book_id: 42,
            identifier_key: "isbn".into(),
            identifier_value: "123".into(),
            format: "epub".into(),
        };
        let target = ReaderTarget::from_expectation("user", "main", None, "isbn:123", &expectation);
        let request = ReaderDeliveryRequest {
            media_file_id: file_id,
            revision: Some(revision),
            target,
            expectation,
        };
        let local = |db: &Database| -> Result<_> {
            let config = ReaderCalibreConfig::native("user", "main", &fx.library_dir)
                .with_pinned_identity("isbn:123");
            let transport =
                ReaderCalibreTransport::new(config, db.clone(), &request.media_file_id)?
                    .with_expected_digest(revision);
            Ok(ReaderDelivery::new(db.clone(), transport))
        };
        let metadata = fx.library_dir.join("metadata.db");
        let before = fs::read(&metadata)?;
        assert!(local(&db)?.deliver(&request).await.is_err());
        assert_eq!(
            db.claim_reader_delivery(&request.media_file_id, request.target.digest(), revision)
                .await?,
            ReaderDeliveryAction::SendOnce
        );
        drop(db);
        let db = Database::open(&db_path)?;
        assert_eq!(
            local(&db)?.deliver(&request).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(fs::read(&metadata)?, before);
        assert_eq!(fs::read_dir(&fx.library_dir)?.count(), 1);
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
    async fn native_calibre_requires_claimed_untampered_epub_and_matching_revision() -> Result<()> {
        let fixture = setup_local_fixture()?;
        let db = Database::open(&fixture.work_dir.join("claim.db"))?;
        let (file, revision, path) = publish_committed_media(
            &db,
            &fixture.work_dir,
            "book-1",
            MediaKind::Book,
            "payload.epub",
            &build_synthetic_epub_bytes("Claim"),
        )
        .await?;
        let target = ReaderTarget::from_expectation(
            "user",
            "main",
            None,
            "book-1",
            &ReaderExpectation::Calibre {
                book_id: 42,
                identifier_key: "isbn".into(),
                identifier_value: "123".into(),
                format: "EPUB".into(),
            },
        );
        assert!(approved_source(&db, &file, &target, revision)
            .await
            .is_err());
        db.claim_reader_delivery(&file, target.digest(), revision)
            .await?;
        assert!(approved_source(&db, &file, &target, [1; 32]).await.is_err());
        assert!(approved_source(&db, &file, &target, revision).await.is_ok());
        fs::write(path, b"tampered")?;
        assert!(approved_source(&db, &file, &target, revision)
            .await
            .is_err());
        let (wrong_kind, wrong_revision, _) = publish_committed_media(
            &db,
            &fixture.work_dir,
            "audio-1",
            MediaKind::Audiobook,
            "audio.epub",
            &build_synthetic_epub_bytes("Audio"),
        )
        .await?;
        db.claim_reader_delivery(&wrong_kind, target.digest(), wrong_revision)
            .await?;
        assert!(approved_source(&db, &wrong_kind, &target, wrong_revision)
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn native_calibre_upload_and_acknowledgement_recovery() -> Result<()> {
        use crate::domains::reader_http::ReaderTransportScope;
        use axum::{
            body::Bytes,
            extract::Query,
            http::{HeaderMap, StatusCode},
            routing::post,
            Json, Router,
        };
        use serde_json::json;
        use std::collections::HashMap;

        let fixture = setup_local_fixture()?;
        let db_path = fixture.work_dir.join("native-server.db");
        let db = Database::open(&db_path)?;
        let payload = build_synthetic_epub_bytes("Owner Test");
        let (file_id, revision, _) = publish_committed_media(
            &db,
            &fixture.work_dir,
            "book-native",
            MediaKind::Book,
            "payload.epub",
            &payload,
        )
        .await?;
        let expectation = ReaderExpectation::Calibre {
            book_id: 42,
            identifier_key: "isbn".into(),
            identifier_value: "123".into(),
            format: "EPUB".into(),
        };
        let target = ReaderTarget::from_expectation(
            "user",
            ReaderCalibreContentServer::scoped_instance("server", "Books")?,
            None,
            "book-native",
            &expectation,
        );
        let request = ReaderDeliveryRequest {
            media_file_id: file_id,
            revision: Some(revision),
            target,
            expectation,
        };
        let uploads = Arc::new(AtomicUsize::new(0));
        let uploaded = uploads.clone();
        let list_count = Arc::new(AtomicUsize::new(0));
        let lists = list_count.clone();
        let upload_count = uploads.clone();
        let app = Router::new()
            .route("/service/cdb/cmd/list/0", post(move |headers:HeaderMap,Query(query):Query<HashMap<String,String>>, Json(args): Json<Value>| {
                let uploaded=uploaded.clone();
                let lists=lists.clone();
                async move {
                    assert_eq!(headers["authorization"],"Basic dXNlcjpwYXNz");
                    assert_eq!(query["library_id"],"Books");
                    assert_eq!(args,json!([["id","identifiers","formats"],null,true,"id:42",2]));
                    lists.fetch_add(1,Ordering::SeqCst);
                    let formats=if uploaded.load(Ordering::SeqCst)==0 {vec!["PDF"]} else {vec!["PDF","EPUB"]};
                    Json(json!({"result":{"book_ids":[42],"data":{"identifiers":{"42":{"isbn":"123"}},"formats":{"42":formats}}}}))
                }
            }))
            .route("/service/cdb/cmd/add_format/0", post(move |headers:HeaderMap,Query(query):Query<HashMap<String,String>>, body:Bytes| {
                let payload=payload.clone();
                let upload_count=upload_count.clone();
                async move {
                    assert_eq!(headers["authorization"],"Basic dXNlcjpwYXNz");
                    assert_eq!(headers["content-type"],"application/x-msgpack");
                    assert_eq!(query["library_id"],"Books");
                    let mut data = body.as_ref();
                    assert_eq!(rmp::decode::read_array_len(&mut data).unwrap(),4);
                    assert_eq!(rmp::decode::read_int::<u64,_>(&mut data).unwrap(),42);
                    assert_eq!(rmp::decode::read_array_len(&mut data).unwrap(),2);
                    assert_eq!(rmp::decode::read_str(&mut data,&mut [0;16]).unwrap(),"book.epub");
                    assert_eq!(rmp::decode::read_bin_len(&mut data).unwrap() as usize,payload.len());
                    assert_eq!(data.split_at(payload.len()),(payload.as_slice(),&b"\xa4EPUB\xc2"[..]));
                    upload_count.fetch_add(1,Ordering::SeqCst);
                    // The server accepted the upload but the reply was lost.
                    StatusCode::BAD_GATEWAY
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}/service", listener.local_addr()?);
        let worker = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = |db: Database| {
            ReaderCalibreContentServer::new(
                db,
                &request,
                &origin,
                "pass".into(),
                ReaderTransportScope::LoopbackFixture,
            )
        };
        let initial = ReaderDelivery::new(db.clone(), server(db.clone())?);
        assert!(initial.deliver(&request).await.is_err());
        assert_eq!(list_count.load(Ordering::SeqCst), 0);
        drop(initial);
        let first = ReaderDelivery::new(db.clone(), server(db)?.with_add_format_opt_in(true));
        assert!(first.deliver(&request).await.is_err());
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        drop(first);
        let db = Database::open(&db_path)?;
        let recovery = ReaderDelivery::new(db.clone(), server(db)?);
        assert_eq!(
            recovery.deliver(&request).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(
            recovery.deliver(&request).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(list_count.load(Ordering::SeqCst), 2);
        assert_eq!(uploads.load(Ordering::SeqCst), 1);
        worker.abort();
        Ok(())
    }
}
