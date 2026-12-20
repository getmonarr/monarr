use anyhow::{anyhow, bail, ensure, Result};
use monarr_arr::domains::book_spine::{
    validate_epub_spine_with_limits, EpubMember, EpubValidationLimits,
};
use monarr_arr::domains::illustrated_pages::{
    comic_info_identity, comic_info_page_count, validate_illustrated_pages_with_budgets,
    ArchivePageInput, IllustratedImageFormat, PageValidationBudgets,
};
use rustix::fs::OFlags;
use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_ENTRIES: usize = 4_096;
const MAX_STREAM_METADATA_BYTES: usize = 4 * 1024 * 1024;
const MAX_MEMBER_NAME_BYTES: usize = 512;
const MAX_MEMBER_PATH_DEPTH: usize = 16;
const MAX_WORKER_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CBZ_PAGES: usize = 2_048;
const MAX_EXTRACTED_PAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PAGE_WIDTH: u32 = 8_192;
const MAX_PAGE_HEIGHT: u32 = 8_192;
const MAX_PIXELS_PER_PAGE: u64 = 16_777_216;
const WORKER_TIMEOUT: Duration = Duration::from_secs(30);
const SOURCE_ARCHIVE_NAME: &str = "source.zip";
const EXTRACTED_PAGE_NAME: &str = "page.bin";
const ZIP_LOCAL_HEADER_MAGIC: &[u8; 4] = b"PK\x03\x04";

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum ReaderKind {
    Epub,
    Cbz,
}

impl ReaderKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Epub => "epub",
            Self::Cbz => "cbz",
        }
    }
}

/// Validate a local EPUB or CBZ archive offline in an isolated child worker.
pub(crate) fn run(input: &Path) -> Result<serde_json::Value> {
    let kind = detect_kind(input)?;
    let bytes = read_bounded_stable_zip(input, MAX_INPUT_BYTES)?;
    let source_sha256 = sha256_hex(&bytes);

    let scratch_dir = tempfile::Builder::new()
        .prefix(".processing-")
        .rand_bytes(12)
        .tempdir()
        .map_err(|_| anyhow!("failed creating private scratch directory"))?;
    fs::set_permissions(scratch_dir.path(), PermissionsExt::from_mode(0o700))
        .map_err(|_| anyhow!("failed setting private scratch permissions"))?;

    write_private_file(
        &scratch_dir.path().join(SOURCE_ARCHIVE_NAME),
        &bytes,
        "private archive copy",
    )?;
    drop(bytes);

    let manifest = spawn_isolated_worker(scratch_dir.path(), kind, None)?;
    attach_source_sha256(manifest, kind, source_sha256)
}

/// Extract original bounded CBZ page bytes from an open verified file descriptor
/// using the isolated `reader-worker` child process.
#[allow(dead_code)]
pub(crate) fn extract_verified_page(
    mut file: File,
    source_sha256: &str,
    page: &monarr_core::VerifiedReaderPage,
) -> monarr_core::Result<Vec<u8>> {
    validate_verified_page_request(source_sha256, page)?;

    let (_, bytes) =
        read_bounded_stable_zip_from_file(&mut file, MAX_INPUT_BYTES).map_err(|_| {
            monarr_core::MonarrError::NotFound("verified reader archive unavailable".to_string())
        })?;
    if sha256_hex(&bytes) != source_sha256 {
        return Err(monarr_core::MonarrError::NotFound(
            "verified reader archive digest mismatch".to_string(),
        ));
    }

    let scratch_dir = tempfile::Builder::new()
        .prefix(".processing-")
        .rand_bytes(12)
        .tempdir()
        .map_err(|_| {
            monarr_core::MonarrError::Storage(
                "failed creating private scratch directory".to_string(),
            )
        })?;
    fs::set_permissions(scratch_dir.path(), PermissionsExt::from_mode(0o700)).map_err(|_| {
        monarr_core::MonarrError::Storage("failed setting private scratch permissions".to_string())
    })?;

    write_private_file(
        &scratch_dir.path().join(SOURCE_ARCHIVE_NAME),
        &bytes,
        "private archive copy",
    )
    .map_err(|_| {
        monarr_core::MonarrError::Storage("failed staging private archive copy".to_string())
    })?;
    drop(bytes);

    let manifest =
        spawn_isolated_worker(scratch_dir.path(), ReaderKind::Cbz, Some(page.page_index)).map_err(
            |_| monarr_core::MonarrError::NotFound("reader page extraction failed".to_string()),
        )?;
    let expected_len = verify_manifest_page_match(&manifest, page).map_err(|_| {
        monarr_core::MonarrError::NotFound("verified reader page mismatch".to_string())
    })?;

    read_private_extracted_page(
        &scratch_dir.path().join(EXTRACTED_PAGE_NAME),
        expected_len,
        &page.encoded_sha256,
    )
    .map_err(|_| {
        monarr_core::MonarrError::NotFound("verified reader page output invalid".to_string())
    })
}

/// Execute inside the isolated disposable `reader-worker` child before Tokio or config load.
pub(crate) fn run_worker(kind: ReaderKind, extract_page: Option<u32>) -> Result<()> {
    if extract_page.is_some() {
        ensure!(
            kind == ReaderKind::Cbz,
            "page extraction is only supported for cbz archives"
        );
    }
    verify_worker_source_magic(Path::new(SOURCE_ARCHIVE_NAME))?;

    let mut writer = BoundedStreamWriter::new(MAX_STREAM_BYTES);
    monarr_archive::archive_stream_to(SOURCE_ARCHIVE_NAME, &mut writer)
        .map_err(|_| anyhow!("archive stream validation failed"))?;

    let files = parse_native_stream(writer.as_slice())?;
    let manifest = match kind {
        ReaderKind::Epub => validate_epub_files(&files)?,
        ReaderKind::Cbz => {
            let (manifest, selected_page) = validate_cbz_files_with_extract(&files, extract_page)?;
            if let Some(page_bytes) = selected_page {
                write_private_file(
                    Path::new(EXTRACTED_PAGE_NAME),
                    page_bytes,
                    "extracted page output",
                )?;
            }
            manifest
        }
    };
    let encoded =
        serde_json::to_vec(&manifest).map_err(|_| anyhow!("failed encoding manifest json"))?;
    ensure!(
        encoded.len() <= MAX_WORKER_RESPONSE_BYTES,
        "manifest response exceeds bounded limit"
    );

    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&encoded)
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|_| anyhow!("failed writing manifest response"))?;
    Ok(())
}

