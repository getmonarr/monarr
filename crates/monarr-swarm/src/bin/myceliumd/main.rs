//! Standalone Mycelium with local-only control. The browser, CLI and Monarr
//! must never need to open a live profile database.

#[cfg(unix)]
mod allocation;
#[cfg(unix)]
mod auth;
#[cfg(unix)]
mod collection;
#[cfg(unix)]
mod control;
#[cfg(unix)]
mod export;
#[cfg(unix)]
mod issuer;
#[cfg(unix)]
mod journal;
#[cfg(unix)]
mod local;
#[cfg(all(unix, test))]
mod mail_lab;
#[cfg(unix)]
mod pair;
#[cfg(unix)]
mod permit;
#[cfg(unix)]
mod receive;
#[cfg(unix)]
mod responder;
#[cfg(unix)]
mod review;
#[cfg(unix)]
mod rewards;
#[cfg(unix)]
mod season;
#[cfg(all(unix, test))]
mod service_probe;
#[cfg(unix)]
mod ui;
#[cfg(unix)]
mod witness;

#[cfg(unix)]
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> std::process::ExitCode {
    match local::run().await {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::FAILURE,
        Err(e) => {
            eprintln!("myceliumd: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("myceliumd requires a protected local Unix socket on this platform");
    std::process::ExitCode::FAILURE
}
