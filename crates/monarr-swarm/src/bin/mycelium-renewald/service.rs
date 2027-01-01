use crate::authority::{Authority, Role, PROFILE_LIMIT};
use crate::files::Directory;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::Utc;
use clap::Parser;
use monarr_swarm::renewal::{
    governance::Checkpoint, verify_governance_request, verify_renewal_request,
};
use monarr_swarm_crypto::{
    certs::{StandingState, SwarmMemberCert, SwarmOperationalEpochSummary, SwarmStandingLease},
    decode_ed25519_pubkey_b64, validate_hex32,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde::Deserialize;
use serde_json::Value;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use uuid::Uuid;
use zeroize::Zeroizing;

pub(super) mod epoch;
mod transport;

const MAX_REQUEST: usize = 4096;

#[derive(Parser)]
#[command(
    name = "mycelium-renewald",
    version,
    about = "Serve one pinned member's renewals or run a daily key authority",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
pub struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(long, value_enum, default_value_t=Role::Relay)]
    role: Role,
    #[arg(long, required = true)]
    credentials: Option<PathBuf>,
    #[arg(long, required = true)]
    listen: Option<SocketAddr>,
    /// Read dated files from this local authority's pinned directory.
    /// Only available to a member coordinator or witness.
    #[arg(long)]
    daily_directory: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Serve one independent daily key witness over HTTPS.
    EpochWitness {
        #[arg(long)]
        credentials: PathBuf,
        #[arg(long)]
        listen: SocketAddr,
    },
    /// Collect the daily key from the configured panel of witnesses.
    EpochPublish {
        #[arg(long)]
        credentials: PathBuf,
        /// Attempt publication once, failing if the panel is unavailable.
        #[arg(long)]
        once: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub(super) swarm_id: String,
    pub(super) member_id: String,
    pub(super) node_pubkey_b64: String,
    pub(super) governance_generation: u64,
    token: String,
}

struct Relay {
    authority: Authority,
    config_digest: blake3::Hash,
    busy: Arc<Semaphore>,
    files: Mutex<Directory>,
    cfg: Config,
    expected: blake3::Hash,
}

struct Delivery {
    bytes: Vec<u8>,
    epoch: Option<(u64, u32)>,
}

impl Relay {
    fn open(files: Directory, role: Role) -> Option<Self> {
        let config = files.read("config.json", 8192).ok()?;
        let mut cfg: Config = serde_json::from_slice(&config).ok()?;
        let key = Zeroizing::new(std::mem::take(&mut cfg.token));
        if !(32..=4096).contains(&key.len())
            || !key.bytes().all(|b| b.is_ascii_graphic())
            || ["cap1.", "scap1.", "svch1."]
                .iter()
                .any(|prefix| key.starts_with(prefix))
            || Uuid::parse_str(&cfg.member_id).ok()?.to_string() != cfg.member_id
        {
            return None;
        }
        validate_hex32(&cfg.swarm_id, "swarm_id").ok()?;
        decode_ed25519_pubkey_b64(&cfg.node_pubkey_b64).ok()?;
        let authority = Authority::open(role, &files, &cfg, &key)?;
        files.init_journal().ok()?;
        Some(Self {
            authority,
            config_digest: blake3::hash(&config),
            busy: Arc::new(Semaphore::new(1)),
            files: Mutex::new(files),
            cfg,
            expected: blake3::hash(key.as_bytes()),
        })
    }

    fn authenticate(&self, headers: &HeaderMap, length: usize) -> bool {
        if matches!(self.authority, Authority::ProfileIssuer { .. })
            && (!(1..=PROFILE_LIMIT).contains(&length)
                || headers
                    .iter()
                    .map(|(name, value)| name.as_str().len() + value.len() + 4)
                    .sum::<usize>()
                    > PROFILE_LIMIT)
        {
            return false;
        }
        transport::authorized(headers, length, self.expected)
    }

