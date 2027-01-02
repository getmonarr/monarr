//! Standalone reader. Pairing also provisions Monarr's separate installation key.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod cli {
    use clap::{Parser, Subcommand};
    use mycelium_api::{Error, Invitation, Product, Query, Result, MAX_REQUEST};
    use mycelium_client::Client;
    use serde_json::{json, Value};
    use std::io::Read;
    use std::path::PathBuf;

    #[derive(Parser)]
    #[command(
        version,
        about = "Read a paired Mycelium profile and manage private follows"
    )]
    struct Args {
        /// Absolute path to the private installation or operator directory.
        #[arg(long)]
        state: PathBuf,
        /// Explicit reader socket for reads, or the separate follow socket for follows.
        #[arg(long)]
        socket: Option<PathBuf>,
        #[command(subcommand)]
        command: Command,
    }

    #[derive(Subcommand)]
    enum Command {
        /// Create a new key in a new directory. Prints only the public identity.
        Init {
            #[arg(long, default_value = "mycelium")]
            product: Product,
        },
        /// Create a separate operator key for local follow actions.
        InitOperator,
        /// Review a follow delegation on stdin. Confirm with the operator's own key.
        AuthorizeFollows {
            #[arg(long)]
            confirm: Option<String>,
        },
        /// Manage local subscriptions without acquiring or sharing files.
        Follow(mycelium_client::follow::cli::Options),
        /// Inspect a signed invitation on stdin. Compare both challenges before confirming.
        Pair {
            #[arg(long)]
            confirm: Option<String>,
        },
        /// Read the service's independent readiness signals.
        Readiness,
        /// Browse the local active catalog without starting a transfer.
        Releases {
            #[arg(default_value = "")]
            query: String,
            #[arg(long, default_value_t = mycelium_api::DEFAULT_LIMIT)]
            limit: u8,
            #[arg(long)]
            after: Option<String>,
        },
    }

    pub async fn run() -> Result<Value> {
        let args = Args::parse();
        let operator = matches!(args.command, Command::AuthorizeFollows { .. });
        let query = match args.command {
            Command::Init { product } => {
                let client = mycelium_client::init(&args.state, product)?;
                return Ok(json!({"product":product, "client":client}));
            }
            Command::InitOperator => {
                return Ok(json!({"operator":mycelium_client::init_operator(&args.state)?}));
            }
            Command::Follow(options) => {
                let proof = options.sign(Product::Mycelium)?;
                let client = Client::open(&args.state, Product::Mycelium)?;
                let socket = args.socket.ok_or(Error::InvalidRequest)?;
                return serde_json::to_value(client.follow(&socket, proof).await?)
                    .map_err(|_| Error::InvalidOwnerReply);
            }
            Command::Pair { confirm } | Command::AuthorizeFollows { confirm } => {
                let mut bytes = Vec::new();
                std::io::stdin()
                    .take((MAX_REQUEST + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|_| Error::InvalidInvitation)?;
                if bytes.len() > MAX_REQUEST {
                    return Err(Error::InvalidInvitation);
                }
                let offer: Invitation =
                    serde_json::from_slice(&bytes).map_err(|_| Error::InvalidInvitation)?;
                let acceptance = if operator {
                    mycelium_client::authorize_operator(&args.state, &offer, confirm.as_deref())?
                } else {
                    mycelium_client::pair(&args.state, &offer, confirm.as_deref())?
                };
                let grant = &offer.invitation.body;
                let mut result = json!({"challenge": grant.challenge(), "product": grant.product,
                    "id": grant.id, "profile": grant.profile, "pool": grant.pool,
                    "scopes": grant.scopes(), "confirm_by": grant.confirm_by});
                if let Some(key) = &grant.follow_operator {
                    result["operator"] = json!(key);
                    result["client"] = json!(grant.client);
                }
                if grant.product == Product::MonarrWeb {
                    result["web_subject"] = json!(grant.actor);
                    result["client"] = json!(grant.client);
                }
                result[if operator {
                    "operator_proof"
                } else {
                    "acceptance"
                }] = json!(acceptance);
                return Ok(result);
            }
            Command::Readiness => Query::GetReadiness {},
            Command::Releases {
                query,
                limit,
                after,
            } => Query::ListReleases {
                query,
                limit,
                after,
            },
        };
        let socket = args.socket.ok_or(Error::InvalidRequest)?;
        let client = Client::open(&args.state, Product::Mycelium)?;
        serde_json::to_value(client.read(&socket, query).await?)
            .map_err(|_| Error::InvalidOwnerReply)
    }
}

#[cfg(unix)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match cli::run().await {
        Ok(view) => {
            println!("{view}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("mycelium: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("mycelium requires a protected local Unix socket on this platform");
    std::process::ExitCode::FAILURE
}
