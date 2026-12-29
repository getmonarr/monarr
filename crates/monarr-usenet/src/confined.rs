//! Tools only see the staged inputs. Archive decoders cannot create paths at
//! all: the parent validates names and writes their stdout to exclusive files.
pub(super) use monarr_archive::confinement::native_subcommand;
use monarr_archive::{confinement, stream};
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

/// Tests run in a harness that cannot dispatch the daemon's subcommands.
/// A release build always resolves the current executable.
pub(super) fn executable(tool: &str) -> Option<PathBuf> {
    #[cfg(test)]
    {
        let binary = PathBuf::from(std::env::var_os("MONARR_TEST_WORKER_BIN")?);
        confinement::executable_path(tool, Some(&binary))
    }
    #[cfg(not(test))]
    confinement::executable_path(tool, None)
}

#[cfg(test)]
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

#[cfg(test)]
pub(crate) const BWRAP_NAMESPACE_DENIED_REASON: &str =
    "bwrap namespace isolation is blocked in this container (CLONE_NEWUSER denied); deploy the usenet-worker sidecar (docker-compose.usenet.yml) and configure usenet.processing.worker_dir, inputs retained";

/// Execute a synchronous one-shot `bwrap --unshare-all` smoke probe to verify that
/// unprivileged Linux user/mount namespaces are actually permitted at runtime (e.g.
/// not blocked with `EPERM` by default Docker seccomp/AppArmor).
#[cfg(test)]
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

#[cfg(test)]
pub(crate) fn isolation_capability_report(
    worker_dir: Option<&Path>,
    par2_bin: &str,
    archive_bin: &str,
) -> IsolationCapabilityReport {
    let worker_bin_installed = executable(archive_bin).is_some() && executable(par2_bin).is_some();
    let worker_socket_configured = worker_dir.is_some();
    #[cfg(unix)]
    let worker_socket_ready =
        worker_dir.is_some_and(|root| super::worker::private_endpoint(root).is_ok());
    #[cfg(not(unix))]
    let worker_socket_ready = false;
    let native_linux = !worker_socket_configured
        && executable(archive_bin).is_some_and(|bin| confinement::native_linux_available(&bin));
    let direct_sandbox = if native_linux {
        "landlock+seccomp"
    } else if cfg!(target_os = "macos") {
        "sandbox-exec"
    } else if cfg!(target_os = "linux") {
        "bwrap"
    } else {
        "unsupported"
    };
    let direct_sandbox_installed = native_linux
        || (!worker_socket_configured && confinement::probe_native_sandbox_capability().is_ok());
    let linux_bwrap_supported = direct_sandbox == "bwrap" && direct_sandbox_installed;
    let held_with_inputs_reason = if worker_socket_configured {
        (!worker_socket_ready).then_some("isolated worker socket is unavailable, inputs retained")
    } else if cfg!(target_os = "linux") && !direct_sandbox_installed {
        Some(BWRAP_NAMESPACE_DENIED_REASON)
    } else if direct_sandbox_installed && worker_bin_installed {
        None
    } else {
        Some("archive or PAR2 helper or its platform sandbox is unavailable, inputs retained")
    };
    IsolationCapabilityReport {
        platform: std::env::consts::OS,
        direct_sandbox,
        direct_sandbox_installed,
        linux_bwrap_supported,
        worker_bin_installed,
        worker_socket_configured,
        worker_socket_ready,
        supported_for_native_processing: held_with_inputs_reason.is_none(),
        held_with_inputs_reason,
    }
}

pub(super) fn installed(tool: &str) -> bool {
    executable(tool).is_some_and(|bin| confinement::sandbox_installed(tool, Some(&bin)))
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
    let program = executable(tool)
        .ok_or_else(|| MonarrError::Policy("Usenet native worker is unavailable".into()))?;
    let confined = confinement::confined_native_command(tool, Some(&program), dir, writable)
        .map_err(|_| MonarrError::Policy("Usenet worker sandbox is unavailable".into()))?;
    let mut cmd = Command::from(confined);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = helper_environment(&mut cmd)
        .args(args)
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
            monarr_core::process::kill_child_group(pid);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    res
}
