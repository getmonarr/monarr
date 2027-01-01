//! Local file metadata shared by library scans, integrity and transcode checks.
//! Only the strict native projection can satisfy a metadata request by itself.
//! Container inventory requires a complete structural walk. Decoding is separate.
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

pub mod audio;
pub mod audio_part;
pub mod clock;
mod comments;
pub mod decode;
mod encode;
pub mod evidence;
mod flac;
pub mod fragmented;
mod input;
mod matroska;
pub mod middle_frame;
mod mp3;
mod mp4;
mod ogg;
mod opus;
pub mod publish;
mod standalone;
pub mod transcode;
pub mod transport;
pub mod trickplay;
pub mod verify;
mod video;
mod vorbis;
mod wave;

pub use input::positioned_reader;
pub use matroska::matroska_declared_truncation;
pub use mp4::mp4_declared_truncation;

pub use middle_frame::{
    verify_audio_middle_frame, MiddleFrameCodec, MiddleFrameError, MiddleFrameProof,
};

const SAFE_CHILD_ENV_KEYS: &[&str] = &[
    "PATH",
    "LANG",
    "TMPDIR",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
];

const SAFE_FFPROBE_FORMAT_WHITELIST: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,avi,asf,mpeg,mpegts,mpegps,flv,ogg,flac,mp3,wav,aac,ac3,eac3,dts,truehd,aiff,ape,wv,tta,mxf,rm,ogv";

/// Build a `tokio::process::Command` for external media tools with the daemon environment
/// cleared and only minimal non-secret runtime variables forwarded (`LC_ALL=C`, plus `PATH`,
/// `LANG`, `TMPDIR`, and dynamic-loader library paths when set).
pub(crate) fn sanitized_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear();
    cmd.env("LC_ALL", "C");
    for key in SAFE_CHILD_ENV_KEYS {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd
}

/// Explicitly terminate and reap a child process on timeout, pipe-limit overflow, or read error.
pub(crate) async fn kill_and_reap(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn regular_file(path: &Path) -> io::Result<File> {
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "symlinks and non-regular files are rejected",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO at a supposed media path must not pin a blocking worker,
        // and symlinks must fail closed atomically via O_NOFOLLOW (`P2-05`).
        options.custom_flags(
            (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW).bits() as i32,
        );
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular media file",
        ));
    }
    Ok(file)
}

pub fn regular_file_nofollow(path: &Path) -> io::Result<Option<File>> {
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A FIFO at a supposed media path must not pin a blocking worker,
        // and a symlink must not be followed between metadata and open.
        options.custom_flags(
            (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOFOLLOW).bits() as i32,
        );
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular media file",
        ));
    }
    Ok(Some(file))
}

/// Bounded native music identifiers extracted from a verified regular FLAC file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlacTrackTags {
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub recording_id: Option<String>,
    pub release_id: Option<String>,
    pub release_track_id: Option<String>,
}

/// Extract bounded Vorbis music identifiers from a verified regular FLAC file.
/// Returns `Ok(None)` for symlinks, unsupported files, unverified streams, or
/// malformed/duplicate/inconsistent identifier tags.
pub fn flac_track_tags(path: &Path) -> io::Result<Option<FlacTrackTags>> {
    let Some(mut file) = regular_file_nofollow(path)? else {
        return Ok(None);
    };
    let len = file.metadata()?.len();
    if len < 42 {
        return Ok(None);
    }
    flac::track_tags(&mut file, len)
}

/// Return only fields used by Monarr in FFprobe's JSON shape. Unsupported or
/// ambiguous audio metadata returns None.
/// Run on a blocking thread when called from an async task.
pub fn probe(path: &Path) -> io::Result<Option<Value>> {
    probe_with_mp4_timing(path, Mp4Timing::default())
}

/// FFprobe's MOV demuxer changed which clock it projects into format.duration.
/// The AAC stream's presentation time is independent of this choice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mp4Timing {
    MovieHeader,
    Presentation,
}

impl Default for Mp4Timing {
    fn default() -> Self {
        if cfg!(feature = "ffprobe4-mp4-timing") {
            Self::MovieHeader
        } else {
            Self::Presentation
        }
    }
}

impl Mp4Timing {
    pub async fn for_ffprobe(bin: &Path) -> Self {
        if bin.as_os_str().is_empty() {
            Self::default()
        } else {
            Self::reference_timing(bin).await
        }
    }

    fn from_banner(stdout: &[u8]) -> Option<Self> {
        let banner = std::str::from_utf8(stdout).ok()?.lines().next()?;
        let release = banner
            .strip_prefix("ffprobe version ")?
            .split_whitespace()
            .next()?;
        let major = release
            .trim_start_matches('n')
            .split_once('.')?
            .0
            .parse::<u16>()
            .ok()?;
        match major {
            4 | 5 => Some(Self::MovieHeader),
            6.. => Some(Self::Presentation),
            _ => None,
        }
    }

    async fn detect(bin: &Path) -> Option<Self> {
        let mut child = sanitized_command(bin)
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let Some(stdout_pipe) = child.stdout.take() else {
            kill_and_reap(&mut child).await;
            return None;
        };
        let Ok(stdout) = bounded_read(stdout_pipe, "version", 32 * 1024).await else {
            kill_and_reap(&mut child).await;
            return None;
        };
        if !child.wait().await.ok()?.success() {
            return None;
        }
        Self::from_banner(&stdout)
    }

    /// Cache even unavailable helpers. A path change selects a separate profile,
    /// and a restart picks up an in-place tool upgrade. Concurrent scans share
    /// the first bounded lookup instead of launching one process per file.
    async fn reference_timing(bin: &Path) -> Self {
        use std::path::PathBuf;
        use tokio::sync::Mutex;
        static CACHE: Mutex<Vec<(PathBuf, Mp4Timing)>> = Mutex::const_new(Vec::new());
        if cfg!(feature = "ffprobe4-mp4-timing") {
            return Self::MovieHeader;
        }
        let mut cache = CACHE.lock().await;
        if let Some((_, profile)) = cache.iter().find(|(key, _)| key == bin) {
            return *profile;
        }
        let profile = tokio::time::timeout(Duration::from_secs(2), Self::detect(bin))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if cache.len() >= 8 {
            cache.remove(0);
        }
        cache.push((bin.to_owned(), profile));
        profile
    }
}

/// Native projection with a preselected reference clock. No helper is run here.
pub fn probe_with_mp4_timing(path: &Path, timing: Mp4Timing) -> io::Result<Option<Value>> {
    audio_report(regular_file(path)?, timing)
}

fn audio_report(mut file: File, timing: Mp4Timing) -> io::Result<Option<Value>> {
    let len = file.metadata()?.len();
    if len < 12 {
        return Ok(None);
    }
    let mut head = [0; 12];
    file.read_exact(&mut head)?;
    if head.starts_with(b"FORM") && &head[8..] == b"AIFF" {
        return standalone::aiff(&mut file, len, &head);
    }
    if head[0] == 0xff && head[1] & 0xf6 == 0xf0 {
        return standalone::adts(&mut file, len);
    }
    if head.starts_with(b"fLaC") {
        return flac::metadata(&mut file, len);
    }
    if head.starts_with(b"OggS") {
        return ogg::metadata(&mut file, len);
    }
    if head.starts_with(b"ID3") || (head[0] == 0xff && head[1] & 0xe7 == 0xe3) {
        return mp3::metadata(&mut file, len, &head);
    }
    if &head[4..8] == b"ftyp" && matches!(&head[8..], b"M4A " | b"isom") {
        return mp4::audio_metadata(&mut file, len, timing);
    }
    if &head[8..] == b"WAVE" && matches!(&head[..4], b"RIFF" | b"RF64") {
        return wave::metadata(&mut file, len, &head);
    }
    Ok(None)
}

