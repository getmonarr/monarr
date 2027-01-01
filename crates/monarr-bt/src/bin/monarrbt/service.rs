//! One bounded, authenticated command per Unix connection. Local data plane
//! sessions opt into either a raw piece or a BitTorrent peer handshake.
use crate::{
    inspector,
    network::{Network, Seed},
    pack,
    registry::Registry,
    verified::{Job, Locations},
    Result,
};
use bytes::Bytes;
use monarr_bt::{
    policy::{compiled_peer_id_prefix, generate_honest_peer_id},
    wire::{Handshake, PeerMessage, BLOCK_SIZE},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    signal::unix::{signal, SignalKind},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Status,
    Seed(Seed),
    Unseed {
        job: String,
    },
    Mycelium,
    Bindings {
        after: Option<String>,
    },
    MyceliumPiece {
        id: String,
        offset: u64,
        length: u32,
    },
    Add {
        job: String,
        metainfo: PathBuf,
        files: Vec<PathBuf>,
    },
    AddObjects {
        job: String,
        metainfo: PathBuf,
        objects: Vec<String>,
    },
    CheckPack(pack::Check),
    AddPack {
        job: String,
        metainfo: PathBuf,
        expected_pool: String,
        torrent_sha256: String,
        objects: Vec<String>,
    },
    PackProof {
        job: String,
    },
    Detach {
        job: String,
    },
    Recheck {
        job: String,
    },
    Piece {
        job: String,
        index: u32,
    },
    Read {
        job: String,
        index: u32,
    },
    Peer {
        job: String,
    },
}

const IDLE: Duration = Duration::from_secs(10);
const MAX_FRAME: u64 = 1024 * 1024;
const LOCAL_PEERS: usize = 32;
const COMMANDS: usize = 32;
// Background local verification and network resume each occupy one outer task.
const WORK_LIMIT: usize = COMMANDS + LOCAL_PEERS + 2;
const IO: &str = "control_io";
const ACCESS: &str = "private_socket_required";

pub fn uid() -> Result<u32> {
    Ok(UnixStream::pair()
        .map_err(|_| IO)?
        .0
        .peer_cred()
        .map_err(|_| ACCESS)?
        .uid())
}

fn private_dir(dir: &Path, create: bool) -> Result<()> {
    if create {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|_| ACCESS)?;
    }
    let m = fs::symlink_metadata(dir).map_err(|_| ACCESS)?;
    if !m.is_dir() || m.uid() != uid()? || m.mode() & 0o077 != 0 {
        return Err(ACCESS);
    }
    Ok(())
}

fn lock(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .mode(0o600)
        .open(path)
        .map_err(|_| ACCESS)?;
    let m = f.metadata().map_err(|_| ACCESS)?;
    if !m.is_file() || m.uid() != uid()? || m.nlink() != 1 || m.mode() & 0o077 != 0 {
        return Err(ACCESS);
    }
    f.try_lock().map_err(|_| "owner_busy")?;
    Ok(f)
}

async fn frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    timeout(
        IDLE,
        BufReader::new(stream)
            .take(MAX_FRAME + 1)
            .read_until(b'\n', &mut buffer),
    )
    .await
    .map_err(|_| "timeout")?
    .map_err(|_| IO)?;
    if buffer.len() as u64 > MAX_FRAME || buffer.last() != Some(&b'\n') {
        return Err("invalid_frame");
    }
    Ok(buffer)
}

async fn send(stream: &mut UnixStream, msg: &impl Serialize) -> Result<()> {
    let mut raw = serde_json::to_vec(msg).map_err(|_| "invalid_json")?;
    raw.push(b'\n');
    if raw.len() as u64 > MAX_FRAME {
        return Err("frame_too_large");
    }
    timeout(IDLE, stream.write_all(&raw))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| IO)
}

pub async fn query(path: &Path, msg: &impl Serialize) -> Result<Value> {
    private_dir(path.parent().ok_or(ACCESS)?, false)?;
    let m = fs::symlink_metadata(path).map_err(|_| "service_unavailable")?;
    if !m.file_type().is_socket() || m.uid() != uid()? || m.mode() & 0o077 != 0 {
        return Err(ACCESS);
    }
    let mut stream = timeout(IDLE, UnixStream::connect(path))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "service_unavailable")?;
    if stream.peer_cred().map_err(|_| ACCESS)?.uid() != uid()? {
        return Err(ACCESS);
    }
    send(&mut stream, msg).await?;
    // A verified, multi-file admission can take significant time. A lost
    // acknowledgment is resolved using the same job key and exact request.
    let mut buffer = Vec::new();
    timeout(
        Duration::from_secs(3600),
        BufReader::new(stream)
            .take(MAX_FRAME + 1)
            .read_until(b'\n', &mut buffer),
    )
    .await
    .map_err(|_| "timeout")?
    .map_err(|_| IO)?;
    if buffer.len() as u64 > MAX_FRAME || buffer.last() != Some(&b'\n') {
        return Err("invalid_frame");
    }
    serde_json::from_slice(&buffer).map_err(|_| "invalid_reply")
}