fn detect_kind(input: &Path) -> Result<ReaderKind> {
    let raw = input.to_string_lossy();
    ensure!(
        !raw.trim().is_empty() && !raw.contains('\0'),
        "invalid input path"
    );
    let ext = input
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| anyhow!("unsupported input format; expected .epub or .cbz"))?;
    if ext.eq_ignore_ascii_case("epub") {
        Ok(ReaderKind::Epub)
    } else if ext.eq_ignore_ascii_case("cbz") {
        Ok(ReaderKind::Cbz)
    } else {
        bail!("unsupported input format; expected .epub or .cbz")
    }
}

fn metadata_matches(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
}

fn open_nofollow_readonly(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|_| anyhow!("failed opening input file"))
}

fn read_bounded_stable_zip_from_file(
    file: &mut File,
    max_bytes: usize,
) -> Result<(Metadata, Vec<u8>)> {
    let fd_meta = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting input file"))?;
    ensure!(fd_meta.is_file(), "input is not a regular file");
    ensure!(
        fd_meta.len() > 0 && fd_meta.len() <= max_bytes as u64,
        "input file is empty or exceeds maximum allowed size"
    );

    file.seek(SeekFrom::Start(0))
        .map_err(|_| anyhow!("failed seeking input file"))?;

    let mut bytes = Vec::with_capacity((fd_meta.len() as usize).min(max_bytes));
    (&*file)
        .take((max_bytes as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow!("failed reading input file"))?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= max_bytes && bytes.len() as u64 == fd_meta.len(),
        "input file size is invalid or changed during read"
    );

    let post_fd_meta = file
        .metadata()
        .map_err(|_| anyhow!("failed re-inspecting input file"))?;
    ensure!(
        metadata_matches(&fd_meta, &post_fd_meta),
        "input file metadata changed during read"
    );
    ensure!(
        bytes.starts_with(ZIP_LOCAL_HEADER_MAGIC),
        "input is not a valid ZIP-based EPUB/CBZ archive"
    );
    Ok((fd_meta, bytes))
}

fn read_bounded_stable_zip(input: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let pre_meta = fs::symlink_metadata(input).map_err(|_| anyhow!("input file does not exist"))?;
    ensure!(
        !pre_meta.file_type().is_symlink() && pre_meta.is_file(),
        "input must be a regular non-symlink file"
    );

    let mut file = open_nofollow_readonly(input)?;
    let pre_fd_meta = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting input file"))?;
    ensure!(
        pre_fd_meta.is_file() && metadata_matches(&pre_meta, &pre_fd_meta),
        "input file metadata changed before read"
    );

    let (fd_meta, bytes) = read_bounded_stable_zip_from_file(&mut file, max_bytes)?;
    let post_path_meta =
        fs::symlink_metadata(input).map_err(|_| anyhow!("input file disappeared during read"))?;
    ensure!(
        !post_path_meta.file_type().is_symlink() && metadata_matches(&fd_meta, &post_path_meta),
        "input path changed during read"
    );

    Ok(bytes)
}

fn write_private_file(dest: &Path, bytes: &[u8], label: &str) -> Result<()> {
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .mode(0o600)
        .open(dest)
        .map_err(|_| anyhow!("failed staging {label}"))?;
    out.write_all(bytes)
        .and_then(|()| out.flush())
        .map_err(|_| anyhow!("failed writing {label}"))?;
    Ok(())
}

fn spawn_isolated_worker(
    scratch_dir: &Path,
    kind: ReaderKind,
    extract_page: Option<u32>,
) -> Result<serde_json::Value> {
    let exe = std::env::current_exe().map_err(|_| anyhow!("failed locating current executable"))?;
    let writable = extract_page.is_some();
    let use_sandbox = {
        #[cfg(target_os = "linux")]
        {
            Path::new("/usr/bin/bwrap").is_file()
        }
        #[cfg(target_os = "macos")]
        {
            Path::new("/usr/bin/sandbox-exec").is_file()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            false
        }
    };
    let mut cmd = if use_sandbox {
        monarr_archive::confinement::confined_std_command(&exe, scratch_dir, writable)
            .map_err(|_| anyhow!("failed initializing sandbox for reader-worker"))?
    } else {
        Command::new(exe)
    };
    monarr_archive::confinement::helper_environment(&mut cmd);
    cmd.arg("reader-worker").arg("--kind").arg(kind.as_str());
    if let Some(page_index) = extract_page {
        cmd.arg("--extract-page").arg(page_index.to_string());
    }
    #[cfg(not(target_os = "linux"))]
    cmd.current_dir(scratch_dir);
    #[cfg(target_os = "linux")]
    if !use_sandbox {
        cmd.current_dir(scratch_dir);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| anyhow!("failed spawning isolated reader-worker"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("reader-worker stdout pipe unavailable"))?;
    let reader_handle = std::thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stdout
            .take((MAX_WORKER_RESPONSE_BYTES as u64) + 1)
            .read_to_end(&mut buf)?;
        Ok(buf)
    });

    let deadline = Instant::now() + WORKER_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader_handle.join();
                    bail!("reader-worker timed out");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader_handle.join();
                bail!("failed waiting for reader-worker");
            }
        }
    };

    let response_bytes = reader_handle
        .join()
        .map_err(|_| anyhow!("reader-worker output reader failed"))?
        .map_err(|_| anyhow!("failed reading reader-worker output"))?;

    ensure!(status.success(), "reader-worker rejected archive");
    ensure!(
        !response_bytes.is_empty() && response_bytes.len() <= MAX_WORKER_RESPONSE_BYTES,
        "reader-worker response missing or exceeds bounded limit"
    );

    let parsed: serde_json::Value = serde_json::from_slice(&response_bytes)
        .map_err(|_| anyhow!("reader-worker returned malformed JSON"))?;
    validate_worker_manifest(&parsed, kind)?;
    Ok(parsed)
}