    fn current(&self, files: &Directory) -> Option<()> {
        (blake3::hash(&files.read("config.json", 8192).ok()?) == self.config_digest).then_some(())
    }

    // Only the operator provisions documents. The client must independently
    // verify the quorum signatures and its own pinned genesis before activation.
    fn history(&self, body: &[u8]) -> Option<Delivery> {
        if !matches!(self.authority, Authority::Coordinator { .. }) {
            return None;
        }
        let files = self.files.lock().ok()?;
        self.current(&files)?;
        let cfg = &self.cfg;
        let now = Utc::now();
        let nonce = verify_governance_request(
            &serde_json::from_slice(body).ok()?,
            &cfg.node_pubkey_b64,
            &cfg.swarm_id,
            &cfg.member_id,
            cfg.governance_generation,
            now,
        )
        .ok()?;
        // Never echo the policy document or arbitrary JSON from it.
        #[derive(Deserialize)]
        struct PublicHistory {
            swarm_id: String,
            certificate: SwarmMemberCert,
            governance_generation: u64,
            #[serde(default)]
            governance: Vec<Checkpoint>,
        }
        let raw = files.read("policy.json", 256 * 1024).ok()?;
        let history: PublicHistory = serde_json::from_slice(&raw).ok()?;
        if history.swarm_id != cfg.swarm_id
            || history.certificate.cert_id.to_string() != cfg.member_id
            || history.certificate.member_ed25519_pubkey_b64 != cfg.node_pubkey_b64
            || history.governance_generation != cfg.governance_generation
            || history.governance.len() as u64 != cfg.governance_generation
            || history.governance.len() > 64
        {
            return None;
        }
        files.reserve_poll(nonce, now.timestamp()).ok()?;
        self.current(&files)?;
        if blake3::hash(&files.read("policy.json", 256 * 1024).ok()?) != blake3::hash(&raw) {
            return None;
        }
        Some(Delivery {
            bytes: serde_json::to_vec(&history.governance).ok()?,
            epoch: epoch::current_hint(&files, &raw, &cfg.swarm_id, now),
        })
    }

    fn release(&self, body: &[u8]) -> Option<Vec<u8>> {
        let request: Value = serde_json::from_slice(body).ok()?;
        let files = self.files.lock().ok()?;
        self.current(&files)?;
        let cfg = &self.cfg;
        let now = Utc::now();
        let nonce = verify_renewal_request(
            &request,
            &cfg.node_pubkey_b64,
            &cfg.swarm_id,
            &cfg.member_id,
            cfg.governance_generation,
            now,
        )
        .ok()?;
        let mut bytes = files.read("bundle.json", 256 * 1024).ok()?;
        let package: Value = serde_json::from_slice(&bytes).ok()?;
        let cert: SwarmMemberCert =
            serde_json::from_value(package["membership"]["certificate"].clone()).ok()?;
        let lease = SwarmStandingLease::decode(package["lease"].as_str()?).ok()?;
        let epoch: SwarmOperationalEpochSummary =
            serde_json::from_value(package["epoch"].clone()).ok()?;
        let psk = Zeroizing::new(STANDARD.decode(package["epoch_psk"].as_str()?).ok()?);
        if package["swarm_id"] != cfg.swarm_id
            || package.as_object()?.len() != 6
            || package["key_signatures"].as_array()?.is_empty()
            || cert.cert_id.to_string() != cfg.member_id
            || cert.member_ed25519_pubkey_b64 != cfg.node_pubkey_b64
            || cert.issued_at > lease.issued_at
            || cert.expires_at < lease.expires_at
            || lease.swarm_id_hex != cfg.swarm_id
            || lease.member_cert_id != cert.cert_id
            || lease.cluster_anchor_cert_id != cert.cluster_anchor_cert_id
            || lease.sponsor_cert_id != Some(cert.parent_id)
            || lease.standing_state != StandingState::Active
            || lease.issued_at > now
            || lease.expires_at <= now
            || lease.witness_sigs.is_empty()
            || epoch.swarm_id_hex != cfg.swarm_id
            || epoch.quorum_sigs.is_empty()
            || epoch.issued_at > lease.issued_at
            || epoch.day != now.timestamp().div_euclid(86400) as u64
            || epoch.issued_at.date_naive() != now.date_naive()
            || epoch.day != lease.operational_epoch_day
            || epoch.rev != lease.operational_epoch_rev
            || psk.len() != 32
            || psk.iter().all(|b| *b == 0)
        {
            return None;
        }
        files.reserve(nonce, now.timestamp()).ok()?;
        self.current(&files)?;
        if blake3::hash(&files.read("bundle.json", 256 * 1024).ok()?) != blake3::hash(&bytes) {
            return None;
        }
        Some(std::mem::take(&mut *bytes))
    }
}

