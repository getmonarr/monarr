//! Shared confinement, volume ordering, wire validation, and WinZip AES key derivation
//! helpers reused by native Usenet and torrent archive pipelines without coupling
//! `monarr-archive` to `monarr-usenet`, `tokio`, or `Cargo.lock` additions.

use crate::stream;
use anyhow::{bail, ensure, Result};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// Magic and per-stream metadata framing overhead outside payload byte limits.
pub const STREAM_OVERHEAD: u64 = stream::MAGIC.len() as u64 + stream::MAX_METADATA + 1;

/// Default execution timeout for confined archive worker invocations.
pub const JOB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Reserved volume index denoting the final disk of a spanning ZIP archive (or standalone `.zip`).
pub const ZIP_LAST: usize = 0;

/// Minimum extra free space headroom (16 MiB) required beyond staged/extracted payload size.
pub const FREE_SPACE_HEADROOM_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipSplit {
    Disk,
    Flat,
}

/// Validate a single archive filename/path segment using the decoder's leaf rules.
pub fn checked_leaf(name: &str) -> Result<()> {
    ensure!(
        crate::safe_leaf(name) && name != "." && name != "..",
        "unsafe or ambiguous archive entry filename"
    );
    Ok(())
}

/// Detect canonical spanning ZIP disk parts (`.z01`..`.z999`) vs raw flat-split ZIP parts
/// (`.zip.001`..`.zip.999`), rejecting malformed forms such as `.z0`, `.z0a`, `.z00`, `.z001`,
/// or `.zip.000`.
pub fn zip_split(name: &str) -> Option<ZipSplit> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    if let Some(digits) = ext.strip_prefix(['z', 'Z']) {
        if matches!(digits.len(), 2 | 3) && digits.bytes().all(|b| b.is_ascii_digit()) {
            let index: usize = digits.parse().ok()?;
            if index >= 1 && digits.len() == if index < 100 { 2 } else { 3 } {
                return Some(ZipSplit::Disk);
            }
        }
        return None;
    }
    if ext.len() == 3
        && ext.bytes().all(|b| b.is_ascii_digit())
        && ext != "000"
        && stem
            .rsplit_once('.')
            .is_some_and(|(base, s)| !base.is_empty() && s.eq_ignore_ascii_case("zip"))
    {
        Some(ZipSplit::Flat)
    } else {
        None
    }
}

/// Detect old-style RAR continuation volume extensions (`.r00`..`.r99`).
pub fn rar_continuation(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    lower.len() == 3 && lower.starts_with('r') && lower[1..].bytes().all(|b| b.is_ascii_digit())
}

/// Return true if `name` ends with a known archive or split-volume extension.
pub fn is_archive_name(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "rar" | "7z" | "zip" | "tar" | "gz" | "tgz" | "xz" | "bz2" | "zst" | "zstd" | "tzst"
    ) || stream::is_bzip_tar(name)
        || rar_continuation(&ext)
        || (ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()))
        || zip_split(name).is_some()
}

/// Return true if `name` is a `.par2` parity volume.
pub fn is_parity_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".par2")
}

/// Return true if `name` belongs to the natively decoded archive subset in `monarr-archive`.
pub fn is_supported_native_archive(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if [".zip", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".rar", ".7z"]
        .iter()
        .any(|s| lower.ends_with(s))
        || stream::is_bzip_tar(name)
        || stream::is_zstd_tar(name)
        || zip_split(name).is_some()
    {
        return true;
    }
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    (ext.len() == 3
        && ext.bytes().all(|b| b.is_ascii_digit())
        && ext != "000"
        && stem
            .strip_suffix(".7z")
            .is_some_and(|base| !base.is_empty()))
        || rar_continuation(ext)
}

/// Validate an extracted relative output path: bounded length/depth, safe leaf components,
/// and fail-closed rejection of nested archives or parity files.
pub fn checked_relative_output(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 2048 && name.split('/').count() <= 16,
        "archive entry path too deep"
    );
    for part in name.split('/') {
        checked_leaf(part)?;
    }
    ensure!(
        !is_archive_name(name) && !is_parity_name(name),
        "nested archive or parity file held for review"
    );
    Ok(())
}