fn is_lowercase_sha256_hex(value: Option<&str>) -> bool {
    value
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn validate_worker_manifest(manifest: &serde_json::Value, expected_kind: ReaderKind) -> Result<()> {
    let obj = manifest
        .as_object()
        .ok_or_else(|| anyhow!("reader-worker returned non-object manifest"))?;
    ensure!(
        obj.get("ok").and_then(serde_json::Value::as_bool) == Some(true),
        "reader-worker returned unsuccessful manifest"
    );
    ensure!(
        obj.get("read_only").and_then(serde_json::Value::as_bool) == Some(true)
            && obj.get("offline").and_then(serde_json::Value::as_bool) == Some(true),
        "reader-worker manifest missing read_only/offline flags"
    );
    let declared_kind = obj
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow!("reader-worker manifest missing kind"))?;
    ensure!(
        declared_kind == expected_kind.as_str(),
        "reader-worker manifest kind mismatch"
    );

    match expected_kind {
        ReaderKind::Epub => {
            ensure!(
                !obj.contains_key("comic_info"),
                "reader-worker epub manifest cannot contain comic_info"
            );
            ensure!(
                obj.get("rootfile_path")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|s| !s.is_empty()),
                "reader-worker epub manifest missing rootfile_path"
            );
            ensure!(
                obj.get("spine_count")
                    .and_then(serde_json::Value::as_u64)
                    .is_some()
                    && obj
                        .get("resource_count")
                        .and_then(serde_json::Value::as_u64)
                        .is_some()
                    && obj
                        .get("resources")
                        .and_then(serde_json::Value::as_array)
                        .is_some(),
                "reader-worker epub manifest missing required fields"
            );
        }
        ReaderKind::Cbz => {
            let page_count = obj
                .get("page_count")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| anyhow!("reader-worker cbz manifest missing page_count"))?;
            let pages = obj
                .get("pages")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| anyhow!("reader-worker cbz manifest missing pages"))?;
            ensure!(
                obj.get("total_encoded_bytes")
                    .and_then(serde_json::Value::as_u64)
                    .is_some()
                    && obj
                        .get("total_decoded_rgba_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .is_some(),
                "reader-worker cbz manifest missing required fields"
            );
            ensure!(
                !pages.is_empty() && pages.len() <= 2_048 && pages.len() as u64 == page_count,
                "reader-worker cbz manifest has invalid page count"
            );
            for (idx, page) in pages.iter().enumerate() {
                let page_obj = page
                    .as_object()
                    .ok_or_else(|| anyhow!("reader-worker cbz page entry is not an object"))?;
                ensure!(
                    page_obj
                        .get("page_index")
                        .and_then(serde_json::Value::as_u64)
                        == Some((idx + 1) as u64),
                    "reader-worker cbz page entry has invalid page_index"
                );
                ensure!(
                    page_obj
                        .get("width")
                        .and_then(serde_json::Value::as_u64)
                        .is_some_and(|w| w > 0)
                        && page_obj
                            .get("height")
                            .and_then(serde_json::Value::as_u64)
                            .is_some_and(|h| h > 0),
                    "reader-worker cbz page entry has invalid dimensions"
                );
                ensure!(
                    is_lowercase_sha256_hex(
                        page_obj
                            .get("encoded_sha256")
                            .and_then(serde_json::Value::as_str)
                    ) && is_lowercase_sha256_hex(
                        page_obj
                            .get("rgba_sha256")
                            .and_then(serde_json::Value::as_str)
                    ),
                    "reader-worker cbz page entry has invalid sha256 digest"
                );
            }
            ensure!(
                obj.get("declared_page_count")
                    .is_none_or(|v| v.as_u64().is_some()),
                "reader-worker cbz manifest has invalid declared_page_count"
            );
            if let Some(comic_info_val) = obj.get("comic_info") {
                ensure!(
                    comic_info_val.is_object(),
                    "reader-worker cbz manifest has invalid comic_info"
                );
                let comic_info: monarr_core::reader_proof::ComicInfoIdentity =
                    serde_json::from_value(comic_info_val.clone()).map_err(|_| {
                        anyhow!("reader-worker cbz manifest has invalid comic_info")
                    })?;
                ensure!(
                    comic_info.series.is_some()
                        || comic_info.number.is_some()
                        || comic_info.volume.is_some()
                        || comic_info.language_iso.is_some(),
                    "reader-worker cbz manifest comic_info cannot be empty"
                );
                comic_info.validate().map_err(|_| {
                    anyhow!("reader-worker cbz manifest comic_info failed validation")
                })?;
            }
        }
    }

    Ok(())
}

fn attach_source_sha256(
    mut manifest: serde_json::Value,
    expected_kind: ReaderKind,
    source_sha256: String,
) -> Result<serde_json::Value> {
    validate_worker_manifest(&manifest, expected_kind)?;
    let obj = manifest
        .as_object_mut()
        .ok_or_else(|| anyhow!("reader-worker returned non-object manifest"))?;
    ensure!(
        !obj.contains_key("source_sha256"),
        "reader-worker manifest unexpectedly contained source_sha256"
    );
    obj.insert(
        "source_sha256".to_string(),
        serde_json::Value::String(source_sha256),
    );
    Ok(manifest)
}

fn verify_worker_source_magic(path: &Path) -> Result<()> {
    let file = open_nofollow_readonly(path)?;
    let meta = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting worker input"))?;
    ensure!(
        meta.is_file() && meta.len() >= ZIP_LOCAL_HEADER_MAGIC.len() as u64,
        "invalid worker input"
    );
    let mut magic = [0u8; 4];
    file.take(4)
        .read_exact(&mut magic)
        .map_err(|_| anyhow!("failed reading worker input header"))?;
    ensure!(
        &magic == ZIP_LOCAL_HEADER_MAGIC,
        "worker input is not a ZIP archive"
    );
    Ok(())
}

struct BoundedStreamWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl BoundedStreamWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
        }
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf
    }
}

impl Write for BoundedStreamWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let next = self
            .buf
            .len()
            .checked_add(data.len())
            .filter(|&total| total <= self.limit)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "archive stream exceeds 64 MiB limit",
                )
            })?;
        self.buf.extend_from_slice(data);
        debug_assert_eq!(self.buf.len(), next);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn validate_safe_member_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= MAX_MEMBER_NAME_BYTES,
        "invalid archive member name length"
    );
    ensure!(
        !name.starts_with('/') && !name.ends_with('/') && !name.contains('\\'),
        "unsafe archive member path separators"
    );
    ensure!(
        !name.bytes().any(|b| b == 0 || b.is_ascii_control()),
        "control or NUL byte in archive member name"
    );
    let mut depth = 0usize;
    for seg in name.split('/') {
        ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "unsafe archive member path segment"
        );
        depth += 1;
        ensure!(
            depth <= MAX_MEMBER_PATH_DEPTH,
            "archive member path depth exceeds limit"
        );
    }
    Ok(())
}