// Reserve before making requests to other processes. Never hold the
// credential directory mutex or a blocking worker across a network wait.
async fn deliver(state: Arc<Relay>, body: Bytes, poll: bool) -> Option<Delivery> {
    let _slot = state.busy.clone().try_acquire_owned().ok()?;
    if poll {
        return tokio::task::spawn_blocking(move || state.history(&body))
            .await
            .ok()?;
    }
    if matches!(state.authority, Authority::ProfileIssuer { .. }) {
        // Never take the directory lock, consume a nonce or issue a grant
        // before our clock reaches the signed lease start. Recheck config,
        // keys, policy, request and standing below even after a short wait.
        let cfg = &state.cfg;
        monarr_swarm::profile_issue::await_request_start(
            &body,
            &cfg.swarm_id,
            &cfg.member_id,
            &cfg.node_pubkey_b64,
            cfg.governance_generation,
        )
        .await?;
    }
    let handle = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        if matches!(handle.authority, Authority::Relay) {
            return handle.release(&body).map(Prepared::Reply);
        }
        let files = handle.files.lock().ok()?;
        handle.current(&files)?;
        let ready = handle.authority.prepare(&handle.cfg, &files, &body)?;
        handle.current(&files)?;
        Some(ready)
    })
    .await
    .ok()??;
    let bytes = match result {
        Prepared::Reply(bytes) => Some(bytes),
        Prepared::Profile(mut grant) => Some(std::mem::take(&mut *grant)),
        Prepared::Issue(mut issuance) => {
            state.authority.collect(&mut issuance).await?;
            tokio::task::spawn_blocking(move || {
                let files = state.files.lock().ok()?;
                state.current(&files)?;
                let grant = issuance.finish(&files)?;
                state.current(&files)?;
                Some(grant)
            })
            .await
            .ok()?
        }
    }?;
    Some(Delivery { bytes, epoch: None })
}

pub(super) enum Prepared {
    Reply(Vec<u8>),
    Profile(Zeroizing<Vec<u8>>),
    Issue(Box<crate::authority::Pending>),
}

async fn renew(
    State(state): State<Arc<Relay>>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let reply = if uri.query().is_none() && state.authenticate(&headers, body.len()) {
        deliver(state, body, uri.path() == "/governance").await
    } else {
        None
    };
    response(reply)
}

fn response(reply: Option<Delivery>) -> Response {
    let (status, bytes, epoch) = reply
        .map(|v| (StatusCode::OK, v.bytes, v.epoch))
        .unwrap_or((StatusCode::FORBIDDEN, Vec::new(), None));
    let mut response = (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::CONNECTION, "close"),
        ],
        Bytes::from_owner(Zeroizing::new(bytes)),
    )
        .into_response();
    let hint = epoch
        .filter(|(day, _)| {
            u64::try_from(Utc::now().timestamp().div_euclid(86400)).ok() == Some(*day)
        })
        .and_then(|(day, rev)| format!("{day}.{rev}").parse().ok());
    if let Some(value) = hint {
        response.headers_mut().insert("x-mycelium-epoch", value);
    }
    response
}