/// Best-effort header evidence when reference metadata is unavailable.
/// The raw prefix supports legacy heuristics when structural parsing declines.
/// Never use either field to certify integrity or a destructive replacement.
pub struct Header {
    pub prefix: Vec<u8>,
    pub partial: Option<Value>,
}

fn probe_header_from_start(file: &mut File, len: u64) -> io::Result<Header> {
    let mut prefix = vec![0; len.min(128 * 1024) as usize];
    file.read_exact(&mut prefix)?;
    let partial = if prefix.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        matroska::metadata(&prefix, len)
    } else if prefix.get(4..8) == Some(b"ftyp") {
        mp4::metadata(file, len)
    } else {
        None
    };
    Ok(Header { prefix, partial })
}

pub fn probe_header(path: &Path) -> io::Result<Header> {
    let mut file = regular_file(path)?;
    let len = file.metadata()?.len();
    probe_header_from_start(&mut file, len)
}

/// Probe header metadata from an already-verified regular file descriptor
/// without path lookup, reading from offset 0 and restoring the caller's
/// file position even on error.
pub fn probe_verified_header(file: &mut File) -> io::Result<Header> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular media file",
        ));
    }
    let saved_pos = file.stream_position()?;
    let result = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| probe_header_from_start(file, metadata.len()));
    let restore = file.seek(SeekFrom::Start(saved_pos));
    match (result, restore) {
        (Ok(header), Ok(_)) => Ok(header),
        (Err(err), _) => Err(err),
        (Ok(_), Err(err)) => Err(err),
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Profile {
    Metadata,
    Integrity,
    Transcode,
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("failed to launch ffprobe: {0}")]
    Launch(io::Error),
    #[error("native media inspection failed: {0}")]
    Io(#[from] io::Error),
    #[error("media inspection {0} exceeded {1} bytes")]
    Limit(&'static str, u64),
    #[error("media inspection timed out after {0}s")]
    Timeout(u64),
}

async fn bounded_read(
    input: impl AsyncRead + Unpin,
    name: &'static str,
    limit: u64,
) -> Result<Vec<u8>, ProbeError> {
    let mut bytes = Vec::new();
    input.take(limit + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > limit {
        return Err(ProbeError::Limit(name, limit));
    }
    Ok(bytes)
}

/// Read complete, unambiguous Matroska audio on a pinned file descriptor.
pub async fn matroska_audio_sha256(path: &Path) -> Option<String> {
    let value = evidence::collect(path, "mkv").await.ok()?;
    let digest = value.as_str()?;
    (digest.len() == 64
        && digest.bytes().all(|b| b.is_ascii_hexdigit())
        && digest != "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        .then(|| digest.to_owned())
}

/// Compatibility adapter. The supplied executable path is ignored.
pub async fn single_audio_sha256(_ffmpeg_bin: &Path, path: &Path) -> Option<String> {
    matroska_audio_sha256(path).await
}

fn color_field(stream: &mut Value, name: &str, code: u64) {
    let value = match (name, code) {
        ("color_transfer", 16) => "smpte2084",
        ("color_transfer", 18) => "arib-std-b67",
        ("color_primaries", 9) => "bt2020",
        ("color_space", 9) => "bt2020nc",
        ("color_space", 10) => "bt2020c",
        ("color_transfer" | "color_space" | "color_primaries", 1) => "bt709",
        _ => return,
    };
    stream[name] = Value::from(value);
}

fn is_known_native_magic(head: &[u8], file_len: u64) -> bool {
    if head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) && matroska_declared_truncation(head, file_len) {
        return true;
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        let declared = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]])) + 8;
        if declared != file_len {
            return true;
        }
    }
    false
}

fn metadata_report(file: File) -> Result<Value, ProbeError> {
    metadata_report_with_timing(file, Mp4Timing::default())
}

fn metadata_report_with_timing(mut file: File, timing: Mp4Timing) -> Result<Value, ProbeError> {
    file.rewind()?;
    let len = file.metadata()?.len();
    let mut report = match audio_report(file.try_clone()?, timing)? {
        Some(report) => report,
        None => {
            let mut header = probe_verified_header(&mut file)?;
            if is_known_native_magic(&header.prefix, len) {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated container header",
                )
                .into());
            }
            let complete = header.partial.is_some()
                && if header.prefix.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
                    header
                        .partial
                        .as_mut()
                        .is_some_and(|doc| matroska::inventory(&mut file, &header.prefix, len, doc))
                } else {
                    mp4::inventory(&mut file, len)
                };
            header.partial.filter(|_| complete).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "incomplete or unsupported media inventory",
                )
            })?
        }
    };
    if file.metadata()?.len() != len {
        return Err(io::Error::other("media changed during inspection").into());
    }
    let streams = report["streams"]
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "empty media inventory"))?;
    report["format"]["nb_streams"] = Value::from(streams.len());
    report["format"]["size"] = Value::String(len.to_string());
    if report["format"].get("bit_rate").is_none() {
        if let Some(seconds) = report["format"]["duration"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0)
        {
            report["format"]["bit_rate"] =
                Value::String(((len as f64 * 8.0 / seconds) as u64).to_string());
        }
    }
    Ok(report)
}

/// Probe media metadata natively first; when native container inspection declines
/// (`ErrorKind::Unsupported`) and a non-empty `bin` path is supplied, invoke the
/// configured `ffprobe` binary (`bin`) under strict environment and format isolation.
pub async fn ffprobe(bin: &Path, path: &Path, profile: Profile) -> Result<Output, ProbeError> {
    let timing = if bin.as_os_str().is_empty() {
        Mp4Timing::default()
    } else {
        Mp4Timing::for_ffprobe(bin).await
    };
    let path_owned = path.to_owned();
    let seconds = match profile {
        Profile::Metadata => 10,
        Profile::Integrity => 15,
        Profile::Transcode => 30,
    };
    let task = tokio::task::spawn_blocking(move || {
        let file = regular_file_nofollow(&path_owned)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "refusing symlink media path")
        })?;
        let report = metadata_report_with_timing(file, timing)?;
        let stdout = serde_json::to_vec(&report).map_err(io::Error::other)?;
        if stdout.len() > 512 * 1024 {
            return Err(ProbeError::Limit("metadata", 512 * 1024));
        }
        Ok(Output {
            status: Default::default(),
            stdout,
            stderr: Vec::new(),
        })
    });
    let native_res = tokio::time::timeout(Duration::from_secs(seconds), task)
        .await
        .map_err(|_| ProbeError::Timeout(seconds))?
        .map_err(io::Error::other)?;
    match native_res {
        Ok(out) => Ok(out),
        Err(ProbeError::Io(ref io_err))
            if io_err.kind() == io::ErrorKind::Unsupported && !bin.as_os_str().is_empty() =>
        {
            run_external_ffprobe(bin, path, profile).await
        }
        Err(err) => Err(err),
    }
}

