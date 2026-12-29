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
    #[cfg(test)]
    Ffprobe,
}

impl HelperKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            #[cfg(test)]
            Self::Ffprobe => "ffprobe",
        }
    }

    const fn version_arg(self) -> &'static str {
        match self {
            Self::Ffmpeg => "-version",
            #[cfg(test)]
            Self::Ffprobe => "-version",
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
    runtime: serde_json::Value,
}

/// Report build and file-config facts separately. This command deliberately
/// does not start a fleet, open the live database, load a model, run a hook
/// or contact an operator-configured provider. Never reflect free-form config.
fn runtime_dependencies(cfg: &MonarrConfig) -> serde_json::Value {
    let clients = &cfg.clients;
    let qbit = clients
        .qbittorrent
        .iter()
        .chain(&clients.qbittorrent_instances);
    let transmission =
        usize::from(clients.transmission.is_some()) + clients.transmission_instances.len();
    let processing = &cfg.usenet.processing;
    let curator = &cfg.horizon.curator;
    let schedule = match curator.backend.trim().to_ascii_lowercase().as_str() {
        _ if !curator.enabled => "off",
        "disabled" => "off",
        "native" => "built_in",
        "agy" | "codex" | "claude" | "cli" => "external_cli",
        "ollama" | "http" => "external_service",
        _ => "unknown",
    };
    serde_json::json!({
        "compiled": {
            "external_clients": cfg!(feature = "bt-external"),
            "monarrbt": cfg!(feature = "swarm"),
            "archive": cfg!(feature = "archive"),
            "usenet": cfg!(feature = "usenet"),
            "subtitle_sync": cfg!(feature = "media-subtitles"),
            "speech": cfg!(feature = "native-speech"),
            "speech_metal": cfg!(all(feature = "native-speech", target_os = "macos", target_arch = "aarch64")),
            "calibre": cfg!(feature = "media-books"),
            "playback": cfg!(feature = "mediaserver"),
            "live_tv": cfg!(feature = "live-tv"),
            "media_feeds": cfg!(feature = "media-feeds"),
            "integrity": cfg!(feature = "integrity"),
            "transcode_jobs": cfg!(feature = "transcode"),
            "indexers": cfg!(feature = "indexers"),
            "diagnosis": cfg!(feature = "web"),
            "curator": cfg!(feature = "horizon")
        },
        "file_config": {
            "external_clients_enabled": cfg.modules.is_enabled(ModuleId::BtExternal),
            "qbittorrent_instances": qbit.clone().count(),
            "qbittorrent_vpn_guard_instances": qbit.filter(|c| c.require_vpn_bound || c.require_vpn_interface.is_some()).count(),
            "transmission_instances": transmission,
            "mycelium_enabled": cfg.modules.is_enabled(ModuleId::Swarm),
            "usenet_processing_enabled": cfg.modules.is_enabled(ModuleId::Usenet) && processing.enabled,
            "usenet_worker_configured": processing.worker_dir.is_some(),
            "external_completion_hook_configured": processing.completion_hook.is_some(),
            "browser_service_configured": cfg.indexers_proxy.flaresolverr_url.is_some(),
            "browser_opt_in_indexers": cfg.indexers.iter().filter(|i| i.enabled && i.flaresolverr_enabled).count(),
            "builtin_diagnosis": cfg.web.assistant_builtin_diagnosis,
            "schedule_review": schedule
        },
        // Expose only fixed choices and override flags. Checking a path or
        // running a program supplied by the environment is outside this probe.
        "environment": {
            "caption_ffmpeg_override_set": std::env::var_os("MONARR_CAPTION_FFMPEG").is_some(),
            "speech_backend": monarr_probe::decode::speech_backend().unwrap_or("invalid"),
            "speech_models_override_set": std::env::var_os("MONARR_WHISPER_MODELS").is_some(),
            "retired_whisper_cli_override_set": std::env::var_os("MONARR_WHISPER_CLI").is_some()
        },
        "retired_executables": [
            "ffprobe", "yt-dlp", "deno", "whisper-cli", "alass", "ffsubsync",
            "calibredb", "bsdtar", "par2", "setsid"
        ]
    })
}