struct Owner {
    registry: Arc<Registry>,
    resume_seeding: bool,
    mycelium: Option<PathBuf>,
    local_peers: Semaphore,
    raw_replies: Semaphore,
    commands: Semaphore,
    readers: Arc<Semaphore>,
    network: Arc<Network>,
}

impl Owner {
    async fn dispatch(&self, req: Request) -> Result<Value> {
        match req {
            Request::Status => {
                self.network
                    .status(&self.registry, self.resume_seeding)
                    .await
            }
            Request::Seed(request) => {
                self.network
                    .activate(self.registry.clone(), self.readers.clone(), request, None)
                    .await
            }
            Request::Unseed { job } => self.network.stop(&self.registry, &job).await,
            Request::Mycelium | Request::Bindings { .. } | Request::MyceliumPiece { .. } => {
                let path = self.mycelium.as_deref().ok_or("mycelium_not_paired")?;
                timeout(IDLE, inspector::inspect(path, req))
                    .await
                    .map_err(|_| "mycelium_timeout")?
            }
            Request::Add {
                job,
                metainfo,
                files,
            } => {
                self.registry
                    .add(&job, &metainfo, Locations::Paths(files))
                    .await
            }
            Request::AddObjects {
                job,
                metainfo,
                objects,
            } => {
                self.registry
                    .add(&job, &metainfo, Locations::Objects { objects })
                    .await
            }
            Request::CheckPack(request) => self.registry.check_pack(request).await,
            Request::AddPack {
                job,
                metainfo,
                expected_pool,
                torrent_sha256,
                objects,
            } => {
                self.registry
                    .add_pack(&job, &metainfo, &expected_pool, &torrent_sha256, objects)
                    .await
            }
            Request::PackProof { job } => self.registry.pack_proof(&job).await,
            Request::Detach { job } => self.network.detach(&self.registry, &job).await,
            Request::Recheck { job } => self.registry.recheck(&job).await,
            _ => Err("invalid_request"),
        }
    }

    async fn connection(&self, mut stream: UnixStream) -> Result<()> {
        let request = serde_json::from_slice::<Request>(&frame(&mut stream).await?);
        // Long local reads or admissions cannot consume the slots needed
        // for status and consent withdrawal. Reject before a peer handshake.
        let _slot = match &request {
            Ok(Request::Status | Request::Unseed { .. }) | Err(_) => None,
            Ok(request) => {
                let (slots, code) = if matches!(request, Request::Peer { .. }) {
                    (&self.local_peers, "peer_capacity")
                } else {
                    (&self.commands, "command_capacity")
                };
                match slots.try_acquire() {
                    Ok(slot) => Some(slot),
                    Err(_) => return send(&mut stream, &json!({"ok":false,"error":code})).await,
                }
            }
        };
        let reply = match request {
            Ok(Request::Peer { job }) => match self.registry.get(&job).await {
                Ok(entry) => {
                    send(
                        &mut stream,
                        &json!({"ok":true,"job":job,"protocol":"bittorrent"}),
                    )
                    .await?;
                    let result = peer(
                        &mut stream,
                        entry.clone(),
                        &self.readers,
                        &Identity::new(None)?,
                        false,
                    )
                    .await;
                    // This stream has already switched to the peer protocol.
                    // Report a persistence failure locally, never on the wire.
                    if let Err(code) = self.registry.withdraw_if_damaged(&job, &entry).await {
                        eprintln!("monarrbt: {code}");
                        return Err(code);
                    }
                    return result;
                }
                Err(e) => Err(e),
            },
            Ok(req @ (Request::Piece { .. } | Request::Read { .. })) => {
                let raw = matches!(req, Request::Read { .. });
                let (Request::Piece { job, index } | Request::Read { job, index }) = req else {
                    unreachable!()
                };
                // A local client may stop consuming the body after the
                // header. Bound those buffers separately so slow sockets
                // cannot occupy all verification permits for network seeds.
                let _raw = if raw {
                    match self.raw_replies.try_acquire() {
                        Ok(slot) => Some(slot),
                        Err(_) => {
                            return send(&mut stream, &json!({"ok":false,"error":"read_capacity"}))
                                .await
                        }
                    }
                } else {
                    None
                };
                match self.registry.get(&job).await {
                    Ok(entry) => {
                        let live = entry.active.read().await;
                        if !*live {
                            Err("detached")
                        } else {
                            let reader = self.readers.acquire().await.map_err(|_| IO)?;
                            match entry.piece(index).await {
                                Err(e) => {
                                    drop(reader);
                                    self.registry
                                        .withdraw_if_damaged(&job, &entry)
                                        .await
                                        .and(Err(e))
                                }
                                Ok(bytes) => {
                                    let msg = json!({"ok":true,"job":job,"index":index,"bytes":bytes.len(),"sha256":hex::encode(Sha256::digest(&bytes))});
                                    drop(reader);
                                    send(&mut stream, &msg).await?;
                                    if raw {
                                        timeout(IDLE, stream.write_all(&bytes))
                                            .await
                                            .map_err(|_| "timeout")?
                                            .map_err(|_| IO)?;
                                    }
                                    return Ok(());
                                }
                            }
                        }
                    }
                    Err(e) => Err(e),
                }
            }
            Ok(req) => self.dispatch(req).await,
            Err(_) => Err("invalid_request"),
        };
        send(
            &mut stream,
            &reply.unwrap_or_else(|e| json!({"ok":false,"error":e})),
        )
        .await
    }
}