fn parse_native_stream(buf: &[u8]) -> Result<Vec<(&str, &[u8])>> {
    use monarr_archive::stream::{DIR, END, FILE, MAGIC};

    ensure!(
        buf.len() >= MAGIC.len() && &buf[..MAGIC.len()] == MAGIC,
        "invalid archive stream magic"
    );
    let mut pos = MAGIC.len();
    let mut entries_seen = 0usize;
    let mut metadata_bytes = 0usize;
    let mut files = Vec::new();
    let mut saw_end = false;

    while pos < buf.len() {
        let tag = buf[pos];
        pos += 1;
        if tag == END {
            ensure!(pos == buf.len(), "trailing data after archive stream END");
            saw_end = true;
            break;
        }
        ensure!(
            tag == FILE || tag == DIR,
            "invalid archive stream frame tag"
        );

        entries_seen += 1;
        ensure!(
            entries_seen <= MAX_STREAM_ENTRIES,
            "archive entry count exceeds limit"
        );

        let header_end = pos
            .checked_add(10)
            .filter(|&end| end <= buf.len())
            .ok_or_else(|| anyhow!("truncated archive stream header"))?;
        let name_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        let payload_len = u64::from_be_bytes([
            buf[pos + 2],
            buf[pos + 3],
            buf[pos + 4],
            buf[pos + 5],
            buf[pos + 6],
            buf[pos + 7],
            buf[pos + 8],
            buf[pos + 9],
        ]);
        pos = header_end;

        ensure!(
            name_len > 0 && name_len <= MAX_MEMBER_NAME_BYTES,
            "invalid archive member name length"
        );
        metadata_bytes = metadata_bytes
            .checked_add(name_len + 40)
            .filter(|&total| total <= MAX_STREAM_METADATA_BYTES)
            .ok_or_else(|| anyhow!("archive stream metadata exceeds limit"))?;

        let name_end = pos
            .checked_add(name_len)
            .filter(|&end| end <= buf.len())
            .ok_or_else(|| anyhow!("truncated archive member name"))?;
        let name = std::str::from_utf8(&buf[pos..name_end])
            .map_err(|_| anyhow!("archive member name is not valid UTF-8"))?;
        validate_safe_member_name(name)?;
        pos = name_end;

        let payload_usize =
            usize::try_from(payload_len).map_err(|_| anyhow!("archive payload size overflow"))?;
        let payload_end = pos
            .checked_add(payload_usize)
            .filter(|&end| end <= buf.len())
            .ok_or_else(|| anyhow!("truncated archive member payload"))?;
        let payload = &buf[pos..payload_end];
        pos = payload_end;

        if tag == DIR {
            ensure!(payload.is_empty(), "directory entry cannot contain payload");
        } else {
            files.push((name, payload));
        }
    }

    ensure!(saw_end, "incomplete archive stream missing END");
    ensure!(!files.is_empty(), "archive contains no file entries");
    Ok(files)
}

#[cfg(test)]
fn validate_stream_bytes(kind: ReaderKind, stream: &[u8]) -> Result<serde_json::Value> {
    let files = parse_native_stream(stream)?;
    match kind {
        ReaderKind::Epub => validate_epub_files(&files),
        ReaderKind::Cbz => validate_cbz_files(&files),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    hex::encode(digest.as_ref())
}

fn validate_epub_files(files: &[(&str, &[u8])]) -> Result<serde_json::Value> {
    let members: Vec<EpubMember<'_>> = files
        .iter()
        .map(|&(path, bytes)| EpubMember::new(path, bytes))
        .collect();
    let validated = validate_epub_spine_with_limits(&members, EpubValidationLimits::default())
        .map_err(|_| anyhow!("epub spine validation failed"))?;

    let by_path: HashMap<&str, &[u8]> = files.iter().copied().collect();
    let mut resources = Vec::with_capacity(validated.linear_resources.len());
    for item in &validated.linear_resources {
        let bytes = by_path
            .get(item.path.as_str())
            .copied()
            .ok_or_else(|| anyhow!("validated epub resource missing from stream"))?;
        resources.push(serde_json::json!({
            "idref": item.idref,
            "path": item.path,
            "media_type": item.media_type,
            "bytes": bytes.len(),
            "sha256": sha256_hex(bytes),
        }));
    }

    Ok(serde_json::json!({
        "ok": true,
        "read_only": true,
        "offline": true,
        "kind": "epub",
        "rootfile_path": validated.rootfile_path,
        "spine_count": validated.spine.len(),
        "resource_count": resources.len(),
        "resources": resources,
    }))
}

fn image_format_label(format: IllustratedImageFormat) -> &'static str {
    match format {
        IllustratedImageFormat::Png => "png",
        IllustratedImageFormat::Jpeg => "jpeg",
        IllustratedImageFormat::Webp => "webp",
    }
}

#[cfg(test)]
fn validate_cbz_files(files: &[(&str, &[u8])]) -> Result<serde_json::Value> {
    validate_cbz_files_with_extract(files, None).map(|(manifest, _)| manifest)
}

