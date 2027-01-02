use crate::control::{read_api::Route, Daemon, Request};
use crate::journal::Journal;
use clap::{Parser, Subcommand};
use monarr_core::{EventBus, Module};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::correction::Action;
use monarr_swarm::{SwarmConfig, SwarmModule};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{signal, SignalKind};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
pub(crate) mod calendar_lab;

// A full 100-file season can include both ID:SHA256 references and the
// authenticated layout from a previous preview, plus the Monarr envelope.
const REQUEST_LIMIT: u64 = 40 * 1024;
const RESPONSE_LIMIT: u64 = 512 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Parser)]
#[command(
    name = "myceliumd",
    version,
    about = "Mycelium local service and control client"
)]
struct Args {
    /// Path to a private Mycelium socket (also accepted after the subcommand).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Clone, clap::ValueEnum)]
enum ClosureReason {
    Recovered,
    Stopped,
}

#[derive(clap::Args)]
struct Correction {
    /// Original award ID. The action always covers the entire interval.
    #[arg(long)]
    id: String,
    #[arg(long, value_parser = crate::rewards::parse_action)]
    action: Action,
    #[arg(long)]
    execute: bool,
}

#[derive(clap::Args)]
struct RescueBatch {
    #[arg(long)]
    authority: PathBuf,
    /// Batch ID in the private `batch-<id>.json` request.
    #[arg(long)]
    id: String,
    #[arg(long)]
    execute: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Prepare a separate observer key and witness key. Export only public.json.
    InitWitness {
        #[arg(long)]
        state: PathBuf,
        /// Keep the operator's already provisioned witness.pk8 in place.
        #[arg(long)]
        use_existing_signer: bool,
        #[arg(long)]
        execute: bool,
    },
    /// Verify a pinned assignment locally. Contact that peer only with --execute.
    ObserveRescue {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        execute: bool,
        /// Wait for this signed job's readiness marker before making a single observation.
        #[arg(long, requires="execute", value_parser=clap::value_parser!(u64).range(1..=300))]
        wait_ready_seconds: Option<u64>,
    },
    /// Deliver one completed observation to a pinned collector. No new measurement.
    ServeObservation(crate::collection::delivery::Serve),
    /// Verify two witness reports against the operator's archived jobs. Never sign or fund.
    CollectRescue {
        #[arg(long)]
        collector: PathBuf,
        /// Award ID for this service interval.
        #[arg(long)]
        id: String,
        /// Atomically publish verified reports in the private collector directory.
        #[arg(long)]
        execute: bool,
        /// Wait for missing reports from these two jobs only.
        #[arg(long, requires="execute", value_parser=clap::value_parser!(u64).range(1..=300))]
        wait_seconds: Option<u64>,
        /// Retrieve both signed reports over dedicated mutual TLS using approved routes.
        #[arg(long, requires = "execute", conflicts_with = "wait_seconds")]
        fetch_from: Option<PathBuf>,
    },
    /// Preview an issuer quote offline. Sign only the confirmed terms on execution.
    IssueRescueOffer {
        #[arg(long)]
        reviewer: PathBuf,
        /// Reservation ID on the quote.
        #[arg(long)]
        id: String,
        /// Sign an initial batch candidate, before a final distribution is available.
        #[arg(long)]
        nominate: bool,
        #[arg(long, requires = "confirm")]
        execute: bool,
        /// Copy the preview digest after reviewing the terms and private target.
        #[arg(long, requires = "execute")]
        confirm: Option<String>,
    },
    /// Preview or sign one funded witness assignment. Does not start a probe or pay a reward.
    IssueRescueJob {
        #[arg(long)]
        reviewer: PathBuf,
        /// Unique job ID on the draft, distinct from the funding slot.
        #[arg(long)]
        id: String,
        #[arg(long, requires = "confirm")]
        execute: bool,
        /// Digest from the independently checked preview.
        #[arg(long, requires = "execute")]
        confirm: Option<String>,
    },
    /// Validate two independent rescue checks offline. Sign only with --execute.
    ReviewRescue {
        #[arg(long)]
        reviewer: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        execute: bool,
    },
    /// Review a disputed award offline. Sign the decision only with --execute.
    ReviewCorrection {
        #[arg(long)]
        reviewer: PathBuf,
        #[command(flatten)]
        correction: Correction,
    },
    /// Check the independent review. Write the signed order only with --execute.
    OrderCorrection {
        #[arg(long)]
        authority: PathBuf,
        #[command(flatten)]
        correction: Correction,
    },
    /// Verify the wallet's signed correction receipt. Record only with --execute.
    ReconcileCorrection {
        #[arg(long)]
        authority: PathBuf,
        #[command(flatten)]
        correction: Correction,
    },
    /// Verify a member's signed posting report. Record it only with --execute.
    ReconcileReward {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        execute: bool,
    },
    /// Audit one member's progress. Only --execute signs a private metadata file.
    IssueProgress {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        execute: bool,
    },
    /// Compare a signed profile audit to the read-only authority journal.
    VerifyWallet {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        report_sha256: String,
    },
    /// Privately check cumulative acknowledged service for one signed claim's actor.
    ServiceStatement {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long)]
        id: String,
    },
    /// Audit a UTC service date and report reserved, acknowledged and pending totals.
    RewardStatement {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long, value_name = "YYYY-MM-DD")]
        date: String,
        /// Report the edition and member term containing this grouped award.
        #[arg(long)]
        id: Option<String>,
    },
    /// Initialize an exclusive offline award journal once. Preview by default.
    InitRewardLedger {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long)]
        execute: bool,
    },
    /// Check an accepted rescue offer. Commit funding only with --execute.
    FundRescue {
        #[arg(long)]
        authority: PathBuf,
        /// Reservation ID on the signed acceptance.
        #[arg(long)]
        id: String,
        #[arg(long)]
        execute: bool,
    },
    /// Preview a rescue batch. With --execute write the private plan only, without reserving funds.
    PlanRescueBatch(RescueBatch),
    /// Check a batch of accepted offers. Commit the batch and publish commitments only with --execute.
    FundRescueBatch(RescueBatch),
    /// Report outstanding commitments and funding totals without signing.
    RewardFunding {
        #[arg(long)]
        authority: PathBuf,
    },
    /// Check a funding cutoff. Record it only with --execute.
    CloseRescue {
        #[arg(long)]
        authority: PathBuf,
        /// Reservation ID on the original commitment.
        #[arg(long)]
        id: String,
        #[arg(long, value_enum)]
        reason: ClosureReason,
        #[arg(long)]
        execute: bool,
    },
    /// Verify a signed issuer review and reserve the award only with --execute.
    AllocateReward {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        execute: bool,
    },
    /// Check only a locally pinned CAPMail mailbox. Sends no mail.
    CheckMailbox {
        #[arg(long)]
        credentials: PathBuf,
    },
    /// Verify a private offline access bundle. Sign only with --execute.
    IssueAccess {
        #[arg(long)]
        authority: PathBuf,
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        execute: bool,
    },
    /// Create a new transport identity. Exchange only cert.der out of band.
    TlsInit {
        #[arg(long)]
        identity: PathBuf,
        /// Restrict this identity to observation delivery. Generate no export signer.
        #[arg(long)]
        observation_only: bool,
    },
    /// Run one local profile. No listener or publication by default.
    Serve {
        #[arg(long)]
        profile: PathBuf,
        /// Enable the separate, paired HTTP reader on a private absolute socket.
        #[arg(long)]
        read_socket: Option<PathBuf>,
        /// Separate endpoint for operator-authorized private subscriptions.
        #[arg(long, requires = "read_socket")]
        follow_socket: Option<PathBuf>,
        /// Explicitly enable the managed binding API.
        #[arg(long)]
        storage_socket: Option<PathBuf>,
        /// Enable one-use proof requests from this private approvals directory.
        #[arg(long, requires_all = ["storage_socket", "capmail"])]
        rescue_dir: Option<PathBuf>,
        /// Only this local Mycelium peer may supply requested transfers.
        #[arg(long, requires = "storage_socket")]
        peer_socket: Option<PathBuf>,
        /// Authenticate this profile using configured CAPMail membership.
        #[arg(long)]
        capmail: bool,
        /// Request quorum and profile approvals using private renewal.json.
        #[arg(long, requires = "capmail")]
        auto_renew: bool,
        #[command(flatten)]
        tls: crate::pair::Options,
    },
    /// Interactive terminal panel. Only the running service opens the profile.
    Ui,
    #[command(flatten)]
    Client(Request),
}