async fn run_external_ffprobe(
    bin: &Path,
    path: &Path,
    profile: Profile,
) -> Result<Output, ProbeError> {
    let checked = regular_file_nofollow(path)?.ok_or_else(|| {
        ProbeError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing symlink media path",
        ))
    })?;
    drop(checked);
    let timeout_secs = match profile {
        Profile::Metadata => 10,
        Profile::Integrity => 15,
        Profile::Transcode => 30,
    };
    let mut cmd = sanitized_command(bin);
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        SAFE_FFPROBE_FORMAT_WHITELIST,
        "-of",
        "json",
    ]);
    match profile {
        Profile::Metadata | Profile::Integrity => cmd.args(["-show_format", "-show_streams"]),
        Profile::Transcode => cmd.args([
            "-show_entries",
            "stream=codec_type,codec_name,width,height:format=duration",
        ]),
    };
    let mut child = cmd
        .arg(std::path::absolute(path)?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(ProbeError::Launch)?;
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            kill_and_reap(&mut child).await;
            return Err(io::Error::other("missing stdout").into());
        }
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => {
            kill_and_reap(&mut child).await;
            return Err(io::Error::other("missing stderr").into());
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        let (stdout, stderr) = tokio::try_join!(
            bounded_read(stdout, "stdout", 512 * 1024),
            bounded_read(stderr, "stderr", 64 * 1024)
        )?;
        Ok::<_, ProbeError>(Output {
            status: child.wait().await?,
            stdout,
            stderr,
        })
    })
    .await;
    match result {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => {
            kill_and_reap(&mut child).await;
            Err(err)
        }
        Err(_) => {
            kill_and_reap(&mut child).await;
            Err(ProbeError::Timeout(timeout_secs))
        }
    }
}

