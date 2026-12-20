//! Optional Docker worker. A bounded JSON request may be followed by a single
//! binary key payload. Dropping the stream cancels the worker process.
use monarr_core::{MonarrError, Result};
use rustix::process::geteuid;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::process::ExitStatus;
use tokio::io::AsyncWrite;
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

mod server;
#[cfg(test)]
pub(crate) use server::serve_worker_in;
pub use server::{serve_worker, serve_worker_with_cancel};

const MAX_REQUEST: usize = 8192;
const CHUNK: usize = 16 * 1024;

fn private_channel(root: &Path, stream: &UnixStream) -> io::Result<()> {
    let dir = root.symlink_metadata()?;
    let socket = root.join("worker.sock").symlink_metadata()?;
    let uid = geteuid().as_raw();
    if !dir.is_dir()
        || !socket.file_type().is_socket()
        || dir.uid() != uid
        || socket.uid() != uid
        || (dir.mode() | socket.mode()) & 0o077 != 0
        || stream.peer_cred()?.uid() != uid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private Usenet worker required",
        ));
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run<W: AsyncWrite + Unpin>(
    root: &Path,
    tool: &str,
    dir: &Path,
    writable: bool,
    args: &[&str],
    sink: &mut W,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    run_with_input(root, tool, dir, writable, args, None, sink, limit, cancel).await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_with_input<W: AsyncWrite + Unpin>(
    root: &Path,
    tool: &str,
    dir: &Path,
    writable: bool,
    args: &[&str],
    keys: Option<&[u8]>,
    sink: &mut W,
    limit: u64,
    cancel: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let aes = super::confined::validate_aes(tool, writable, args, keys.map(<[u8]>::len), limit)?;
    let invalid = || MonarrError::Policy("invalid Usenet worker directory or response".into());
    let root = root.canonicalize()?;
    let dir = dir.canonicalize()?;
    let socket = root.join("worker.sock");
    if !root.is_absolute()
        || root.parent().is_none()
        || root.metadata()?.mode() & 0o077 != 0
        || !socket.symlink_metadata()?.file_type().is_socket()
        || dir.parent() != Some(root.as_path())
    {
        return Err(invalid());
    }
    let name = dir
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or_else(invalid)?;
    let program = Path::new(tool)
        .file_name()
        .and_then(|p| p.to_str())
        .ok_or_else(invalid)?;
    let mut header = serde_json::json!({
        "dir":name, "tool":program, "args":args, "write":writable, "limit":limit
    });
    if let Some(keys) = keys {
        header["key_len"] = keys.len().into();
    }
    let req = serde_json::to_vec(&header).map_err(|_| invalid())?;
    if req.len() > MAX_REQUEST {
        return Err(invalid());
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(MonarrError::Policy("Usenet worker cancelled".into())),
        _ = tokio::time::sleep(super::confined::JOB_TIMEOUT) => {
            Err(MonarrError::Policy("Usenet worker timed out".into()))
        },
        result = async {
            let mut stream = UnixStream::connect(socket).await?;
            if aes.is_some() {
                private_channel(&root, &stream)?;
            }
            stream.write_all(&req).await?;
            stream.write_all(b"\n").await?;
            if let Some(keys) = keys {
                stream.write_all(keys).await?;
            }
            let mut buf = [0u8; CHUNK];
            let mut written = 0u64;
            loop {
                let size = stream.read_u32().await? as usize;
                if size == 0 {
                    let code = stream.read_u8().await?;
                    sink.flush().await?;
                    return Ok((ExitStatus::from_raw(i32::from(code) << 8), written));
                }
                if size > buf.len() || size as u64 > limit.saturating_sub(written) {
                    return Err(invalid());
                }
                stream.read_exact(&mut buf[..size]).await?;
                sink.write_all(&buf[..size]).await?;
                written += size as u64;
            }
        } => result,
    }
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
pub(super) async fn run<W: AsyncWrite + Unpin>(
    _: &Path,
    _: &str,
    _: &Path,
    _: bool,
    _: &[&str],
    _: &mut W,
    _: u64,
    _: &CancellationToken,
) -> Result<(ExitStatus, u64)> {
    Err(MonarrError::Policy(
        "Usenet worker requires a Unix socket".into(),
    ))
}