pub async fn run() -> io::Result<bool> {
    run_with(Args::parse()).await
}

async fn run_with(args: Args) -> io::Result<bool> {
    if let Command::ServeObservation(server) = &args.cmd {
        let reply = server
            .run()
            .await
            .map_err(|_| io::Error::other("observation delivery held"))?;
        println!("{reply}");
        return Ok(true);
    }
    if let Command::CollectRescue {
        collector,
        id,
        execute,
        wait_seconds,
        fetch_from,
    } = &args.cmd
    {
        let reply = crate::collection::run(
            collector,
            id,
            *execute,
            *wait_seconds,
            fetch_from.as_deref(),
        )
        .await
        .map_err(|_| io::Error::other("rescue collection held"))?;
        println!("{reply}");
        return Ok(true);
    }
    if let Command::IssueRescueJob {
        reviewer,
        id,
        execute,
        confirm,
    } = &args.cmd
    {
        let reply = crate::review::job::run(reviewer, id, *execute, confirm.as_deref())
            .map_err(|_| io::Error::other("rescue job held"))?;
        println!("{reply}");
        return Ok(true);
    }
    if let Command::IssueRescueOffer {
        reviewer,
        id,
        nominate,
        execute,
        confirm,
    } = &args.cmd
    {
        let reply =
            crate::review::offer::run(reviewer, id, *nominate, *execute, confirm.as_deref())
                .map_err(|_| io::Error::other("rescue offer held"))?;
        println!("{reply}");
        return Ok(true);
    }
    if let Command::ReviewRescue {
        reviewer,
        id,
        execute,
    } = &args.cmd
    {
        let reply = crate::review::run(reviewer, id, *execute)
            .map_err(|_| io::Error::other("rescue review held"))?;
        println!("{reply}");
        return Ok(true);
    }
    let witness = match &args.cmd {
        Command::InitWitness {
            state,
            execute,
            use_existing_signer,
        } => Some(crate::witness::init(state, *execute, *use_existing_signer)),
        Command::ObserveRescue {
            state,
            id,
            execute,
            wait_ready_seconds,
        } => Some(match wait_ready_seconds {
            Some(wait) => crate::witness::scheduled(state, id, *wait).await,
            None => crate::witness::observe(state, id, *execute).await,
        }),
        _ => None,
    };
    if let Some(result) = witness {
        let reply = result.map_err(|_|io::Error::other("witness held. Check private state, assignment, current standing and any unfinished claim"))?;
        println!("{reply}");
        return Ok(true);
    }
    let correction = match &args.cmd {
        Command::ReviewCorrection {
            reviewer,
            correction: c,
        } => Some(crate::review::correction::run(
            reviewer, &c.id, c.action, c.execute,
        )),
        Command::OrderCorrection {
            authority,
            correction: c,
        } => Some(crate::allocation::correction::order(
            authority, &c.id, c.action, c.execute,
        )),
        Command::ReconcileCorrection {
            authority,
            correction: c,
        } => Some(crate::allocation::correction::reconcile(
            authority, &c.id, c.action, c.execute,
        )),
        _ => None,
    };
    if let Some(result) = correction {
        let reply = result.map_err(|_| {
            io::Error::other(
                "reward correction held. Check the original award, action, signed documents and journal",
            )
        })?;
        println!("{reply}");
        return Ok(true);
    }
    if let Command::ReconcileReward {
        authority,
        id,
        execute,
    } = &args.cmd
    {
        let result=crate::allocation::reconcile(authority,id,*execute)
            .map_err(|_|io::Error::other("reward reconciliation held. Check the original allocation and profile acknowledgment"))?;
        println!("{result}");
        return Ok(true);
    }
    if let Command::IssueProgress {
        authority,
        id,
        execute,
    } = &args.cmd
    {
        let result = crate::allocation::issue_progress(authority, id, *execute).map_err(|_| {
            io::Error::other(
                "service progress held. Check policy, funding, acknowledgments and corrections",
            )
        })?;
        println!("{result}");
        return Ok(true);
    }
    if let Command::VerifyWallet {
        authority,
        id,
        report_sha256,
    } = &args.cmd
    {
        let result =
            crate::allocation::verify_wallet(authority, id, report_sha256).map_err(|_| {
                io::Error::other(
                    "wallet audit held. Check the signed report, current progress and journal",
                )
            })?;
        println!("{result}");
        return Ok(true);
    }
    if let Command::ServiceStatement { authority, id } = &args.cmd {
        let result = crate::allocation::service_statement(authority, id).map_err(|_| {
            io::Error::other(
                "service statement held. Check scope, proof and acknowledgment records",
            )
        })?;
        println!("{result}");
        return Ok(true);
    }
    if let Command::RewardStatement {
        authority,
        date,
        id,
    } = &args.cmd
    {
        let result =
            crate::allocation::statement(authority, date, id.as_deref()).map_err(|_| {
                io::Error::other(
                    "reward statement held. Check date, signatures and ledger integrity",
                )
            })?;
        println!("{result}");
        return Ok(true);
    }
    let funding = match &args.cmd {
        Command::FundRescue {
            authority,
            id,
            execute,
        } => Some(crate::allocation::fund(authority, id, *execute)),
        Command::PlanRescueBatch(batch) => Some(crate::allocation::batch::plan(
            &batch.authority,
            &batch.id,
            batch.execute,
        )),
        Command::FundRescueBatch(batch) => Some(crate::allocation::batch::fund(
            &batch.authority,
            &batch.id,
            batch.execute,
        )),
        Command::RewardFunding { authority } => Some(crate::allocation::funding(authority)),
        Command::CloseRescue {
            authority,
            id,
            reason,
            execute,
        } => Some(crate::allocation::close(
            authority,
            id,
            matches!(reason, ClosureReason::Recovered),
            *execute,
        )),
        _ => None,
    };
    if let Some(result) = funding {
        let reply = result.map_err(|_| {
            io::Error::other(
                "rescue funding held. Check the private authority journal, signed terms and budget",
            )
        })?;
        println!("{reply}");
        return Ok(true);
    }
    let allocation = match &args.cmd {
        Command::InitRewardLedger { authority, execute } => Some((authority, None, *execute)),
        Command::AllocateReward {
            authority,
            id,
            execute,
        } => Some((authority, Some(id.as_str()), *execute)),
        _ => None,
    };
    if let Some((dir, id, execute)) = allocation {
        let reply=crate::allocation::run(dir,id,execute).map_err(|_|io::Error::other("reward allocation held. Check the journal, review, budget and private files before retrying the same ID"))?;
        println!("{reply}");
        return Ok(true);
    }
    if let Command::CheckMailbox { credentials } = &args.cmd {
        let result = crate::auth::check_mailbox(credentials).await?;
        println!("{result}");
        return Ok(true);
    }
    if let Command::IssueAccess {
        authority,
        bundle,
        execute,
    } = &args.cmd
    {
        let reply = crate::issuer::issue(authority, bundle, *execute).map_err(|_| {
            io::Error::other("access issuance held. Verify private files, approvals and standing")
        })?;
        println!("{reply}");
        return Ok(true);
    }
    if let Command::TlsInit {
        identity,
        observation_only,
    } = &args.cmd
    {
        if *observation_only {
            crate::pair::initialize_for(identity, true)?;
        } else {
            crate::pair::initialize(identity)?;
        }
        return Ok(true);
    }
    let socket = args
        .socket
        .ok_or_else(|| io::Error::other("--socket is required"))?;
    guard_legacy_path(&socket)?;
    match args.cmd {
        Command::InitRewardLedger { .. }
        | Command::InitWitness { .. }
        | Command::ObserveRescue { .. }
        | Command::CollectRescue { .. }
        | Command::ServeObservation(_)
        | Command::IssueRescueJob { .. }
        | Command::IssueRescueOffer { .. }
        | Command::ReviewRescue { .. }
        | Command::ReviewCorrection { .. }
        | Command::OrderCorrection { .. }
        | Command::ReconcileCorrection { .. }
        | Command::ReconcileReward { .. }
        | Command::IssueProgress { .. }
        | Command::VerifyWallet { .. }
        | Command::ServiceStatement { .. }
        | Command::RewardStatement { .. }
        | Command::FundRescue { .. }
        | Command::PlanRescueBatch(_)
        | Command::FundRescueBatch(_)
        | Command::RewardFunding { .. }
        | Command::CloseRescue { .. }
        | Command::AllocateReward { .. }
        | Command::TlsInit { .. }
        | Command::IssueAccess { .. }
        | Command::CheckMailbox { .. } => {
            unreachable!()
        }
        Command::Serve {
            profile,
            read_socket,
            follow_socket,
            storage_socket,
            rescue_dir,
            peer_socket,
            capmail,
            auto_renew,
            tls,
        } => {
            run_service(
                &socket,
                read_socket,
                follow_socket,
                profile,
                storage_socket,
                peer_socket,
                capmail,
                auto_renew,
                tls,
                rescue_dir,
            )
            .await?;
            Ok(true)
        }
        Command::Ui => {
            crate::ui::panel(&socket).await?;
            Ok(true)
        }
        Command::Client(request) => {
            let reply = call(&socket, &request).await?;
            println!("{reply}");
            Ok(reply["ok"].as_bool().unwrap_or(false))
        }
    }
}

