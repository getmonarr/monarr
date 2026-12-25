//! Tools only see the staged inputs. Archive decoders cannot create paths at
//! all: the parent validates names and writes their stdout to exclusive files.
use monarr_archive::stream;
use monarr_core::{MonarrError, Result};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

pub(super) const JOB_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Apply the same minimal environment in the namespace and socket paths.
/// On musl, mimalloc ordinarily reserves a 1 GiB virtual arena at startup.
/// The helper has a 512 MiB address-space ceiling. Use direct OS allocations
/// for these short-lived children so even libc can still allocate after the cap.
pub(super) fn helper_environment(command: &mut Command) -> &mut Command {
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("OMP_NUM_THREADS", "1")
        .env("TOKIO_WORKER_THREADS", "1")
        .env("MIMALLOC_DISALLOW_ARENA_ALLOC", "1")
}

/// Reserved selectors never search PATH. The same executable handles each
/// parser as a separate, resource-constrained process inside the sandbox.
pub(super) fn native_subcommand(tool: &str) -> Option<&'static str> {
    match tool {
        "monarr-archive" => Some("usenet-archive"),
        "monarr-par2" => Some("usenet-par2"),
        _ => None,
    }
}

pub(super) fn executable(tool: &str) -> Option<PathBuf> {
    let path = Path::new(tool);
    let path = if native_subcommand(tool).is_some() {
        // Unit tests are a separate harness and cannot dispatch the daemon's
        // hidden subcommands. A release binary always executes itself.
        #[cfg(test)]
        let binary = std::env::var_os("MONARR_TEST_WORKER_BIN")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())?;
        #[cfg(not(test))]
        let binary = std::env::current_exe().ok()?;
        binary
    } else if path.is_absolute() {
        path.to_owned()
    } else if path.components().count() == 1 {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .filter(|p| p.is_absolute())
            .map(|dir| dir.join(path))
            .find(|p| p.is_file())?
    } else {
        return None;
    };
    let path = path.canonicalize().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.metadata().ok()?.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    path.is_file().then_some(path)
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IsolationCapabilityReport {
    pub(crate) platform: &'static str,
    pub(crate) direct_sandbox: &'static str,
    pub(crate) direct_sandbox_installed: bool,
    pub(crate) linux_bwrap_supported: bool,
    pub(crate) worker_bin_installed: bool,
    pub(crate) worker_socket_configured: bool,
    pub(crate) worker_socket_ready: bool,
    pub(crate) supported_for_native_processing: bool,
    pub(crate) held_with_inputs_reason: Option<&'static str>,
}

#[allow(dead_code)]
pub(crate) const BWRAP_NAMESPACE_DENIED_REASON: &str =
    "bwrap namespace isolation is blocked in this container (CLONE_NEWUSER denied); deploy the usenet-worker sidecar (docker-compose.usenet.yml) and configure usenet.processing.worker_dir, inputs retained";

