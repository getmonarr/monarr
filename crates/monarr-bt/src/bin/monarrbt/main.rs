//! Complete-file MonarrBT owner. Network sessions require explicit activation.
#[cfg(unix)]
mod inspector;
#[cfg(unix)]
mod network;
#[cfg(unix)]
mod pack;
#[cfg(unix)]
mod registry;
#[cfg(unix)]
mod service;
#[cfg(unix)]
mod verified;

#[cfg(unix)]
type Result<T> = std::result::Result<T, &'static str>;

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("MonarrBT requires a verified local Unix socket transport on this platform.");
    std::process::ExitCode::FAILURE
}

#[cfg(unix)]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    use clap::{Parser, Subcommand};
    use service::Request;
    use std::{path::PathBuf, process::ExitCode};

    #[derive(Parser)]
    #[command(
        name = "monarrbt",
        version,
        about = "MonarrBT verified piece service. Networking defaults to off."
    )]
    struct Args {
        #[arg(long, global = true)]
        socket: Option<PathBuf>,
        #[command(subcommand)]
        op: Command,
    }

    #[derive(Subcommand)]
    enum Command {
        /// Serve local verified jobs on a private same-user Unix socket.
        Serve {
            #[arg(long)]
            state: PathBuf,
            #[arg(long)]
            storage: PathBuf,
            #[arg(long)]
            mycelium: Option<PathBuf>,
            /// Approved HTTPS origins without path or credentials. Repeat per tracker.
            #[arg(long = "allow-tracker")]
            origins: Vec<String>,
            /// Isolated synthetic tests only. Require numeric loopback HTTP origins.
            #[arg(long)]
            allow_loopback_fixtures: bool,
            /// Resume opted-in jobs on this boot, respecting saved and new tracker waits.
            #[arg(long)]
            resume_seeding: bool,
        },
        /// Explicitly announce and serve a verified job until unseed or shutdown.
        Seed {
            job: String,
            #[arg(long)]
            tracker: String,
            #[arg(long)]
            listen: std::net::SocketAddr,
            /// Remember this job's activation until unseed. Requires serve --resume-seeding on future starts.
            #[arg(long)]
            resume_on_restart: bool,
        },
        /// Close all TCP peers for this job and send its stopped announce.
        Unseed { job: String },
        /// List isolated read jobs without tracker credentials or private hashes.
        Status,
        /// Inspect the explicitly connected Mycelium service.
        Mycelium,
        /// List the verified bindings the local Mycelium owner exposes.
        Bindings {
            #[arg(long)]
            after: Option<String>,
        },
        /// Verify a bounded byte range served by the paired Mycelium owner.
        MyceliumPiece {
            id: String,
            offset: u64,
            length: u32,
        },
        /// Check all data before enabling reads. Supply real files in torrent order, omitting padding.
        Add {
            job: String,
            metainfo: PathBuf,
            #[arg(required = true)]
            files: Vec<PathBuf>,
        },
        /// Reuse existing broker objects in torrent order without learning their paths.
        AddObjects {
            job: String,
            metainfo: PathBuf,
            #[arg(required = true)]
            objects: Vec<String>,
        },
        /// Reverify a registered v1 or hybrid pack and return its portable layout digest.
        PackProof { job: String },
        /// Verify a piece again and report its length and SHA-256 without exporting media.
        Piece { job: String, index: u32 },
        /// Detach one job and its own references. Never deletes payload.
        Detach { job: String },
        /// Retry recovery of a previously held job.
        Recheck { job: String },
    }
    let args = Args::parse();
    let Some(socket) = args.socket else {
        eprintln!("--socket is required");
        return ExitCode::FAILURE;
    };
    let result = async {
        let request = match args.op {
            Command::Serve {
                state,
                storage,
                mycelium,
                origins,
                allow_loopback_fixtures,
                resume_seeding,
            } => {
                let network = network::Network::new(origins, allow_loopback_fixtures)?;
                return service::run(&state, &socket, storage, mycelium, network, resume_seeding)
                    .await;
            }
            Command::Seed {
                job,
                tracker,
                listen,
                resume_on_restart,
            } => Request::Seed(network::Seed {
                job,
                tracker,
                listen,
                resume_on_restart,
            }),
            Command::Unseed { job } => Request::Unseed { job },
            Command::Status => Request::Status,
            Command::Mycelium => Request::Mycelium,
            Command::Bindings { after } => Request::Bindings { after },
            Command::MyceliumPiece { id, offset, length } => {
                Request::MyceliumPiece { id, offset, length }
            }
            Command::Recheck { job } => Request::Recheck { job },
            Command::PackProof { job } => Request::PackProof { job },
            Command::Add {
                job,
                metainfo,
                files,
            } => Request::Add {
                job,
                metainfo: std::path::absolute(metainfo).map_err(|_| "invalid_path")?,
                files,
            },
            Command::AddObjects {
                job,
                metainfo,
                objects,
            } => Request::AddObjects {
                job,
                metainfo: std::path::absolute(metainfo).map_err(|_| "invalid_path")?,
                objects,
            },
            Command::Piece { job, index } => Request::Piece { job, index },
            Command::Detach { job } => Request::Detach { job },
        };
        let reply = service::query(&socket, &request).await?;
        println!("{reply}");
        if reply["ok"] != true {
            return Err("command_refused");
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("monarrbt: {message}");
            ExitCode::FAILURE
        }
    }
}
