//! Local storage owner and inspection CLI. No implicit default data directory.
use clap::{Parser, Subcommand};
use monarr_storage::payload::Client;
use std::io;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "monarr-storaged",
    version,
    about = "Manage one private single-copy payload pool"
)]
struct Args {
    #[arg(long)]
    socket: PathBuf,
    /// Private journal directory outside the pool
    #[arg(long)]
    state: Option<PathBuf>,
    /// Existing payload pool directory
    #[arg(long)]
    root: Option<PathBuf>,
    /// Enable verified acquisitions on a dedicated, isolated payload root
    #[arg(long)]
    allow_writes: bool,
    /// Report launch and pool-open durations to stderr, without paths or identities.
    #[arg(long)]
    startup_timing: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Check the running owner
    Status,
    /// Accept this pool's independently audited v3 protection set and seal it for future restarts
    #[command(name = "seal-v3")]
    SealV3 { pool_id: String },
    /// Verify an existing file in place
    Adopt { owner: String, path: PathBuf },
    /// Add a reader without creating any filesystem name
    Bind { owner: String, object_id: String },
    /// Create only a verified hardlink, with no copy fallback
    Link {
        owner: String,
        object_id: String,
        path: PathBuf,
    },
    /// Recheck a binding
    Inspect { owner: String },
    /// Drop the owner reference. All file names are preserved
    Detach { owner: String },
}

fn main() -> io::Result<()> {
    let entry = std::time::Instant::now();
    // Even --help and --version must work without starting an I/O runtime.
    let args = Args::parse();
    let parse_time = entry.elapsed();
    if args.startup_timing && args.command.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--startup-timing requires service mode",
        ));
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(run(args, entry, parse_time))
}

async fn run(
    args: Args,
    entry: std::time::Instant,
    parse_time: std::time::Duration,
) -> io::Result<()> {
    let client = Client::new(&args.socket);
    let Some(cmd) = args.command else {
        let required = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "--state and --root required to start storage",
            )
        };
        let (state, root) = (
            args.state.ok_or_else(required)?,
            args.root.ok_or_else(required)?,
        );
        #[cfg(unix)]
        return monarr_storage::payload::serve_with_startup(
            &args.socket,
            &state,
            &root,
            args.allow_writes,
            |open_time| {
                if args.startup_timing {
                    use std::io::Write;
                    // Diagnostics must not interrupt service if the log consumer exits.
                    let _ = writeln!(
                        io::stderr(),
                        "{}",
                        serde_json::json!({
                            "event": "storage_listening",
                            "main_to_listen_us": entry.elapsed().as_micros(),
                            "parse_us": parse_time.as_micros(),
                            "store_open_us": open_time.as_micros(),
                        })
                    );
                }
            },
        )
        .await;
        #[cfg(not(unix))]
        {
            let _ = (state, root, entry, parse_time);
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
    };
    let object = match cmd {
        Command::Status => {
            println!("{}", serde_json::to_string(&client.health().await?)?);
            return Ok(());
        }
        Command::SealV3 { pool_id } => {
            println!(
                "{}",
                serde_json::to_string(&client.seal_v3(&pool_id).await?)?
            );
            return Ok(());
        }
        Command::Adopt { owner, path } => client.adopt(&owner, path).await?,
        Command::Bind { owner, object_id } => client.bind(&owner, &object_id).await?,
        Command::Link {
            owner,
            object_id,
            path,
        } => client.link(&owner, &object_id, path).await?,
        Command::Inspect { owner } => client.inspect(&owner).await?,
        Command::Detach { owner } => client.detach(&owner).await?,
    };
    println!("{}", serde_json::to_string(&object)?);
    Ok(())
}