/// Parse an archive volume filename into `(normalized_set_key, one_based_part_index_or_ZIP_LAST)`.
pub fn classify_volume(name: &str) -> Result<(String, usize)> {
    let low = name.to_ascii_lowercase();
    let (stem, ext) = low
        .rsplit_once('.')
        .ok_or_else(|| anyhow::anyhow!("missing archive extension"))?;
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
            .map_err(|_| anyhow::anyhow!("invalid split ZIP part"))?;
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
            _ => bail!("invalid split ZIP numbering"),
        };
    }
    if ext == "rar" {
        if let Some((base, part)) = stem.rsplit_once(".part") {
            if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) {
                return Ok((
                    format!("{base}.part.rar"),
                    part.parse()
                        .map_err(|_| anyhow::anyhow!("invalid RAR part"))?,
                ));
            }
        }
    } else if rar_continuation(ext) {
        return Ok((
            format!("{stem}.rar"),
            2 + ext[1..].parse::<usize>().unwrap_or(0),
        ));
    } else if ext.len() == 3 && ext.bytes().all(|b| b.is_ascii_digit()) {
        ensure!(stem.ends_with(".7z"), "unknown split archive format");
        return Ok((stem.to_owned(), ext.parse().unwrap_or(0)));
    }
    Ok((low, 1))
}

/// Verify contiguous `1..=N` archive volume numbering and disambiguate disk vs flat ZIP sets.
pub fn order_volumes(key: &str, parts: &mut BTreeMap<usize, String>) -> Result<()> {
    if key.ends_with(".zip") {
        let last = parts.remove(&ZIP_LAST);
        let expected = if last.is_some() {
            ZipSplit::Disk
        } else {
            ZipSplit::Flat
        };
        ensure!(
            !parts.values().any(|name| zip_split(name) != Some(expected)),
            "missing last ZIP disk or mixed ZIP layouts"
        );
        if let Some(last) = last {
            ensure!(
                parts.insert(parts.len() + 1, last).is_none(),
                "missing ZIP disk"
            );
        }
    }
    ensure!(
        !parts.is_empty() && parts.keys().copied().eq(1..=parts.len()),
        "missing archive volume"
    );
    ensure!(
        !(parts.len() > 1 && parts[&1].to_ascii_lowercase().ends_with(".7z")),
        "mixed standalone and split 7z inputs"
    );
    Ok(())
}

/// Reject archive/parity/compression containers disguised with a media or subtitle extension.
pub fn check_media_prefix_bytes(prefix: &[u8]) -> Result<()> {
    const SIGNATURES: &[&[u8]] = &[
        b"PK\x03\x04",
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
    ];
    let has_ustar = prefix.len() >= 262 && &prefix[257..262] == b"ustar";
    ensure!(
        !(SIGNATURES.iter().any(|sig| prefix.starts_with(sig)) || has_ustar),
        "archive or parity data disguised as media"
    );
    Ok(())
}

/// Enforce minimum available filesystem headroom before copying or publishing files.
pub fn check_space(dir: &Path, bytes: u64) -> Result<()> {
    #[cfg(unix)]
    {
        let disk = rustix::fs::statvfs(dir)?;
        let free = disk.f_bavail.saturating_mul(disk.f_frsize);
        ensure!(
            free >= bytes.saturating_add(FREE_SPACE_HEADROOM_BYTES),
            "insufficient disk space for archive processing"
        );
    }
    #[cfg(not(unix))]
    let _ = (dir, bytes);
    Ok(())
}

/// Flush directory entries to disk after creating or renaming outputs/receipts.
pub fn sync_directory(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Atomically rename without overwriting an existing destination where supported by the OS.
/// Returns `Ok(false)` only when the filesystem reports `RENAME_NOREPLACE` unsupported.
pub fn rename_exclusive(from: &Path, to: &Path) -> Result<bool> {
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
            Err(err) => Err(io::Error::from(err).into()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (from, to);
        Ok(false)
    }
}

/// Require a private endpoint owned by this daemon before staging inputs.
/// The connected client and server also verify peer credentials before I/O.
#[cfg(unix)]
pub fn private_worker_endpoint(root: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let dir = root.symlink_metadata()?;
    let socket = root.join("worker.sock").symlink_metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    if !dir.is_dir()
        || !socket.file_type().is_socket()
        || dir.uid() != uid
        || socket.uid() != uid
        || (dir.mode() | socket.mode()) & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private archive worker required",
        ));
    }
    Ok(())
}

