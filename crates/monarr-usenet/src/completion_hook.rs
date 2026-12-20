//! Minimal, opt-in, sandboxed completion hook runner for Usenet jobs.
use monarr_core::config::UsenetCompletionHookConfig;
use monarr_core::{MonarrError, Result};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use sha2::{Digest, Sha256};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::fs;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::io;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Stdio;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::time::Duration;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tempfile::TempDir;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tokio::io::AsyncWriteExt;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_HOOK_BYTES: u64 = 16 * 1024 * 1024;
const MIN_TIMEOUT_MS: u64 = 10;
const MAX_TIMEOUT_MS: u64 = 30_000;

pub(super) fn valid_config(cfg: &UsenetCompletionHookConfig) -> bool {
    cfg.executable.is_absolute()
        && cfg.executable.file_name().is_some()
        && (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&cfg.timeout_ms)
        && cfg.sha256.len() == 64
        && cfg
            .sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn is_supported_native_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.starts_with(b"#!") {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        bytes.starts_with(b"\x7fELF")
    }
    #[cfg(target_os = "macos")]
    {
        bytes.len() >= 4
            && matches!(
                &bytes[..4],
                [0xfe, 0xed, 0xfa, 0xce]
                    | [0xce, 0xfa, 0xed, 0xfe]
                    | [0xfe, 0xed, 0xfa, 0xcf]
                    | [0xcf, 0xfa, 0xed, 0xfe]
                    | [0xca, 0xfe, 0xba, 0xbe]
                    | [0xbe, 0xba, 0xfe, 0xca]
                    | [0xca, 0xfe, 0xba, 0xbf]
                    | [0xbf, 0xba, 0xfe, 0xca]
            )
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_nofollow_readonly(path: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn prepare_sandbox(cfg: &UsenetCompletionHookConfig) -> Result<(TempDir, PathBuf, PathBuf)> {
    let rejected = || MonarrError::Policy("Usenet completion hook executable rejected".into());

    let link_meta = fs::symlink_metadata(&cfg.executable).map_err(|_| rejected())?;
    if !link_meta.is_file() {
        return Err(rejected());
    }

    let src = open_nofollow_readonly(&cfg.executable).map_err(|_| rejected())?;
    let meta = src.metadata().map_err(|_| rejected())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() >= MAX_HOOK_BYTES {
        return Err(rejected());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let euid = rustix::process::geteuid().as_raw();
        let uid = meta.uid();
        let mode = meta.mode();
        if (uid != euid && uid != 0) || (mode & 0o022 != 0) || (mode & 0o111 == 0) {
            return Err(rejected());
        }
    }

    let mut raw = Vec::new();
    let mut reader = io::Read::take(&src, MAX_HOOK_BYTES);
    io::Read::read_to_end(&mut reader, &mut raw).map_err(|_| rejected())?;
    drop(src);

    if raw.is_empty() || (raw.len() as u64) >= MAX_HOOK_BYTES || !is_supported_native_binary(&raw) {
        return Err(rejected());
    }

    let mut scratch_builder = tempfile::Builder::new();
    scratch_builder.prefix("monarr-hook-");
    let scratch = if let Some(custom) = std::env::var_os("MONARR_HOOK_SCRATCH_DIR") {
        let custom_path = PathBuf::from(custom);
        if !custom_path.is_absolute() {
            return Err(rejected());
        }
        let cmeta = fs::symlink_metadata(&custom_path).map_err(|_| rejected())?;
        if !cmeta.is_dir()
            || custom_path.canonicalize().ok().as_deref() != Some(custom_path.as_path())
        {
            return Err(rejected());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let euid = rustix::process::geteuid().as_raw();
            if cmeta.uid() != euid || (cmeta.mode() & 0o077 != 0) {
                return Err(rejected());
            }
        }
        scratch_builder.tempdir_in(custom_path)
    } else {
        scratch_builder.tempdir()
    }
    .map_err(|_| MonarrError::Internal("Usenet completion hook scratch unavailable".into()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(scratch.path(), fs::Permissions::from_mode(0o700)).map_err(|_| {
            MonarrError::Internal("Usenet completion hook scratch setup failed".into())
        })?;
    }

    // Canonicalize scratch root so macOS Seatbelt literal/subpath rules match
    // the resolved vnode paths (e.g. /var -> /private/var).
    let scratch_root = scratch
        .path()
        .canonicalize()
        .map_err(|_| MonarrError::Internal("Usenet completion hook scratch setup failed".into()))?;

    let cwd = scratch_root.join("cwd");
    fs::create_dir(&cwd)
        .map_err(|_| MonarrError::Internal("Usenet completion hook scratch setup failed".into()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cwd, fs::Permissions::from_mode(0o500)).map_err(|_| {
            MonarrError::Internal("Usenet completion hook scratch setup failed".into())
        })?;
    }

    let staged = scratch_root.join("hook");
    {
        let mut dst_opts = fs::OpenOptions::new();
        dst_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            dst_opts
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let mut dst = dst_opts
            .open(&staged)
            .map_err(|_| MonarrError::Internal("Usenet completion hook staging failed".into()))?;
        io::Write::write_all(&mut dst, &raw)
            .map_err(|_| MonarrError::Internal("Usenet completion hook staging failed".into()))?;
        io::Write::flush(&mut dst)
            .map_err(|_| MonarrError::Internal("Usenet completion hook staging failed".into()))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o500))
            .map_err(|_| MonarrError::Internal("Usenet completion hook staging failed".into()))?;
    }

    // Hash the exact staged bytes after closing the writable descriptor and
    // locking permissions to read-only execute mode.
    let verify_file = open_nofollow_readonly(&staged).map_err(|_| rejected())?;
    let verify_meta = verify_file.metadata().map_err(|_| rejected())?;
    if !verify_meta.is_file() || verify_meta.len() != raw.len() as u64 {
        return Err(rejected());
    }
    let mut staged_bytes = Vec::with_capacity(raw.len());
    let mut verify_reader = io::Read::take(&verify_file, MAX_HOOK_BYTES);
    io::Read::read_to_end(&mut verify_reader, &mut staged_bytes).map_err(|_| rejected())?;
    drop(verify_file);
    if staged_bytes.len() != raw.len() {
        return Err(rejected());
    }
    let digest = hex::encode(Sha256::digest(&staged_bytes));
    if digest != cfg.sha256 {
        return Err(MonarrError::Policy(
            "Usenet completion hook digest mismatch".into(),
        ));
    }

    Ok((scratch, cwd, staged))
}

#[cfg(target_os = "macos")]
fn build_sandbox_command(program: &Path, cwd: &Path) -> Result<Command> {
    if !Path::new("/usr/bin/sandbox-exec").is_file() {
        return Err(MonarrError::Policy(
            "Usenet completion hook sandbox unavailable".into(),
        ));
    }
    let profile = r##"(version 1)(deny default)(import "system.sb")
        (deny network*)
        (deny process-fork)
        (allow process-exec (literal (param "TOOL")))
        (allow file-read* (literal (param "TOOL")) (literal "/dev/null")
            (subpath (param "ROOT")))
        (allow sysctl-read)"##;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-D")
        .arg(format!("ROOT={}", cwd.display()))
        .arg("-D")
        .arg(format!("TOOL={}", program.display()))
        .arg("-p")
        .arg(profile)
        .arg(program);
    Ok(cmd)
}

#[cfg(target_os = "linux")]
fn build_sandbox_command(program: &Path, cwd: &Path) -> Result<Command> {
    if !Path::new("/usr/bin/bwrap").is_file() {
        return Err(MonarrError::Policy(
            "Usenet completion hook sandbox unavailable".into(),
        ));
    }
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
        .arg("/hook")
        .args(["--dev", "/dev"])
        .arg("--ro-bind")
        .arg(cwd)
        .args(["/job", "--chdir", "/job", "--", "/hook"]);
    Ok(cmd)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
struct ChildGuard {
    child: Option<Child>,
    #[cfg(unix)]
    pgid: Option<rustix::process::Pid>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ChildGuard {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
            .filter(|p| *p != rustix::process::Pid::INIT);
        Self {
            child: Some(child),
            #[cfg(unix)]
            pgid,
        }
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    fn kill_group(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.pgid.take() {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }

    async fn terminate_and_wait(&mut self) {
        self.kill_group();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_group();
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = child.try_wait();
        }
    }
}

#[derive(Debug)]
pub(super) enum HookRunError {
    PreStart(MonarrError),
    Uncertain(MonarrError),
}

pub(super) async fn run_classified(
    cfg: &UsenetCompletionHookConfig,
    files: usize,
    bytes: u64,
    cancel: &CancellationToken,
) -> std::result::Result<(), HookRunError> {
    if cancel.is_cancelled() {
        return Err(HookRunError::PreStart(MonarrError::Policy(
            "Usenet completion hook cancelled".into(),
        )));
    }
    if !valid_config(cfg) {
        return Err(HookRunError::PreStart(MonarrError::Config(
            "invalid Usenet completion hook configuration".into(),
        )));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (files, bytes);
        return Err(HookRunError::PreStart(MonarrError::Policy(
            "Usenet completion hook sandbox unavailable".into(),
        )));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let payload = serde_json::to_vec(&serde_json::json!({
            "files": files,
            "bytes": bytes,
        }))
        .map_err(|_| {
            HookRunError::PreStart(MonarrError::Internal(
                "failed to encode Usenet completion hook payload".into(),
            ))
        })?;

        let deadline_at = tokio::time::Instant::now() + Duration::from_millis(cfg.timeout_ms);
        let sleep = tokio::time::sleep_until(deadline_at);
        tokio::pin!(sleep);

        let cfg_cloned = cfg.clone();
        let setup_handle = tokio::task::spawn_blocking(move || prepare_sandbox(&cfg_cloned));
        let (scratch, cwd, staged) = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(HookRunError::PreStart(MonarrError::Policy(
                    "Usenet completion hook cancelled".into(),
                )));
            }
            _ = &mut sleep => {
                return Err(HookRunError::PreStart(MonarrError::Policy(
                    "Usenet completion hook timed out".into(),
                )));
            }
            res = setup_handle => {
                res.map_err(|_| {
                    HookRunError::PreStart(MonarrError::Internal(
                        "Usenet completion hook setup failed".into(),
                    ))
                })?
                .map_err(HookRunError::PreStart)?
            }
        };

        if cancel.is_cancelled() {
            let _ = scratch.close();
            return Err(HookRunError::PreStart(MonarrError::Policy(
                "Usenet completion hook cancelled".into(),
            )));
        }
        if tokio::time::Instant::now() >= deadline_at {
            let _ = scratch.close();
            return Err(HookRunError::PreStart(MonarrError::Policy(
                "Usenet completion hook timed out".into(),
            )));
        }

        let mut cmd = build_sandbox_command(&staged, &cwd).map_err(HookRunError::PreStart)?;
        cmd.env_clear()
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let child = cmd.spawn().map_err(|_| {
            HookRunError::PreStart(MonarrError::Policy(
                "Usenet completion hook failed to start".into(),
            ))
        })?;
        let mut guard = ChildGuard::new(child);

        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                Err(HookRunError::Uncertain(MonarrError::Policy(
                    "Usenet completion hook cancelled".into(),
                )))
            }
            _ = &mut sleep => {
                Err(HookRunError::Uncertain(MonarrError::Policy(
                    "Usenet completion hook timed out".into(),
                )))
            }
            res = async {
                if let Some(mut stdin) = guard.child_mut().and_then(|c| c.stdin.take()) {
                    match stdin.write_all(&payload).await {
                        Ok(()) => {
                            let _ = stdin.shutdown().await;
                        }
                        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                        Err(_) => {
                            return Err(HookRunError::Uncertain(MonarrError::Policy(
                                "Usenet completion hook stdin failed".into(),
                            )));
                        }
                    }
                    drop(stdin);
                }
                let status = guard
                    .child_mut()
                    .ok_or_else(|| {
                        HookRunError::Uncertain(MonarrError::Internal(
                            "Usenet completion hook child missing".into(),
                        ))
                    })?
                    .wait()
                    .await
                    .map_err(|_| {
                        HookRunError::Uncertain(MonarrError::Policy(
                            "Usenet completion hook wait failed".into(),
                        ))
                    })?;
                // Leader PID has already been reaped; never signal its PGID afterward (PID reuse risk).
                #[cfg(unix)]
                {
                    guard.pgid = None;
                }
                guard.child = None;
                if status.success() {
                    Ok(())
                } else {
                    Err(HookRunError::Uncertain(MonarrError::Policy(
                        "Usenet completion hook failed".into(),
                    )))
                }
            } => res,
        };

        if outcome.is_err() {
            guard.terminate_and_wait().await;
        }
        drop(guard);
        let _ = scratch.close();
        outcome
    }
}

#[cfg(test)]
pub(super) async fn run(
    cfg: &UsenetCompletionHookConfig,
    files: usize,
    bytes: u64,
    cancel: &CancellationToken,
) -> Result<()> {
    run_classified(cfg, files, bytes, cancel)
        .await
        .map_err(|err| match err {
            HookRunError::PreStart(e) | HookRunError::Uncertain(e) => e,
        })
}

#[cfg(test)]
#[path = "completion_hook_tests.rs"]
mod tests;