#[cfg(any(test, feature = "reference-tools"))]
/// Drain both pipes concurrently under a single deadline, using a cleared minimal child
/// environment (`sanitized_command`), pre-spawn non-symlink regular-file verification
/// (rejecting FIFOs/devices/symlinks immediately), `-format_whitelist` (excluding `hls`,
/// `dash`, `concat`, `image2`, etc.), and explicit kill+reap on timeout or output overflow.
pub async fn reference_probe(
    bin: &Path,
    path: &Path,
    profile: Profile,
) -> Result<Output, ProbeError> {
    run_external_ffprobe(bin, path, profile).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn single_audio_hash_requires_a_clean_nonempty_stream_on_bound_input() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("sample.mkv");
        let link = dir.path().join("link.mkv");
        let clip = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/gray-silence.mp4"
        ));
        let mut dest = File::create(&media).unwrap();
        transcode::convert(
            File::open(clip).unwrap(),
            &mut dest,
            &transcode::Options::new("copy", "mkv").unwrap(),
            || false,
        )
        .unwrap();
        drop(dest);
        symlink(&media, &link).unwrap();
        // Independently measured on the AAC payload of the original MP4.
        assert_eq!(
            single_audio_sha256(&dir.path().join("missing-ffmpeg"), &media)
                .await
                .as_deref(),
            Some("62d46a9b934be32ac9460ee0406e7cde7718f0b476160c7a2854269a86d3f801")
        );
        assert_eq!(matroska_audio_sha256(&link).await, None);
        assert_eq!(matroska_audio_sha256(clip).await, None);
        let len = std::fs::metadata(&media).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&media)
            .unwrap()
            .set_len(len / 2)
            .unwrap();
        assert_eq!(matroska_audio_sha256(&media).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn m4a_timing_is_cached_by_helper_and_respects_the_legacy_pin() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for (name, version, expected) in [
            ("legacy", "n4.4.1", Mp4Timing::MovieHeader),
            ("debian", "5.1.9-0+deb12u1", Mp4Timing::MovieHeader),
            ("nas", "6.1.2", Mp4Timing::Presentation),
            ("unknown", "custom", Mp4Timing::Presentation),
        ] {
            let bin = dir.path().join(name);
            std::fs::write(&bin, format!(
                "#!/bin/sh\n[ \"$*\" = -version ] || exit 1\necho x >> \"$0.calls\"\necho 'ffprobe version {version} Copyright'\n"
            )).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
            let profiles = tokio::join!(
                Mp4Timing::reference_timing(&bin),
                Mp4Timing::reference_timing(&bin)
            );
            let calls = bin.with_extension("calls");
            if cfg!(feature = "ffprobe4-mp4-timing") {
                assert_eq!(profiles, (Mp4Timing::MovieHeader, Mp4Timing::MovieHeader));
                assert!(!calls.exists());
            } else {
                assert_eq!(profiles, (expected, expected));
                assert_eq!(std::fs::read_to_string(calls).unwrap(), "x\n");
            }
        }
        assert_eq!(
            Mp4Timing::reference_timing(&dir.path().join("missing")).await,
            Mp4Timing::default()
        );
    }

    #[tokio::test]
    async fn pipe_caps_reject_overflow_instead_of_truncating_validation() {
        assert_eq!(
            bounded_read(&b"123"[..], "stdout", 3).await.unwrap(),
            b"123"
        );
        assert!(matches!(
            bounded_read(&b"1234"[..], "stderr", 3).await,
            Err(ProbeError::Limit("stderr", 3))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ffprobe_clears_monarr_secrets_and_rejects_symlinks_and_fifos() {
        use std::os::unix::fs::PermissionsExt;

        // Re-exec this single test with sentinel secrets in the parent env without unsafe set_var.
        if std::env::var_os("MONARR_VAULT_KEY").is_none() {
            let exe = std::env::current_exe().unwrap();
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "tests::ffprobe_clears_monarr_secrets_and_rejects_symlinks_and_fifos",
                ])
                .env("MONARR_VAULT_KEY", "probe-secret-sentinel")
                .env("MONARR_AUTH_TOKEN", "auth-secret-sentinel")
                .status()
                .unwrap();
            assert!(status.success(), "child env-isolation test failed");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("sample.mp3");
        std::fs::write(&media, b"fake").unwrap();

        let stub = dir.path().join("stub_ffprobe");
        std::fs::write(
            &stub,
            "#!/bin/sh\necho \"$*\" > \"$0.args\"\nenv > \"$0.env\"\nprintf '{\"format\":{\"format_name\":\"mp3\",\"duration\":\"1.0\"},\"streams\":[{\"codec_type\":\"audio\",\"codec_name\":\"mp3\",\"duration\":\"1.0\"}]}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700)).unwrap();

        let out = reference_probe(&stub, &media, Profile::Metadata)
            .await
            .unwrap();
        assert!(out.status.success());
        let env_dump = std::fs::read_to_string(stub.with_extension("env")).unwrap();
        assert!(
            !env_dump.contains("MONARR_VAULT_KEY")
                && !env_dump.contains("probe-secret-sentinel")
                && !env_dump.contains("MONARR_AUTH_TOKEN")
                && !env_dump.contains("auth-secret-sentinel"),
            "secret leaked into ffprobe child env: {env_dump}"
        );
        let args_dump = std::fs::read_to_string(stub.with_extension("args")).unwrap();
        assert!(args_dump.contains("-format_whitelist"));
        assert!(!args_dump.contains("hls") && !args_dump.contains("concat"));

        // Reject symlink media path pre-spawn.
        let sym = dir.path().join("link.mp3");
        std::os::unix::fs::symlink(&media, &sym).unwrap();
        assert!(matches!(
            reference_probe(&stub, &sym, Profile::Metadata).await,
            Err(ProbeError::Io(ref e)) if e.kind() == io::ErrorKind::InvalidInput
        ));

        // Reject FIFO media path immediately without blocking.
        let fifo = dir.path().join("pipe.mp3");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        assert!(matches!(
            reference_probe(&stub, &fifo, Profile::Metadata).await,
            Err(ProbeError::Io(ref e)) if e.kind() == io::ErrorKind::InvalidInput
        ));

        // A forged helper cannot certify malformed native audio.
        let never = dir.path().join("no-helper");
        assert!(audio_part::inspect_audio_part(&never, &never, &media)
            .await
            .is_err());

        // Configured custom ffprobe binary path is honored by `ffprobe(bin, ...)` on non-native containers (e.g. MPEG-TS).
        let ts_file = dir.path().join("capture.ts");
        std::fs::write(&ts_file, [0x47u8; 188]).unwrap();
        let custom_bin = dir.path().join("custom_opt_ffprobe");
        std::fs::write(
            &custom_bin,
            "#!/bin/sh\nif [ \"$*\" = \"-version\" ]; then echo 'ffprobe version 6.1.2 Copyright'; exit 0; fi\necho \"$*\" > \"$0.invoked\"\nprintf '{\"format\":{\"format_name\":\"mpegts\",\"duration\":\"12.0\"},\"streams\":[{\"index\":0,\"codec_type\":\"video\",\"codec_name\":\"h264\",\"width\":1920,\"height\":1080}]}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&custom_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let custom_out = ffprobe(&custom_bin, &ts_file, Profile::Metadata)
            .await
            .expect("custom ffprobe binary path must be honored");
        assert!(custom_out.status.success());
        assert!(custom_bin.with_extension("invoked").exists());
        let parsed: Value = serde_json::from_slice(&custom_out.stdout).unwrap();
        assert_eq!(parsed["format"]["format_name"], "mpegts");
    }
}

#[cfg(test)]
mod wave_tests {
    use super::*;

    #[tokio::test]
    async fn native_profiles_ignore_helper_and_reject_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.wav");
        let wave = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x04\0\0\0\0\0\0\0";
        std::fs::write(&path, wave).unwrap();
        for profile in [Profile::Metadata, Profile::Integrity, Profile::Transcode] {
            let out = ffprobe(Path::new("/missing"), &path, profile)
                .await
                .unwrap();
            assert!(out.status.success());
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report["format"]["nb_streams"], 1);
            assert_eq!(report["streams"][0]["channels"], 2);
        }
        std::fs::write(&path, &wave[..wave.len() - 1]).unwrap();
        assert!(ffprobe(Path::new("/missing"), &path, Profile::Integrity)
            .await
            .is_err());
    }

    #[test]
    fn unsupported_or_inconsistent_wave_headers_defer_to_reference() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut wave = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x04\0\0\0\0\0\0\0".to_vec();
        std::fs::write(file.path(), &wave).unwrap();
        let report = probe(file.path()).unwrap().unwrap();
        assert_eq!(report["streams"][0]["codec_name"], "pcm_s16le");
        assert_eq!(report["streams"][0]["bit_rate"], "1536000");
        assert_eq!(report["format"]["duration"], "0.000021");
        for (pos, replacement) in [
            (4, 39),   // RIFF length mismatch
            (16, 255), // oversized format
            (20, 3),   // float
            (22, 6),   // unsupported layout
            (28, 1),   // contradictory byte rate
            (32, 0),   // invalid block align
            (40, 3),   // incomplete sample
            (40, 5),   // payload past EOF
        ] {
            let original = std::mem::replace(&mut wave[pos], replacement);
            std::fs::write(file.path(), &wave).unwrap();
            assert!(probe(file.path()).unwrap().is_none(), "offset {pos}");
            wave[pos] = original;
        }
    }

    #[test]
    fn pcm_rf64_checks_large_sizes_before_accepting_a_stream() {
        // Simulate a 4 GiB payload with only the header readable. Even a
        // successful inspection must not read or allocate the sample data.
        let mut header = b"RF64\xff\xff\xff\xffWAVEds64\x1c\0\0\0".to_vec();
        let bytes = 1u64 << 32;
        let len = bytes + 80;
        header.extend((len - 8).to_le_bytes());
        header.extend(bytes.to_le_bytes());
        header.extend((bytes / 4).to_le_bytes());
        header.extend([0; 4]);
        header.extend(
            b"fmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\xff\xff\xff\xff",
        );
        let inspect = |data: &[u8]| {
            wave::metadata(
                &mut std::io::Cursor::new(data),
                len,
                data[..12].try_into().unwrap(),
            )
            .unwrap()
        };
        let report = inspect(&header).unwrap();
        assert_eq!(report["streams"][0]["duration_ts"], bytes / 4);
        assert_eq!(report["format"]["size"], len.to_string());
        for i in [4, 12, 16, 20, 28, 36, 44, 76] {
            let mut bad = header.clone();
            bad[i] ^= 1;
            assert!(
                inspect(&bad).is_none(),
                "accepted invalid RF64 field at {i}"
            );
        }
        // Even after padding to the same file length, a partial frame is invalid.
        header[28..36].copy_from_slice(&(bytes - 1).to_le_bytes());
        assert!(inspect(&header).is_none());
        header[28..36].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(inspect(&header).is_none());
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg and ffprobe on PATH"]
    async fn pcm_metadata_matches_reference() {
        let dir = tempfile::tempdir().unwrap();
        let codecs = [
            "pcm_u8",
            "pcm_s16le",
            "pcm_s24le",
            "pcm_s32le",
            "pcm_f32le",
            "pcm_f64le",
        ];
        let basic = codecs
            .into_iter()
            .flat_map(|codec| [("mono", codec, false), ("stereo", codec, false)]);
        let surround = [
            "mono",
            "stereo",
            "2.1",
            "3.0",
            "3.0(back)",
            "4.0",
            "quad",
            "quad(side)",
            "3.1",
            "5.0",
            "5.0(side)",
            "4.1",
            "5.1",
            "5.1(side)",
            "6.0",
            "6.0(front)",
            "hexagonal",
            "6.1",
            "6.1(back)",
            "6.1(front)",
            "7.0",
            "7.0(front)",
            "7.1",
            "7.1(wide)",
            "7.1(wide-side)",
            "octagonal",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, layout)| {
            (
                layout,
                ["pcm_s24le", "pcm_f32le", "pcm_s16le", "pcm_f64le"][i % 4],
                i % 3 != 2,
            )
        });
        for (i, (layout, codec, rf64)) in basic.chain(surround).enumerate() {
            let path = dir.path().join(format!("{i}.wav"));
            assert!(Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=480:sample_rate=44100",
                    "-t",
                    // FFmpeg 4.4 includes alignment padding in some RF64 data
                    // lengths. Use whole frames with even byte counts for RF64.
                    if rf64 { "0.12" } else { "0.125" },
                    "-c:a",
                    codec,
                    "-channel_layout",
                    layout,
                    "-rf64",
                    if rf64 { "always" } else { "never" },
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success());
            let output = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                .await
                .unwrap();
            assert!(output.status.success());
            let reference: Value = serde_json::from_slice(&output.stdout).unwrap();
            let native = probe(&path)
                .unwrap()
                .unwrap_or_else(|| panic!("deferred {codec}, {layout}, RF64={rf64}"));
            assert_eq!(reference["streams"].as_array().unwrap().len(), 1);
            if i >= codecs.len() * 2 {
                assert_eq!(native["streams"][0]["channel_layout"], layout);
            }
            for section in ["/format", "/streams/0"] {
                for (key, value) in native.pointer(section).unwrap().as_object().unwrap() {
                    let pointer = format!("{section}/{key}");
                    assert_eq!(
                        reference.pointer(&pointer),
                        Some(value),
                        "mismatch at {pointer} ({codec}, {layout}, RF64={rf64})"
                    );
                }
            }
            if codec == "pcm_f32le" && layout == "stereo" {
                let original = std::fs::read(&path).unwrap();
                let offset = |tag| original.windows(4).position(|v| v == tag).unwrap() + 8;
                let fmt = offset(b"fmt ");
                let fact = offset(b"fact");
                for index in [fmt + 18, fmt + 20, fmt + 26, fact] {
                    let mut bad = original.clone();
                    bad[index] ^= 1;
                    std::fs::write(&path, bad).unwrap();
                    assert!(probe(&path).unwrap().is_none(), "bad field at {index}");
                }
            }
        }
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    fn compare_projection(native: &Value, reference: &Value, path: &str) {
        match native {
            Value::Object(map) => {
                for (name, value) in map {
                    let reference = reference
                        .get(name)
                        .unwrap_or_else(|| panic!("missing {path}/{name}"));
                    compare_projection(value, reference, &format!("{path}/{name}"));
                }
            }
            Value::Array(items) => {
                let expected = reference.as_array().unwrap();
                assert_eq!(items.len(), expected.len(), "{path}");
                for (index, (item, target)) in items.iter().zip(expected).enumerate() {
                    compare_projection(item, target, &format!("{path}/{index}"));
                }
            }
            _ => assert_eq!(native, reference, "{path}"),
        }
    }

    #[test]
    fn oversized_atoms_and_unknown_leaf_lengths_cannot_invent_tracks() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        for bytes in [
            &b"\0\0\0\x10ftypisom\0\0\0\0\0\0\0\x01moov\xff\xff\xff\xff\xff\xff\xff\xffavc1"[..],
            &b"\0\0\0\x10ftypisom\0\0\0\0\0\0\0\x07moovmp4a"[..],
            &b"\x1aE\xdf\xa3\xffV_MPEG4/ISO/AVC"[..],
            &b"\x1aE\xdf\xa3\x8bB\x82\x88matroska\x18S\x80g\xff\x16T\xaek\xffA_AAC"[..],
        ] {
            std::fs::write(tmp.path(), bytes).unwrap();
            assert!(probe(tmp.path()).unwrap().is_none());
            assert!(probe_header(tmp.path()).unwrap().partial.is_none());
        }
    }

    #[test]
    fn probe_verified_header_reads_from_zero_restores_position_and_ignores_swapped_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("media.mkv");
        let mkv: &[u8] = &[
            0x1a, 0x45, 0xdf, 0xa3, 0x8b, 0x42, 0x82, 0x88, b'm', b'a', b't', b'r', b'o', b's',
            b'k', b'a', 0x18, 0x53, 0x80, 0x67, 0xff, 0x15, 0x49, 0xa9, 0x66, 0x8e, 0x2a, 0xd7,
            0xb1, 0x83, 0x0f, 0x42, 0x40, 0x44, 0x89, 0x84, 0x41, 0x20, 0x00, 0x00, 0x16, 0x54,
            0xae, 0x6b, 0xa0, 0xae, 0x9e, 0x83, 0x81, 0x01, 0x86, 0x8f, b'V', b'_', b'M', b'P',
            b'E', b'G', b'4', b'/', b'I', b'S', b'O', b'/', b'A', b'V', b'C', 0xe0, 0x88, 0xb0,
            0x82, 0x05, 0x00, 0xba, 0x82, 0x02, 0xd0,
        ];
        std::fs::write(&path, mkv).unwrap();

        let expected = probe_header(&path).unwrap();
        assert!(expected.partial.is_some());

        let mut file = File::open(&path).unwrap();
        file.seek(SeekFrom::Start(13)).unwrap();

        let replacement = dir.path().join("replacement.mkv");
        std::fs::write(&replacement, b"not-media").unwrap();
        std::fs::rename(&replacement, &path).unwrap();

        let actual = probe_verified_header(&mut file).unwrap();
        assert_eq!(file.stream_position().unwrap(), 13);
        assert_eq!(actual.prefix, expected.prefix);
        assert_eq!(actual.partial, expected.partial);

        let mut dir_handle = File::open(dir.path()).unwrap();
        let err = probe_verified_header(&mut dir_handle)
            .err()
            .expect("non-regular directory handle must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let mut write_only = OpenOptions::new().write(true).open(&path).unwrap();
        write_only.seek(SeekFrom::Start(5)).unwrap();
        assert!(probe_verified_header(&mut write_only).is_err());
        assert_eq!(write_only.stream_position().unwrap(), 5);
    }

    #[test]
    fn flac_missing_or_inconsistent_streaminfo_and_tag_only_media_defer() {
        // 400 silent mono samples at 8 kHz (fLaC + STREAMINFO + 1 frame).
        const SILENCE: &[u8] = b"fLaC\x80\0\0\"\x02@\x02@\0\0\r\0\0\r\x01\xf4\0\xf0\0\0\x01\x90\
            kC\x1b\xf2\xda|\x93\x12\xb3\xe5\xc2\x1eg\xf6Y\x1b\xff\xf8t\x08\0\x01\x8f$\0\0\0}_";

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), SILENCE).unwrap();
        let report = probe(tmp.path()).unwrap().unwrap();
        assert_eq!(report["streams"][0]["codec_name"], "flac");
        assert_eq!(report["format"]["duration"], "0.050000");

        // Missing STREAMINFO (non-STREAMINFO first block) and truncated STREAMINFO.
        let mut missing_streaminfo = SILENCE.to_vec();
        missing_streaminfo[4] = 0x81;
        for bytes in [&missing_streaminfo[..], &SILENCE[..12], &SILENCE[..41]] {
            std::fs::write(tmp.path(), bytes).unwrap();
            assert!(probe(tmp.path()).unwrap().is_none());
        }

        // Zero sample count in STREAMINFO.
        let mut zero_samples = SILENCE.to_vec();
        zero_samples[21] &= 0xf0;
        zero_samples[22..26].fill(0);
        std::fs::write(tmp.path(), &zero_samples).unwrap();
        assert!(probe(tmp.path()).unwrap().is_none());

        // Disagreement between STREAMINFO and frame/container fields.
        for (pos, xor) in [
            (11, 1), // max_block_size != min_block_size
            (19, 1), // sample rate != frame rate
            (20, 2), // channels != frame channels
        ] {
            let mut mismatched = SILENCE.to_vec();
            mismatched[pos] ^= xor;
            std::fs::write(tmp.path(), &mismatched).unwrap();
            assert!(probe(tmp.path()).unwrap().is_none(), "offset {pos}");
        }

        let mut trailing = SILENCE.to_vec();
        trailing.push(0);
        for bytes in [&SILENCE[..SILENCE.len() - 1], &trailing[..]] {
            std::fs::write(tmp.path(), bytes).unwrap();
            assert!(probe(tmp.path()).unwrap().is_none());
        }

        // Tag-only / fake media must never be accepted as verified.
        let mut flac_tags_only = SILENCE[..42].to_vec();
        flac_tags_only[4] = 0x00;
        flac_tags_only.extend_from_slice(b"\x84\0\0\x08\0\0\0\0\0\0\0\0");
        let id3_fake = b"ID3\x04\0\0\0\0\0\x0a\0\0\0\0\0\0\0\0\0\0not-mp3-audio";
        for bytes in [&flac_tags_only[..], &id3_fake[..]] {
            std::fs::write(tmp.path(), bytes).unwrap();
            assert!(probe(tmp.path()).unwrap().is_none());
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg with libopus and ffprobe on PATH"]
    async fn opus_metadata_matches_reference() {
        let dir = tempfile::tempdir().unwrap();
        for (frame, rate, duration, channels) in [
            ("2.5", "48000", "1.23456", "2"),
            ("5", "8000", "0.031", "1"),
            ("10", "16000", "0.000125", "1"),
            ("20", "24000", "15.001", "2"),
            ("40", "48000", "0.125", "1"),
            ("60", "48000", "1.23456", "2"),
            ("80", "48000", "1.125", "1"),
            ("100", "48000", "2.723", "2"),
            ("120", "48000", "0.125", "2"),
        ] {
            let path = dir.path().join(format!("{frame}.opus"));
            assert!(Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=sample_rate={rate}"),
                    "-t",
                    duration,
                    "-ac",
                    channels,
                    "-c:a",
                    "libopus",
                    "-frame_duration",
                    frame,
                    "-metadata",
                    "title=café",
                    "-metadata:s:a",
                    "language=fra",
                    "-metadata",
                    &format!("comment={}", "a".repeat(300))
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success());
            compare_ogg(&path, frame).await;
        }
    }

    async fn compare_ogg(path: &Path, label: &str) -> Value {
        let output = reference_probe(Path::new("ffprobe"), path, Profile::Metadata)
            .await
            .unwrap();
        assert!(output.status.success());
        let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
        let native = probe(path)
            .unwrap()
            .unwrap_or_else(|| panic!("native probe declined {label}"));
        compare_projection(&native, &expected, label);
        assert_eq!(native["streams"][0]["tags"]["language"], "fra");
        assert_eq!(native["streams"][0]["tags"]["title"], "café");
        assert!(native["format"]["duration"].is_string());
        native
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg with libopus and ffprobe on PATH"]
    async fn opus_surround_and_continued_comments_match_reference() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = dir.path().join("tags.txt");
        // Force OpusTags across pages without relying on large command lines.
        std::fs::write(
            &metadata,
            format!(";FFMETADATA1\ncomment={}\n", "x".repeat(70_000)),
        )
        .unwrap();
        for (layout, frame) in [
            ("mono", "2.5"),
            ("stereo", "5"),
            ("3.0", "10"),
            ("quad", "40"),
            ("5.0", "60"),
            ("5.1", "20"),
            ("6.1", "80"),
            ("7.1", "120"),
        ] {
            let path = dir.path().join(format!("{layout}.opus"));
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=sample_rate=48000",
                "-i",
            ])
            .arg(&metadata)
            .args([
                "-map_metadata",
                "1",
                "-c:a",
                "libopus",
                "-channel_layout",
                layout,
                "-mapping_family",
                "1",
                "-frame_duration",
                frame,
                "-metadata",
                "title=café",
                "-metadata:s:a",
                "language=fra",
            ]);
            if layout == "5.1" {
                // Large pages and packets also exercise continued audio.
                cmd.args(["-t", "6.11", "-b:a", "640k", "-page_duration", "7000000"]);
            } else {
                cmd.args(["-t", "1.25"]);
            }
            assert!(cmd.arg(&path).status().await.unwrap().success(), "{layout}");
            compare_ogg(&path, layout).await;
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg with libvorbis and ffprobe on PATH"]
    async fn vorbis_modes_surround_and_continued_headers_match_reference() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = dir.path().join("tags.txt");
        std::fs::write(
            &metadata,
            format!(";FFMETADATA1\ncomment={}\n", "x".repeat(70_000)),
        )
        .unwrap();
        for (layout, rate, duration) in [
            ("mono", 8000, "0.000125"), // One sample and one mode
            ("stereo", 44100, "1.23456"),
            ("3.0", 16000, "2.1"),
            ("quad", 24000, "1.11"),
            ("5.0", 32000, "2.38"),
            ("5.1", 48000, "7.25"),
            ("6.1", 44100, "0.3"),
            ("7.1", 48000, "1.17"),
        ] {
            let path = dir.path().join(format!("{layout}.ogg"));
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=sample_rate={rate}"),
            ]);
            if layout == "5.1" {
                cmd.arg("-i").arg(&metadata).args([
                    "-map_metadata",
                    "1",
                    "-q:a",
                    "8",
                    "-page_duration",
                    "5000000",
                ]);
            }
            assert!(
                cmd.args([
                    "-t",
                    duration,
                    "-channel_layout",
                    layout,
                    "-c:a",
                    "libvorbis",
                    "-metadata",
                    "title=café",
                    "-metadata:s:a",
                    "language=fra",
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success(),
                "{layout}"
            );
            let native = compare_ogg(&path, layout).await;
            assert_eq!(native["streams"][0]["channel_layout"], layout);
            assert!(native["streams"][0]["bit_rate"].is_string());
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg and ffprobe on PATH"]
    async fn flac_metadata_matches_reference() {
        let dir = tempfile::tempdir().unwrap();
        for (channels, rate, sample_fmt, duration) in [
            ("1", "8000", "s16", "0.05"),
            ("2", "44100", "s32", "15.001"), // tail read and multi-byte frame number
            ("3", "44100", "s16", "0.125"),
            ("4", "48000", "s16", "0.125"),
            ("5", "96000", "s32", "0.25"),
            ("6", "48000", "s32", "0.125"),
            ("7", "44100", "s16", "0.125"),
            ("8", "48000", "s16", "0.125"),
        ] {
            let path = dir.path().join(format!("{channels}.flac"));
            assert!(Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=sample_rate={rate}"),
                    "-t",
                    duration,
                    "-c:a",
                    "flac",
                    "-ac",
                    channels,
                    "-sample_fmt",
                    sample_fmt,
                    "-metadata",
                    "title=fixture"
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success());
            let out = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                .await
                .unwrap();
            assert!(out.status.success());
            let reference: Value = serde_json::from_slice(&out.stdout).unwrap();
            let native = probe(&path).unwrap().unwrap();
            compare_projection(&native, &reference, channels);
            for pointer in [
                "/streams/0/codec_name",
                "/streams/0/channel_layout",
                "/streams/0/channels",
                "/streams/0/sample_rate",
                "/streams/0/bits_per_raw_sample",
                "/format/format_name",
                "/format/duration",
            ] {
                assert!(native.pointer(pointer).is_some(), "missing {pointer}");
            }
            if channels == "2" {
                let file = OpenOptions::new().write(true).open(&path).unwrap();
                let len = file.metadata().unwrap().len();
                assert!(len > 128 * 1024);
                file.set_len(len - 1).unwrap();
                assert!(probe(&path).unwrap().is_none());
            }
        }
    }

    #[tokio::test]
    #[ignore = "generated MP3 fixtures require ffmpeg with libmp3lame and ffprobe"]
    async fn mp3_matches_indexed_vbr_cbr_and_unindexed_cbr() {
        let dir = tempfile::tempdir().unwrap();
        for (i, (rate, channels, duration, policy, version)) in [
            (44100, "2", "1.23456", "vbr", "4"),
            (44100, "2", "1.23456", "cbr", "4"),
            (44100, "2", "1.23456", "raw", "4"),
            (44100, "1", "1.65", "vbr", "3"),
            (44100, "2", "1.83", "vbr", "0"),
            (44100, "1", "1.8", "raw", "0"),
            (44100, "1", "1.5", "cbr", "3"),
            (48000, "1", "2.55", "cbr", "4"),
            (48000, "2", "1.679", "vbr", "4"),
            (32000, "2", "2.0", "vbr", "3"),
            (24000, "1", "1.53", "vbr", "4"),
            (22050, "2", "2.14", "vbr", "4"),
            (16000, "2", "0.75", "vbr", "4"),
            (12000, "1", "1.2", "vbr", "4"),
            (11025, "2", "1.27", "vbr", "4"),
            (8000, "1", "1.22", "vbr", "4"),
            (8000, "1", "2.55", "cbr", "3"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("sample-{i}.mp3"));
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=sample_rate={rate}"),
                "-t",
                duration,
                "-ac",
                channels,
                "-c:a",
                "libmp3lame",
                "-id3v2_version",
                version,
            ]);
            if policy == "vbr" {
                cmd.args(["-q:a", "2"]);
            } else {
                cmd.args(["-b:a", if rate < 32000 { "16k" } else { "128k" }]);
                if policy == "raw" {
                    cmd.args(["-write_xing", "0"]);
                }
            }
            if version != "0" {
                for tag in [
                    "title=Test café",
                    "artist=John",
                    "album=Music",
                    "album_artist=Ed",
                    "composer=Mel",
                    "copyright=Studio",
                    "genre=Rock",
                    "date=2025",
                    "track=2/10",
                    "disc=1/2",
                    "language=eng",
                    "comment=Demo",
                ] {
                    cmd.args(["-metadata", tag]);
                }
            }
            if version == "3" {
                cmd.args(["-write_id3v1", "1"]);
            }
            assert!(cmd.arg(&path).status().await.unwrap().success());
            let output = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                .await
                .unwrap();
            assert!(output.status.success());
            let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
            let native = probe(&path)
                .unwrap()
                .unwrap_or_else(|| panic!("deferred fixture {i}"));
            compare_projection(&native, &expected, &format!("MP3 {i}"));
            if version != "0" {
                assert_eq!(native["format"]["tags"]["title"], "Test café");
                assert_eq!(native["format"]["tags"].as_object().unwrap().len(), 13);
            }
            if i == 0 {
                let bytes = std::fs::read(&path).unwrap();
                let xing = bytes.windows(4).position(|v| v == b"Xing").unwrap();
                for (index, mask) in [
                    (5, 0x80),
                    (6, 0x80),
                    (14, 0x80),
                    (19, 1),
                    (xing + 11, 1),
                    (xing + 15, 1),
                    (xing - 33, 0xc0),
                    (xing + 17, 0xff),
                ] {
                    let mut damaged = bytes.clone();
                    damaged[index] ^= mask;
                    std::fs::write(&path, damaged).unwrap();
                    assert!(
                        probe(&path).unwrap().is_none(),
                        "accepted corruption at {index}"
                    );
                }
                std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
                assert!(probe(&path).unwrap().is_none());
            }
        }
    }

    #[tokio::test]
    #[ignore = "generated AAC fixtures require ffmpeg and ffprobe on PATH"]
    async fn m4a_metadata_matches_reference_and_refuses_inconsistent_tables() {
        let timing = Mp4Timing::reference_timing(Path::new("ffprobe")).await;
        let tmp = tempfile::tempdir().unwrap();
        for (i, (ext, rate, duration, channels, fast, edits)) in [
            ("m4a", 44100, "1.23456", "2", false, true),
            ("m4a", 44100, "1", "1", true, true),
            ("m4a", 44100, "1.23456", "2", false, false),
            ("m4a", 22050, "1.23", "2", false, true),
            ("m4a", 8000, "0.125", "1", true, true),
            ("m4a", 96000, "1.11", "2", true, true),
            ("m4a", 24000, "2.5", "6", false, true),
            ("m4a", 44100, "1", "3", true, true),
            ("mp4", 48000, "1.23456", "2", true, true),
            ("mp4", 48000, "0.002", "1", false, true),
            ("mp4", 48000, "1.30", "4", true, true),
            ("mp4", 48000, "1.30", "5", false, true),
            ("mp4", 48000, "1.30", "6", true, true),
            ("mp4", 48000, "1.30", "8", false, true),
        ]
        .into_iter()
        .enumerate()
        {
            let path = tmp.path().join(format!("fixture-{i}.{ext}"));
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=sample_rate={rate}"),
                "-t",
                duration,
                "-ac",
                channels,
                "-c:a",
                "aac",
                "-metadata:s:a",
                "language=spa",
                "-metadata",
                "title=café",
                "-metadata",
                "artist=Sample",
                "-metadata",
                "album=Collection",
                "-metadata",
                "date=2021",
                "-metadata",
                "comment=Test",
                "-metadata",
                "genre=Music",
            ]);
            if channels == "3" {
                cmd.args(["-channel_layout", "3.0"]);
            }
            if fast {
                cmd.args(["-movflags", "+faststart"]);
            }
            if !edits {
                cmd.args(["-use_editlist", "0"]);
            }
            assert!(cmd.arg(&path).status().await.unwrap().success());
            let reference = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                .await
                .unwrap();
            assert!(reference.status.success());
            let reference: Value = serde_json::from_slice(&reference.stdout).unwrap();
            let native = probe_with_mp4_timing(&path, timing)
                .unwrap()
                .unwrap_or_else(|| panic!("deferred fixture {i}"));
            compare_projection(&native, &reference, &format!("fixture {i}"));
            assert_eq!(native["format"]["tags"]["title"], "café");
            assert_eq!(native["streams"][0]["tags"]["language"], "spa");
            if i == 0 {
                let original = std::fs::read(&path).unwrap();
                // Keep the packets, movie clock and encoder tag intact.
                // Both mdhd conventions must work with the same reference.
                let mut other_clock = original.clone();
                let offset = original.windows(4).position(|v| v == b"mdhd").unwrap() + 20;
                let word = &mut other_clock[offset..offset + 4];
                let ticks = u32::from_be_bytes(word[..].try_into().unwrap());
                let alternate = match ticks {
                    54_444 => 55_468u32,
                    55_468 => 54_444u32,
                    _ => panic!("unexpected fixture clock {ticks}"),
                };
                word.copy_from_slice(&alternate.to_be_bytes());
                std::fs::write(&path, other_clock).unwrap();
                let other = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                    .await
                    .unwrap();
                assert!(other.status.success());
                compare_projection(
                    &probe_with_mp4_timing(&path, timing)
                        .unwrap()
                        .expect("alternate AAC media clock"),
                    &serde_json::from_slice(&other.stdout).unwrap(),
                    "alternate AAC clock",
                );

                for (tag, offset) in [
                    (b"stco", 15),
                    (b"stts", 19),
                    (b"stsc", 19),
                    (b"stsz", 19),
                    (b"sgpd", 8),
                    (b"sbgp", 19),
                    (b"elst", 19),
                    (b"mdhd", 19),
                    (b"mvhd", 19),
                    (b"url ", 7),
                    (b"esds", 39),
                    (b"mp4a", 11),
                    (b"moov", 0),
                    (b"mdat", 0),
                ] {
                    let mut changed = original.clone();
                    let index = original.windows(4).position(|v| v == tag).unwrap();
                    changed[index + offset] ^= 1;
                    std::fs::write(&path, changed).unwrap();
                    assert!(
                        probe_with_mp4_timing(&path, timing).unwrap().is_none(),
                        "accepted corrupt {tag:?}"
                    );
                }
                std::fs::write(&path, &original[..original.len() - 1]).unwrap();
                assert!(probe_with_mp4_timing(&path, timing).unwrap().is_none());
            }
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg and ffprobe on PATH"]
    async fn m4a_uniform_and_compact_sample_tables_match_reference() {
        let timing = Mp4Timing::reference_timing(Path::new("ffprobe")).await;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("silence.m4a");
        // Bitexact mode suppresses the encoder tag in the first AAC packet,
        // so the muxer writes a constant size for all silent frames.
        assert!(Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=channel_layout=mono:sample_rate=48000",
                "-t",
                "0.5",
                "-c:a",
                "aac",
                "-flags:a",
                "+bitexact",
            ])
            .arg(&path)
            .status()
            .await
            .unwrap()
            .success());
        let original = std::fs::read(&path).unwrap();
        let find = |tag: &[u8; 4]| original.windows(4).rposition(|v| v == tag).unwrap();
        let word = |i: usize| u32::from_be_bytes(original[i..i + 4].try_into().unwrap());
        let sizes = find(b"stsz");
        let size = word(sizes + 8);
        let count = word(sizes + 12) as usize;
        assert_eq!(word(sizes - 4), 20);
        assert!((1..=15).contains(&size));
        assert_eq!(count, 25);
        assert!(find(b"mdat") < find(b"moov"));
        for width in [0u32, 4, 8, 16] {
            let mut bytes = original.clone();
            if width != 0 {
                // Replace the fixed-size box without touching the payload.
                let mut packed = vec![0u8; (count * width as usize).div_ceil(8)];
                for i in 0..count {
                    match width {
                        4 => packed[i / 2] |= (size as u8) << (4 - 4 * (i % 2)),
                        8 => packed[i] = size as u8,
                        _ => packed[2 * i..2 * i + 2].copy_from_slice(&(size as u16).to_be_bytes()),
                    }
                }
                for tag in [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsz"] {
                    let i = find(tag);
                    bytes[i - 4..i]
                        .copy_from_slice(&(word(i - 4) + packed.len() as u32).to_be_bytes());
                }
                bytes[sizes..sizes + 4].copy_from_slice(b"stz2");
                bytes[sizes + 8..sizes + 12].copy_from_slice(&width.to_be_bytes());
                bytes.splice(sizes + 16..sizes + 16, packed);
            }
            std::fs::write(&path, bytes).unwrap();
            let reference = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                .await
                .unwrap();
            assert!(reference.status.success());
            compare_projection(
                &probe_with_mp4_timing(&path, timing).unwrap().unwrap(),
                &serde_json::from_slice(&reference.stdout).unwrap(),
                &format!("AAC table width {width}"),
            );
        }
        for (offset, value) in [(sizes + 8, size + 1), (sizes + 12, u32::MAX)] {
            let mut bad = original.clone();
            bad[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
            std::fs::write(&path, bad).unwrap();
            assert!(probe_with_mp4_timing(&path, timing).unwrap().is_none());
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg and ffprobe on PATH"]
    async fn m4a_multiple_chunks_extents_and_album_tags_match_reference() {
        let timing = Mp4Timing::reference_timing(Path::new("ffprobe")).await;
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("album.m4a");
        assert!(Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=sample_rate=48000",
                "-t",
                "2",
                "-ac",
                "2",
                "-c:a",
                "aac",
                "-b:a",
                "224k",
                "-metadata",
                "track=4/10",
                "-metadata",
                "disc=1/2",
                "-metadata",
                "album_artist=René",
                "-metadata",
                "composer=Music",
                "-metadata",
                "copyright=Label",
                "-metadata",
                "lyrics=Melodies",
                "-metadata",
                "grouping=Collection",
            ])
            .arg(&path)
            .status()
            .await
            .unwrap()
            .success());
        // Avoid depending on the encoder's bitrate or chunking threshold.
        // Split the first three packets into their own sample-to-chunk run.
        let original = fs::read(&path).unwrap();
        let pos = |tag: &[u8; 4]| original.windows(4).rposition(|v| v == tag).unwrap();
        let word = |i: usize| u32::from_be_bytes(original[i..i + 4].try_into().unwrap());
        let map = pos(b"stsc");
        let offsets = pos(b"stco");
        let size = pos(b"stsz");
        assert_eq!(word(map + 8), 1);
        assert_eq!(word(offsets + 8), 1);
        let second = word(offsets + 12) + (0..3).map(|i| word(size + 16 + 4 * i)).sum::<u32>();
        let mut data = original.clone();
        for tag in [b"moov", b"trak", b"mdia", b"minf", b"stbl"] {
            let i = pos(tag);
            data[i - 4..i].copy_from_slice(&(word(i - 4) + 16).to_be_bytes());
        }
        data[map - 4..map].copy_from_slice(&(word(map - 4) + 12).to_be_bytes());
        data[offsets - 4..offsets].copy_from_slice(&(word(offsets - 4) + 4).to_be_bytes());
        data[offsets + 8..offsets + 12].copy_from_slice(&2u32.to_be_bytes());
        data.splice(offsets + 16..offsets + 16, second.to_be_bytes());
        data[map + 8..map + 12].copy_from_slice(&2u32.to_be_bytes());
        data[map + 16..map + 20].copy_from_slice(&3u32.to_be_bytes());
        data.splice(
            map + 24..map + 24,
            [2, word(map + 16) - 3, 1]
                .into_iter()
                .flat_map(u32::to_be_bytes),
        );
        let find = |tag: &[u8; 4]| data.windows(4).rposition(|v| v == tag).unwrap();
        let read = |offset| u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap());
        let stco = find(b"stco");
        let mdat = find(b"mdat");
        let stsc = find(b"stsc");
        assert_eq!(read(stco + 8), 2);
        assert_eq!(read(stsc + 8), 2);
        assert!(stco > mdat);
        let a = read(stco + 12);
        let b = read(stco + 16);
        // Keep the sample payload intact. Give the second chunk its own mdat
        // and use 64-bit offsets in a second copy of the same media.
        let mut split = data.clone();
        let first_len = b - (mdat - 4) as u32;
        split[mdat - 4..mdat].copy_from_slice(&first_len.to_be_bytes());
        split[stco + 16..stco + 20].copy_from_slice(&(b + 8).to_be_bytes());
        let header = [(read(mdat - 4) - first_len + 8).to_be_bytes(), *b"mdat"].concat();
        split.splice(b as usize..b as usize, header);
        let mut wide = data.clone();
        for kind in [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stco"] {
            let pos = find(kind);
            wide[pos - 4..pos].copy_from_slice(&(read(pos - 4) + 8).to_be_bytes());
        }
        wide[stco..stco + 4].copy_from_slice(b"co64");
        wide.splice(
            stco + 12..stco + 20,
            [a, b].into_iter().flat_map(|x| u64::from(x).to_be_bytes()),
        );
        for (name, bytes) in [("stco", &data), ("co64", &wide), ("split", &split)] {
            fs::write(&path, bytes).unwrap();
            let reference = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                .await
                .unwrap();
            assert!(reference.status.success());
            let native = probe_with_mp4_timing(&path, timing)
                .unwrap()
                .unwrap_or_else(|| panic!("unexpected fallback: {name}"));
            assert_eq!(native["format"]["tags"]["track"], "4/10");
            assert_eq!(native["format"]["tags"]["disc"], "1/2");
            compare_projection(
                &native,
                &serde_json::from_slice(&reference.stdout).unwrap(),
                name,
            );
        }
        for (pos, value) in [
            (stco + 16, b + 1),
            (stco + 16, a),
            (stsc + 24, 1),
            (stsc + 28, u32::MAX),
            (stsc + 32, 2),
            (find(b"trkn") + 20, 0),
        ] {
            let mut bad = data.clone();
            bad[pos..pos + 4].copy_from_slice(&value.to_be_bytes());
            fs::write(&path, bad).unwrap();
            assert!(
                probe_with_mp4_timing(&path, timing).unwrap().is_none(),
                "invalid byte offset {pos}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "generated local fixtures require ffmpeg and ffprobe on PATH"]
    async fn video_headers_match_reference_for_projection_only() {
        let dir = tempfile::tempdir().unwrap();
        for ext in ["mkv", "mp4"] {
            let path = dir.path().join(format!("fixture.{ext}"));
            assert!(Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x180:rate=24",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=480:sample_rate=48000",
                    "-t",
                    "2",
                    "-c:v",
                    "mpeg4",
                    "-c:a",
                    "aac",
                    "-ac",
                    "1"
                ])
                .arg(&path)
                .status()
                .await
                .unwrap()
                .success());
            let out = reference_probe(Path::new("ffprobe"), &path, Profile::Metadata)
                .await
                .unwrap();
            assert!(out.status.success());
            let reference: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert!(
                probe(&path).unwrap().is_none(),
                "video requires reference validation"
            );
            let native = probe_header(&path).unwrap().partial.unwrap();
            compare_projection(&native, &reference, ext);
            if ext == "mkv" {
                assert_eq!(native["streams"][0]["r_frame_rate"], "24/1");
            }
            assert_eq!(native["streams"].as_array().unwrap().len(), 2);
            for pointer in [
                "/format/format_name",
                "/format/duration",
                "/streams/0/index",
                "/streams/0/codec_name",
                "/streams/0/codec_type",
                "/streams/0/width",
                "/streams/0/height",
                "/streams/1/index",
                "/streams/1/codec_name",
                "/streams/1/codec_type",
                "/streams/1/channels",
                "/streams/1/sample_rate",
            ] {
                assert!(native.pointer(pointer).is_some(), "{ext} missing {pointer}");
            }
        }
    }
}