fn resolve_gate(consumers: &[(bool, bool)]) -> (bool, bool) {
    let enabled = consumers.iter().any(|&(en, _)| en);
    let compiled = consumers.iter().any(|&(en, comp)| en && comp);
    (enabled, compiled)
}

/// These three settings can name different programs. Never probe a disabled
/// consumer's path, and only run a shared version probe once per invocation.
async fn ffmpeg_checks(cfg: &MonarrConfig) -> (HelperCheckEntry, serde_json::Value) {
    let shared = resolve_gate(&[
        (
            cfg.modules.is_enabled(ModuleId::Transcode),
            cfg!(feature = "transcode"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::MediaServer),
            cfg!(feature = "mediaserver"),
        ),
        (
            cfg.modules.is_enabled(ModuleId::Integrity),
            cfg!(feature = "integrity"),
        ),
    ]);
    let consumers = [
        ("mediaserver", shared, &cfg.mediaserver.ffmpeg_bin),
        (
            "live_tv",
            (
                cfg.modules.is_enabled(ModuleId::LiveTv),
                cfg!(feature = "live-tv"),
            ),
            &cfg.arr.live_tv.ffmpeg_bin,
        ),
        (
            "media_feeds",
            (
                cfg.modules.is_enabled(ModuleId::MediaFeeds),
                cfg!(feature = "media-feeds"),
            ),
            &cfg.arr.feeds.ffmpeg_bin,
        ),
    ];
    let mut previous = std::collections::BTreeMap::<&str, HelperCheckEntry>::new();
    let mut details = serde_json::Map::new();
    let mut primary = None;
    for (name, (enabled, compiled), bin) in consumers {
        let entry = if let Some(known) = previous.get(bin.as_str()).filter(|_| enabled && compiled)
        {
            known.clone()
        } else {
            let result =
                check_helper(HelperKind::Ffmpeg, enabled, compiled, bin, CHECK_TIMEOUT).await;
            if enabled && compiled {
                previous.insert(bin, result.clone());
            }
            result
        };
        details.insert(name.into(), serde_json::json!(&entry));
        if enabled && primary.is_none() {
            primary = Some(entry);
        }
    }
    (
        primary.unwrap_or_else(|| HelperCheckEntry::unverified("ffmpeg", false, "disabled")),
        serde_json::Value::Object(details),
    )
}