pub(crate) fn uid() -> io::Result<u32> {
    // Private documents are also checked on the synchronous database
    // worker. Reading our effective UID requires no socket or async runtime.
    Ok(rustix::process::geteuid().as_raw())
}

pub(crate) fn check_dir(path: &Path, owner: u32, create: bool) -> io::Result<()> {
    if create {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("expected a private, owned 0700 directory"));
    }
    Ok(())
}

fn socket_parent(socket: &Path) -> io::Result<&Path> {
    socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("socket needs a private parent directory"))
}

pub fn private_file(path: &Path, create: bool) -> io::Result<File> {
    open_private(path, File::options().write(true).create(create))
}

pub(super) fn private_reader(path: &Path) -> io::Result<File> {
    open_private(path, &mut File::options())
}

fn open_private(path: &Path, options: &mut fs::OpenOptions) -> io::Result<File> {
    let file = options
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as _)
        .mode(0o600)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != uid()? || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe profile file"));
    }
    Ok(file)
}

fn lock(path: &Path) -> io::Result<File> {
    let file = private_file(path, true)?;
    file.try_lock()
        .map_err(|_| io::Error::other("profile or endpoint already owned"))?;
    Ok(file)
}

fn socket_lock(socket: &Path) -> PathBuf {
    let mut path = socket.as_os_str().to_os_string();
    path.push(".lock");
    path.into()
}