/// Map reserved selector tool names to Monarr's isolated subcommands.
pub fn native_subcommand(tool: &str) -> Option<&'static str> {
    match tool {
        "monarr-archive" => Some("usenet-archive"),
        "monarr-par2" => Some("usenet-par2"),
        _ => None,
    }
}

fn canonical_executable(path: PathBuf) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    let meta = path.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(path)
}

/// Only the two native operations can resolve a worker executable. The
/// explicit override is supplied by integration-test harnesses only.
pub fn executable_path(tool: &str, test_worker_bin: Option<&Path>) -> Option<PathBuf> {
    native_subcommand(tool)?;
    let candidate = match test_worker_bin {
        Some(worker) if worker.is_absolute() => worker.to_owned(),
        Some(_) => return None,
        None => std::env::current_exe().ok()?,
    };
    canonical_executable(candidate)
}

#[cfg(target_os = "linux")]
pub(crate) const LINUX_SANDBOX_MARKER: &str = "monarr-landlock-v1";

/// Subprocess-only capability check. No real job or credentials are opened.
#[cfg(target_os = "linux")]
pub fn linux_sandbox_probe(repair: bool) -> Result<()> {
    crate::linux_sandbox::probe(&crate::scratch()?, repair)
}

#[cfg(target_os = "linux")]
fn probe_child(cmd: &mut std::process::Command) -> bool {
    use std::process::Stdio;
    let Ok(mut child) = helper_environment(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Both policies must pass in real, disposable Monarr children. The actual
/// worker installs the policy again on every invocation, before parsing.
#[cfg(target_os = "linux")]
pub fn native_linux_available(program: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    static CACHED: std::sync::OnceLock<(PathBuf, bool)> = std::sync::OnceLock::new();
    let (probed, supported) = CACHED.get_or_init(|| {
        let passed = [false, true].into_iter().all(|repair| {
            let Ok(dir) = tempfile::Builder::new()
                .prefix(".processing-")
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()
            else {
                return false;
            };
            let mut cmd = std::process::Command::new(program);
            cmd.current_dir(dir.path()).arg("archive-sandbox-probe");
            if repair {
                cmd.arg("--repair");
            }
            probe_child(&mut cmd)
        });
        (program.to_owned(), passed)
    });
    *supported && program == probed
}

#[cfg(not(target_os = "linux"))]
pub fn native_linux_available(_: &Path) -> bool {
    false
}

/// Return a cached smoke-probe verdict for native host process sandboxing (`sandbox-exec` on macOS,
/// `bwrap --unshare-all` on Linux). Detects unprivileged container `CLONE_NEWUSER` / `EPERM`
/// failures up front so callers report actionable `usenet-worker` guidance instead of failing mid-job.
pub fn probe_native_sandbox_capability() -> std::result::Result<(), String> {
    static CACHED: std::sync::OnceLock<std::result::Result<(), String>> =
        std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            #[cfg(target_os = "macos")]
            {
                if canonical_executable("/usr/bin/sandbox-exec".into()).is_some() {
                    Ok(())
                } else {
                    Err("macOS /usr/bin/sandbox-exec is not available".to_string())
                }
            }
            #[cfg(target_os = "linux")]
            {
                let Some(bwrap) = canonical_executable("/usr/bin/bwrap".into()) else {
                    return Err(
                        "Linux /usr/bin/bwrap is not installed; install bubblewrap or configure `usenet-worker` (`docker-compose.usenet.yml`)"
                            .to_string(),
                    );
                };
                let mut cmd = std::process::Command::new(&bwrap);
                cmd.args([
                    "--unshare-all",
                    "--die-with-parent",
                    "--new-session",
                    "--cap-drop",
                    "ALL",
                ]);
                for lib in [
                    "/lib",
                    "/lib64",
                    "/usr/lib",
                    "/usr/lib64",
                    "/etc/ld.so.cache",
                ] {
                    if Path::new(lib).exists() {
                        cmd.args(["--ro-bind", lib, lib]);
                    }
                }
                cmd.arg("--ro-bind")
                    .arg(&bwrap)
                    .arg("/helper")
                    .args(["--dev", "/dev", "--", "/helper", "--version"]);
                if probe_child(&mut cmd) {
                    Ok(())
                } else {
                    Err("Linux bwrap sandbox probe failed or timed out; configure an isolated usenet-worker (worker_dir) or enable user namespaces".into())
                }
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                Err("no native process sandbox available on this platform".to_string())
            }
        })
        .clone()
}

