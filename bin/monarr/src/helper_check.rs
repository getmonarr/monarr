use anyhow::Result;
use monarr_core::{ModuleId, MonarrConfig};
use ring::digest::{Context, SHA256};
use serde::Serialize;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_OUTPUT_BYTES: usize = 8 * 1024;
const HASH_CHUNK_BYTES: usize = 64 * 1024;
const BENIGN_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperKind {
    Ffmpeg,
    Ffprobe,
    Par2,
}

impl HelperKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
            Self::Par2 => "par2",
        }
    }

    const fn version_arg(self) -> &'static str {
        match self {
            Self::Ffmpeg | Self::Ffprobe => "-version",
            Self::Par2 => "-V",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct HelperCheckEntry {
    name: &'static str,
    enabled: bool,
    verified: bool,
    version: Option<String>,
    sha256: Option<String>,
    reason: Option<String>,
}

impl HelperCheckEntry {
    fn unverified(name: &'static str, enabled: bool, reason: &'static str) -> Self {
        Self {
            name,
            enabled,
            verified: false,
            version: None,
            sha256: None,
            reason: Some(reason.to_string()),
        }
    }

    fn verified(name: &'static str, version: String, sha256: String) -> Self {
        Self {
            name,
            enabled: true,
            verified: true,
            version: Some(version),
            sha256: Some(sha256),
            reason: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct HelperCheckReport {
    helpers: Vec<HelperCheckEntry>,
}

fn resolve_gate(consumers: &[(bool, bool)]) -> (bool, bool) {
    let enabled = consumers.iter().any(|&(en, _)| en);
    let compiled = consumers.iter().any(|&(en, comp)| en && comp);
    (enabled, compiled)
}

/// Explicitly check configured, enabled external `ffmpeg`, `ffprobe`, and `par2` helpers
/// using read-only `-version` / `-V` probes and before/after SHA-256 verification.
pub(crate) async fn run(cfg: &MonarrConfig) -> Result<serde_json::Value> {
    let (ffmpeg_enabled, ffmpeg_compiled) = resolve_gate(&[
        (
            cfg.modules.is_enabled(ModuleId::Transcode),
            cfg!(feature = "transcode"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::MediaServer),
            cfg!(feature = "mediaserver"),
        ),
    ]);
    let ffprobe_same_bin_for_integrity = cfg.media.ffprobe_bin.trim() == "ffprobe";
    let (ffprobe_enabled, ffprobe_compiled) = resolve_gate(&[
        (
            cfg.modules.is_enabled(ModuleId::MediaTv),
            cfg!(feature = "media-tv"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::MediaMovies),
            cfg!(feature = "media-movies"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::MediaMusic),
            cfg!(feature = "media-music"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::MediaBooks),
            cfg!(feature = "media-books"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::MediaIllustrated),
            cfg!(feature = "media-illustrated"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::Transcode),
            cfg!(feature = "transcode"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::Integrity) && ffprobe_same_bin_for_integrity,
            cfg!(feature = "integrity"),
        ),
    ]);
    let par2_enabled = cfg.modules.is_enabled(ModuleId::Usenet)
        && cfg.usenet.verify_par2
        && cfg.usenet.processing.enabled;

    let ffmpeg = check_helper(
        HelperKind::Ffmpeg,
        ffmpeg_enabled,
        ffmpeg_compiled,
        &cfg.mediaserver.ffmpeg_bin,
        CHECK_TIMEOUT,
    )
    .await;

    let ffprobe = check_helper(
        HelperKind::Ffprobe,
        ffprobe_enabled,
        ffprobe_compiled,
        &cfg.media.ffprobe_bin,
        CHECK_TIMEOUT,
    )
    .await;

    let par2 =
        if par2_enabled && cfg!(feature = "usenet") && cfg.usenet.processing.worker_dir.is_some() {
            HelperCheckEntry::unverified(
                HelperKind::Par2.name(),
                true,
                "held: dedicated external worker_dir configured",
            )
        } else {
            check_helper(
                HelperKind::Par2,
                par2_enabled,
                cfg!(feature = "usenet"),
                &cfg.usenet.processing.par2_bin,
                CHECK_TIMEOUT,
            )
            .await
        };

    Ok(serde_json::to_value(HelperCheckReport {
        helpers: vec![ffmpeg, ffprobe, par2],
    })?)
}

async fn check_helper(
    kind: HelperKind,
    enabled: bool,
    feature_compiled: bool,
    configured_bin: &str,
    timeout: Duration,
) -> HelperCheckEntry {
    let name = kind.name();
    if !enabled {
        return HelperCheckEntry::unverified(name, false, "disabled");
    }
    if !feature_compiled {
        return HelperCheckEntry::unverified(name, true, "held: feature not compiled");
    }
    if kind == HelperKind::Par2 && configured_bin.trim() == "monarr-par2" {
        return HelperCheckEntry::unverified(
            name,
            true,
            "held: built-in monarr-par2 is unavailable for external proof",
        );
    }
    if matches!(configured_bin.trim(), "monarr-archive" | "monarr-par2") {
        return HelperCheckEntry::unverified(name, true, "held: invalid helper executable");
    }

    let Some(canonical_bin) = resolve_service_executable(configured_bin) else {
        return HelperCheckEntry::unverified(name, true, "helper executable missing or invalid");
    };

    let bin_for_before = canonical_bin.clone();
    let Ok(before_hash) =
        tokio::task::spawn_blocking(move || inspect_and_hash_regular_executable(&bin_for_before))
            .await
            .unwrap_or(Err(()))
    else {
        return HelperCheckEntry::unverified(name, true, "helper executable missing or invalid");
    };

    let (stdout, stderr) = match run_version_probe(kind, &canonical_bin, timeout).await {
        Ok(output) => output,
        Err(reason) => return HelperCheckEntry::unverified(name, true, reason),
    };

    let bin_for_after = canonical_bin;
    let Ok(after_hash) =
        tokio::task::spawn_blocking(move || inspect_and_hash_regular_executable(&bin_for_after))
            .await
            .unwrap_or(Err(()))
    else {
        return HelperCheckEntry::unverified(
            name,
            true,
            "helper executable missing or invalid after check",
        );
    };

    if before_hash != after_hash {
        return HelperCheckEntry::unverified(name, true, "helper executable changed during check");
    }

    let Some(version) = parse_tool_version(kind, &stdout, &stderr) else {
        return HelperCheckEntry::unverified(name, true, "helper version output invalid");
    };

    HelperCheckEntry::verified(name, version, after_hash)
}

fn validate_executable_candidate(candidate: &Path) -> Option<PathBuf> {
    let canonical = candidate.canonicalize().ok()?;
    let meta = fs::symlink_metadata(&canonical).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(canonical)
}

fn resolve_service_executable(raw: &str) -> Option<PathBuf> {
    resolve_service_executable_with_path(raw, std::env::var_os("PATH").as_deref())
}

fn resolve_service_executable_with_path(
    raw: &str,
    path_env: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if raw.is_empty() || raw.trim() != raw || raw.contains('\0') {
        return None;
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        validate_executable_candidate(path)
    } else if path.components().count() == 1 {
        let path_env = path_env?;
        std::env::split_paths(path_env)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(path))
            .find_map(|p| validate_executable_candidate(&p))
    } else {
        None
    }
}

fn open_nofollow_readonly(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    opts.open(path)
}

fn metadata_matches(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev()
            && a.ino() == b.ino()
            && a.len() == b.len()
            && a.mtime() == b.mtime()
            && a.mtime_nsec() == b.mtime_nsec()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

fn inspect_and_hash_regular_executable(canonical_path: &Path) -> std::result::Result<String, ()> {
    let pre_meta = fs::symlink_metadata(canonical_path).map_err(|_| ())?;
    if pre_meta.file_type().is_symlink() || !pre_meta.is_file() || pre_meta.len() == 0 {
        return Err(());
    }

    let mut file = open_nofollow_readonly(canonical_path).map_err(|_| ())?;
    let fd_meta = file.metadata().map_err(|_| ())?;
    if !fd_meta.is_file() || fd_meta.len() == 0 || !metadata_matches(&pre_meta, &fd_meta) {
        return Err(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fd_meta.permissions().mode() & 0o111 == 0 {
            return Err(());
        }
    }

    let mut ctx = Context::new(&SHA256);
    let mut buf = vec![0u8; HASH_CHUNK_BYTES];
    let mut total_read: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(|_| ())?;
        if n == 0 {
            break;
        }
        total_read = total_read.checked_add(n as u64).ok_or(())?;
        ctx.update(&buf[..n]);
    }

    if total_read == 0 || total_read != fd_meta.len() {
        return Err(());
    }
    let post_fd_meta = file.metadata().map_err(|_| ())?;
    let post_path_meta = fs::symlink_metadata(canonical_path).map_err(|_| ())?;
    if post_path_meta.file_type().is_symlink()
        || !metadata_matches(&fd_meta, &post_fd_meta)
        || !metadata_matches(&fd_meta, &post_path_meta)
    {
        return Err(());
    }

    Ok(hex::encode(ctx.finish().as_ref()))
}

async fn read_bounded_stream<R: AsyncRead + Unpin>(
    mut stream: R,
    limit: usize,
) -> std::result::Result<Vec<u8>, ()> {
    let mut buf = Vec::with_capacity(limit.min(2048));
    (&mut stream)
        .take((limit as u64) + 1)
        .read_to_end(&mut buf)
        .await
        .map_err(|_| ())?;
    if buf.len() > limit {
        return Err(());
    }
    Ok(buf)
}

async fn run_version_probe(
    kind: HelperKind,
    canonical_bin: &Path,
    timeout: Duration,
) -> std::result::Result<(Vec<u8>, Vec<u8>), &'static str> {
    let mut cmd = Command::new(canonical_bin);
    cmd.arg(kind.version_arg())
        .env_clear()
        .env("PATH", BENIGN_PATH)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|_| "helper execution failed")?;
    let stdout = child.stdout.take().ok_or("helper stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("helper stderr unavailable")?;

    let probe = async {
        let (out_res, err_res) = tokio::join!(
            read_bounded_stream(stdout, MAX_OUTPUT_BYTES),
            read_bounded_stream(stderr, MAX_OUTPUT_BYTES),
        );
        let out = out_res.map_err(|()| "helper output exceeded bound")?;
        let err = err_res.map_err(|()| "helper output exceeded bound")?;
        let status = child.wait().await.map_err(|_| "helper execution failed")?;
        Ok::<_, &'static str>((out, err, status))
    };

    match tokio::time::timeout(timeout, probe).await {
        Ok(Ok((out, err, status))) => {
            if !status.success() {
                return Err("helper exited with non-zero status");
            }
            Ok((out, err))
        }
        Ok(Err(reason)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(reason)
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err("helper check timed out")
        }
    }
}

fn parse_tool_version(kind: HelperKind, stdout: &[u8], stderr: &[u8]) -> Option<String> {
    let out_str = std::str::from_utf8(stdout).ok()?;
    match kind {
        HelperKind::Ffmpeg => parse_prefixed_version(out_str, &["ffmpeg version "]),
        HelperKind::Ffprobe => parse_prefixed_version(out_str, &["ffprobe version "]),
        HelperKind::Par2 => {
            let prefixes = [
                "par2cmdline-turbo version ",
                "par2cmdline version ",
                "par2 version ",
            ];
            parse_prefixed_version(out_str, &prefixes).or_else(|| {
                let err_str = std::str::from_utf8(stderr).ok()?;
                parse_prefixed_version(err_str, &prefixes)
            })
        }
    }
}

fn parse_prefixed_version(text: &str, prefixes: &[&str]) -> Option<String> {
    let first_line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let rest = prefixes
        .iter()
        .find_map(|prefix| first_line.strip_prefix(prefix))?;
    let token = rest.split_whitespace().next()?;
    let version_token = token.strip_prefix(['n', 'v']).unwrap_or(token);
    extract_strict_numeric_version(version_token)
}

fn extract_strict_numeric_version(token: &str) -> Option<String> {
    let end = token
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(token.len());
    let candidate = &token[..end];
    if candidate.is_empty() || candidate.len() > 32 {
        return None;
    }
    let mut count = 0usize;
    for part in candidate.split('.') {
        if part.is_empty() || part.len() > 6 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        count += 1;
    }
    (2..=4).contains(&count).then(|| candidate.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn write_executable_script(dir: &Path, name: &str, body: &str) -> (PathBuf, String) {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create script");
        file.write_all(body.as_bytes()).expect("write script");
        file.sync_all().expect("sync script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        let canonical = path.canonicalize().expect("canonicalize script");
        let digest = inspect_and_hash_regular_executable(&canonical).expect("hash script");
        (canonical, digest)
    }

    #[tokio::test]
    async fn helper_check_disabled_skips_execution_and_reports_three_helpers() {
        let mut cfg = MonarrConfig::default();
        cfg.modules.transcode = false;
        cfg.modules.mediaserver = false;
        cfg.modules.integrity = false;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.music_catalog = false;
        cfg.modules.book_catalog = false;
        cfg.modules.illustrated_catalog = false;
        cfg.modules.usenet = false;
        cfg.mediaserver.ffmpeg_bin = "/nonexistent/should-not-run-ffmpeg".to_string();
        cfg.media.ffprobe_bin = "/nonexistent/should-not-run-ffprobe".to_string();
        cfg.usenet.processing.par2_bin = "/nonexistent/should-not-run-par2".to_string();

        let report = run(&cfg).await.expect("helper_check should succeed");
        let helpers = report["helpers"].as_array().expect("helpers array");
        assert_eq!(helpers.len(), 3);
        let names: Vec<&str> = helpers.iter().filter_map(|h| h["name"].as_str()).collect();
        assert_eq!(names, vec!["ffmpeg", "ffprobe", "par2"]);
        for h in helpers {
            assert_eq!(h["enabled"], false);
            assert_eq!(h["verified"], false);
            assert!(h["version"].is_null());
            assert!(h["sha256"].is_null());
            assert_eq!(h["reason"], "disabled");
        }
    }

    #[tokio::test]
    async fn helper_check_builtin_par2_and_unsupported_held() {
        let mut cfg = MonarrConfig::default();
        cfg.modules.transcode = false;
        cfg.modules.mediaserver = false;
        cfg.modules.integrity = false;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.usenet = true;
        cfg.usenet.verify_par2 = true;
        cfg.usenet.processing.enabled = true;
        cfg.usenet.processing.par2_bin = "monarr-par2".to_string();

        let report = run(&cfg).await.expect("helper_check should succeed");
        let helpers = report["helpers"].as_array().expect("helpers array");
        let par2 = helpers.iter().find(|h| h["name"] == "par2").expect("par2");
        if cfg!(feature = "usenet") {
            assert_eq!(par2["enabled"], true);
            assert_eq!(par2["verified"], false);
            assert!(par2["version"].is_null());
            assert!(par2["sha256"].is_null());
            assert!(par2["reason"]
                .as_str()
                .is_some_and(|r| r.contains("monarr-par2")));
        }

        let unsupported = check_helper(
            HelperKind::Ffmpeg,
            true,
            false,
            "/nonexistent/ffmpeg",
            CHECK_TIMEOUT,
        )
        .await;
        assert!(unsupported.enabled);
        assert!(!unsupported.verified);
        assert!(unsupported.version.is_none());
        assert!(unsupported.sha256.is_none());
        assert_eq!(
            unsupported.reason.as_deref(),
            Some("held: feature not compiled")
        );
    }

    #[tokio::test]
    async fn helper_check_absent_binary_rejected() {
        let entry = check_helper(
            HelperKind::Ffprobe,
            true,
            true,
            "/nonexistent/monarr-missing-ffprobe-binary",
            CHECK_TIMEOUT,
        )
        .await;
        assert!(entry.enabled);
        assert!(!entry.verified);
        assert!(entry.version.is_none());
        assert!(entry.sha256.is_none());
        assert_eq!(
            entry.reason.as_deref(),
            Some("helper executable missing or invalid")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_check_malformed_version_and_nonzero_exit_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (bad_ver_bin, _) = write_executable_script(
            dir.path(),
            "fake-ffmpeg-bad-ver",
            "#!/bin/sh\necho 'ffprobe version 7.1.1'\n",
        );
        let entry = check_helper(
            HelperKind::Ffmpeg,
            true,
            true,
            bad_ver_bin.to_str().expect("utf8 path"),
            CHECK_TIMEOUT,
        )
        .await;
        assert!(!entry.verified);
        assert!(entry.version.is_none());
        assert!(entry.sha256.is_none());
        assert_eq!(
            entry.reason.as_deref(),
            Some("helper version output invalid")
        );

        let (nonzero_bin, _) = write_executable_script(
            dir.path(),
            "fake-par2-fail",
            "#!/bin/sh\necho 'par2cmdline version 0.8.1'\nexit 2\n",
        );
        let entry = check_helper(
            HelperKind::Par2,
            true,
            true,
            nonzero_bin.to_str().expect("utf8 path"),
            CHECK_TIMEOUT,
        )
        .await;
        assert!(!entry.verified);
        assert!(entry.version.is_none());
        assert!(entry.sha256.is_none());
        assert_eq!(
            entry.reason.as_deref(),
            Some("helper exited with non-zero status")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_check_redaction_hides_paths_config_values_and_output_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (noisy_bin, _) = write_executable_script(
            dir.path(),
            "noisy-ffmpeg",
            "#!/bin/sh\necho 'SECRET_STDOUT_TOKEN_999 /private/secret/path'\necho 'SECRET_STDERR_PASSKEY=abc' >&2\nexit 1\n",
        );

        let absent_secret_entry = check_helper(
            HelperKind::Ffprobe,
            true,
            true,
            "/secret/vault/passkey=supersecret123/ffprobe",
            CHECK_TIMEOUT,
        )
        .await;
        let noisy_entry = check_helper(
            HelperKind::Ffmpeg,
            true,
            true,
            noisy_bin.to_str().expect("utf8 path"),
            CHECK_TIMEOUT,
        )
        .await;

        let serialized = serde_json::to_string(&vec![absent_secret_entry, noisy_entry])
            .expect("serialize entries");
        for forbidden in [
            "supersecret123",
            "passkey",
            "/secret/vault",
            "SECRET_STDOUT_TOKEN_999",
            "SECRET_STDERR_PASSKEY",
            "/private/secret/path",
            dir.path().to_str().expect("dir str"),
        ] {
            assert!(
                !serialized.contains(forbidden),
                "output leaked forbidden string"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_check_success_verifies_sha256_and_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (ffmpeg_bin, ffmpeg_sha) = write_executable_script(
            dir.path(),
            "ffmpeg",
            "#!/bin/sh\n[ \"$1\" = \"-version\" ] || exit 1\necho 'ffmpeg version 7.1.1-static Copyright (c) FFmpeg'\n",
        );
        let (ffprobe_bin, ffprobe_sha) = write_executable_script(
            dir.path(),
            "ffprobe",
            "#!/bin/sh\n[ \"$1\" = \"-version\" ] || exit 1\necho 'ffprobe version 7.1.1 Copyright (c) FFmpeg'\n",
        );
        let (par2_bin, par2_sha) = write_executable_script(
            dir.path(),
            "par2",
            "#!/bin/sh\n[ \"$1\" = \"-V\" ] || exit 1\necho 'par2cmdline version 0.8.1'\n",
        );

        let ffmpeg = check_helper(
            HelperKind::Ffmpeg,
            true,
            true,
            ffmpeg_bin.to_str().expect("utf8"),
            CHECK_TIMEOUT,
        )
        .await;
        assert!(ffmpeg.verified);
        assert_eq!(ffmpeg.version.as_deref(), Some("7.1.1"));
        assert_eq!(ffmpeg.sha256.as_deref(), Some(ffmpeg_sha.as_str()));
        assert!(ffmpeg.reason.is_none());

        let ffprobe = check_helper(
            HelperKind::Ffprobe,
            true,
            true,
            ffprobe_bin.to_str().expect("utf8"),
            CHECK_TIMEOUT,
        )
        .await;
        assert!(ffprobe.verified);
        assert_eq!(ffprobe.version.as_deref(), Some("7.1.1"));
        assert_eq!(ffprobe.sha256.as_deref(), Some(ffprobe_sha.as_str()));
        assert!(ffprobe.reason.is_none());

        let par2 = check_helper(
            HelperKind::Par2,
            true,
            true,
            par2_bin.to_str().expect("utf8"),
            CHECK_TIMEOUT,
        )
        .await;
        assert!(par2.verified);
        assert_eq!(par2.version.as_deref(), Some("0.8.1"));
        assert_eq!(par2.sha256.as_deref(), Some(par2_sha.as_str()));
        assert!(par2.reason.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_check_changing_executable_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let self_path = dir.path().join("mutating-ffmpeg");
        let script = format!(
            "#!/bin/sh\necho '# modified' >> '{}'\necho 'ffmpeg version 7.1.1'\n",
            self_path.display()
        );
        let (bin_path, _) = write_executable_script(dir.path(), "mutating-ffmpeg", &script);

        let entry = check_helper(
            HelperKind::Ffmpeg,
            true,
            true,
            bin_path.to_str().expect("utf8"),
            CHECK_TIMEOUT,
        )
        .await;
        assert!(!entry.verified);
        assert!(entry.version.is_none());
        assert!(entry.sha256.is_none());
        assert_eq!(
            entry.reason.as_deref(),
            Some("helper executable changed during check")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_check_accepts_prefixed_banner_versions_and_rejects_raw_strings() {
        assert_eq!(
            parse_tool_version(
                HelperKind::Ffmpeg,
                b"ffmpeg version 4.4 Copyright (c) 2000-2021 the FFmpeg developers\n",
                b"",
            )
            .as_deref(),
            Some("4.4")
        );
        assert_eq!(
            parse_tool_version(
                HelperKind::Ffprobe,
                b"ffprobe version n4.4.1 Copyright (c) 2007-2021 the FFmpeg developers\n",
                b"",
            )
            .as_deref(),
            Some("4.4.1")
        );
        assert_eq!(
            parse_tool_version(
                HelperKind::Ffmpeg,
                b"ffmpeg version v4.4.1 Copyright (c) 2000-2021 the FFmpeg developers\n",
                b"",
            )
            .as_deref(),
            Some("4.4.1")
        );
        assert_eq!(
            parse_tool_version(HelperKind::Par2, b"par2cmdline version 2.0.0\n", b"").as_deref(),
            Some("2.0.0")
        );

        for raw in [
            b"4.4.1\n".as_slice(),
            b"n4.4.1\n".as_slice(),
            b"v2.0.0\n".as_slice(),
            b"ffprobe version nightly\n".as_slice(),
            b"ffprobe version nv4.4.1\n".as_slice(),
            b"ffprobe version n4\n".as_slice(),
        ] {
            assert!(
                parse_tool_version(HelperKind::Ffprobe, raw, b"").is_none(),
                "expected raw/invalid version string to be rejected"
            );
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let (ffprobe_bin, ffprobe_sha) = write_executable_script(
            dir.path(),
            "ffprobe",
            "#!/bin/sh\n[ \"$1\" = \"-version\" ] || exit 1\necho 'ffprobe version n4.4.1 Copyright (c) 2007-2021 the FFmpeg developers'\n",
        );
        let entry = check_helper(
            HelperKind::Ffprobe,
            true,
            true,
            ffprobe_bin.to_str().expect("utf8"),
            CHECK_TIMEOUT,
        )
        .await;
        assert!(entry.verified);
        assert_eq!(entry.version.as_deref(), Some("4.4.1"));
        assert_eq!(entry.sha256.as_deref(), Some(ffprobe_sha.as_str()));
        assert!(entry.reason.is_none());
    }

    #[tokio::test]
    async fn helper_check_cfg_gates_include_mediaserver_transcode_and_integrity_same_bin() {
        assert_eq!(
            resolve_gate(&[(false, true), (false, false)]),
            (false, false)
        );
        assert_eq!(resolve_gate(&[(true, false), (false, true)]), (true, false));
        assert_eq!(resolve_gate(&[(false, true), (true, true)]), (true, true));

        let mut base = MonarrConfig::default();
        base.modules.transcode = false;
        base.modules.mediaserver = false;
        base.modules.integrity = false;
        base.modules.media_tv = false;
        base.modules.media_movies = false;
        base.modules.music_catalog = false;
        base.modules.book_catalog = false;
        base.modules.illustrated_catalog = false;
        base.modules.usenet = false;
        base.mediaserver.ffmpeg_bin = "/nonexistent/should-not-run-ffmpeg".to_string();
        base.media.ffprobe_bin = "/nonexistent/should-not-run-ffprobe".to_string();

        let mut mediaserver_cfg = base.clone();
        mediaserver_cfg.modules.mediaserver = true;
        let report = run(&mediaserver_cfg).await.expect("helper_check");
        let helpers = report["helpers"].as_array().expect("helpers");
        let ffmpeg = helpers
            .iter()
            .find(|h| h["name"] == "ffmpeg")
            .expect("ffmpeg");
        assert_eq!(ffmpeg["enabled"], true);

        let mut transcode_cfg = base.clone();
        transcode_cfg.modules.transcode = true;
        let report = run(&transcode_cfg).await.expect("helper_check");
        let helpers = report["helpers"].as_array().expect("helpers");
        let ffprobe = helpers
            .iter()
            .find(|h| h["name"] == "ffprobe")
            .expect("ffprobe");
        assert_eq!(ffprobe["enabled"], true);

        let mut integrity_same_bin = base.clone();
        integrity_same_bin.modules.integrity = true;
        integrity_same_bin.media.ffprobe_bin = "ffprobe".to_string();
        let report = run(&integrity_same_bin).await.expect("helper_check");
        let helpers = report["helpers"].as_array().expect("helpers");
        let ffprobe = helpers
            .iter()
            .find(|h| h["name"] == "ffprobe")
            .expect("ffprobe");
        assert_eq!(ffprobe["enabled"], true);

        let mut integrity_custom_bin = base;
        integrity_custom_bin.modules.integrity = true;
        integrity_custom_bin.media.ffprobe_bin = "/custom/ffprobe".to_string();
        let report = run(&integrity_custom_bin).await.expect("helper_check");
        let helpers = report["helpers"].as_array().expect("helpers");
        let ffprobe = helpers
            .iter()
            .find(|h| h["name"] == "ffprobe")
            .expect("ffprobe");
        assert_eq!(ffprobe["enabled"], false);
        assert_eq!(ffprobe["reason"], "disabled");
    }

    #[tokio::test]
    async fn helper_check_par2_held_for_external_worker_dir() {
        let mut cfg = MonarrConfig::default();
        cfg.modules.transcode = false;
        cfg.modules.mediaserver = false;
        cfg.modules.integrity = false;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.usenet = true;
        cfg.usenet.verify_par2 = true;
        cfg.usenet.processing.enabled = true;
        cfg.usenet.processing.worker_dir = Some(PathBuf::from("/var/lib/monarr/secret-worker-dir"));
        cfg.usenet.processing.par2_bin = "/nonexistent/should-not-probe-par2".to_string();

        let report = run(&cfg).await.expect("helper_check should succeed");
        let helpers = report["helpers"].as_array().expect("helpers array");
        let par2 = helpers.iter().find(|h| h["name"] == "par2").expect("par2");
        if cfg!(feature = "usenet") {
            assert_eq!(par2["enabled"], true);
            assert_eq!(par2["verified"], false);
            assert!(par2["version"].is_null());
            assert!(par2["sha256"].is_null());
            assert!(par2["reason"]
                .as_str()
                .is_some_and(|r| r.contains("worker_dir")));
            let serialized = serde_json::to_string(&report).expect("serialize");
            assert!(!serialized.contains("secret-worker-dir"));
            assert!(!serialized.contains("should-not-probe-par2"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_service_executable_skips_nonexecutable_path_entries() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;

        let dir1 = tempfile::tempdir().expect("tempdir 1");
        let dir2 = tempfile::tempdir().expect("tempdir 2");

        let nonexec = dir1.path().join("ffmpeg");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&nonexec)
            .expect("create nonexec");
        f.write_all(b"not executable").expect("write nonexec");
        f.sync_all().expect("sync nonexec");
        fs::set_permissions(&nonexec, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        let (exec, _) = write_executable_script(
            dir2.path(),
            "ffmpeg",
            "#!/bin/sh\necho 'ffmpeg version 4.4'\n",
        );

        let path_env = std::env::join_paths([dir1.path(), dir2.path()]).expect("join PATH entries");
        let resolved = resolve_service_executable_with_path("ffmpeg", Some(path_env.as_os_str()));
        assert_eq!(resolved.as_deref(), Some(exec.as_path()));
    }
}