pub(super) struct Identity {
    pub id: [u8; 20],
    pub uploaded: AtomicU64,
    cache: Option<Arc<Semaphore>>,
}

impl Identity {
    pub fn new(cache: Option<Arc<Semaphore>>) -> Result<Self> {
        let id = compiled_peer_id_prefix()
            .and_then(|prefix| generate_honest_peer_id(&prefix))
            .map_err(|_| IO)?;
        Ok(Self {
            id,
            uploaded: AtomicU64::new(0),
            cache,
        })
    }
}

pub(super) async fn peer<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    job: Arc<Job>,
    readers: &Semaphore,
    identity: &Identity,
    outbound: bool,
) -> Result<()> {
    let reply = Handshake::new(job.meta.info_hash_v1, identity.id, false).encode();
    if outbound {
        timeout(IDLE, stream.write_all(&reply))
            .await
            .map_err(|_| "timeout")?
            .map_err(|_| IO)?;
    }
    let hs = timeout(IDLE, Handshake::read_from(stream))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| IO)?;
    if hs.peer_id == identity.id
        || hs.info_hash != job.meta.info_hash_v1
        || job.corrupt()
        || !*job.active.read().await
    {
        return Err("wrong_job");
    }
    // Verify the pins even if this peer would only request healthy pieces.
    job.ensure_current(readers).await?;
    let count = job.meta.total_piece_count();
    let mut map = vec![255; count.div_ceil(8)];
    if !count.is_multiple_of(8) {
        map[count / 8] <<= 8 - count % 8;
    }
    timeout(IDLE, async {
        if !outbound {
            stream.write_all(&reply).await.map_err(|_| IO)?;
        }
        PeerMessage::Bitfield(map)
            .write_to(stream)
            .await
            .map_err(|_| IO)
    })
    .await
    .map_err(|_| "timeout")??;
    let mut interested = false;
    // Consecutive 16 KiB requests often belong to one multi-MiB piece.
    // Reuse only the authenticated in-memory piece on this exact connection,
    // bounded by a process-wide byte allowance. Never stage a file on disk.
    let mut cached: Option<(u32, Vec<u8>, tokio::sync::OwnedSemaphorePermit)> = None;
    loop {
        let message = tokio::select! {
            biased;
            _ = job.retired.cancelled() => return Err("detached"),
            result = timeout(IDLE, PeerMessage::read_from(stream)) => match result {
                Ok(Ok(message)) => message,
                _ => break,
            }
        };
        match message {
            PeerMessage::KeepAlive
            | PeerMessage::Choke
            | PeerMessage::Unchoke
            | PeerMessage::Cancel { .. }
            | PeerMessage::Have(_)
            | PeerMessage::Bitfield(_) => continue,
            PeerMessage::NotInterested => interested = false,
            PeerMessage::Interested => {
                interested = true;
                timeout(IDLE, PeerMessage::Unchoke.write_to(stream))
                    .await
                    .map_err(|_| "timeout")?
                    .map_err(|_| IO)?;
            }
            PeerMessage::Request {
                index,
                begin,
                length,
            } if interested && length > 0 && length <= BLOCK_SIZE => {
                let end = begin.checked_add(length).ok_or("invalid_range")? as usize;
                if end as u64 > job.meta.piece_length {
                    return Err("invalid_range");
                }
                let live = job.active.read().await;
                if !*live || job.corrupt() {
                    return Err("detached");
                }
                let range = begin as usize..end;
                let block = if let Some((_, bytes, _)) =
                    cached.as_ref().filter(|(i, _, _)| *i == index)
                {
                    Bytes::copy_from_slice(bytes.get(range).ok_or("invalid_range")?)
                } else {
                    cached = None;
                    let _reader = readers.acquire().await.map_err(|_| IO)?;
                    let bytes = job.piece(index).await?;
                    let block = Bytes::copy_from_slice(bytes.get(range).ok_or("invalid_range")?);
                    if let Some(budget) = identity.cache.as_ref() {
                        if let Ok(permit) =
                            budget.clone().try_acquire_many_owned(bytes.len() as u32)
                        {
                            cached = Some((index, bytes, permit));
                        }
                    }
                    block
                };
                let out = PeerMessage::Piece {
                    index,
                    begin,
                    block,
                };
                timeout(IDLE, out.write_to(stream))
                    .await
                    .map_err(|_| "timeout")?
                    .map_err(|_| IO)?;
                identity
                    .uploaded
                    .fetch_add(u64::from(length), Ordering::Relaxed);
            }
            _ => break,
        }
    }
    Ok(())
}

