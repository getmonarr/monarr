//! An operator pairs transport certificates out of band. Each peer protocol
//! has a dedicated ALPN. None expose an operator RPC method.
use super::control::Daemon;
use super::journal::{Journal, Result};
use super::local;
use clap::Args;
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm_crypto::SwarmSigningKey;
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::timeout;
use tokio_rustls::{client::TlsStream, TlsAcceptor, TlsConnector};
use zeroize::Zeroizing;

use crate::auth::Auth;
use crate::export::{Query, Reply};
use crate::permit::{Exchange, Permit};

mod handoff;
pub(crate) mod report;

#[cfg(test)]
#[path = "pair_handoff_tests.rs"]
mod handoff_tests;

#[cfg(test)]
#[path = "pair_test.rs"]
mod tests;

const NAME: &str = "pair.mycelium.invalid";
const ISOLATED: &[u8] = b"mycelium-isolated/1";
const MEMBER: &[u8] = b"mycelium-transfer/2";
const MAX_PERMIT: usize = 1536;
const IDLE: Duration = Duration::from_secs(15);
const MAX_QUERY: usize = 512;
const MAX_REPLY: usize = 32 * 1024;
const MAX_KEY: usize = 16 * 1024;

#[derive(Args, Default)]
pub struct Options {
    /// Re-export a verified member receipt over a separate approved listener.
    #[arg(long, requires_all=["capmail","tls_identity","tls_listen"], conflicts_with_all=["tls_peer","isolated_pair","rescue_dir"])]
    pub(crate) handoff: bool,
    /// Isolated paired transport qualification, without membership or credit.
    #[arg(long, requires = "tls_identity", conflicts_with = "capmail")]
    isolated_pair: bool,
    /// Dedicated transport identity generated with tls-init.
    #[arg(long,requires_all=["storage_socket","tls_peer_cert"],conflicts_with="peer_socket")]
    tls_identity: Option<PathBuf>,
    /// Exact DER certificate received from the approved peer.
    #[arg(long, requires = "tls_identity")]
    tls_peer_cert: Option<PathBuf>,
    /// Offer explicit grants via mutual TLS on this numeric interface.
    #[arg(long, requires = "tls_identity")]
    tls_listen: Option<SocketAddr>,
    /// Pull approved grants only from this numeric endpoint.
    #[arg(long, requires = "tls_identity")]
    tls_peer: Option<SocketAddr>,
}

fn invalid() -> io::Error {
    io::Error::other("invalid paired transport identity, address or message")
}

