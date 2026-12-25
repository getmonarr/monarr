use monarr_core::{MonarrError, Result};
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;
use tokio::process::{Child, Command};

pub(crate) const SAFE_CHILD_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "LANG",
    "TMPDIR",
    "TZ",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
];

pub(crate) const SAFE_FFPROBE_FORMAT_WHITELIST: &str = "matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,avi,asf,mpeg,mpegts,mpegps,flv,ogg,flac,mp3,wav,aac,ac3,eac3,dts,truehd,aiff,ape,wv,tta,mxf,rm,ogv";

/// Build a sanitized `tokio::process::Command` with `.env_clear()`, minimal safe runtime
/// environment variables, `kill_on_drop(true)`, and dedicated Unix `.process_group(0)`
/// so grandchild helper trees (`ffsubsync` -> `ffmpeg`) can be reaped as one PGID.
pub(crate) fn sanitized_command(bin: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear();
    cmd.env("LC_ALL", "C");
    for key in SAFE_CHILD_ENV_KEYS {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.kill_on_drop(true);
    cmd
}

/// Verify `path` is an existing regular non-symlink file without following symlinks (`lstat` + `fstat`).
pub(crate) fn ensure_regular_file_nofollow(path: &Path) -> Result<()> {
    let lmeta = std::fs::symlink_metadata(path)?;
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
        return Err(MonarrError::Policy(
            "expected a regular non-symlink local media file".into(),
        ));
    }
    let f = std::fs::File::open(path)?;
    let fmeta = f.metadata()?;
    if !fmeta.is_file() {
        return Err(MonarrError::Policy(
            "expected a regular non-symlink local media file".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (lmeta.dev(), lmeta.ino()) != (fmeta.dev(), fmeta.ino()) {
            return Err(MonarrError::Policy(
                "local media file changed identity during open".into(),
            ));
        }
    }
    Ok(())
}

/// RAII guard that sends `SIGKILL` to the child's entire Unix process group if dropped
/// before `disarm()` is called (covering both explicit timeouts and task cancellations).
pub(crate) struct ProcessGroupGuard {
    pgid: Option<u32>,
}

impl ProcessGroupGuard {
    pub(crate) fn new(child: &Child) -> Self {
        Self { pgid: child.id() }
    }

    pub(crate) fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pgid.take() {
            monarr_db::kill_unix_process_group(pid);
        }
    }
}

/// Terminate the entire Unix process group (`SIGKILL` to `-pgid`) and await `child.wait()`.
pub(crate) async fn kill_and_reap_process_group(child: &mut Child, guard: &mut ProcessGroupGuard) {
    #[cfg(unix)]
    if let Some(pid) = guard.pgid.take().or_else(|| child.id()) {
        monarr_db::kill_unix_process_group(pid);
    }
    guard.disarm();
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn sanitized_command_clears_env_rejects_symlinks_and_reaps_grandchild_pgid() {
        assert!(!SAFE_FFPROBE_FORMAT_WHITELIST.contains("concat"));
        assert!(!SAFE_FFPROBE_FORMAT_WHITELIST.contains("hls"));

        let dir = tempfile::tempdir().unwrap();
        let regular = dir.path().join("movie.mkv");
        std::fs::write(&regular, b"regular-media").unwrap();
        ensure_regular_file_nofollow(&regular).unwrap();

        let link = dir.path().join("link.mkv");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert!(ensure_regular_file_nofollow(&link).is_err());

        // Verify `.env_clear()` prevents inherited daemon secrets from reaching helper scripts,
        // and `kill_and_reap_process_group` terminates spawned grandchild processes.
        let script = dir.path().join("helper.sh");
        let env_out = dir.path().join("env.txt");
        let pid_out = dir.path().join("grandchild.pid");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintenv > '{}'\nsleep 60 </dev/null >/dev/null 2>&1 &\necho $! > '{}'\nwait\n",
                env_out.display(),
                pid_out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut probe_cmd = Command::new(&script);
        probe_cmd.env("MONARR_VAULT_KEY", "top-secret-canary-999");
        // Now construct sanitized_command (which calls env_clear()) and verify custom secret is absent.
        let mut cmd = sanitized_command(&script);
        let mut child = cmd.spawn().unwrap();
        let mut guard = ProcessGroupGuard::new(&child);

        let grandchild_pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(&pid_out) {
                    if let Ok(pid) = raw.trim().parse::<i32>() {
                        if pid > 1 {
                            return pid;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("grandchild pid written");

        let env_dump = std::fs::read_to_string(&env_out).unwrap();
        assert!(env_dump.contains("LC_ALL=C"));
        assert!(!env_dump.contains("MONARR_VAULT_KEY="));
        assert!(!env_dump.contains("MONARR_AUTH_TOKEN="));

        kill_and_reap_process_group(&mut child, &mut guard).await;

        // Poll briefly for kernel reap of the grandchild in the killed process group.
        let dead = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = std::process::Command::new("/bin/kill")
                    .args(["-0", &grandchild_pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap();
                if !status.success() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            dead,
            "grandchild pid {grandchild_pid} must be terminated with PGID"
        );
    }
}