pub async fn run(
    state: &Path,
    socket: &Path,
    storage: PathBuf,
    mycelium: Option<PathBuf>,
    network: Network,
    resume_seeding: bool,
) -> Result<()> {
    let user = uid()?;
    for path in [state, socket] {
        monarr_storage::payload::guard_legacy_path(path).map_err(|_| ACCESS)?;
    }
    private_dir(state, true)?;
    private_dir(socket.parent().ok_or(ACCESS)?, true)?;
    let _state = lock(&state.join("owner.lock"))?;
    let _socket = lock(&socket.with_extension("socket-lock"))?;
    match fs::symlink_metadata(socket) {
        Ok(m) if m.file_type().is_socket() && m.uid() == user => {
            match UnixStream::connect(socket).await {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                    fs::remove_file(socket).map_err(|_| ACCESS)?
                }
                _ => return Err("socket_busy"),
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        _ => return Err(ACCESS),
    }
    let owner = Arc::new(Owner {
        registry: Arc::new(Registry::open(state, storage).await?),
        resume_seeding,
        mycelium,
        local_peers: Semaphore::new(LOCAL_PEERS),
        raw_replies: Semaphore::new(2),
        commands: Semaphore::new(COMMANDS - 2),
        readers: Arc::new(Semaphore::new(2)),
        network: Arc::new(network),
    });
    // Snapshot before accepting commands. An unseed during queued recovery
    // still wins because each start rechecks this permission under the gate.
    let restarts = if resume_seeding {
        owner.registry.restarts().await?
    } else {
        Vec::new()
    };
    let listener = UnixListener::bind(socket).map_err(|_| IO)?;
    fs::set_permissions(socket, Permissions::from_mode(0o600)).map_err(|_| ACCESS)?;
    let bound = fs::symlink_metadata(socket).map_err(|_| IO)?;
    let mut work = JoinSet::new();
    let mut term = signal(SignalKind::terminate()).map_err(|_| IO)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| IO)?;
    let registry = owner.registry.clone();
    let preferred = restarts.iter().map(|g| g.job.clone()).collect();
    work.spawn(async move {
        registry.restore_local(preferred).await;
        Ok(())
    });
    if !restarts.is_empty() {
        let service = owner.clone();
        work.spawn(async move {
            service
                .network
                .restore(service.registry.clone(), service.readers.clone(), restarts)
                .await;
            Ok(())
        });
    }
    loop {
        tokio::select! {
            _=term.recv()=>break,
            _=interrupt.recv()=>break,
            Some(_)=work.join_next(), if !work.is_empty()=>{},
            connection=listener.accept(), if work.len()<WORK_LIMIT=>{
                let (stream,_)=connection.map_err(|_|IO)?;
                if stream.peer_cred().map(|p|p.uid()).ok()==Some(user){
                    let service=owner.clone();
                    work.spawn(async move{service.connection(stream).await});
                }
            }
        }
    }
    owner.network.cancel();
    drop(listener);
    if let Ok(current) = fs::symlink_metadata(socket) {
        if current.file_type().is_socket()
            && current.dev() == bound.dev()
            && current.ino() == bound.ino()
        {
            fs::remove_file(socket).map_err(|_| IO)?;
        }
    }
    // Control and restart tasks can own an in-flight announce and its
    // compensating stop. Allow both replies to reach the durable journal.
    // Interrupted admissions are reconciled on the next boot.
    if timeout(IDLE.max(crate::network::SHUTDOWN_GRACE), async {
        while work.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        work.shutdown().await;
    }
    owner.network.shutdown().await;
    Ok(())
}