fn validate_cbz_files_with_extract<'a>(
    files: &[(&'a str, &'a [u8])],
    extract_page: Option<u32>,
) -> Result<(serde_json::Value, Option<&'a [u8]>)> {
    let mut comic_info_bytes: Option<&[u8]> = None;
    let mut entries = Vec::with_capacity(files.len());
    for &(path, bytes) in files {
        if path.eq_ignore_ascii_case("ComicInfo.xml") {
            ensure!(
                comic_info_bytes.is_none(),
                "duplicate ComicInfo.xml metadata entry"
            );
            comic_info_bytes = Some(bytes);
        } else {
            entries.push(ArchivePageInput { path, bytes });
        }
    }
    ensure!(!entries.is_empty(), "cbz archive contains no page images");

    let (declared_page_count, comic_info) = match comic_info_bytes {
        Some(bytes) => {
            let page_count = comic_info_page_count(bytes)
                .map_err(|_| anyhow!("invalid ComicInfo.xml metadata"))?;
            let identity = comic_info_identity(bytes)
                .map_err(|_| anyhow!("invalid ComicInfo.xml metadata"))?
                .filter(|info| {
                    info.series.is_some()
                        || info.number.is_some()
                        || info.volume.is_some()
                        || info.language_iso.is_some()
                });
            if let Some(ref info) = identity {
                info.validate()
                    .map_err(|_| anyhow!("invalid ComicInfo.xml metadata"))?;
            }
            (Some(page_count), identity)
        }
        None => (None, None),
    };
    let expected_page_count = declared_page_count.unwrap_or(entries.len());

    let budgets = PageValidationBudgets {
        max_pages: MAX_CBZ_PAGES,
        max_encoded_bytes_per_page: MAX_EXTRACTED_PAGE_BYTES,
        max_total_encoded_bytes: MAX_STREAM_BYTES,
        max_width: MAX_PAGE_WIDTH,
        max_height: MAX_PAGE_HEIGHT,
        max_pixels_per_page: MAX_PIXELS_PER_PAGE,
        max_total_decoded_rgba_bytes: 256 * 1024 * 1024,
    };
    let validated = validate_illustrated_pages_with_budgets(&entries, expected_page_count, budgets)
        .map_err(|_| anyhow!("cbz page validation failed"))?;

    let selected_bytes = if let Some(target_page_index) = extract_page {
        ensure!(
            target_page_index >= 1 && target_page_index as usize <= MAX_CBZ_PAGES,
            "requested cbz page_index out of bounds"
        );
        let target_page = validated
            .pages
            .get((target_page_index - 1) as usize)
            .ok_or_else(|| anyhow!("requested cbz page not found"))?;
        let raw = entries
            .iter()
            .find(|entry| entry.path == target_page.normalized_path)
            .map(|entry| entry.bytes)
            .ok_or_else(|| anyhow!("validated cbz page missing from stream"))?;
        ensure!(
            raw.len() == target_page.encoded_bytes
                && raw.len() <= MAX_EXTRACTED_PAGE_BYTES
                && sha256_hex(raw) == target_page.encoded_sha256,
            "selected cbz page digest or size mismatch"
        );
        Some(raw)
    } else {
        None
    };

    let pages: Vec<serde_json::Value> = validated
        .pages
        .iter()
        .enumerate()
        .map(|(idx, page)| {
            let page_index =
                u32::try_from(idx + 1).map_err(|_| anyhow!("cbz page_index overflow"))?;
            Ok(serde_json::json!({
                "page_index": page_index,
                "path": page.normalized_path,
                "format": image_format_label(page.format),
                "width": page.width,
                "height": page.height,
                "encoded_bytes": page.encoded_bytes,
                "encoded_sha256": page.encoded_sha256,
                "decoded_rgba_bytes": page.decoded_rgba_bytes,
                "rgba_sha256": page.rgba_sha256,
            }))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut manifest = serde_json::json!({
        "ok": true,
        "read_only": true,
        "offline": true,
        "kind": "cbz",
        "page_count": pages.len(),
        "total_encoded_bytes": validated.total_encoded_bytes,
        "total_decoded_rgba_bytes": validated.total_decoded_rgba_bytes,
        "pages": pages,
    });
    if let Some(count) = declared_page_count {
        if let Some(obj) = manifest.as_object_mut() {
            obj.insert("declared_page_count".to_string(), serde_json::json!(count));
        }
    }
    if let Some(info) = comic_info {
        if let Some(obj) = manifest.as_object_mut() {
            obj.insert(
                "comic_info".to_string(),
                serde_json::to_value(info)
                    .map_err(|_| anyhow!("failed encoding ComicInfo.xml metadata"))?,
            );
        }
    }
    Ok((manifest, selected_bytes))
}

#[allow(dead_code)]
fn validate_verified_page_request(
    source_sha256: &str,
    page: &monarr_core::VerifiedReaderPage,
) -> monarr_core::Result<()> {
    if !is_lowercase_sha256_hex(Some(source_sha256)) {
        return Err(monarr_core::MonarrError::Parse(
            "invalid source sha256 digest".to_string(),
        ));
    }
    if page.page_index == 0 || page.page_index as usize > MAX_CBZ_PAGES {
        return Err(monarr_core::MonarrError::NotFound(
            "reader page not found".to_string(),
        ));
    }
    if page.width == 0
        || page.height == 0
        || page.width > MAX_PAGE_WIDTH
        || page.height > MAX_PAGE_HEIGHT
        || u64::from(page.width) * u64::from(page.height) > MAX_PIXELS_PER_PAGE
    {
        return Err(monarr_core::MonarrError::Policy(
            "invalid reader page dimensions".to_string(),
        ));
    }
    if !is_lowercase_sha256_hex(Some(page.encoded_sha256.as_str()))
        || !is_lowercase_sha256_hex(Some(page.rgba_sha256.as_str()))
    {
        return Err(monarr_core::MonarrError::Parse(
            "invalid reader page sha256 digest".to_string(),
        ));
    }
    Ok(())
}

#[allow(dead_code)]
fn verify_manifest_page_match(
    manifest: &serde_json::Value,
    page: &monarr_core::VerifiedReaderPage,
) -> Result<usize> {
    let pages = manifest
        .get("pages")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("reader-worker cbz manifest missing pages"))?;
    let idx = page
        .page_index
        .checked_sub(1)
        .map(|v| v as usize)
        .ok_or_else(|| anyhow!("invalid cbz page index"))?;
    let entry = pages
        .get(idx)
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| anyhow!("requested cbz page missing from manifest"))?;

    ensure!(
        entry.get("page_index").and_then(serde_json::Value::as_u64)
            == Some(u64::from(page.page_index)),
        "manifest page_index mismatch"
    );
    ensure!(
        entry.get("width").and_then(serde_json::Value::as_u64) == Some(u64::from(page.width))
            && entry.get("height").and_then(serde_json::Value::as_u64)
                == Some(u64::from(page.height)),
        "manifest page dimensions mismatch"
    );
    ensure!(
        entry
            .get("encoded_sha256")
            .and_then(serde_json::Value::as_str)
            == Some(page.encoded_sha256.as_str())
            && entry.get("rgba_sha256").and_then(serde_json::Value::as_str)
                == Some(page.rgba_sha256.as_str()),
        "manifest page digest mismatch"
    );

    let encoded_bytes = entry
        .get("encoded_bytes")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow!("manifest page missing encoded_bytes"))?;
    ensure!(
        encoded_bytes > 0 && encoded_bytes <= MAX_EXTRACTED_PAGE_BYTES as u64,
        "manifest page encoded_bytes out of bounds"
    );
    Ok(encoded_bytes as usize)
}