fn write_new(path: PathBuf, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

pub fn initialize(dir: &Path) -> io::Result<()> {
    initialize_for(dir, false)
}

pub(crate) fn initialize_for(dir: &Path, observation_only: bool) -> io::Result<()> {
    guard_legacy_path(dir)?;
    let key = KeyPair::generate_for(&rcgen::PKCS_ED25519).map_err(|_| invalid())?;
    let mut params = CertificateParams::new(vec![NAME.to_owned()]).map_err(|_| invalid())?;
    let now = SystemTime::now();
    params.not_before = (now - Duration::from_secs(300)).into();
    params.not_after = (now + Duration::from_secs(365 * 86400)).into();
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let cert = params.self_signed(&key).map_err(|_| invalid())?;
    let encoded = Zeroizing::new(key.serialize_der());
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    write_new(dir.join("tls.pk8"), &encoded)?;
    if !observation_only {
        let signer = SwarmSigningKey::generate().map_err(|_| invalid())?;
        write_new(dir.join("exports.pk8"), signer.pkcs8_der())?;
    }
    write_new(dir.join("cert.der"), cert.der())?;
    if observation_only {
        // Commit the dedicated purpose before announcing the public pin.
        report::Identity::open(dir)?;
    }
    File::open(dir)?.sync_all()?;
    println!(
        "{}",
        json!({"ok":true,"certificate":"cert.der","sha256":hex::encode(Sha256::digest(cert.der()))})
    );
    Ok(())
}

fn read_secret(path: &Path) -> io::Result<Zeroizing<Vec<u8>>> {
    guard_legacy_path(path)?;
    let mut bytes = Zeroizing::new(Vec::new());
    local::private_file(path, false)?
        .take(MAX_KEY as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_KEY {
        return Err(invalid());
    }
    Ok(bytes)
}

fn certificate(path: &Path) -> io::Result<CertificateDer<'static>> {
    guard_legacy_path(path)?;
    let file = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as _)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || m.uid() != local::uid()? || m.mode() & 0o022 != 0 {
        return Err(invalid());
    }
    let mut bytes = vec![];
    file.take(MAX_KEY as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_KEY {
        return Err(invalid());
    }
    Ok(bytes.into())
}

// Keep the identity locked while validating the keys and committing its
// purpose. Both protocols use the same lock but different durable bindings.
struct TlsIdentity {
    lock: File,
    cert: CertificateDer<'static>,
    provider: Arc<rustls::crypto::CryptoProvider>,
    resolver: Arc<rustls::sign::SingleCertAndKey>,
}

impl TlsIdentity {
    fn open(dir: &Path) -> io::Result<Self> {
        local::check_dir(dir, local::uid()?, false)?;
        let owner = dir.join("pair.owner");
        guard_legacy_path(&owner)?;
        let lock = local::private_file(&owner, true)?;
        lock.try_lock()
            .map_err(|_| io::Error::other("transport identity already in use"))?;
        let cert = certificate(&dir.join("cert.der"))?;
        let mut bytes = read_secret(&dir.join("tls.pk8"))?;
        let key: PrivateKeyDer<'static> =
            PrivatePkcs8KeyDer::from(std::mem::take(&mut *bytes)).into();
        // Select the workspace's ring provider explicitly, including on musl.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let certified = rustls::sign::CertifiedKey::from_der(vec![cert.clone()], key, &provider)
            .map_err(|_| invalid())?;
        let resolver = Arc::new(rustls::sign::SingleCertAndKey::from(certified));
        Ok(Self {
            lock,
            cert,
            provider,
            resolver,
        })
    }

    fn bind(&mut self, dir: &Path, owner: &[u8; 32]) -> io::Result<()> {
        match self.lock.metadata()?.len() {
            0 => {
                self.lock.write_all(owner)?;
                self.lock.sync_all()?;
                File::open(dir)?.sync_all()?;
            }
            32 => {
                let mut stored = [0; 32];
                std::io::Read::read_exact(&mut self.lock, &mut stored)?;
                if &stored != owner {
                    return Err(invalid());
                }
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn transport(
        &self,
        pinned: CertificateDer<'static>,
        alpn: &'static [u8],
    ) -> io::Result<PinnedTls> {
        if self.cert == pinned {
            return Err(invalid());
        }
        let mut roots = RootCertStore::empty();
        roots.add(pinned.clone()).map_err(|_| invalid())?;
        let verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots.clone()),
            self.provider.clone(),
        )
        .build()
        .map_err(|_| invalid())?;
        let versions = &[&rustls::version::TLS13];
        let mut server = ServerConfig::builder_with_provider(self.provider.clone())
            .with_protocol_versions(versions)
            .map_err(|_| invalid())?
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(self.resolver.clone());
        server.send_tls13_tickets = 0;
        server.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        server.alpn_protocols = vec![alpn.into()];
        let mut client = ClientConfig::builder_with_provider(self.provider.clone())
            .with_protocol_versions(versions)
            .map_err(|_| invalid())?
            .with_root_certificates(roots)
            .with_client_cert_resolver(self.resolver.clone());
        client.resumption = rustls::client::Resumption::disabled();
        client.alpn_protocols = vec![alpn.into()];
        Ok(PinnedTls {
            pinned,
            alpn,
            acceptor: TlsAcceptor::from(Arc::new(server)),
            connector: TlsConnector::from(Arc::new(client)),
        })
    }
}

#[derive(Clone)]
struct PinnedTls {
    pinned: CertificateDer<'static>,
    alpn: &'static [u8],
    acceptor: TlsAcceptor,
    connector: TlsConnector,
}

impl PinnedTls {
    fn check(&self, connection: &rustls::CommonState) -> io::Result<()> {
        if connection.alpn_protocol() != Some(self.alpn)
            || connection
                .peer_certificates()
                .and_then(|chain| chain.first())
                != Some(&self.pinned)
        {
            return Err(invalid());
        }
        Ok(())
    }

    async fn connect(&self, address: SocketAddr) -> io::Result<TlsStream<TcpStream>> {
        let socket = TcpStream::connect(address).await?;
        socket.set_nodelay(true)?;
        let stream = self
            .connector
            .connect(ServerName::try_from(NAME).map_err(|_| invalid())?, socket)
            .await?;
        self.check(stream.get_ref().1)?;
        Ok(stream)
    }

    async fn accept(
        &self,
        socket: TcpStream,
    ) -> io::Result<tokio_rustls::server::TlsStream<TcpStream>> {
        socket.set_nodelay(true)?;
        let stream = self.acceptor.accept(socket).await?;
        self.check(stream.get_ref().1)?;
        Ok(stream)
    }
}

#[cfg(test)]
type BlockObserver = tokio::sync::mpsc::Sender<(u64, tokio::sync::oneshot::Sender<()>)>;

pub struct Pair {
    #[cfg(test)]
    pub(crate) block_observer: std::sync::OnceLock<BlockObserver>,
    pub isolated: bool,
    pub(crate) handoff: bool,
    original_recipient: Option<String>,
    _renewal_route: Option<Arc<crate::auth::HandoffRoute>>,
    _identity_lock: File,
    pub signer: SwarmSigningKey,
    pub local_pin: String,
    pub peer_pin: String,
    pub listen: Option<SocketAddr>,
    pub peer: Option<SocketAddr>,
    tls: PinnedTls,
    outbound: Mutex<Option<Channel>>,
}

struct Channel {
    stream: TlsStream<TcpStream>,
    exchange: Option<Exchange>,
}

impl Options {
    #[cfg(test)]
    pub async fn open(
        self,
        journal: &Journal,
        capmail: bool,
    ) -> io::Result<(Option<Pair>, Option<TcpListener>)> {
        self.open_for(journal, capmail, None).await
    }

    pub(crate) async fn open_for(
        self,
        journal: &Journal,
        capmail: bool,
        auth: Option<&Auth>,
    ) -> io::Result<(Option<Pair>, Option<TcpListener>)> {
        if self.handoff
            && (!capmail
                || self.isolated_pair
                || self.tls_listen.is_none()
                || self.tls_peer.is_some()
                || self.tls_identity.is_none())
        {
            return Err(invalid());
        }
        let Some(dir) = self.tls_identity else {
            return Ok((None, None));
        };
        if self.isolated_pair == capmail {
            return Err(io::Error::other(
                "paired mode requires --capmail or explicit --isolated-pair",
            ));
        }
        if self.tls_peer.is_none() && self.tls_listen.is_none() {
            return Err(invalid());
        }
        for address in self.tls_peer.iter().chain(self.tls_listen.iter()) {
            let ip = address.ip();
            if ip.is_unspecified()
                || ip.is_multicast()
                || ip.to_canonical().is_unspecified()
                || matches!(ip.to_canonical(),std::net::IpAddr::V4(v) if v.is_broadcast() || v.is_multicast())
            {
                return Err(invalid());
            }
        }
        if self.tls_peer.is_some_and(|s| s.port() == 0) {
            return Err(invalid());
        }
        let mut identity = TlsIdentity::open(&dir)?;
        let pinned = certificate(&self.tls_peer_cert.ok_or_else(invalid)?)?;
        let local_pin = hex::encode(Sha256::digest(&identity.cert));
        let peer_pin = hex::encode(Sha256::digest(&pinned));
        let signer = SwarmSigningKey::from_pkcs8_der(read_secret(&dir.join("exports.pk8"))?)
            .map_err(|_| invalid())?;
        if signer.public_key_b64() == journal.profile() {
            return Err(invalid());
        }
        let alpn = if self.isolated_pair { ISOLATED } else { MEMBER };
        let tls = identity.transport(pinned, alpn)?;
        let binding = json!([
            local_pin,
            peer_pin,
            signer.public_key_b64(),
            self.isolated_pair
        ])
        .to_string();
        // The original TLS pin remains immutable when a different
        // approved listener serves completed receipts to a new recipient.
        let (kind, original_recipient, owner) = if self.handoff {
            let subject =
                handoff::recipient(journal, &local_pin, &peer_pin, &signer.public_key_b64())?;
            (
                format!("handoff/{peer_pin}"),
                Some(subject),
                json!(["mycelium.handoff.v1", journal.profile(), binding]),
            )
        } else {
            ("tls".to_owned(), None, json!([journal.profile(), binding]))
        };
        let known = journal
            .check_pin(&kind, &binding)
            .map_err(io::Error::other)?;
        if let (Some(subject), Some(auth)) = (&original_recipient, auth) {
            match auth.transfer("export", &local_pin, &peer_pin) {
                Ok((member, permit))
                    if member.transport_subject() == *subject
                        && member.profile_id == journal.profile()
                        && !permit.receive => {}
                // A previously enrolled route may reopen held during an outage.
                // Both durable bindings are mandatory. The worker can retry but
                // every handshake, grant and block still requires live approval.
                Err(_)
                    if known
                        && auth.handoff_worker_enabled()
                        && identity.lock.metadata()?.len() == 32 => {}
                _ => return Err(invalid()),
            }
        }
        let owner = Sha256::digest(owner.to_string());
        identity.bind(&dir, &owner.into())?;
        let listener = match self.tls_listen {
            Some(address) => Some(TcpListener::bind(address).await?),
            None => None,
        };
        let listen = listener.as_ref().map(TcpListener::local_addr).transpose()?;
        journal.pin(&kind, &binding).map_err(io::Error::other)?;
        let renewal_route = match (original_recipient.as_deref(), auth) {
            (Some(subject), Some(auth)) if auth.handoff_worker_enabled() => {
                Some(auth.register_handoff(&local_pin, &peer_pin, subject)?)
            }
            _ => None,
        };
        Ok((
            Some(Pair {
                #[cfg(test)]
                block_observer: std::sync::OnceLock::new(),
                _identity_lock: identity.lock,
                isolated: self.isolated_pair,
                handoff: self.handoff,
                original_recipient,
                _renewal_route: renewal_route,
                signer,
                local_pin,
                peer_pin,
                listen,
                peer: self.tls_peer,
                tls,
                outbound: Mutex::new(None),
            }),
            listener,
        ))
    }
}

// One length-prefixed bounded JSON message. Peer data never enters the
// operator command parser. No generic proxy, URL or filesystem operations.
async fn read<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    max: usize,
) -> io::Result<T> {
    let length = stream.read_u32().await? as usize;
    if length == 0 || length > max {
        return Err(invalid());
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

async fn write(
    stream: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
    max: usize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > max {
        return Err(invalid());
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await
}

#[derive(PartialEq, Eq)]
enum StreamState {
    Current,
    Replaced,
    Denied,
}

impl Pair {
    async fn connect(&self) -> io::Result<TlsStream<TcpStream>> {
        self.tls.connect(self.peer.ok_or_else(invalid)?).await
    }

    // Both sides must independently hold the issuer's approval for the
    // exact TLS certificates, in opposite roles. No export ID is exchanged
    // until the peer has proved its authorization.
    async fn handshake(
        &self,
        auth: &Auth,
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        client: bool,
    ) -> io::Result<Option<Exchange>> {
        if self.isolated {
            return Ok(None);
        }
        let role = if client { "receive" } else { "export" };
        let (member, local, continuity) = self.approval(auth, role).map_err(|_| invalid())?;
        if client {
            write(stream, &local, MAX_PERMIT).await?;
        }
        let remote: Permit = read(stream, MAX_PERMIT).await?;
        let exchange = Exchange::new(
            local.clone(),
            remote,
            continuity,
            role,
            &member.issuer_key,
            &member.swarm_id,
        )
        .map_err(|_| invalid())?;
        self.active(auth, Some(&exchange), role)?;
        if !client {
            write(stream, &local, MAX_PERMIT).await?;
        }
        Ok(Some(exchange))
    }

    fn stream_state(&self, auth: &Auth, exchange: Option<&Exchange>, role: &str) -> StreamState {
        match (self.isolated, exchange) {
            (true, None) => StreamState::Current,
            (false, Some(proof)) => {
                let Ok((_, permit, continuity)) = self.approval(auth, role) else {
                    return StreamState::Denied;
                };
                if !Arc::ptr_eq(&continuity, &proof.continuity) {
                    StreamState::Denied
                } else if proof.replaced(&permit) {
                    StreamState::Replaced
                } else if proof.check(&permit, role).is_ok() {
                    StreamState::Current
                } else {
                    StreamState::Denied
                }
            }
            _ => StreamState::Denied,
        }
    }

    fn active(&self, auth: &Auth, exchange: Option<&Exchange>, role: &str) -> io::Result<()> {
        (self.stream_state(auth, exchange, role) == StreamState::Current)
            .then_some(())
            .ok_or_else(invalid)
    }

    pub async fn request(&self, auth: &Auth, query: Query) -> Result<Reply> {
        // The lab advances the two real issuers at deterministic block
        // boundaries inside a single receive, without an extra reservation.
        #[cfg(test)]
        if let (Some(observer), Query::Block { offset, .. }) = (self.block_observer.get(), &query) {
            if !observer.is_closed() {
                let (resume, wait) = tokio::sync::oneshot::channel();
                observer.send((*offset, resume)).await.unwrap();
                wait.await.unwrap();
            }
        }
        let mut cached = self.outbound.lock().await;
        let mut previous = cached.take();
        // Retry at most once on a stale cached stream. The new connection
        // must independently prove both permits for the exact same query.
        // Never reinterpret an explicit refusal as a reconnect request.
        loop {
            let reused = previous.is_some();
            let request = async {
                let mut channel = match previous.take() {
                    Some(s) => s,
                    None => {
                        let mut stream = self.connect().await?;
                        let exchange = self.handshake(auth, &mut stream, true).await?;
                        Channel { stream, exchange }
                    }
                };
                self.active(auth, channel.exchange.as_ref(), "receive")?;
                write(&mut channel.stream, &query, MAX_QUERY).await?;
                let answer = read::<Reply>(&mut channel.stream, MAX_REPLY).await?;
                if !matches!(answer, Reply::Held) {
                    self.active(auth, channel.exchange.as_ref(), "receive")?;
                }
                Ok::<_, io::Error>((channel, answer))
            };
            match timeout(IDLE, request).await {
                Ok(Ok((_, Reply::Held))) => return Err("peer_refused"),
                Ok(Ok((stream, answer))) => {
                    *cached = Some(stream);
                    return Ok(answer);
                }
                Ok(Err(_)) if reused => continue,
                _ => return Err("paired_peer_unavailable"),
            }
        }
    }

    pub async fn serve(daemon: Arc<Daemon>, socket: TcpStream) -> io::Result<()> {
        let pair = daemon.pair.as_ref().ok_or_else(invalid)?;
        let mut stream = timeout(IDLE, pair.tls.accept(socket)).await??;
        let exchange = timeout(IDLE, pair.handshake(&daemon.auth, &mut stream, false)).await??;
        let start = tokio::time::Instant::now();
        while start.elapsed() < Duration::from_secs(300) {
            let query = timeout(IDLE, read::<Query>(&mut stream, MAX_QUERY)).await??;
            let status = || pair.stream_state(&daemon.auth, exchange.as_ref(), "export");
            let mut authority = status();
            let response = if authority == StreamState::Current {
                let response = timeout(IDLE, daemon.export(query))
                    .await?
                    .unwrap_or(Reply::Held);
                // A failed per-file check always wins, even if the permit
                // changed while the storage read was in flight.
                if matches!(response, Reply::Held) {
                    authority = StreamState::Denied;
                } else {
                    authority = status();
                }
                response
            } else {
                Reply::Held
            };
            match authority {
                StreamState::Current => {}
                StreamState::Replaced => {
                    // Withhold all bytes and retire this channel. A cached
                    // client can repeat the read under a fresh handshake.
                    return timeout(IDLE, stream.shutdown()).await?;
                }
                StreamState::Denied => {
                    return timeout(IDLE, write(&mut stream, &Reply::Held, MAX_REPLY)).await?;
                }
            }
            timeout(IDLE, write(&mut stream, &response, MAX_REPLY)).await??;
        }
        Ok(())
    }
}
