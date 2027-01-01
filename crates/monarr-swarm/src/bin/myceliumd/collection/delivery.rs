//! Pull one completed receipt and check over a dedicated mutually pinned
//! transport. No pathname, destination, policy or dial address comes from a
//! network message. The receipt and check remain independently verifiable.
use super::{
    decode, files, held, read, valid_id, Boundary, Bytes, Check, Job, CHECK_LIMIT,
    MAX_ENVELOPE_BYTES,
};
use crate::{
    pair::report::{Identity, Peer},
    witness::report::Report,
};
use clap::Args;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::timeout;

const REQUEST: usize = 32;
const ACK: u8 = 1;
const IO: Duration = Duration::from_secs(10);
const MAX_TRIES: usize = 16;

fn private(addr: SocketAddr) -> bool {
    match addr {
        SocketAddr::V4(a) => a.ip().is_loopback() || a.ip().is_private(),
        SocketAddr::V6(a) => {
            a.scope_id() == 0
                && a.flowinfo() == 0
                && (a.ip().is_loopback() || a.ip().is_unique_local())
        }
    }
}

fn fingerprint(path: &Path) -> io::Result<String> {
    let dir = path.parent().ok_or_else(held)?;
    let name = path.file_name().and_then(|s| s.to_str()).ok_or_else(held)?;
    Ok(hex::encode(Sha256::digest(
        read(dir, name, 16 * 1024)?.as_slice(),
    )))
}

// Recheck the operator's local approval instead of relying exclusively on
// in-memory TLS configuration while waiting for the other party.
struct Local {
    identity: Identity,
    path: PathBuf,
    stamp: (u64, u64),
    key: String,
}

impl Local {
    fn open(path: &Path) -> io::Result<Self> {
        let path = files::directory(path)?;
        let meta = path.symlink_metadata()?;
        let key = fingerprint(&path.join("tls.pk8"))?;
        let identity = Identity::open(&path)?;
        let local = Self {
            identity,
            path,
            stamp: (meta.dev(), meta.ino()),
            key,
        };
        local.current()?;
        Ok(local)
    }

    fn current(&self) -> io::Result<()> {
        let meta = files::directory(&self.path)?.symlink_metadata()?;
        self.identity.check_owner(&self.path)?;
        if self.stamp != (meta.dev(), meta.ino())
            || self.key != fingerprint(&self.path.join("tls.pk8"))?
            || self.identity.pin() != fingerprint(&self.path.join("cert.der"))?
        {
            return Err(held());
        }
        Ok(())
    }
}

struct Remote {
    peer: Peer,
    path: PathBuf,
}

impl Remote {
    fn open(local: &Local, path: PathBuf) -> io::Result<Self> {
        if !path.is_absolute() || path.canonicalize()?.as_os_str() != path.as_os_str() {
            return Err(held());
        }
        let peer = local.identity.peer(&path)?;
        let remote = Self { peer, path };
        remote.current()?;
        Ok(remote)
    }
    fn current(&self) -> io::Result<()> {
        if fingerprint(&self.path)? != self.peer.pin() {
            return Err(held());
        }
        Ok(())
    }
}

#[derive(Args)]
pub(crate) struct Serve {
    /// Private witness directory with one completed, archived observation.
    #[arg(long)]
    state: PathBuf,
    #[arg(long)]
    id: String,
    /// Dedicated tls-init identity, separate from member transfer identities.
    #[arg(long)]
    identity: PathBuf,
    /// Exact operator-approved collector certificate in DER form.
    #[arg(long)]
    collector_cert: PathBuf,
    /// Loopback or private numeric address. Port zero requests a local port.
    #[arg(long)]
    listen: SocketAddr,
    /// Total lifetime including unsuccessful connections and acknowledgment.
    #[arg(long,default_value_t=60,value_parser=clap::value_parser!(u64).range(1..=300))]
    wait_seconds: u64,
    #[arg(long, required = true)]
    execute: bool,
}

impl Serve {
    pub(crate) async fn run(&self) -> io::Result<Value> {
        if !self.execute
            || !valid_id(&self.id)
            || !private(self.listen)
            || self.identity.starts_with(&self.state)
            || self.state.starts_with(&self.identity)
            || self.collector_cert.starts_with(&self.state)
        {
            return Err(held());
        }
        let report = Report::load(&self.state, &self.id)?;
        let local = Local::open(&self.identity)?;
        let collector = Remote::open(&local, self.collector_cert.clone())?;
        let listener = TcpListener::bind(self.listen).await?;
        println!("{}", json!({"ready":true, "listen":listener.local_addr()?}));
        io::stdout().flush()?;
        timeout(Duration::from_secs(self.wait_seconds), async {
            for _ in 0..MAX_TRIES {
                let (socket, addr) = listener.accept().await?;
                if !private(addr) {
                    continue;
                }
                // Failed authentication or a partial exchange cannot consume
                // the job. No claim is created and there is no new observation.
                let attempt = async {
                    let mut stream = collector.peer.accept(socket).await?;
                    let mut request = [0; REQUEST];
                    stream.read_exact(&mut request).await?;
                    if request != self.id.as_bytes() {
                        return Err(held());
                    }
                    report.unchanged()?;
                    local.current()?;
                    collector.current()?;
                    send(&mut stream, report.receipt(), MAX_ENVELOPE_BYTES).await?;
                    report.unchanged()?;
                    local.current()?;
                    collector.current()?;
                    send(&mut stream, report.check(), CHECK_LIMIT as usize).await?;
                    stream.flush().await?;
                    if stream.read_u8().await? != ACK {
                        return Err(held());
                    }
                    stream.write_u8(ACK).await?;
                    stream.shutdown().await
                };
                if let Ok(Ok(())) = timeout(IO * 2, attempt).await {
                    return Ok(json!({"ok":true,"delivered":true}));
                }
            }
            Err(held())
        })
        .await
        .map_err(|_| held())?
    }
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8], max: usize) -> io::Result<()> {
    if bytes.is_empty() || bytes.len() > max {
        return Err(held());
    }
    stream
        .write_u32(u32::try_from(bytes.len()).map_err(|_| held())?)
        .await?;
    stream.write_all(bytes).await
}