/// Execute a synchronous one-shot `bwrap --unshare-all` smoke probe to verify that
/// unprivileged Linux user/mount namespaces are actually permitted at runtime (e.g.
/// not blocked with `EPERM` by default Docker seccomp/AppArmor).
#[allow(dead_code)]
pub(crate) fn probe_bwrap_unshare_binary(bwrap_bin: &Path) -> bool {
    let mut cmd = std::process::Command::new(bwrap_bin);
    cmd.env_clear()
        .env("LC_ALL", "C")
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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
    cmd.arg("--ro-bind").arg(bwrap_bin).arg("/probe").args([
        "--dev",
        "/dev",
        "--",
        "/probe",
        "--version",
    ]);

    let Ok(mut child) = cmd.spawn() else {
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

#[cfg(target_os = "linux")]
fn linux_bwrap_runtime_supported() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let Some(bwrap_bin) = executable("/usr/bin/bwrap") else {
        return false;
    };
    *CACHED.get_or_init(|| probe_bwrap_unshare_binary(&bwrap_bin))
}

#[cfg(not(target_os = "linux"))]
fn linux_bwrap_runtime_supported() -> bool {
    false
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn isolation_capability_report(
    worker_dir: Option<&Path>,
    par2_bin: &str,
    archive_bin: &str,
) -> IsolationCapabilityReport {
    isolation_capability_report_with_bwrap_probe(
        worker_dir,
        par2_bin,
        archive_bin,
        linux_bwrap_runtime_supported,
    )
}

#[allow(dead_code)]
pub(crate) fn isolation_capability_report_with_bwrap_probe<F>(
    worker_dir: Option<&Path>,
    par2_bin: &str,
    archive_bin: &str,
    bwrap_probe: F,
) -> IsolationCapabilityReport
where
    F: FnOnce() -> bool,
{
    let platform = std::env::consts::OS;
    let direct_sandbox = if cfg!(target_os = "macos") {
        "sandbox-exec"
    } else if cfg!(target_os = "linux") {
        "bwrap"
    } else {
        "unsupported"
    };
    let direct_sandbox_installed = if cfg!(target_os = "macos") {
        executable("/usr/bin/sandbox-exec").is_some()
    } else if cfg!(target_os = "linux") {
        executable("/usr/bin/bwrap").is_some()
    } else {
        false
    };
    let worker_bin_installed = executable(archive_bin).is_some() && executable(par2_bin).is_some();
    let worker_socket_configured = worker_dir.is_some();
    let linux_bwrap_supported = if cfg!(target_os = "linux") && direct_sandbox_installed {
        if worker_socket_configured {
            true
        } else {
            bwrap_probe()
        }
    } else {
        false
    };
    #[cfg(unix)]
    let worker_socket_ready = worker_dir.is_some_and(|root| {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        root.metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
            && root
                .join("worker.sock")
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_socket())
    });
    #[cfg(not(unix))]
    let worker_socket_ready = false;

    let direct_sandbox_usable = if cfg!(target_os = "linux") {
        direct_sandbox_installed && linux_bwrap_supported
    } else {
        direct_sandbox_installed
    };

    let (supported_for_native_processing, held_with_inputs_reason) = if worker_socket_configured {
        if worker_socket_ready {
            (true, None)
        } else {
            (
                false,
                Some("isolated worker socket is unavailable, inputs retained"),
            )
        }
    } else if cfg!(target_os = "linux") && direct_sandbox_installed && !linux_bwrap_supported {
        (false, Some(BWRAP_NAMESPACE_DENIED_REASON))
    } else if direct_sandbox_usable && worker_bin_installed {
        (true, None)
    } else {
        (
            false,
            Some("archive or PAR2 helper or its platform sandbox is unavailable, inputs retained"),
        )
    };

    IsolationCapabilityReport {
        platform,
        direct_sandbox,
        direct_sandbox_installed,
        linux_bwrap_supported,
        worker_bin_installed,
        worker_socket_configured,
        worker_socket_ready,
        supported_for_native_processing,
        held_with_inputs_reason,
    }
}

pub(super) fn installed(tool: &str) -> bool {
    let sandbox_ok = if cfg!(target_os = "macos") {
        executable("/usr/bin/sandbox-exec").is_some()
    } else if cfg!(target_os = "linux") {
        executable("/usr/bin/bwrap").is_some() && linux_bwrap_runtime_supported()
    } else {
        false
    };
    sandbox_ok && executable(tool).is_some()
}

/// Apply the same key/operation binding before opening a pipe or socket and
/// when accepting a worker request. Return the validated AES input index.
pub(super) fn validate_aes(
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
            stream::MAX_BYTES + super::processing::STREAM_OVERHEAD
        }
        (Some(stream::AES_OPEN), None) | (_, Some(_)) => return Err(invalid()),
        (_, None) => return Ok(None),
    };
    let index = stream::aes_input(args).ok_or_else(invalid)?;
    if tool != "monarr-archive"
        || writable
        || limit > maximum
        || super::processing::checked_name(args[index]).is_err()
    {
        return Err(invalid());
    }
    Ok(Some(index))
}

/// Drop the pipe immediately after the one-shot key payload. The decoder
/// checks EOF before beginning extraction.
pub(super) async fn feed_keys(child: &mut Child, keys: &[u8]) -> io::Result<()> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing helper stdin"))?;
    stdin.write_all(keys).await
}