fn preflight(profile: &Path, socket: &Path) -> io::Result<()> {
    // Validate the entire layout before creating even a private lock or
    // directory. An existing subdirectory could itself be an enrolled pool.
    guard_legacy_path(profile)?;
    guard_legacy_path(socket_parent(socket)?)?;
    guard_legacy_path(socket_lock(socket))?;
    for name in [
        "torrents",
        "keys",
        "seeds",
        "mycelium.lock",
        "local-signing-key.pk8",
    ] {
        guard_legacy_path(profile.join(name))?;
    }
    for db in ["swarm.db", "swarm_catalog.db", "bindings.db"] {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            guard_legacy_path(profile.join(format!("{db}{suffix}")))?;
        }
    }
    Ok(())
}

struct Endpoint {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Endpoint {
    async fn open(socket: &Path, owner: u32) -> io::Result<Self> {
        let parent = socket_parent(socket)?;
        check_dir(parent, owner, true)?;
        let guard = lock(&socket_lock(socket))?;
        if let Ok(meta) = fs::symlink_metadata(socket) {
            if !meta.file_type().is_socket()
                || meta.uid() != owner
                || meta.nlink() != 1
                || !UnixStream::connect(socket)
                    .await
                    .is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused)
            {
                return Err(io::Error::other("socket path is occupied"));
            }
            fs::remove_file(socket)?;
        }
        let listener = UnixListener::bind(socket)?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
        let meta = fs::symlink_metadata(socket)?;
        Ok(Self {
            listener,
            path: socket.to_owned(),
            identity: (meta.dev(), meta.ino()),
            _lock: guard,
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_service(
    socket: &Path,
    read_socket: Option<PathBuf>,
    follow_socket: Option<PathBuf>,
    profile: PathBuf,
    storage: Option<PathBuf>,
    peer: Option<PathBuf>,
    capmail: bool,
    auto_renew: bool,
    tls: crate::pair::Options,
    rescue_dir: Option<PathBuf>,
) -> io::Result<()> {
    let owner = uid()?;
    preflight(&profile, socket)?;
    if follow_socket.is_some() && (read_socket.is_none() || follow_socket == read_socket) {
        return Err(io::Error::other("follows need a distinct reader socket"));
    }
    for path in read_socket.iter().chain(follow_socket.iter()) {
        if !path.is_absolute()
            || path == socket
            || storage.iter().chain(peer.iter()).any(|p| p == path)
        {
            return Err(io::Error::other(
                "reader needs its own absolute socket path",
            ));
        }
        guard_legacy_path(path)?;
        guard_legacy_path(socket_parent(path)?)?;
        guard_legacy_path(socket_lock(path))?;
    }
    for endpoint in storage.iter().chain(peer.iter()) {
        guard_legacy_path(endpoint)?;
    }
    let responder = rescue_dir
        .as_deref()
        .map(|root| crate::responder::Responder::new(root, storage.as_deref(), capmail))
        .transpose()?;
    check_dir(&profile, owner, true)?;
    let _owner = lock(&profile.join("mycelium.lock"))?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let endpoint = Endpoint::open(socket, owner).await?;
    let reader = match &read_socket {
        Some(path) => Some(Endpoint::open(path, owner).await?),
        None => None,
    };
    let follower = match &follow_socket {
        Some(path) => Some(Endpoint::open(path, owner).await?),
        None => None,
    };
    let journal = Journal::open(&profile)?;
    let swarm = Arc::new(SwarmModule::new(
        SwarmConfig {
            enabled: true,
            data_dir: profile.clone(),
            auto_ingest: false,
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
        EventBus::new(32),
    ));
    let backend = swarm
        .ensure_opened()
        .await
        .map_err(|_| io::Error::other("profile database unavailable"))?;
    let auth = crate::auth::Auth::open(
        &profile,
        &journal.profile(),
        capmail,
        auto_renew,
        tls.handoff,
        backend.swarm_db().clone(),
    )
    .await?;
    drop(backend);
    let rewards = crate::rewards::Rewards::open(&profile)?;
    let (pair, listener) = tls.open_for(&journal, capmail, Some(&auth)).await?;
    #[cfg(test)]
    calendar_lab::install_observer(pair.as_ref())?;
    let daemon = Arc::new(
        Daemon::new(swarm.clone(), journal, storage, peer, pair, auth, rewards)?
            .with_readers(reader.is_some())?
            .with_follows(follower.is_some())?
            .with_responder(responder),
    );
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let mut maintenance = tokio::spawn(async move { swarm.run(token).await });
    let mut clients = JoinSet::new();
    let mut readers = JoinSet::new();
    let mut followers = JoinSet::new();
    let mut peers = JoinSet::new();
    let result = loop {
        tokio::select! {
            _ = terminate.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
            _ = &mut maintenance => break Err(io::Error::other("swarm maintenance stopped")),
            Some(_) = clients.join_next(), if !clients.is_empty() => {},
            Some(_) = readers.join_next(), if !readers.is_empty() => {},
            accepted = async {
                match &reader {
                    Some(endpoint) => endpoint.listener.accept().await,
                    None => std::future::pending().await,
                }
            }, if readers.len() < 8 => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(e) => break Err(e),
                };
                if stream.peer_cred().is_ok_and(|p| p.uid() == owner) {
                    readers.spawn(Route::Reader.serve(daemon.clone(), stream));
                }
            }
            Some(_) = followers.join_next(), if !followers.is_empty() => {},
            accepted = async {
                match &follower {
                    Some(endpoint) => endpoint.listener.accept().await,
                    None => std::future::pending().await,
                }
            }, if followers.len() < 8 => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(e) => break Err(e),
                };
                if stream.peer_cred().is_ok_and(|p| p.uid() == owner) {
                    followers.spawn(Route::Follows.serve(daemon.clone(), stream));
                }
            }
            Some(_) = peers.join_next(), if !peers.is_empty()=>{},
            accepted=async{
                match &listener {
                    Some(listener)=>listener.accept().await,
                    None=>std::future::pending().await,
                }
            }, if peers.len()<8=>{
                match accepted {
                    Ok((socket,_))=>{peers.spawn(crate::pair::Pair::serve(daemon.clone(),socket));}
                    Err(error)=>break Err(error),
                }
            }
            client = endpoint.listener.accept(), if clients.len() < 16 => {
                let stream = match client {
                    Ok((socket,_)) => socket,
                    Err(e) => break Err(e),
                };
                if stream.peer_cred().is_ok_and(|peer| peer.uid() == owner) {
                    clients.spawn(serve_client(daemon.clone(), stream));
                }
            }
        }
    };
    drop(listener);
    followers.shutdown().await;
    readers.shutdown().await;
    peers.shutdown().await;
    // Keep ownership until all in-flight handlers have quiesced. Interrupted
    // broker commands have a durable intent and are reconciled on retry.
    if timeout(IO_TIMEOUT, async {
        while clients.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        clients.shutdown().await;
    }
    cancel.cancel();
    if !maintenance.is_finished() {
        maintenance
            .await
            .map_err(io::Error::other)?
            .map_err(|_| io::Error::other("swarm shutdown failed"))?;
    }
    drop(daemon);
    result
}

async fn read_frame(stream: &mut UnixStream, limit: u64, wait: Duration) -> io::Result<Vec<u8>> {
    let mut bytes = vec![];
    let mut reader = BufReader::new(stream.take(limit + 1));
    let n = timeout(wait, reader.read_until(b'\n', &mut bytes)).await??;
    if n as u64 > limit || bytes.last() != Some(&b'\n') {
        return Err(io::Error::other("invalid local message"));
    }
    Ok(bytes)
}

async fn write_frame(
    stream: &mut UnixStream,
    value: &impl serde::Serialize,
    limit: u64,
) -> io::Result<()> {
    let mut message = serde_json::to_vec(value)?;
    message.push(b'\n');
    if message.len() as u64 > limit {
        return Err(io::Error::other("local message too large"));
    }
    timeout(IO_TIMEOUT, stream.write_all(&message)).await??;
    Ok(())
}

// The operator CLI uses the bare request. Monarr additionally binds a
// transfer to the exact profile and pool it inspected on a prior socket.
// A legacy daemon cannot mistake this envelope for an unguarded command.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PairedControl {
    expected_profile: String,
    expected_pool: String,
    expected_transport: ExpectedTransport,
    request: Request,
}

#[derive(serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedTransport {
    Local,
    Responder {},
    Paired {
        isolated: bool,
        local: String,
        peer: String,
    },
}