async fn frame(stream: &mut (impl AsyncRead + Unpin), max: usize) -> io::Result<Bytes> {
    let len = stream.read_u32().await? as usize;
    if len == 0 || len > max {
        return Err(held());
    }
    let mut bytes = Bytes::new(vec![0; len]);
    stream.read_exact(&mut bytes).await?;
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    id: String,
    endpoint: SocketAddr,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    opening: Route,
    closing: Route,
}

impl Plan {
    fn validate(&self, ids: [&str; 2]) -> io::Result<()> {
        if self.opening.endpoint == self.closing.endpoint || ids[0] == ids[1] {
            return Err(held());
        }
        for (route, id) in [(&self.opening, ids[0]), (&self.closing, ids[1])] {
            if route.id != id
                || !valid_id(id)
                || route.endpoint.port() == 0
                || !private(route.endpoint)
            {
                return Err(held());
            }
        }
        Ok(())
    }
}

pub(super) struct Routes {
    directory: PathBuf,
    raw: Bytes,
    plan: Plan,
    local: Local,
    opening: Remote,
    closing: Remote,
}

impl Routes {
    pub(super) fn open(dir: &Path, inbox: &Path, ids: [&str; 2]) -> io::Result<Self> {
        let directory = files::directory(dir)?;
        if directory.starts_with(inbox) || inbox.starts_with(&directory) {
            return Err(held());
        }
        let raw = read(dir, "routes.json", 4096)?;
        let plan: Plan = serde_json::from_slice(&raw)?;
        plan.validate(ids)?;
        let local = Local::open(&directory.join("identity"))?;
        let opening = Remote::open(&local, directory.join("opening.der"))?;
        let closing = Remote::open(&local, directory.join("closing.der"))?;
        if opening.peer.same_key(&closing.peer)? {
            return Err(held());
        }
        let routes = Self {
            directory,
            raw,
            plan,
            local,
            opening,
            closing,
        };
        routes.unchanged()?;
        Ok(routes)
    }

    pub(super) fn unchanged(&self) -> io::Result<()> {
        let dir = files::directory(&self.directory)?;
        let mut names = std::fs::read_dir(&dir)?
            .map(|e| e.map(|v| v.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        if names != ["closing.der", "identity", "opening.der", "routes.json"]
            || self.raw != read(&dir, "routes.json", 4096)?
        {
            return Err(held());
        }
        self.local.current()?;
        self.opening.current()?;
        self.closing.current()
    }

    async fn request<'a>(
        &'a self,
        route: &Route,
        remote: &'a Remote,
    ) -> io::Result<Received<impl AsyncRead + AsyncWrite + Unpin + 'a>> {
        let mut stream = remote.peer.connect(route.endpoint).await?;
        self.unchanged()?;
        stream.write_all(route.id.as_bytes()).await?;
        stream.flush().await?;
        let receipt = frame(&mut stream, MAX_ENVELOPE_BYTES).await?;
        let check = frame(&mut stream, CHECK_LIMIT as usize).await?;
        Ok(Received {
            stream,
            receipt,
            check,
        })
    }

    pub(super) async fn fetch(
        &self,
    ) -> io::Result<[Received<impl AsyncRead + AsyncWrite + Unpin + '_>; 2]> {
        self.unchanged()?;
        let (first, last) = timeout(IO, async {
            tokio::try_join!(
                self.request(&self.plan.opening, &self.opening),
                self.request(&self.plan.closing, &self.closing)
            )
        })
        .await
        .map_err(|_| held())??;
        Ok([first, last])
    }
}

pub(super) struct Received<S> {
    stream: S,
    receipt: Bytes,
    check: Bytes,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Received<S> {
    pub(super) fn decode(&self, job: Job) -> io::Result<(Boundary, Check)> {
        decode(job, &self.check, &self.receipt)
    }
    pub(super) async fn confirm(mut self) -> io::Result<()> {
        timeout(IO, async {
            self.stream.write_u8(ACK).await?;
            self.stream.flush().await?;
            if self.stream.read_u8().await? != ACK {
                return Err(held());
            }
            Ok(())
        })
        .await
        .map_err(|_| held())?
    }
}

#[cfg(test)]
mod tests;