#[cfg(target_os = "macos")]
fn confined(program: &Path, dir: &Path, writable: bool) -> Command {
    let mut profile = String::from(
        r##"(version 1)(deny default)(import "system.sb")
        (allow process-exec (literal (param "TOOL")))
        (allow file-read* (literal (param "TOOL")) (literal "/dev/null")
            (subpath (param "ROOT")))
        (allow file-read* file-map-executable
            (regex #"^(/opt/homebrew|/usr/local)/(Cellar|opt)/[^/]+(/[^/]+)?/lib/[^/]+\.dylib$"))
        (allow sysctl-read)"##,
    );
    if writable {
        profile.push_str(r#"(allow file-write* (subpath (param "ROOT")))"#);
    }
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-D")
        .arg(format!("ROOT={}", dir.display()))
        .arg("-D")
        .arg(format!("TOOL={}", program.display()))
        .arg("-p")
        .arg(profile)
        .arg(program);
    cmd
}

#[cfg(target_os = "linux")]
fn confined(program: &Path, dir: &Path, writable: bool) -> Command {
    let mut cmd = Command::new("/usr/bin/bwrap");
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
    cmd
}

/// Stderr and environment are deliberately excluded. Neither filenames from
/// malformed archives nor health-probe secrets belong in public error strings.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run<W: AsyncWrite + Unpin>(
    worker_dir: Option<&Path>,
    tool: &str,
    dir: &Path,
    writable: bool,
    args: &[&str],
    sink: &mut W,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    if let Some(root) = worker_dir {
        #[cfg(unix)]
        return super::worker::run(root, tool, dir, writable, args, sink, limit, cancel).await;
        #[cfg(not(unix))]
        return Err(MonarrError::Policy("Unix socket worker unavailable".into()));
    }
    run_local(tool, dir, writable, args, None, sink, limit, cancel).await
}

pub(super) async fn run_keyed<W: AsyncWrite + Unpin>(
    worker_dir: Option<&Path>,
    dir: &Path,
    args: &[&str],
    keys: &[u8],
    sink: &mut W,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    if let Some(root) = worker_dir {
        #[cfg(unix)]
        return super::worker::run_with_input(
            root,
            "monarr-archive",
            dir,
            false,
            args,
            Some(keys),
            sink,
            limit,
            cancel,
        )
        .await;
        #[cfg(not(unix))]
        return Err(MonarrError::Policy("Unix socket worker unavailable".into()));
    }
    run_local(
        "monarr-archive",
        dir,
        false,
        args,
        Some(keys),
        sink,
        limit,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_local<W: AsyncWrite + Unpin>(
    tool: &str,
    dir: &Path,
    writable: bool,
    args: &[&str],
    keys: Option<&[u8]>,
    sink: &mut W,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    validate_aes(tool, writable, args, keys.map(<[u8]>::len), limit)?;
    if !installed(tool) {
        return Err(MonarrError::Policy(
            "Usenet helper or its sandbox is unavailable".into(),
        ));
    }
    let program = executable(tool)
        .ok_or_else(|| MonarrError::Policy("Usenet helper is unavailable".into()))?;
    let dir = dir.canonicalize()?;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut cmd = confined(&program, &dir, writable);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let mut cmd: Command = return Err(MonarrError::Policy("no process sandbox available".into()));
    if let Some(subcommand) = native_subcommand(tool) {
        cmd.arg(subcommand);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = helper_environment(&mut cmd)
        .args(args)
        .current_dir(dir)
        .stdin(if keys.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Internal("helper stdout unavailable".into()))?;
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(MonarrError::Policy("Usenet processing cancelled".into())),
        _ = tokio::time::sleep(JOB_TIMEOUT) => Err(MonarrError::Policy("Usenet helper timed out".into())),
        r = async {
            if let Some(keys) = keys {
                feed_keys(&mut child, keys).await?;
            }
            let n = tokio::io::copy(&mut stdout.take(limit.saturating_add(1)), sink).await?;
            if n > limit {
                return Err(MonarrError::Policy("Usenet helper output limit exceeded".into()));
            }
            sink.flush().await?;
            Ok((child.wait().await?, n))
        } => r,
    };
    if res.is_err() {
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            let kill_bin = if Path::new("/bin/kill").is_file() {
                "/bin/kill"
            } else {
                "/usr/bin/kill"
            };
            let _ = std::process::Command::new(kill_bin)
                .env_clear()
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    res
}