impl ExpectedTransport {
    fn permits(&self, request: &Request) -> bool {
        match request {
            Request::Bind { .. } | Request::Inspect { .. } => true,
            Request::Receive { .. } | Request::Season { .. } => !matches!(self, Self::Responder {}),
            // Only the read-only member listing crosses the Monarr envelope.
            // Even previewing a single offer creates a confirmation token.
            Request::Rewards {
                command: crate::rewards::Command::Offers { .. },
            } => !matches!(self, Self::Paired { isolated: true, .. }),
            _ => false,
        }
    }

    fn matches(&self, daemon: &Daemon) -> bool {
        match self {
            Self::Local => daemon.local_only(),
            Self::Responder {} => daemon.responder_only(),
            Self::Paired {
                isolated,
                local,
                peer,
            } => daemon.pair.as_ref().is_some_and(|p| {
                *isolated == p.isolated && local == &p.local_pin && peer == &p.peer_pin
            }),
        }
    }
}

async fn dispatch(daemon: &Daemon, bytes: &[u8]) -> crate::journal::Result<Value> {
    if let Ok(request) = serde_json::from_slice::<Request>(bytes) {
        return daemon.execute(request).await;
    }
    let paired: PairedControl = serde_json::from_slice(bytes).map_err(|_| "invalid_request")?;
    if !paired.expected_transport.permits(&paired.request) {
        return Err("invalid_request");
    }
    if paired.expected_profile != daemon.journal()?.profile() {
        return Err("profile_changed");
    }
    if !paired.expected_transport.matches(daemon) {
        return Err("transport_changed");
    }
    let (_, health) = daemon.broker().await?;
    if paired.expected_pool != health.pool_id {
        return Err("storage_pool_changed");
    }
    // The status probe may have preceded a renewal or revocation. Check the
    // current session after the broker round trip, before accepting the action.
    if (matches!(paired.expected_transport, ExpectedTransport::Responder {})
        || matches!(paired.request, Request::Rewards { .. }))
        && daemon.auth.authorize("reward")?.profile_id != paired.expected_profile
    {
        return Err("profile_changed");
    }
    daemon.execute(paired.request).await
}