#[allow(dead_code)]
fn read_private_extracted_page(
    path: &Path,
    expected_len: usize,
    expected_sha256: &str,
) -> Result<Vec<u8>> {
    ensure!(
        expected_len > 0 && expected_len <= MAX_EXTRACTED_PAGE_BYTES,
        "expected extracted page size out of bounds"
    );
    let pre_meta =
        fs::symlink_metadata(path).map_err(|_| anyhow!("extracted page output missing"))?;
    ensure!(
        !pre_meta.file_type().is_symlink() && pre_meta.is_file(),
        "extracted page output must be a regular non-symlink file"
    );

    let file = open_nofollow_readonly(path)?;
    let fd_meta = file
        .metadata()
        .map_err(|_| anyhow!("failed inspecting extracted page output"))?;
    ensure!(
        fd_meta.is_file() && metadata_matches(&pre_meta, &fd_meta),
        "extracted page output changed before read"
    );
    ensure!(
        fd_meta.len() == expected_len as u64 && fd_meta.len() <= MAX_EXTRACTED_PAGE_BYTES as u64,
        "extracted page output size mismatch"
    );

    let mut bytes = Vec::with_capacity(expected_len);
    (&file)
        .take((MAX_EXTRACTED_PAGE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow!("failed reading extracted page output"))?;
    ensure!(
        bytes.len() == expected_len && bytes.len() <= MAX_EXTRACTED_PAGE_BYTES,
        "extracted page output size changed during read"
    );

    let post_fd_meta = file
        .metadata()
        .map_err(|_| anyhow!("failed re-inspecting extracted page output"))?;
    ensure!(
        metadata_matches(&fd_meta, &post_fd_meta),
        "extracted page output metadata changed during read"
    );
    let post_path_meta = fs::symlink_metadata(path)
        .map_err(|_| anyhow!("extracted page output disappeared during read"))?;
    ensure!(
        !post_path_meta.file_type().is_symlink() && metadata_matches(&fd_meta, &post_path_meta),
        "extracted page output path changed during read"
    );
    ensure!(
        sha256_hex(&bytes) == expected_sha256,
        "extracted page digest mismatch"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_archive::stream::{DIR, END, FILE, MAGIC};

    const TINY_PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn push_frame(out: &mut Vec<u8>, tag: u8, name: &str, payload: &[u8]) {
        out.push(tag);
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(payload);
    }

    fn build_stream(entries: &[(u8, &str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        for &(tag, name, payload) in entries {
            push_frame(&mut out, tag, name, payload);
        }
        out.push(END);
        out
    }

    #[test]
    fn bounded_stream_writer_rejects_over_limit_without_overallocating() {
        let mut writer = BoundedStreamWriter::new(8);
        assert_eq!(writer.write(b"1234").unwrap(), 4);
        let err = writer.write(b"56789").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(writer.as_slice(), b"1234");
    }

    #[test]
    fn parse_native_stream_accepts_valid_and_rejects_trailing_truncated_or_unsafe() {
        let valid = build_stream(&[(DIR, "pages", b""), (FILE, "pages/01.png", TINY_PNG_1X1)]);
        let parsed = parse_native_stream(&valid).unwrap();
        assert_eq!(parsed, vec![("pages/01.png", TINY_PNG_1X1)]);

        let mut trailing = valid.clone();
        trailing.push(0);
        assert!(parse_native_stream(&trailing).is_err());

        let truncated = &valid[..valid.len() - 1];
        assert!(parse_native_stream(truncated).is_err());

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(parse_native_stream(&bad_magic).is_err());

        let unsafe_name = build_stream(&[(FILE, "../escape.png", TINY_PNG_1X1)]);
        assert!(parse_native_stream(&unsafe_name).is_err());

        let dir_with_payload = build_stream(&[(DIR, "pages", b"bad")]);
        assert!(parse_native_stream(&dir_with_payload).is_err());
    }

    #[test]
    fn validate_epub_and_cbz_stream_payloads_produce_ordered_manifests() {
        let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;
        let opf_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;
        let ch1 = b"<html/>".as_slice();
        let ch2 = b"<html><body/></html>".as_slice();
        let epub_stream = build_stream(&[
            (FILE, "mimetype", b"application/epub+zip"),
            (FILE, "META-INF/container.xml", container_xml),
            (FILE, "OEBPS/content.opf", opf_xml),
            (FILE, "OEBPS/ch1.xhtml", ch1),
            (FILE, "OEBPS/ch2.xhtml", ch2),
        ]);
        let epub_json = validate_stream_bytes(ReaderKind::Epub, &epub_stream).unwrap();
        assert_eq!(epub_json["ok"], true);
        assert_eq!(epub_json["kind"], "epub");
        assert_eq!(epub_json["resource_count"], 2);
        assert_eq!(epub_json["resources"][0]["path"], "OEBPS/ch1.xhtml");
        assert_eq!(epub_json["resources"][1]["path"], "OEBPS/ch2.xhtml");
        assert!(epub_json["resources"][0]["sha256"]
            .as_str()
            .is_some_and(|s| s.len() == 64));

        let cbz_stream = build_stream(&[
            (FILE, "page10.png", TINY_PNG_1X1),
            (FILE, "page2.png", TINY_PNG_1X1),
        ]);
        let cbz_json = validate_stream_bytes(ReaderKind::Cbz, &cbz_stream).unwrap();
        assert_eq!(cbz_json["ok"], true);
        assert_eq!(cbz_json["kind"], "cbz");
        assert_eq!(cbz_json["page_count"], 2);
        assert!(cbz_json.get("declared_page_count").is_none());
        assert_eq!(cbz_json["pages"][0]["page_index"], 1);
        assert_eq!(cbz_json["pages"][0]["path"], "page2.png");
        assert_eq!(cbz_json["pages"][1]["page_index"], 2);
        assert_eq!(cbz_json["pages"][1]["path"], "page10.png");
        assert_eq!(
            cbz_json["pages"][0]["encoded_sha256"],
            sha256_hex(TINY_PNG_1X1)
        );
        assert_eq!(
            cbz_json["pages"][1]["encoded_sha256"],
            sha256_hex(TINY_PNG_1X1)
        );
        assert_ne!(
            cbz_json["pages"][0]["encoded_sha256"],
            cbz_json["pages"][0]["rgba_sha256"]
        );
        assert_eq!(
            cbz_json["pages"][0]["rgba_sha256"],
            cbz_json["pages"][1]["rgba_sha256"]
        );
        assert!(cbz_json["pages"][0]["rgba_sha256"]
            .as_str()
            .is_some_and(|s| s.len() == 64));
    }

    #[test]
    fn validate_cbz_stream_handles_comic_info_metadata_and_rejects_duplicates_or_nested() {
        let comic_info_two = br#"<?xml version="1.0" encoding="utf-8"?>
<ComicInfo><PageCount>2</PageCount></ComicInfo>"#;
        let valid = build_stream(&[
            (FILE, "comicinfo.xml", comic_info_two),
            (FILE, "page10.png", TINY_PNG_1X1),
            (FILE, "page2.png", TINY_PNG_1X1),
        ]);
        let json = validate_stream_bytes(ReaderKind::Cbz, &valid).unwrap();
        assert_eq!(json["page_count"], 2);
        assert_eq!(json["declared_page_count"], 2);
        assert_eq!(json["pages"][0]["page_index"], 1);
        assert_eq!(json["pages"][0]["path"], "page2.png");
        assert_eq!(json["pages"][0]["encoded_sha256"], sha256_hex(TINY_PNG_1X1));
        assert_eq!(json["pages"][1]["page_index"], 2);
        assert_eq!(json["pages"][1]["path"], "page10.png");
        assert_eq!(json["pages"][1]["encoded_sha256"], sha256_hex(TINY_PNG_1X1));

        let comic_info_three = br#"<?xml version="1.0" encoding="utf-8"?>
<ComicInfo><PageCount>3</PageCount></ComicInfo>"#;
        let mismatch = build_stream(&[
            (FILE, "ComicInfo.xml", comic_info_three),
            (FILE, "page1.png", TINY_PNG_1X1),
            (FILE, "page2.png", TINY_PNG_1X1),
        ]);
        assert!(validate_stream_bytes(ReaderKind::Cbz, &mismatch).is_err());

        let duplicate = build_stream(&[
            (FILE, "ComicInfo.xml", comic_info_two),
            (FILE, "comicinfo.xml", comic_info_two),
            (FILE, "page1.png", TINY_PNG_1X1),
            (FILE, "page2.png", TINY_PNG_1X1),
        ]);
        assert!(validate_stream_bytes(ReaderKind::Cbz, &duplicate).is_err());

        let nested = build_stream(&[
            (FILE, "nested/ComicInfo.xml", comic_info_two),
            (FILE, "page1.png", TINY_PNG_1X1),
            (FILE, "page2.png", TINY_PNG_1X1),
        ]);
        assert!(validate_stream_bytes(ReaderKind::Cbz, &nested).is_err());

        let unknown_entry = build_stream(&[
            (FILE, "notes.txt", b"extra"),
            (FILE, "page1.png", TINY_PNG_1X1),
        ]);
        assert!(validate_stream_bytes(ReaderKind::Cbz, &unknown_entry).is_err());

        let metadata_only = build_stream(&[(FILE, "ComicInfo.xml", comic_info_two)]);
        assert!(validate_stream_bytes(ReaderKind::Cbz, &metadata_only).is_err());
    }

    #[test]
    fn validate_cbz_stream_emits_contiguous_page_index_and_encoded_digest_for_gapped_order() {
        let comic_info_three = br#"<?xml version="1.0" encoding="utf-8"?>
<ComicInfo><PageCount>3</PageCount></ComicInfo>"#;
        let stream = build_stream(&[
            (FILE, "ComicInfo.xml", comic_info_three),
            (FILE, "10.png", TINY_PNG_1X1),
            (FILE, "2.png", TINY_PNG_1X1),
            (FILE, "1.png", TINY_PNG_1X1),
        ]);
        let json = validate_stream_bytes(ReaderKind::Cbz, &stream).unwrap();
        assert_eq!(json["page_count"], 3);
        assert_eq!(json["declared_page_count"], 3);

        let expected_encoded = sha256_hex(TINY_PNG_1X1);
        let pages = json["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 3);
        for (idx, expected_path) in ["1.png", "2.png", "10.png"].iter().enumerate() {
            assert_eq!(pages[idx]["page_index"], (idx + 1) as u64);
            assert_eq!(pages[idx]["path"], *expected_path);
            assert_eq!(pages[idx]["encoded_sha256"], expected_encoded);
            assert_ne!(pages[idx]["encoded_sha256"], pages[idx]["rgba_sha256"]);
        }

        let mut bad_index = json.clone();
        bad_index["pages"][0]["page_index"] = serde_json::json!(0);
        assert!(validate_worker_manifest(&bad_index, ReaderKind::Cbz).is_err());

        let mut bad_digest = json;
        bad_digest["pages"][0]["encoded_sha256"] = serde_json::json!("not-hex");
        assert!(validate_worker_manifest(&bad_digest, ReaderKind::Cbz).is_err());
    }

    #[test]
    fn attach_source_sha256_validates_child_manifest_and_attaches_only_hash() {
        let cbz_stream = build_stream(&[(FILE, "page1.png", TINY_PNG_1X1)]);
        let manifest = validate_stream_bytes(ReaderKind::Cbz, &cbz_stream).unwrap();
        let expected_hash = sha256_hex(b"PK\x03\x04cbz-bytes");

        let attached =
            attach_source_sha256(manifest.clone(), ReaderKind::Cbz, expected_hash.clone()).unwrap();
        assert_eq!(attached["source_sha256"], expected_hash);
        assert_eq!(attached["kind"], "cbz");
        assert!(attached.get("path").is_none());
        assert!(attached.get("user").is_none());

        assert!(
            attach_source_sha256(manifest.clone(), ReaderKind::Epub, expected_hash.clone())
                .is_err()
        );
        assert!(attach_source_sha256(attached, ReaderKind::Cbz, expected_hash.clone()).is_err());

        let incomplete = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "kind": "cbz",
        });
        assert!(attach_source_sha256(incomplete, ReaderKind::Cbz, expected_hash).is_err());
    }

    #[test]
    fn read_bounded_stable_zip_rejects_symlinks_wrong_magic_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let valid_path = dir.path().join("ok.cbz");
        fs::write(&valid_path, b"PK\x03\x04payload").unwrap();
        assert_eq!(
            read_bounded_stable_zip(&valid_path, 64).unwrap(),
            b"PK\x03\x04payload"
        );
        assert!(read_bounded_stable_zip(&valid_path, 4).is_err());

        let symlink_path = dir.path().join("link.cbz");
        std::os::unix::fs::symlink(&valid_path, &symlink_path).unwrap();
        assert!(read_bounded_stable_zip(&symlink_path, 64).is_err());

        let bad_magic_path = dir.path().join("bad.epub");
        fs::write(&bad_magic_path, b"NOTAZIP").unwrap();
        assert!(read_bounded_stable_zip(&bad_magic_path, 64).is_err());
    }

    #[test]
    fn validate_cbz_stream_extracts_comic_info_identity_and_rejects_malformed_manifests() {
        let no_identity_stream = build_stream(&[
            (
                FILE,
                "ComicInfo.xml",
                br#"<?xml version="1.0" encoding="utf-8"?><ComicInfo><PageCount>1</PageCount></ComicInfo>"#,
            ),
            (FILE, "01.png", TINY_PNG_1X1),
        ]);
        let no_identity_json = validate_stream_bytes(ReaderKind::Cbz, &no_identity_stream).unwrap();
        assert!(no_identity_json.get("comic_info").is_none());
        assert!(validate_worker_manifest(&no_identity_json, ReaderKind::Cbz).is_ok());

        let with_identity_stream = build_stream(&[
            (
                FILE,
                "ComicInfo.xml",
                br#"<?xml version="1.0" encoding="utf-8"?>
<ComicInfo>
  <Series>Saga</Series>
  <Number>12</Number>
  <Volume>2</Volume>
  <LanguageISO>en</LanguageISO>
  <PageCount>1</PageCount>
</ComicInfo>"#,
            ),
            (FILE, "01.png", TINY_PNG_1X1),
        ]);
        let with_identity_json =
            validate_stream_bytes(ReaderKind::Cbz, &with_identity_stream).unwrap();
        assert_eq!(with_identity_json["comic_info"]["series"], "Saga");
        assert_eq!(with_identity_json["comic_info"]["number"], "12");
        assert_eq!(with_identity_json["comic_info"]["volume"], "2");
        assert_eq!(with_identity_json["comic_info"]["language_iso"], "en");
        assert!(validate_worker_manifest(&with_identity_json, ReaderKind::Cbz).is_ok());

        let mut bad_type = with_identity_json.clone();
        bad_type["comic_info"] = serde_json::json!("Saga");
        assert!(validate_worker_manifest(&bad_type, ReaderKind::Cbz).is_err());

        let mut null_info = with_identity_json.clone();
        null_info["comic_info"] = serde_json::Value::Null;
        assert!(validate_worker_manifest(&null_info, ReaderKind::Cbz).is_err());

        let mut empty_info = with_identity_json.clone();
        empty_info["comic_info"] = serde_json::json!({});
        assert!(validate_worker_manifest(&empty_info, ReaderKind::Cbz).is_err());

        let mut injected_field = with_identity_json.clone();
        injected_field["comic_info"]["extra"] = serde_json::json!("injected");
        assert!(validate_worker_manifest(&injected_field, ReaderKind::Cbz).is_err());

        let mut overlong_field = with_identity_json;
        overlong_field["comic_info"]["series"] = serde_json::json!("x".repeat(1024));
        assert!(validate_worker_manifest(&overlong_field, ReaderKind::Cbz).is_err());

        let epub_with_comic_info = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "kind": "epub",
            "rootfile_path": "OEBPS/content.opf",
            "spine_count": 1,
            "resource_count": 1,
            "resources": [],
            "comic_info": { "series": "Saga" },
        });
        assert!(validate_worker_manifest(&epub_with_comic_info, ReaderKind::Epub).is_err());
    }

    #[test]
    fn validate_cbz_files_with_extract_selects_exact_ordered_page_bytes() {
        let mut second_png = TINY_PNG_1X1.to_vec();
        // Flip a harmless tEXt/trailing byte? Instead use a valid 1x1 PNG with identical IDAT
        // or test distinct ordering with a 2-page CBZ where page 2 is 10.png and page 1 is 2.png.
        // Here we verify natural numeric order selects 2.png for page 1 and rejects out-of-range.
        second_png.shrink_to_fit();
        let stream = build_stream(&[
            (
                FILE,
                "ComicInfo.xml",
                br#"<?xml version="1.0" encoding="utf-8"?><ComicInfo><PageCount>2</PageCount></ComicInfo>"#,
            ),
            (FILE, "10.png", TINY_PNG_1X1),
            (FILE, "2.png", &second_png),
        ]);
        let files = parse_native_stream(&stream).unwrap();

        let (manifest_none, selected_none) = validate_cbz_files_with_extract(&files, None).unwrap();
        assert_eq!(manifest_none["page_count"], 2);
        assert!(selected_none.is_none());

        let (manifest, selected_1) = validate_cbz_files_with_extract(&files, Some(1)).unwrap();
        assert_eq!(manifest["pages"][0]["path"], "2.png");
        assert_eq!(selected_1.unwrap(), TINY_PNG_1X1);

        let (_, selected_2) = validate_cbz_files_with_extract(&files, Some(2)).unwrap();
        assert_eq!(selected_2.unwrap(), TINY_PNG_1X1);

        assert!(validate_cbz_files_with_extract(&files, Some(0)).is_err());
        assert!(validate_cbz_files_with_extract(&files, Some(3)).is_err());
    }

    #[test]
    fn verify_manifest_page_match_and_private_output_reject_mismatches() {
        let cbz_stream = build_stream(&[(FILE, "01.png", TINY_PNG_1X1)]);
        let manifest = validate_stream_bytes(ReaderKind::Cbz, &cbz_stream).unwrap();
        let encoded_sha = sha256_hex(TINY_PNG_1X1);
        let rgba_sha = manifest["pages"][0]["rgba_sha256"]
            .as_str()
            .unwrap()
            .to_string();

        let verified_page = monarr_core::VerifiedReaderPage {
            page_index: 1,
            width: 1,
            height: 1,
            encoded_sha256: encoded_sha.clone(),
            rgba_sha256: rgba_sha.clone(),
        };
        assert_eq!(
            verify_manifest_page_match(&manifest, &verified_page).unwrap(),
            TINY_PNG_1X1.len()
        );

        let mut wrong_width = verified_page.clone();
        wrong_width.width = 2;
        assert!(verify_manifest_page_match(&manifest, &wrong_width).is_err());

        let mut wrong_digest = verified_page.clone();
        wrong_digest.encoded_sha256 = "0".repeat(64);
        assert!(verify_manifest_page_match(&manifest, &wrong_digest).is_err());

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join(EXTRACTED_PAGE_NAME);
        write_private_file(&out_path, TINY_PNG_1X1, "extracted page output").unwrap();
        let mode = fs::symlink_metadata(&out_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            read_private_extracted_page(&out_path, TINY_PNG_1X1.len(), &encoded_sha).unwrap(),
            TINY_PNG_1X1
        );
        assert!(
            read_private_extracted_page(&out_path, TINY_PNG_1X1.len(), &"f".repeat(64)).is_err()
        );
        assert!(
            read_private_extracted_page(&out_path, TINY_PNG_1X1.len() + 1, &encoded_sha).is_err()
        );

        let link_path = dir.path().join("page-link.bin");
        std::os::unix::fs::symlink(&out_path, &link_path).unwrap();
        assert!(read_private_extracted_page(&link_path, TINY_PNG_1X1.len(), &encoded_sha).is_err());
    }

    #[test]
    fn extract_verified_page_rejects_invalid_requests_and_tampered_archives() {
        let dir = tempfile::tempdir().unwrap();
        let cbz_path = dir.path().join("book.cbz");
        let payload = b"PK\x03\x04tampered-or-not-real-zip";
        fs::write(&cbz_path, payload).unwrap();
        let source_sha = sha256_hex(payload);

        let valid_page = monarr_core::VerifiedReaderPage {
            page_index: 1,
            width: 1,
            height: 1,
            encoded_sha256: sha256_hex(TINY_PNG_1X1),
            rgba_sha256: "a".repeat(64),
        };

        let file = open_nofollow_readonly(&cbz_path).unwrap();
        assert!(extract_verified_page(file, "not-a-sha256", &valid_page).is_err());

        let mut bad_page = valid_page.clone();
        bad_page.page_index = 0;
        let file = open_nofollow_readonly(&cbz_path).unwrap();
        assert!(extract_verified_page(file, &source_sha, &bad_page).is_err());

        let file = open_nofollow_readonly(&cbz_path).unwrap();
        let wrong_source_sha = "b".repeat(64);
        assert!(extract_verified_page(file, &wrong_source_sha, &valid_page).is_err());

        let mut seeked = open_nofollow_readonly(&cbz_path).unwrap();
        seeked.seek(SeekFrom::End(0)).unwrap();
        let (_, read_back) = read_bounded_stable_zip_from_file(&mut seeked, 1024).unwrap();
        assert_eq!(read_back, payload);
    }
}
