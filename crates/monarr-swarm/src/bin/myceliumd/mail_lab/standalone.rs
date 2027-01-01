//! External loopback providers for a separately launched myceliumd. Only the
//! test driver controls revocation and counters, over inherited pipes.
use super::{matches_member, MailLab};
use crate::{issuer, local};
use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_storage::payload::guard_legacy_path;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env,
    io::{self, BufRead, Read, Write},
};

fn invalid() -> io::Error {
    io::Error::other("invalid standalone mailbox fixture")
}

fn fixture_key(members: &[&str]) -> io::Result<String> {
    if env::var("MYCELIUM_SYNTHETIC_LAB").as_deref() != Ok("1") {
        return Err(invalid());
    }
    let root = env::current_dir()?;
    let owner = local::uid()?;
    guard_legacy_path(&root)?;
    local::check_dir(&root, owner, false)?;
    let mut key = None;
    for (index, member) in members.iter().enumerate() {
        let profile = root.join(member);
        guard_legacy_path(&profile)?;
        local::check_dir(&profile, owner, false)?;
        let trust: Value =
            serde_json::from_slice(&issuer::read(&profile, "capmail-trust.json", 4096)?)
                .map_err(|_| invalid())?;
        let token = issuer::read(&profile, "capmail.token", 513)?;
        let current = trust["server_key"].as_str().ok_or_else(invalid)?;
        if !matches_member(
            index,
            trust["server"].as_str().ok_or_else(invalid)?,
            trust["mailbox"].as_str().ok_or_else(invalid)?,
            std::str::from_utf8(&token).map_err(|_| invalid())?,
        ) || monarr_swarm_crypto::decode_ed25519_pubkey_b64(current).is_err()
            || key.as_deref().is_some_and(|k| k != current)
        {
            return Err(invalid());
        }
        key = Some(current.to_owned());
    }
    key.ok_or_else(invalid)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    index: usize,
    denied: Option<bool>,
}

fn control(labs: Vec<MailLab>) -> io::Result<()> {
    let routes: Vec<_> = labs
        .iter()
        .map(|lab| json!({"address":lab.addr, "tls_root_der":STANDARD.encode(&lab.root_der)}))
        .collect();
    // Separate our first record from the test harness's own progress text.
    let mut stdout = io::stdout();
    writeln!(stdout, "\nmail-lab {}", Value::Array(routes))?;
    stdout.flush()?;
    let mut stdin = io::stdin().lock();
    loop {
        let mut bytes = Vec::new();
        if stdin.by_ref().take(256).read_until(b'\n', &mut bytes)? == 0 {
            return Ok(());
        }
        if bytes.last() != Some(&b'\n') {
            return Err(invalid());
        }
        let command: Command = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let lab = labs.get(command.index).ok_or_else(invalid)?;
        if let Some(denied) = command.denied {
            lab.revoke(command.index, denied);
        }
        writeln!(stdout, "mail-lab {}", lab.report())?;
        stdout.flush()?;
    }
}

async fn run(members: &[&str]) -> io::Result<()> {
    let key = fixture_key(members)?;
    let mut labs = Vec::new();
    for _ in members {
        labs.push(MailLab::start_handoff(key.clone()).await);
    }
    tokio::task::spawn_blocking(move || control(labs))
        .await
        .map_err(|_| invalid())?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires three synthetic profiles and a private test driver on stdin"]
async fn serve() -> io::Result<()> {
    if env::var("MYCELIUM_SERVICE_RECEIVED").as_deref() == Ok("1") {
        // The middle member is also the wallet's original test member 0.
        return run(&[
            "recipient/award-lab/profile",
            "incoming/sender",
            "incoming/recipient",
        ])
        .await;
    }
    run(&["sender", "receiver", "recipient"]).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated award-lab wallet and a private test driver on stdin"]
async fn serve_wallet() -> io::Result<()> {
    if !env::current_dir()?.ends_with("award-lab") {
        return Err(invalid());
    }
    run(&["profile"]).await
}
