//! The test executable cannot run daemon subcommands. Relay generated test
//! jobs to a real, platform-confined Monarr binary using the worker protocol.
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

pub(super) fn binary() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("MONARR_TEST_WORKER_BIN")?);
    monarr_archive::confinement::sandbox_installed("monarr-archive", Some(&path)).then_some(path)
}

pub(super) struct FixtureWorker {
    task: tokio::task::JoinHandle<()>,
    _root: tempfile::TempDir,
}

impl Drop for FixtureWorker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) async fn attach(
    cfg: &mut monarr_core::config::UsenetConfig,
) -> std::io::Result<FixtureWorker> {
    let bin = binary().expect("MONARR_TEST_WORKER_BIN and platform isolation required");
    let root = tempfile::Builder::new().prefix("mw-").tempdir_in("/tmp")?;
    let dir = root.path().canonicalize()?;
    let task = spawn_mock_worker_socket(
        &dir,
        MockWorkerBehavior::RealNative(bin),
        CancellationToken::new(),
    )
    .await?;
    cfg.processing.worker_dir = Some(dir);
    Ok(FixtureWorker { task, _root: root })
}

#[allow(dead_code)]
pub(super) enum MockWorkerBehavior {
    HangForTimeout,
    ExitCode(u8),
    RealNative(PathBuf),
}

pub(super) async fn spawn_mock_worker_socket(
    worker_dir: &Path,
    behavior: MockWorkerBehavior,
    stop: CancellationToken,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::AsyncReadExt;

    fs::create_dir_all(worker_dir)?;
    fs::set_permissions(worker_dir, fs::Permissions::from_mode(0o700))?;
    let socket = worker_dir.join("worker.sock");
    let listener = tokio::net::UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let root = worker_dir.to_path_buf();
    Ok(tokio::spawn(async move {
        loop {
            let (mut stream, _) = tokio::select! {
                res = listener.accept() => match res {
                    Ok(pair) => pair,
                    Err(_) => break,
                },
                _ = stop.cancelled() => break,
            };
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            match &behavior {
                MockWorkerBehavior::HangForTimeout => {
                    tokio::select! {
                        _ = stop.cancelled() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                }
                MockWorkerBehavior::ExitCode(code) => {
                    let _ = stream.write_all(&[0, 0, 0, 0, *code]).await;
                    let _ = stream.flush().await;
                }
                MockWorkerBehavior::RealNative(worker_bin) => {
                    let req: Value =
                        serde_json::from_str(line.trim()).expect("worker request JSON");
                    let dir = req["dir"].as_str().expect("worker request dir");
                    assert!(
                        dir.starts_with(".processing-") && !dir.contains(['/', '\\']),
                        "unexpected worker dir {dir}"
                    );
                    let tool = req["tool"].as_str().expect("worker request tool");
                    let args: Vec<String> = req["args"]
                        .as_array()
                        .expect("worker request args")
                        .iter()
                        .map(|v| v.as_str().expect("worker arg str").to_owned())
                        .collect();
                    let cmd = monarr_archive::confinement::confined_native_command(
                        tool,
                        Some(worker_bin),
                        &root.join(dir),
                        req["write"].as_bool().expect("worker access mode"),
                    )
                    .expect("native isolation required");
                    let mut child = tokio::process::Command::from(cmd)
                        .args(&args)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .expect("spawn native worker helper");
                    let mut stdout = child.stdout.take().expect("helper stdout");
                    let mut frame = vec![0u8; 4 + 16 * 1024];
                    loop {
                        let n = stdout.read(&mut frame[4..]).await.unwrap_or(0);
                        if n == 0 {
                            let status = child.wait().await.expect("wait native worker helper");
                            let code = status.code().unwrap_or(255) as u8;
                            let _ = stream.write_all(&[0, 0, 0, 0, code]).await;
                            let _ = stream.flush().await;
                            break;
                        }
                        frame[..4].copy_from_slice(&(n as u32).to_be_bytes());
                        if stream.write_all(&frame[..4 + n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }))
}
