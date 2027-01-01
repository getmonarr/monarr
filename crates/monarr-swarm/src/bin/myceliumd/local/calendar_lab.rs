//! One ignored test per process. Exercise the normal service timers with
//! synthetic profiles, loopback TLS authorities and a local CAPMail provider.
#[cfg(not(test))]
compile_error!("the calendar rehearsal belongs in the test binary only");

use super::{check_dir, guard_legacy_path, run_with, uid, Args};
use crate::{
    issuer::read,
    mail_lab::{matches_member, MailLab},
    pair::Pair,
};
use clap::Parser;
use monarr_core::SecretString;
use monarr_swarm::capmail_bridge::verify_mailbox_access_with_builder;
use serde_json::Value;
use std::{
    env,
    fs::{self, File},
    io::{self, Write},
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

struct Fixture {
    root: PathBuf,
    role: &'static str,
    index: usize,
    key: String,
    mail: MailLab,
    observe_block: bool,
}

// The daemon schedules probes in spawned tasks. A process-scoped provider
// covers those tasks too and cannot be replaced midway through a run.
static FIXTURE: OnceLock<Fixture> = OnceLock::new();

fn invalid() -> io::Error {
    io::Error::other("invalid isolated timer fixture")
}

fn present(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn loopback(value: &str) -> io::Result<SocketAddrV4> {
    let address = value.parse::<SocketAddrV4>().map_err(|_| invalid())?;
    if *address.ip() != Ipv4Addr::LOCALHOST || address.port() == 0 || address.to_string() != value {
        return Err(invalid());
    }
    Ok(address)
}

impl Fixture {
    fn report(&self) -> io::Result<()> {
        check_dir(&self.root, uid()?, false)?;
        let output = self.root.join(format!("{}.mail.json", self.role));
        guard_legacy_path(&output)?;
        if present(&output)? {
            let m = output.symlink_metadata()?;
            if !m.is_file() || m.uid() != uid()? || m.nlink() != 1 || m.mode() & 0o077 != 0 {
                return Err(invalid());
            }
        }
        let mut pending = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(&mut pending, &self.mail.report())?;
        pending.as_file().sync_all()?;
        pending.persist(output).map_err(|e| e.error)?;
        File::open(&self.root)?.sync_all()
    }
}

// Only the test-specific TLS root and name resolution differ. Never send
// a real credential or attempt external mail if the fixture is inconsistent.
pub(crate) async fn probe(
    server: &str,
    key: &str,
    mailbox: &str,
    bearer: &SecretString,
) -> Option<crate::journal::Result<()>> {
    const DENIED: &str = "capmail_access_denied";
    let Some(lab) = FIXTURE.get() else {
        return env::var_os("MYCELIUM_TIMER_ROLE")
            .or_else(|| env::var_os("MYCELIUM_HANDOFF_ROLE"))
            .map(|_| Err(DENIED));
    };
    let allowed =
        key == lab.key && matches_member(lab.index, server, mailbox, bearer.expose_secret());
    let passed = if allowed {
        let denied = present(&lab.root.join(format!("{}.deny", lab.role))).unwrap_or(true);
        lab.mail.revoke(lab.index, denied);
        verify_mailbox_access_with_builder(server, key, mailbox, bearer, lab.mail.builder())
            .await
            .is_ok()
    } else {
        false
    };
    Some((lab.report().is_ok() && passed).then_some(()).ok_or(DENIED))
}

fn mark(path: &Path) -> io::Result<()> {
    guard_legacy_path(path)?;
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(b"1")?;
    file.sync_all()
}

// The observer is already part of the test-only mutual TLS transport. Arm
// it only for the receiver's first block, before any destination write.
pub(super) fn install_observer(pair: Option<&Pair>) -> io::Result<()> {
    let Some(lab) = FIXTURE.get() else {
        return Ok(());
    };
    let go = lab.root.join("resume.go");
    if !lab.observe_block || present(&go)? {
        return Ok(());
    }
    let pair = pair.ok_or_else(invalid)?;
    let (signal, mut blocks) = tokio::sync::mpsc::channel(1);
    pair.block_observer.set(signal).map_err(|_| invalid())?;
    tokio::spawn(async move {
        let Some((offset, resume)) = blocks.recv().await else {
            return;
        };
        assert_eq!(offset, 0);
        mark(&lab.root.join("resume.ready")).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while !present(&go).unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timer fixture did not acknowledge the first block");
        mark(&lab.root.join("resume.released")).unwrap();
        drop(blocks);
        let _ = resume.send(());
    });
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a private timer rehearsal and a dedicated process per synthetic profile"]
async fn serve() -> io::Result<()> {
    if env::var("MYCELIUM_SYNTHETIC_LAB").as_deref() != Ok("1") {
        return Err(invalid());
    }
    let handoff = env::var_os("MYCELIUM_HANDOFF_ROLE").is_some();
    let (role, other, index, exporting) = if handoff {
        if env::var_os("MYCELIUM_TIMER_ROLE").is_some() {
            return Err(invalid());
        }
        match env::var("MYCELIUM_HANDOFF_ROLE").as_deref() {
            Ok("sender") => ("sender", "receiver", 0, true),
            Ok("receiver") => ("receiver", "sender", 1, false),
            Ok("relay") => ("relay", "recipient", 1, true),
            Ok("recipient") => ("recipient", "relay", 2, false),
            _ => return Err(invalid()),
        }
    } else {
        match env::var("MYCELIUM_TIMER_ROLE").as_deref() {
            Ok("sender") => ("sender", "receiver", 0, true),
            Ok("receiver") => ("receiver", "sender", 1, false),
            _ => return Err(invalid()),
        }
    };
    let root = env::current_dir()?;
    let member = if role == "relay" { "receiver" } else { role };
    let profile = root.join(member);
    let identity = root.join(format!("{role}-transport"));
    let peer = root.join(format!("{other}-transport"));
    let storage = root.join(format!("{member}-store"));
    for path in [&root, &profile, &identity, &peer, &storage] {
        guard_legacy_path(path)?;
        check_dir(path, uid()?, false)?;
        if path.canonicalize()?.as_os_str() != path.as_os_str() {
            return Err(invalid());
        }
    }
    let trust: Value = serde_json::from_slice(&read(&profile, "capmail-trust.json", 4096)?)
        .map_err(|_| invalid())?;
    let token = read(&profile, "capmail.token", 513)?;
    if !matches_member(
        index,
        trust["server"].as_str().ok_or_else(invalid)?,
        trust["mailbox"].as_str().ok_or_else(invalid)?,
        std::str::from_utf8(&token).map_err(|_| invalid())?.trim(),
    ) {
        return Err(invalid());
    }
    drop(token);
    let key = trust["server_key"].as_str().ok_or_else(invalid)?.to_owned();
    let renew = !handoff
        || (env::var("MYCELIUM_HANDOFF_RENEW").as_deref() == Ok("1")
            && (member == "receiver"
                || (member == "recipient"
                    && env::var("MYCELIUM_HANDOFF_MIDNIGHT").as_deref() == Ok("1"))));
    if !renew {
        // Outside the rotating receiver, all approvals are offline.
        if present(&profile.join("renewal.json"))? || present(&profile.join("renewal-active.json"))?
        {
            return Err(invalid());
        }
    } else {
        // Keep renewal on the ordinary pinned client and require the isolated
        // coordinator and profile issuer before running any scheduler pass.
        let endpoints: Value = serde_json::from_slice(&read(&profile, "renewal.json", 65536)?)
            .map_err(|_| invalid())?;
        for (name, route) in [("coordinator", "/renew"), ("issuer", "/profile")] {
            let address = endpoints[name]["url"]
                .as_str()
                .and_then(|s| s.strip_prefix("https://"))
                .and_then(|s| s.strip_suffix(route))
                .ok_or_else(invalid)?;
            loopback(address)?;
        }
    }
    let (option, address) = if exporting {
        ("--tls-listen", "127.0.0.1:0".to_owned())
    } else {
        let source = env::var("MYCELIUM_TIMER_SOURCE").map_err(|_| invalid())?;
        ("--tls-peer", loopback(&source)?.to_string())
    };
    let mut args = vec![
        PathBuf::from("myceliumd"),
        "--socket".into(),
        profile.join("m"),
        "serve".into(),
        "--profile".into(),
        profile,
        "--storage-socket".into(),
        storage.join("s"),
        "--capmail".into(),
        "--tls-identity".into(),
        identity,
        "--tls-peer-cert".into(),
        peer.join("cert.der"),
        option.into(),
        address.into(),
    ];
    if renew {
        args.push("--auto-renew".into());
    }
    if role == "relay" {
        args.push("--handoff".into());
    }
    let args = Args::try_parse_from(args).map_err(|_| invalid())?;
    let mail = if handoff {
        MailLab::start_handoff(key.clone()).await
    } else {
        MailLab::start(key.clone()).await
    };
    FIXTURE
        .set(Fixture {
            root,
            role,
            index,
            key,
            mail,
            observe_block: !handoff && role == "receiver",
        })
        .map_err(|_| invalid())?;
    run_with(args).await?.then_some(()).ok_or_else(invalid)
}