// Axum owns HTTP parsing. Bound the total connection lifetime including TLS,
// request headers, body and response without blocking later handshakes.
struct Listener {
    tcp: TcpListener,
    tls: TlsAcceptor,
    slots: Arc<Semaphore>,
}
impl axum::serve::Listener for Listener {
    type Io = tokio::io::DuplexStream;
    type Addr = SocketAddr;
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let Ok((tcp, addr)) = self.tcp.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let Ok(slot) = self.slots.clone().try_acquire_owned() else {
                continue;
            };
            let tls = self.tls.clone();
            let (app, mut io) = tokio::io::duplex(8192);
            tokio::spawn(async move {
                let _slot = slot;
                let _ = tokio::time::timeout(Duration::from_secs(8), async move {
                    if let Ok(mut stream) = tls.accept(tcp).await {
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut io).await;
                    }
                })
                .await;
            });
            return (app, addr);
        }
    }
}

async fn bind(listen: SocketAddr) -> io::Result<TcpListener> {
    if listen.ip().is_unspecified() || listen.ip().is_multicast() {
        return Err(io::Error::other("invalid listen address"));
    }
    TcpListener::bind(listen).await
}

pub async fn run(args: Args) -> io::Result<()> {
    match args.command {
        Some(Command::EpochPublish { credentials, once }) => {
            crate::rollover::publish(Directory::open(&credentials)?, once).await
        }
        Some(Command::EpochWitness {
            credentials,
            listen,
        }) => {
            let dir = Directory::open(&credentials)?;
            transport::serve_epoch(bind(listen).await?, dir).await
        }
        None => {
            let held = || io::Error::other("relay unavailable");
            if args.daily_directory.is_some()
                && !matches!(args.role, Role::Coordinator | Role::Witness)
            {
                return Err(held());
            }
            let dir = Directory::open_with_daily(
                &args.credentials.ok_or_else(held)?,
                args.daily_directory.as_deref(),
            )?;
            serve_role(bind(args.listen.ok_or_else(held)?).await?, dir, args.role).await
        }
    }
}

#[cfg(test)]
pub(super) async fn serve(tcp: TcpListener, dir: Directory) -> io::Result<()> {
    serve_role(tcp, dir, Role::Relay).await
}

fn tls(dir: &Directory) -> io::Result<TlsAcceptor> {
    let held = || io::Error::other("relay unavailable");
    let cert = CertificateDer::from(dir.read("cert.der", 65536)?.to_vec());
    let mut der = dir.read("key.der", 16384)?;
    let key = PrivatePkcs8KeyDer::from(std::mem::take(&mut *der));
    // Keep the workspace's explicitly selected ring provider on static musl too.
    #[allow(deprecated)]
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|_| held())?
    .with_no_client_auth()
    .with_single_cert(vec![cert], key.into())
    .map_err(|_| held())?;
    config.send_tls13_tickets = 0;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub(super) async fn serve_role(tcp: TcpListener, dir: Directory, role: Role) -> io::Result<()> {
    let tls = tls(&dir)?;
    let state =
        Arc::new(Relay::open(dir, role).ok_or_else(|| io::Error::other("relay unavailable"))?);
    let mut router = Router::new().route(role.route(), post(renew));
    if matches!(role, Role::Coordinator) {
        router = router.route("/governance", post(renew));
    }
    let limit = match role {
        Role::ProfileIssuer => PROFILE_LIMIT,
        Role::Witness => 8192,
        Role::Relay | Role::Coordinator => MAX_REQUEST,
    };
    let router = router.layer(DefaultBodyLimit::max(limit)).with_state(state);
    serve_tls(tcp, tls, router).await
}

async fn serve_tls(tcp: TcpListener, tls: TlsAcceptor, router: Router) -> io::Result<()> {
    println!("ready {}", tcp.local_addr()?);
    axum::serve(
        Listener {
            tcp,
            tls,
            slots: Arc::new(Semaphore::new(8)),
        },
        router,
    )
    .await
}