/// Keep the legacy report slots for compatibility without searching for PAR2
/// or FFprobe executables.
pub(crate) async fn run(cfg: &MonarrConfig) -> Result<serde_json::Value> {
    let (ffmpeg, consumers) = ffmpeg_checks(cfg).await;
    let mut runtime = runtime_dependencies(cfg);
    runtime["ffmpeg"] = consumers;
    let par2_enabled = cfg.modules.is_enabled(ModuleId::Usenet)
        && cfg.usenet.verify_par2
        && cfg.usenet.processing.enabled;

    let ffprobe = HelperCheckEntry::unverified("ffprobe", false, "disabled");

    let par2 = if !par2_enabled {
        HelperCheckEntry::unverified("par2", false, "disabled")
    } else if !cfg!(feature = "usenet") {
        HelperCheckEntry::unverified("par2", false, "feature not compiled")
    } else {
        HelperCheckEntry::unverified("par2", false, "built-in monarr-par2 selected")
    };

    Ok(serde_json::to_value(HelperCheckReport {
        helpers: vec![ffmpeg, ffprobe, par2],
        runtime,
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

fn parse_tool_version(kind: HelperKind, stdout: &[u8], _stderr: &[u8]) -> Option<String> {
    let out_str = std::str::from_utf8(stdout).ok()?;
    match kind {
        HelperKind::Ffmpeg => parse_prefixed_version(out_str, &["ffmpeg version "]),
        #[cfg(test)]
        HelperKind::Ffprobe => parse_prefixed_version(out_str, &["ffprobe version "]),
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

    #[test]
    fn helper_check_inventory_distinguishes_config_from_build_without_exposing_values() {
        let cfg = MonarrConfig::from_toml_str(
            r#"
            [clients.qbittorrent]
            url = "https://private-host.invalid"
            require_vpn_bound = true
            require_vpn_interface = "private-vpn"
            [clients.transmission]
            url = "https://private-client.invalid/transmission/rpc"
            [[clients.transmission_instances]]
            id = "other"
            url = "https://private-backup.invalid/transmission/rpc"
            [horizon.curator]
            enabled = true
            backend = "native"
        "#,
        )
        .unwrap();
        let info = runtime_dependencies(&cfg);
        let file = &info["file_config"];
        assert_eq!(file["transmission_instances"], 2);
        assert_eq!(file["qbittorrent_instances"], 1);
        assert_eq!(file["qbittorrent_vpn_guard_instances"], 1);
        assert_eq!(file["schedule_review"], "built_in");
        assert_eq!(info["compiled"]["speech"], cfg!(feature = "native-speech"));
        assert!(!info.to_string().contains("private-"));
    }

    #[tokio::test]
    async fn helper_check_disabled_skips_execution_and_reports_three_helpers() {
        let mut cfg = MonarrConfig::default();
        cfg.modules.transcode = false;
        cfg.modules.mediaserver = false;
        cfg.modules.integrity = false;
        cfg.modules.live_tv = false;
        cfg.modules.media_feeds = false;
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

    #[cfg(all(
        unix,
        feature = "live-tv",
        feature = "media-feeds",
        feature = "integrity"
    ))]
    #[tokio::test]
    async fn helper_check_reports_separate_live_and_feed_programs_once() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("calls");
        let (live, sha) = write_executable_script(
            dir.path(),
            "live-private-tool",
            &format!(
                "#!/bin/sh\necho call >> '{}'\necho 'ffmpeg version 7.1'\n",
                seen.display()
            ),
        );
        let mut cfg = MonarrConfig::default();
        cfg.modules.mediaserver = false;
        cfg.modules.transcode = false;
        cfg.modules.integrity = false;
        cfg.modules.media_feeds = false;
        cfg.modules.live_tv = true;
        cfg.mediaserver.ffmpeg_bin = "/missing/shared-private-tool".into();
        cfg.arr.live_tv.ffmpeg_bin = live.to_str().unwrap().into();
        cfg.arr.feeds.ffmpeg_bin = cfg.arr.live_tv.ffmpeg_bin.clone();
        let report = run(&cfg).await.unwrap();
        assert_eq!(report["helpers"][0]["sha256"], sha);
        assert_eq!(report["runtime"]["ffmpeg"]["live_tv"]["verified"], true);
        assert_eq!(report["runtime"]["ffmpeg"]["media_feeds"]["enabled"], false);
        assert_eq!(fs::read_to_string(&seen).unwrap(), "call\n");

        cfg.modules.integrity = true;
        cfg.modules.media_feeds = true;
        let report = run(&cfg).await.unwrap();
        assert_eq!(report["helpers"][0]["enabled"], true);
        assert_eq!(report["helpers"][0]["verified"], false);
        assert_eq!(report["runtime"]["ffmpeg"]["media_feeds"]["sha256"], sha);
        assert_eq!(report["runtime"]["ffmpeg"]["live_tv"]["sha256"], sha);
        assert!(!report.to_string().contains("private-tool"));
        assert_eq!(fs::read_to_string(&seen).unwrap(), "call\ncall\n");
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
            assert_eq!(par2["enabled"], false);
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
            "fake-ffmpeg-fail",
            "#!/bin/sh\necho 'ffmpeg version 0.8.1'\nexit 2\n",
        );
        let entry = check_helper(
            HelperKind::Ffmpeg,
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
        assert_eq!(ffprobe["enabled"], false);

        let mut integrity_same_bin = base.clone();
        integrity_same_bin.modules.integrity = true;
        integrity_same_bin.media.ffprobe_bin = "ffprobe".to_string();
        let report = run(&integrity_same_bin).await.expect("helper_check");
        let helpers = report["helpers"].as_array().expect("helpers");
        let ffprobe = helpers
            .iter()
            .find(|h| h["name"] == "ffprobe")
            .expect("ffprobe");
        assert_eq!(ffprobe["enabled"], false);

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
    async fn helper_check_par2_never_executes_a_configured_path() {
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
            assert_eq!(par2["enabled"], false);
            assert_eq!(par2["verified"], false);
            assert!(par2["version"].is_null());
            assert!(par2["sha256"].is_null());
            assert!(par2["reason"]
                .as_str()
                .is_some_and(|r| r.contains("monarr-par2")));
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
