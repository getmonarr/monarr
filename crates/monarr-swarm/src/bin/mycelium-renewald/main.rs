//! Deliver one enrolled member's renewals, or run one swarm's independent
//! daily key service. No role reads payloads or mailbox credentials.
#[cfg(unix)]
mod authority;
#[cfg(unix)]
mod collect;
#[cfg(unix)]
mod files;
#[cfg(unix)]
pub(crate) mod rollover;
#[cfg(unix)]
mod service;
#[cfg(all(unix, test))]
mod tests;

#[cfg(unix)]
const EPOCH_LIMIT: usize = 512 * 1024;

#[cfg(unix)]
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> std::process::ExitCode {
    use clap::Parser;
    if service::run(service::Args::parse()).await.is_ok() {
        std::process::ExitCode::SUCCESS
    } else {
        eprintln!("mycelium-renewald could not start or continue serving");
        std::process::ExitCode::FAILURE
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("mycelium-renewald requires a private Unix credential directory");
    std::process::ExitCode::FAILURE
}
