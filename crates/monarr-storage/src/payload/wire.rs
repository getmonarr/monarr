//! One command per connection. Payload bytes travel in a bounded binary tail.
//! Offload disk work to a single owner thread. Idle clients cannot hold its lock.

use super::{invalid, store::Store, Envelope, Reply, Request, BLOCK, MAX_READ, PROTOCOL};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::timeout;

mod pin;

const CONTROL: usize = 16 * 1024;
const IDLE: Duration = Duration::from_secs(10);

fn uid() -> io::Result<u32> {
    Ok(UnixStream::pair()?.0.peer_cred()?.uid())
}

fn check_peer(stream: &UnixStream, expected: u32) -> io::Result<()> {
    if stream.peer_cred()?.uid() != expected {
        return Err(io::Error::from(ErrorKind::PermissionDenied));
    }
    Ok(())
}

async fn send(stream: &mut UnixStream, header: &impl Serialize, data: &[u8]) -> io::Result<()> {
    let encoded = serde_json::to_vec(header)?;
    if encoded.len() > CONTROL || data.len() > MAX_READ as usize {
        return Err(invalid("oversized storage frame"));
    }
    stream.write_u32(encoded.len() as u32).await?;
    stream.write_u32(data.len() as u32).await?;
    stream.write_all(&encoded).await?;
    stream.write_all(data).await?;
    stream.flush().await
}

async fn recv<T: DeserializeOwned>(
    stream: &mut UnixStream,
    limit: usize,
) -> io::Result<(T, Vec<u8>)> {
    let control = stream.read_u32().await? as usize;
    let n = stream.read_u32().await? as usize;
    if control > CONTROL || n > limit {
        return Err(invalid("oversized storage frame"));
    }
    let mut json = vec![0; control];
    stream.read_exact(&mut json).await?;
    let header = serde_json::from_slice(&json)?;
    let mut bytes = vec![0; n];
    stream.read_exact(&mut bytes).await?;
    Ok((header, bytes))
}

fn kind(code: &str) -> ErrorKind {
    match code {
        "InvalidData" => ErrorKind::InvalidData,
        "InvalidInput" => ErrorKind::InvalidInput,
        "PermissionDenied" => ErrorKind::PermissionDenied,
        "AlreadyExists" => ErrorKind::AlreadyExists,
        "WouldBlock" => ErrorKind::WouldBlock,
        "NotFound" => ErrorKind::NotFound,
        "Unsupported" => ErrorKind::Unsupported,
        _ => ErrorKind::Other,
    }
}

pub(super) async fn exchange(
    socket: &Path,
    envelope: Envelope,
    data: &[u8],
) -> io::Result<(Reply, Vec<u8>)> {
    let mut stream = timeout(IDLE, UnixStream::connect(socket)).await??;
    check_peer(&stream, uid()?)?;
    let wants_pin = matches!(&envelope.request, Request::Pin { .. });
    timeout(IDLE, send(&mut stream, &envelope, data)).await??;
    match timeout(
        Duration::from_secs(300),
        recv::<Reply>(&mut stream, MAX_READ as usize),
    )
    .await??
    {
        (
            Reply::Error {
                kind: code,
                message,
            },
            _,
        ) => Err(io::Error::new(kind(&code), message)),
        (Reply::Pinned { object, .. }, bytes) if wants_pin && bytes.is_empty() => {
            let file = timeout(IDLE, pin::receive(&mut stream, &object)).await??;
            Ok((
                Reply::Pinned {
                    object,
                    file: Some(file),
                },
                bytes,
            ))
        }
        (Reply::Pinned { .. }, _) => Err(invalid("unexpected read descriptor")),
        ok => Ok(ok),
    }
}

type Job = (
    Envelope,
    Vec<u8>,
    oneshot::Sender<io::Result<(Reply, Vec<u8>)>>,
);

async fn respond(mut stream: UnixStream, tx: mpsc::Sender<Job>) -> io::Result<()> {
    let (envelope, data) = timeout(IDLE, recv::<Envelope>(&mut stream, BLOCK)).await??;
    if envelope.protocol != PROTOCOL
        || data.is_empty() == matches!(&envelope.request, Request::Write { .. })
    {
        return Err(invalid("incompatible storage request"));
    }
    let (sender, receiver) = oneshot::channel();
    tx.send((envelope, data, sender))
        .await
        .map_err(|_| invalid("owner stopped"))?;
    let (header, bytes) = receiver
        .await
        .map_err(|_| invalid("owner unavailable"))?
        .unwrap_or_else(|e| {
            let message = if matches!(
                e.kind(),
                ErrorKind::InvalidData
                    | ErrorKind::AlreadyExists
                    | ErrorKind::WouldBlock
                    | ErrorKind::PermissionDenied
                    | ErrorKind::NotFound
            ) {
                e.to_string()
            } else {
                "storage effect unavailable".into()
            };
            (
                Reply::Error {
                    kind: format!("{:?}", e.kind()),
                    message,
                },
                Vec::new(),
            )
        });
    timeout(IDLE, send(&mut stream, &header, &bytes)).await??;
    if let Reply::Pinned {
        object,
        file: Some(file),
    } = header
    {
        timeout(IDLE, pin::send(&mut stream, &object, &file)).await??;
    }
    Ok(())
}

/// Serve until process termination. The OS releases locks on exit. On recovery
/// the owner fences old epochs before accepting requests.
pub async fn serve(socket: &Path, state: &Path, root: &Path, allow_writes: bool) -> io::Result<()> {
    serve_with_startup(socket, state, root, allow_writes, |_| {}).await
}

/// As with [serve], plus a single notification after binding the private
/// listener. The duration covers opening the store, including inventory
/// and journal recovery. Clients must still confirm health and pool ID.
pub async fn serve_with_startup(
    socket: &Path,
    state: &Path,
    root: &Path,
    allow_writes: bool,
    listening: impl FnOnce(Duration),
) -> io::Result<()> {
    let user = uid()?;
    let parent = socket
        .parent()
        .ok_or_else(|| invalid("missing socket directory"))?;
    super::store::outside_pool(parent, root)?;
    let open_start = std::time::Instant::now();
    let mut store = Store::open(state, root, allow_writes, user)?;
    let open_time = open_start.elapsed();
    super::store::private_dir(parent, user)?;
    if parent.canonicalize()?.starts_with(root.canonicalize()?) {
        return Err(invalid("socket must be outside the payload pool"));
    }
    // Protect stale socket replacement with an independent, persistent lock.
    let _socket_lock = super::store::exclusive_file(&socket.with_extension("socket-lock"), user)?;
    match fs::symlink_metadata(socket) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == user => {
            match UnixStream::connect(socket).await {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => fs::remove_file(socket)?,
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::AddrInUse,
                        "storage socket is active",
                    ))
                }
            }
        }
        Ok(_) => return Err(invalid("unexpected object at storage socket")),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    let (tx, mut rx) = mpsc::channel::<Job>(16);
    let mut worker = tokio::task::spawn_blocking(move || {
        while let Some((envelope, data, sender)) = rx.blocking_recv() {
            let _ = sender.send(store.dispatch(envelope, &data));
        }
    });
    let slots = Arc::new(Semaphore::new(32));
    listening(open_time);
    loop {
        let permit = slots
            .clone()
            .acquire_owned()
            .await
            .map_err(io::Error::other)?;
        let (stream, _) = tokio::select! {
            res=listener.accept()=>res?,
            _=&mut worker=>return Err(invalid("storage owner stopped")),
        };
        if check_peer(&stream, user).is_err() {
            continue;
        }
        let sender = tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = respond(stream, sender).await;
        });
    }
}