pub(super) async fn serve_client(daemon: Arc<Daemon>, mut stream: UnixStream) -> io::Result<()> {
    let bytes = read_frame(&mut stream, REQUEST_LIMIT, IO_TIMEOUT).await?;
    let reply = dispatch(&daemon, &bytes)
        .await
        .unwrap_or_else(|code| json!({"ok":false, "error":code}));
    write_frame(&mut stream, &reply, RESPONSE_LIMIT).await
}

pub async fn call(socket: &Path, request: &Request) -> io::Result<Value> {
    let owner = uid()?;
    check_dir(socket_parent(socket)?, owner, false)?;
    let meta = fs::symlink_metadata(socket)?;
    if !meta.file_type().is_socket() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe service endpoint"));
    }
    let mut stream = timeout(IO_TIMEOUT, UnixStream::connect(socket)).await??;
    if stream.peer_cred()?.uid() != owner {
        return Err(io::Error::other("unexpected service identity"));
    }
    write_frame(&mut stream, request, REQUEST_LIMIT).await?;
    // A transfer can span many verified blocks. A lost reply can always be
    // reconciled through transfers + receive with the original id and digest.
    let wait = if matches!(request, Request::Receive { .. } | Request::Season { .. }) {
        Duration::from_secs(3600)
    } else if matches!(
        request,
        Request::AnswerRescue { .. } | Request::ImportRescueManifest { .. }
    ) {
        crate::responder::LIMIT + IO_TIMEOUT
    } else if matches!(request, Request::Authenticate {}) {
        Duration::from_secs(60)
    } else {
        IO_TIMEOUT
    };
    let data = read_frame(&mut stream, RESPONSE_LIMIT, wait).await?;
    Ok(serde_json::from_slice(&data)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_storage::payload::{self, Client};

    #[test]
    fn corrections_default_to_preview_and_reject_client_selected_amounts() {
        let id = "a".repeat(32);
        for (command, path) in [
            ("review-correction", "--reviewer"),
            ("order-correction", "--authority"),
            ("reconcile-correction", "--authority"),
        ] {
            let args = Args::try_parse_from([
                "myceliumd",
                command,
                path,
                "private",
                "--id",
                &id,
                "--action",
                "reverse",
            ])
            .unwrap();
            let correction = match args.cmd {
                Command::ReviewCorrection { correction, .. }
                | Command::OrderCorrection { correction, .. }
                | Command::ReconcileCorrection { correction, .. } => correction,
                _ => panic!("expected an offline correction"),
            };
            assert_eq!(correction.action, Action::Reverse);
            assert!(!correction.execute);
        }
        let wallet = |action| {
            Args::try_parse_from([
                "myceliumd",
                "--socket",
                "private.sock",
                "rewards",
                "correct",
                "--id",
                &id,
                "--action",
                action,
            ])
        };
        assert!(matches!(
            wallet("restore").unwrap().cmd,
            Command::Client(Request::Rewards {
                command: crate::rewards::Command::Correct {
                    action: Action::Restore,
                    post: false,
                    ..
                },
            })
        ));
        assert!(wallet("reprice").is_err());
        let recovery = [
            "myceliumd",
            "--socket",
            "private.sock",
            "rewards",
            "acknowledge-correction",
            "--id",
            &id,
            "--action",
            "reverse",
        ];
        assert!(matches!(
            Args::try_parse_from(recovery).unwrap().cmd,
            Command::Client(Request::Rewards {
                command: crate::rewards::Command::AcknowledgeCorrection {
                    action: Action::Reverse,
                    ..
                },
            })
        ));
        assert!(Args::try_parse_from(recovery.into_iter().chain(["--post"])).is_err());
        assert!(serde_json::from_value::<crate::rewards::Command>(json!({
            "operation":"acknowledge_correction","action":"restore","id":id,"post":true
        }))
        .is_err());
        assert!(serde_json::from_value::<crate::rewards::Command>(json!({
            "operation":"correct","action":"restore","id":id,"amount_mbp":100
        }))
        .is_err());
    }

    #[test]
    fn paired_control_exposes_only_the_offer_list_among_reward_operations() {
        let id = "a".repeat(32);
        let request = |command: Value| {
            serde_json::from_value::<Request>(json!({"action":"rewards", "command":command}))
        };
        let list = request(json!({"operation":"offers","after":id})).unwrap();
        let pair = |isolated| ExpectedTransport::Paired {
            isolated,
            local: "ab".repeat(32),
            peer: "cd".repeat(32),
        };
        assert!(!pair(true).permits(&list));
        assert!(request(json!({"operation":"offers", "after":null, "post":true})).is_err());
        for mode in [
            ExpectedTransport::Responder {},
            ExpectedTransport::Local,
            pair(false),
        ] {
            assert!(mode.permits(&list));
            for command in [
                json!({"operation":"status"}),
                json!({"operation":"offer","id":id}),
                json!({"operation":"accept","id":id,"confirm":"ab".repeat(32)}),
                json!({"operation":"commitment","id":id}),
                json!({"operation":"settle","id":id,"post":true}),
                json!({"operation":"acknowledge","id":id}),
                json!({"operation":"acknowledge_correction","id":id,"action":"restore"}),
                json!({"operation":"correct","id":id,"action":"reverse","post":true}),
                json!({"operation":"quote","size_bytes":10,"seeds":1}),
            ] {
                assert!(!mode.permits(&request(command).unwrap()));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responder_bindings_require_a_matching_envelope_and_live_authority() {
        #[cfg(target_os = "macos")]
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(target_os = "macos"))]
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = base.join("store");
        let socket = store.join("broker.sock");
        let profile = base.join("profile");
        let rescue = base.join("rescue");
        let pool = base.join("pool");
        for path in [&profile, &rescue, &pool] {
            check_dir(path, uid().unwrap(), true).unwrap();
        }
        fs::write(pool.join("episode"), b"one physical file").unwrap();
        let broker_path = socket.clone();
        let broker = tokio::spawn(async move {
            payload::serve(&broker_path, &store, &pool, true)
                .await
                .unwrap()
        });
        let client = Client::new(&socket);
        let health = timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(health) = client.health().await {
                    break health;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let object = client.adopt("tracker", "episode").await.unwrap();
        let journal = Journal::open(&profile).unwrap();
        let signer = journal.profile();
        let swarm = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                auto_ingest: false,
                data_dir: profile.clone(),
                ..Default::default()
            },
            EventBus::new(8),
        ));
        let db = swarm.ensure_opened().await.unwrap().swarm_db().clone();
        let (auth, _, _) =
            crate::auth::fixture_for_profile(&profile, db, signer.clone(), None).await;
        let responder = crate::responder::Responder::new(&rescue, Some(&socket), true).unwrap();
        let daemon = Daemon::new(
            swarm,
            journal,
            Some(socket),
            None,
            None,
            auth,
            crate::rewards::Rewards::open(&profile).unwrap(),
        )
        .unwrap()
        .with_responder(Some(responder));

        let mut envelope = json!({
            "expected_transport":{"mode":"responder"}, "expected_profile":signer,
            "expected_pool":health.pool_id, "request":{"action":"bind",
                "object_id":object.object_id, "sha256":object.sha256}
        });
        let mut offers = envelope.clone();
        offers["request"] =
            json!({"action":"rewards","command":{"operation":"offers","after":null}});
        for (field, value, reason) in [
            ("expected_profile", json!("wrong"), "profile_changed"),
            ("expected_pool", json!("wrong"), "storage_pool_changed"),
            (
                "expected_transport",
                json!({"mode":"local"}),
                "transport_changed",
            ),
            (
                "expected_transport",
                json!({"mode":"responder","peer":"unexpected"}),
                "invalid_request",
            ),
            (
                "expected_transport",
                json!({"mode":"paired","local":"a","peer":"b","isolated":false}),
                "transport_changed",
            ),
        ] {
            let mut denied = envelope.clone();
            denied[field] = value;
            assert_eq!(
                dispatch(&daemon, denied.to_string().as_bytes()).await,
                Err(reason)
            );
            let mut denied_offers = offers.clone();
            denied_offers[field] = denied[field].clone();
            assert_eq!(
                dispatch(&daemon, denied_offers.to_string().as_bytes()).await,
                Err(reason)
            );
        }
        for request in [
            json!({"action":"receive","id":"id","sha256":object.sha256}),
            json!({"action":"season","files":[],"execute":false}),
        ] {
            let mut denied = envelope.clone();
            denied["request"] = request.clone();
            assert_eq!(
                dispatch(&daemon, denied.to_string().as_bytes()).await,
                Err("invalid_request")
            );
            assert_eq!(
                dispatch(&daemon, request.to_string().as_bytes()).await,
                Err("no_configured_peer")
            );
        }
        assert_eq!(client.health().await.unwrap().bindings, 1);
        let bound = dispatch(&daemon, envelope.to_string().as_bytes())
            .await
            .unwrap();
        assert_eq!(bound["reused"], false);
        envelope["request"] = json!({"action":"inspect", "id":bound["binding"]["id"]});
        let inspect = envelope.to_string();
        let receipt = dispatch(&daemon, inspect.as_bytes()).await.unwrap();
        assert_eq!(receipt["binding"], bound["binding"]);
        assert_eq!(receipt["storage_pool_id"], health.pool_id);
        // A failed login invalidates a previously valid Monarr probe. Existing
        // same-user readers still need to verify their local receipts.
        assert!(daemon.auth.refresh().await.is_err());
        assert_eq!(
            dispatch(&daemon, offers.to_string().as_bytes()).await,
            Err("authentication_required")
        );
        assert_eq!(
            dispatch(&daemon, inspect.as_bytes()).await,
            Err("authentication_required")
        );
        let raw = envelope["request"].to_string();
        assert_eq!(dispatch(&daemon, raw.as_bytes()).await.unwrap(), receipt);
        assert_eq!(client.health().await.unwrap().bindings, 2);
        broker.abort();
    }
}