/// A usable native parser must also have a proven isolation boundary.
pub fn sandbox_installed(tool: &str, test_worker_bin: Option<&Path>) -> bool {
    executable_path(tool, test_worker_bin).is_some_and(|program| {
        native_linux_available(&program) || probe_native_sandbox_capability().is_ok()
    })
}

/// For the dedicated networkless worker container only. Keep its outer
/// isolation on older kernels. Apply the same per-job protection inside
/// the container when the kernel supports the required filesystem policy.
#[cfg(unix)]
pub fn dedicated_worker_command(
    tool: &str,
    test_worker_bin: Option<&Path>,
) -> Result<std::process::Command> {
    let subcommand = native_subcommand(tool).ok_or_else(|| anyhow::anyhow!("unknown worker"))?;
    let program = executable_path(tool, test_worker_bin)
        .ok_or_else(|| anyhow::anyhow!("native worker unavailable"))?;
    let mut cmd = std::process::Command::new(program);
    helper_environment(&mut cmd);
    cmd.arg(subcommand);
    #[cfg(target_os = "linux")]
    if crate::linux_sandbox::sidecar_supported()? {
        cmd.arg(LINUX_SANDBOX_MARKER);
    }
    Ok(cmd)
}

/// Launch only an internal archive or PAR2 operation. Other consumers of
/// confined_std_command, such as user hooks, never use this in-child policy.
pub fn confined_native_command(
    tool: &str,
    test_worker_bin: Option<&Path>,
    dir: &Path,
    writable: bool,
) -> Result<std::process::Command> {
    let subcommand = native_subcommand(tool).ok_or_else(|| anyhow::anyhow!("unknown worker"))?;
    ensure!(
        !writable || tool == "monarr-par2",
        "read-only archive worker"
    );
    let program = executable_path(tool, test_worker_bin)
        .ok_or_else(|| anyhow::anyhow!("native worker unavailable"))?;
    let dir = dir.canonicalize()?;
    #[cfg(target_os = "linux")]
    if native_linux_available(&program) {
        let mut cmd = std::process::Command::new(program);
        helper_environment(&mut cmd);
        cmd.current_dir(dir)
            .arg(subcommand)
            .arg(LINUX_SANDBOX_MARKER);
        return Ok(cmd);
    }
    let mut cmd = confined_std_command(&program, &dir, writable)?;
    cmd.current_dir(dir).arg(subcommand);
    Ok(cmd)
}

/// Strip inherited environment and force single-threaded deterministic worker allocation.
pub fn helper_environment(command: &mut std::process::Command) -> &mut std::process::Command {
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("OMP_NUM_THREADS", "1")
        .env("TOKIO_WORKER_THREADS", "1")
        .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
}

