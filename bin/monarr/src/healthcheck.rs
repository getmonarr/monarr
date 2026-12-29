//! Container readiness probe. Avoid loading the daemon config, vault or database.
use anyhow::{ensure, Result};
use std::time::Duration;

pub(crate) fn run() -> Result<()> {
    let bind = std::env::var("MONARR_BIND").unwrap_or_default();
    let port = bind
        .rsplit_once(':')
        .map(|(_, port)| port)
        .filter(|port| !port.is_empty())
        .unwrap_or("8787")
        .parse::<u16>()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(check(port))
}

async fn check(port: u16) -> Result<()> {
    let status = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?
        .get(format!("http://127.0.0.1:{port}/readyz"))
        .send()
        .await?
        .status();
    ensure!(status.is_success(), "readiness probe returned {status}");
    Ok(())
}