/// Construct a platform-confined child `std::process::Command` restricted to `dir`.
pub fn confined_std_command(
    program: &Path,
    dir: &Path,
    writable: bool,
) -> Result<std::process::Command> {
    let program = program.canonicalize()?;
    let dir = dir.canonicalize()?;
    ensure!(program.is_file(), "sandbox helper must be a regular file");
    ensure!(dir.is_dir(), "sandbox directory must be a directory");
    if let Err(reason) = probe_native_sandbox_capability() {
        bail!("{reason}");
    }
    #[cfg(target_os = "macos")]
    {
        let mut profile = String::from(
            r##"(version 1)(deny default)(import "system.sb")
            (allow process-exec (literal (param "TOOL")))
            (allow file-read* (literal (param "TOOL")) (literal "/dev/null")
                (subpath (param "ROOT")))
            (allow file-read* file-map-executable
                (regex #"^/(opt/homebrew|usr/local)/Cellar/[^/]+/[^/]+/lib/[^/]+\.dylib$")
                (regex #"^/(opt/homebrew|usr/local)/opt/[^/]+/lib/[^/]+\.dylib$"))
            (allow sysctl-read)"##,
        );
        if writable {
            profile.push_str(r#"(allow file-write* (subpath (param "ROOT")))"#);
        }
        let mut cmd = std::process::Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-D")
            .arg(format!("ROOT={}", dir.display()))
            .arg("-D")
            .arg(format!("TOOL={}", program.display()))
            .arg("-p")
            .arg(profile)
            .arg(program);
        helper_environment(&mut cmd);
        Ok(cmd)
    }
    #[cfg(target_os = "linux")]
    {
        let mut cmd = std::process::Command::new("/usr/bin/bwrap");
        cmd.args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
        ]);
        for lib in [
            "/lib",
            "/lib64",
            "/usr/lib",
            "/usr/lib64",
            "/etc/ld.so.cache",
        ] {
            if Path::new(lib).exists() {
                cmd.args(["--ro-bind", lib, lib]);
            }
        }
        cmd.arg("--ro-bind")
            .arg(program)
            .arg("/helper")
            .args(["--dev", "/dev"])
            .arg(if writable { "--bind" } else { "--ro-bind" })
            .arg(dir)
            .args(["/job", "--chdir", "/job", "--", "/helper"]);
        helper_environment(&mut cmd);
        Ok(cmd)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (program, dir, writable);
        bail!("no process sandbox available");
    }
}

/// Bind WinZip AES helper requests to `monarr-archive` read-only execution and bounded inputs.
pub fn validate_aes_request(
    tool: &str,
    writable: bool,
    args: &[&str],
    key_len: Option<usize>,
    limit: u64,
) -> io::Result<Option<usize>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid encrypted ZIP request");
    let maximum = match (args.first().copied(), key_len) {
        (Some(stream::AES_PLAN), None) => stream::AES_MAX_PLAN_BYTES as u64,
        (Some(stream::AES_OPEN), Some(1..=stream::AES_MAX_KEY_BYTES)) => {
            stream::MAX_BYTES + STREAM_OVERHEAD
        }
        (Some(stream::AES_OPEN), None) | (_, Some(_)) => return Err(invalid()),
        (_, None) => return Ok(None),
    };
    let index = stream::aes_input(args).ok_or_else(invalid)?;
    if tool != "monarr-archive" || writable || limit > maximum || checked_leaf(args[index]).is_err()
    {
        return Err(invalid());
    }
    Ok(Some(index))
}

/// Bounded WinZip AES encryption metadata parsing and constant-time key derivation.
pub mod aes {
    use crate::stream;
    use ring::pbkdf2;
    use std::collections::BTreeSet;
    use std::fmt;
    use std::num::NonZeroU32;
    use subtle::ConstantTimeEq;
    use zeroize::Zeroizing;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AesEntry {
        pub salt: Vec<u8>,
        pub verifier: [u8; 2],
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum AesError {
        InvalidPlan,
        IncorrectPassword,
        Cancelled,
    }

    impl fmt::Display for AesError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::InvalidPlan => f.write_str("invalid or excessive ZIP encryption metadata"),
                Self::IncorrectPassword => {
                    f.write_str("ZIP password verification failed, check the job's vault entry")
                }
                Self::Cancelled => f.write_str("archive key derivation cancelled"),
            }
        }
    }

    impl std::error::Error for AesError {}

    /// Parse an `MNAE0001` key-derivation plan emitted by `monarr-archive --zip-aes-plan-v1`.
    pub fn parse_plan(
        input: &[u8],
        seen_salts: &mut BTreeSet<Vec<u8>>,
    ) -> Result<Vec<AesEntry>, AesError> {
        let data = input
            .strip_prefix(stream::AES_MAGIC)
            .ok_or(AesError::InvalidPlan)?;
        let [hi, lo, rest @ ..] = data else {
            return Err(AesError::InvalidPlan);
        };
        let mut rest = rest;
        let n = usize::from(u16::from_be_bytes([*hi, *lo]));
        if n > stream::AES_MAX_ENTRIES.saturating_sub(seen_salts.len()) {
            return Err(AesError::InvalidPlan);
        }
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n {
            let (&strength, after_strength) = rest.split_first().ok_or(AesError::InvalidPlan)?;
            let len = match strength {
                1 => 8,
                2 => 12,
                3 => 16,
                _ => return Err(AesError::InvalidPlan),
            };
            let (salt, after_salt) = after_strength
                .split_at_checked(len)
                .ok_or(AesError::InvalidPlan)?;
            let (verifier, tail) = after_salt
                .split_first_chunk::<2>()
                .ok_or(AesError::InvalidPlan)?;
            // Reusing a salt with one password would repeat an AES counter stream.
            if !seen_salts.insert(salt.to_vec()) {
                return Err(AesError::InvalidPlan);
            }
            entries.push(AesEntry {
                salt: salt.to_vec(),
                verifier: *verifier,
            });
            rest = tail;
        }
        if !rest.is_empty() {
            return Err(AesError::InvalidPlan);
        }
        Ok(entries)
    }

    /// Derive WinZip AES key pairs (without stripping password whitespace) and check all
    /// verifiers in constant time before returning key material.
    pub fn derive_keys<F>(
        entries: &[AesEntry],
        password: &[u8],
        is_cancelled: F,
    ) -> Result<Zeroizing<Vec<u8>>, AesError>
    where
        F: Fn() -> bool,
    {
        if entries.len() > stream::AES_MAX_ENTRIES
            || entries
                .iter()
                .any(|entry| !matches!(entry.salt.len(), 8 | 12 | 16))
        {
            return Err(AesError::InvalidPlan);
        }
        let mut keys = Zeroizing::new(Vec::with_capacity(stream::AES_MAX_KEY_BYTES));
        let mut valid = subtle::Choice::from(1);
        for entry in entries {
            if is_cancelled() {
                return Err(AesError::Cancelled);
            }
            let n = entry.salt.len() * 4;
            if keys
                .len()
                .checked_add(n)
                .is_none_or(|len| len > keys.capacity())
            {
                return Err(AesError::InvalidPlan);
            }
            let mut material = Zeroizing::new([0u8; 66]);
            pbkdf2::derive(
                pbkdf2::PBKDF2_HMAC_SHA1,
                NonZeroU32::new(1000).expect("non-zero PBKDF2 rounds"),
                &entry.salt,
                password,
                &mut material[..n + 2],
            );
            valid &= material[n..n + 2].ct_eq(&entry.verifier);
            keys.extend_from_slice(&material[..n]);
        }
        if !bool::from(valid) {
            return Err(AesError::IncorrectPassword);
        }
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn relative_output_rejects_traversal_and_nested_archives() {
        assert!(checked_relative_output("Show/Season 01/Episode.S01E01.mkv").is_ok());
        for bad in [
            "",
            "../escape.mkv",
            "a//b.mkv",
            ".hidden.mkv",
            "-flag.mkv",
            "nested.zip",
            "nested.r00",
            "nested.zip.001",
            "nested.par2",
        ] {
            assert!(checked_relative_output(bad).is_err(), "{bad} must fail");
        }
    }

    #[test]
    fn volume_ordering_handles_disk_flat_zip_rar_and_7z() {
        let mut disk_zip = BTreeMap::new();
        for name in ["pack.zip", "pack.z01", "pack.z02"] {
            let (k, i) = classify_volume(name).unwrap();
            assert!(disk_zip.insert((k.clone(), i), name.to_string()).is_none());
            let _ = k;
        }
        let mut parts: BTreeMap<usize, String> = BTreeMap::new();
        for name in ["pack.zip", "pack.z01", "pack.z02"] {
            let (_, i) = classify_volume(name).unwrap();
            parts.insert(i, name.to_string());
        }
        order_volumes("pack.zip", &mut parts).unwrap();
        assert_eq!(parts[&1], "pack.z01");
        assert_eq!(parts[&2], "pack.z02");
        assert_eq!(parts[&3], "pack.zip");

        let mut flat_zip = BTreeMap::new();
        for name in ["pack.zip.001", "pack.zip.002"] {
            let (_, i) = classify_volume(name).unwrap();
            flat_zip.insert(i, name.to_string());
        }
        order_volumes("pack.zip", &mut flat_zip).unwrap();
        assert_eq!(flat_zip[&1], "pack.zip.001");
        assert_eq!(flat_zip[&2], "pack.zip.002");

        let mut bad_rar = BTreeMap::new();
        let (_, i) = classify_volume("rel.part01.rar").unwrap();
        bad_rar.insert(i, "rel.part01.rar".to_string());
        let (_, i3) = classify_volume("rel.part03.rar").unwrap();
        bad_rar.insert(i3, "rel.part03.rar".to_string());
        assert!(order_volumes("rel.part.rar", &mut bad_rar).is_err());
    }

    #[test]
    fn media_prefix_sniffer_blocks_disguised_archives_and_allows_media() {
        assert!(check_media_prefix_bytes(b"\x1a\x45\xdf\xa3matroska").is_ok());
        for sig in [
            b"PK\x03\x04payload".as_slice(),
            b"Rar!\x1a\x07\x01",
            b"7z\xbc\xaf\x27\x1c\x00",
            b"PAR2\0PKT\x00",
            b"\x1f\x8b\x08\x00",
        ] {
            assert!(check_media_prefix_bytes(sig).is_err());
        }
    }

    #[test]
    fn aes_plan_and_key_derivation_match_reference_vectors() {
        for (strength, verifier, digest) in [
            (
                1u8,
                [0xd1, 0x2b],
                "e20936ed1c6a9a6842c6b3af1e512ee4fa24a66f6e73e2b236557986697cc16a",
            ),
            (
                2u8,
                [0x80, 0xd1],
                "12ec1722dfb47bc1c049874127bfdb034f390ae98afe473829764380381e7d83",
            ),
            (
                3u8,
                [0x3a, 0x04],
                "45a8b6dbcccb4b7a1ce58eda7bb4f046e8c2ce4de1355fcb072326c726de2154",
            ),
        ] {
            let mut data = stream::AES_MAGIC.to_vec();
            data.extend([0, 1, strength]);
            data.extend(0..(strength + 1) * 4);
            data.extend(verifier);
            let entries = aes::parse_plan(&data, &mut BTreeSet::new()).unwrap();
            let keys = aes::derive_keys(&entries, b" spaced ", || false).unwrap();
            let got = Sha256::digest(&*keys);
            let got_hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(got_hex, digest);
            assert_eq!(
                aes::derive_keys(&entries, b"spaced", || false).unwrap_err(),
                aes::AesError::IncorrectPassword
            );
            let cancel = AtomicBool::new(true);
            assert_eq!(
                aes::derive_keys(&entries, b" spaced ", || cancel.load(Ordering::Relaxed))
                    .unwrap_err(),
                aes::AesError::Cancelled
            );
        }
    }

    #[test]
    fn aes_derive_keys_rejects_invalid_salt_and_excess_entries() {
        for bad_len in [0usize, 7, 9, 17] {
            let entries = [aes::AesEntry {
                salt: vec![1u8; bad_len],
                verifier: [0, 0],
            }];
            assert_eq!(
                aes::derive_keys(&entries, b"pw", || false).unwrap_err(),
                aes::AesError::InvalidPlan,
                "salt len {bad_len} must be rejected"
            );
        }
        let too_many: Vec<_> = (0..=stream::AES_MAX_ENTRIES)
            .map(|i| aes::AesEntry {
                salt: (i as u64).to_le_bytes().to_vec(),
                verifier: [0, 0],
            })
            .collect();
        assert_eq!(too_many.len(), 129);
        assert_eq!(
            aes::derive_keys(&too_many, b"pw", || false).unwrap_err(),
            aes::AesError::InvalidPlan
        );
    }

    #[test]
    fn zip_split_rejects_malformed_parts_and_matches_canonical_forms() {
        for valid_disk in ["pack.z01", "pack.Z99", "pack.z100", "pack.z127"] {
            assert_eq!(zip_split(valid_disk), Some(ZipSplit::Disk), "{valid_disk}");
            assert!(is_supported_native_archive(valid_disk), "{valid_disk}");
        }
        for valid_flat in ["pack.zip.001", "pack.ZIP.128"] {
            assert_eq!(zip_split(valid_flat), Some(ZipSplit::Flat), "{valid_flat}");
            assert!(is_supported_native_archive(valid_flat), "{valid_flat}");
        }
        for invalid in [
            "pack.z0",
            "pack.z0a",
            "pack.z00",
            "pack.z001",
            "pack.z12a",
            "pack.zip.000",
            "pack.zip.01",
            "pack.zip.0a1",
            "pack.zip.0001",
            ".z01",
            ".zip.001",
        ] {
            assert_eq!(zip_split(invalid), None, "{invalid}");
            assert!(!is_supported_native_archive(invalid), "{invalid}");
        }
        assert!(!is_supported_native_archive("pack.7z.000"));
        assert!(!is_supported_native_archive(".7z.001"));
    }

    #[cfg(unix)]
    #[test]
    fn executable_path_rejects_external_tools_and_paths() {
        for tool in ["bsdtar", "/usr/bin/bsdtar", "par2", "/bin/sh", "monarr"] {
            assert!(executable_path(tool, None).is_none());
        }
        assert_eq!(
            executable_path("monarr-archive", None),
            std::env::current_exe().and_then(std::fs::canonicalize).ok()
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn confined_std_command_canonicalizes_paths_and_sets_helper_env() -> Result<()> {
        use std::ffi::OsStr;
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir()?;
        let real_dir = tmp.path().join("real_dir");
        std::fs::create_dir(&real_dir)?;
        let link_dir = tmp.path().join("link_dir");
        symlink(&real_dir, &link_dir)?;
        let real_bin = tmp.path().join("real_tool");
        std::fs::write(&real_bin, b"#!/bin/sh\n")?;
        std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755))?;
        let link_bin = tmp.path().join("link_tool");
        symlink(&real_bin, &link_bin)?;

        #[cfg(target_os = "linux")]
        if let Err(probe_err) = probe_native_sandbox_capability() {
            let err = confined_std_command(&link_bin, &link_dir, false).expect_err(
                "confined_std_command must fail closed when Linux bwrap sandbox is unavailable",
            );
            assert!(
                err.to_string().contains("bwrap") && err.to_string().contains("usenet-worker"),
                "expected actionable bwrap/usenet-worker error, got: {err} (probe: {probe_err})"
            );
            return Ok(());
        }

        let cmd = confined_std_command(&link_bin, &link_dir, false)?;
        let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        for (key, value) in [
            ("LC_ALL", "C"),
            ("OMP_NUM_THREADS", "1"),
            ("TOKIO_WORKER_THREADS", "1"),
            ("MIMALLOC_DISALLOW_ARENA_ALLOC", "1"),
        ] {
            assert_eq!(envs.get(OsStr::new(key)), Some(&Some(OsStr::new(value))));
        }
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let canon_dir = real_dir.canonicalize()?.display().to_string();
        let canon_bin = real_bin.canonicalize()?.display().to_string();
        assert!(args.iter().any(|a| a.contains(&canon_dir)), "{args:?}");
        assert!(args.iter().any(|a| a.contains(&canon_bin)), "{args:?}");
        assert!(
            args.iter()
                .all(|a| !a.contains("link_dir") && !a.contains("link_tool")),
            "{args:?}"
        );
        #[cfg(target_os = "macos")]
        {
            assert!(
                args.iter().any(|a| {
                    a.contains("opt/homebrew") && a.contains("usr/local") && a.contains("Cellar")
                }),
                "macOS Seatbelt profile must allow both Apple Silicon and Intel Homebrew dylib paths: {args:?}"
            );
        }
        assert!(probe_native_sandbox_capability().is_ok());
        Ok(())
    }
}
