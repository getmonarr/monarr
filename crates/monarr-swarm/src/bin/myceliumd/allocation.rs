//! Offline operator only. No signing method is exposed on a control socket.
use crate::{control, issuer::read, local};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::{
    allocation::{funding::Acceptance, Assignments, Review, Trust},
    Policy,
};
use monarr_swarm_crypto::SwarmSigningKey;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

pub(super) mod batch;
pub(super) mod correction;

fn held() -> io::Error {
    io::Error::other("reward authority held")
}

fn scope(dir: &Path) -> io::Result<(std::path::PathBuf, Trust)> {
    guard_legacy_path(dir)?;
    local::check_dir(dir, local::uid()?, false)?;
    let dir = dir.canonicalize()?;
    let trust: Trust = serde_json::from_slice(&read(&dir, "reward-trust.json", 4096)?)?;
    trust.validate().map_err(|_| held())?;
    Ok((dir, trust))
}

fn open(path: &Path) -> io::Result<Connection> {
    journal(path, true)
}

fn journal(path: &Path, writable: bool) -> io::Result<Connection> {
    guard_legacy_path(path)?;
    let mode = if writable {
        local::private_file(path, false)?;
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        local::private_reader(path)?;
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .map_err(|_| held())?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|_| held())?;
    db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")
        .map_err(|_| held())?;
    db.execute_batch(if writable {
        "PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;"
    } else {
        "PRAGMA query_only=ON;"
    })
    .map_err(|_| held())?;
    Ok(db)
}

fn authority_signer(dir: &Path, execute: bool) -> io::Result<Option<SwarmSigningKey>> {
    if !execute {
        return Ok(None);
    }
    SwarmSigningKey::from_pkcs8_der(read(dir, "authority.pk8", 1024)?)
        .map(Some)
        .map_err(|_| held())
}

pub fn fund(dir: &Path, id: &str, execute: bool) -> io::Result<Value> {
    if !control::valid_id(id) {
        return Err(held());
    }
    let (dir, trust) = scope(dir)?;
    let policy: Policy = serde_json::from_slice(&read(&dir, "rewards-policy.json", 16 * 1024)?)
        .map_err(|_| held())?;
    let acceptance: Acceptance =
        serde_json::from_slice(&read(&dir, &format!("acceptance-{id}.json"), 32 * 1024)?)
            .map_err(|_| held())?;
    if acceptance.offer.quote.grant.reservation_id != id {
        return Err(held());
    }
    let name = format!("commitment-{id}.json");
    guard_legacy_path(dir.join(&name))?;
    let mut db = journal(&dir.join("allocations.sqlite"), execute)?;
    let signer = authority_signer(&dir, execute)?;
    let result = trust
        .fund(&mut db, &policy, &acceptance, signer.as_ref())
        .map_err(|_| held())?;
    if execute {
        let commitment = result.commitment.as_ref().ok_or_else(held)?;
        let bytes = serde_json::to_vec(commitment).map_err(|_| held())?;
        write_document(&dir, &name, &bytes, result.replayed)?;
    }
    Ok(json!({
        "ok":true, "preview":!execute, "funded":result.funded,
        "replayed":result.replayed, "rate_mbp_per_hour":result.rate_mbp_per_hour,
        "maximum_mbp":result.maximum_mbp
    }))
}

pub fn funding(dir: &Path) -> io::Result<Value> {
    let (dir, trust) = scope(dir)?;
    let mut db = journal(&dir.join("allocations.sqlite"), false)?;
    let report = trust.funding_statement(&mut db).map_err(|_| held())?;
    Ok(json!({"ok":true, "funding":report}))
}

pub fn close(dir: &Path, id: &str, recovered: bool, execute: bool) -> io::Result<Value> {
    if !control::valid_id(id) {
        return Err(held());
    }
    let (dir, trust) = scope(dir)?;
    let mut db = journal(&dir.join("allocations.sqlite"), execute)?;
    let signer = authority_signer(&dir, execute)?;
    let result = trust
        .close_funding(&mut db, id, recovered, signer.as_ref())
        .map_err(|_| held())?;
    Ok(json!({
        "ok":true, "preview":!execute, "closed":execute || result.replayed,
        "replayed":result.replayed, "cutoff":result.cutoff
    }))
}

pub fn reconcile(dir: &Path, id: &str, execute: bool) -> io::Result<Value> {
    if !control::valid_id(id) {
        return Err(held());
    }
    let (dir, trust) = scope(dir)?;
    let ack: monarr_swarm::rewards::delivery::Acknowledgment =
        serde_json::from_slice(&read(&dir, &format!("ack-{id}.json"), 4096)?)?;
    if ack.id != id {
        return Err(held());
    }
    let mut db = open(&dir.join("allocations.sqlite"))?;
    let replayed = trust
        .reconcile(&mut db, &ack, execute)
        .map_err(io::Error::other)?;
    Ok(
        json!({"ok":true,"preview":!execute,"acknowledged":execute||replayed,"replayed":replayed,
      "amount_mbp":ack.amount_mbp}),
    )
}

pub fn issue_progress(dir: &Path, id: &str, execute: bool) -> io::Result<Value> {
    use sha2::{Digest, Sha256};
    let (dir, trust) = scope(dir)?;
    let policy: Policy = serde_json::from_slice(&read(&dir, "rewards-policy.json", 16 * 1024)?)?;
    let mut db = journal(&dir.join("allocations.sqlite"), false)?;
    let signer = authority_signer(&dir, execute)?;
    let card = trust
        .issue_progress(&mut db, id, &policy, signer.as_ref())
        .map_err(|_| held())?;
    let document = if let Some(card) = card {
        let bytes = serde_json::to_vec(&card)?;
        if bytes.len() > 32 * 1024 {
            return Err(held());
        }
        let name = format!("progress-{}.json", hex::encode(Sha256::digest(&bytes)));
        batch::publish(&dir, &name, &card)?;
        Some(name)
    } else {
        None
    };
    Ok(json!({"ok":true,"preview":!execute,"document":document}))
}

pub fn verify_wallet(dir: &Path, id: &str, hash: &str) -> io::Result<Value> {
    use monarr_swarm::rewards::delivery::WalletReport;
    use sha2::{Digest, Sha256};
    if !control::valid_id(id) || monarr_swarm_crypto::validate_hex32(hash, "report").is_err() {
        return Err(held());
    }
    let (dir, trust) = scope(dir)?;
    let raw = read(&dir, &format!("wallet-audit-{hash}.json"), 4096)?;
    if hex::encode(Sha256::digest(raw.as_slice())) != hash {
        return Err(held());
    }
    let report: WalletReport = serde_json::from_slice(&raw)?;
    let pin = report.card_sha256().map_err(|_| held())?;
    let card = read(&dir, &format!("progress-{pin}.json"), 32 * 1024)?;
    if hex::encode(Sha256::digest(card.as_slice())) != pin {
        return Err(held());
    }
    let policy = serde_json::from_slice(&read(&dir, "rewards-policy.json", 16 * 1024)?)?;
    let mut db = journal(&dir.join("allocations.sqlite"), false)?;
    let totals = trust
        .verify_wallet(
            &mut db,
            id,
            &policy,
            &serde_json::from_slice(&card)?,
            &report,
        )
        .map_err(|_| held())?;
    Ok(json!({"ok":true,"matched":true,"posted":false,"totals":totals}))
}

pub fn service_statement(dir: &Path, id: &str) -> io::Result<Value> {
    let (dir, trust) = scope(dir)?;
    let mut db = journal(&dir.join("allocations.sqlite"), false)?;
    let service = trust.service_statement(&mut db, id).map_err(|_| held())?;
    Ok(json!({"ok":true,"service":service}))
}

pub fn statement(dir: &Path, date: &str, id: Option<&str>) -> io::Result<Value> {
    let day = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map_err(|_| held())?
        .signed_duration_since(chrono::NaiveDate::from_ymd_opt(1970, 1, 1).ok_or_else(held)?)
        .num_days();
    let (dir, trust) = scope(dir)?;
    let mut db = open(&dir.join("allocations.sqlite"))?;
    db.execute_batch("PRAGMA query_only=ON;")
        .map_err(|_| held())?;
    if let Some(id) = id {
        let report = trust
            .edition_statement(&mut db, day, id)
            .map_err(io::Error::other)?;
        return Ok(json!({"ok":true,"date":date,"edition":report}));
    }
    let report = trust.statement(&mut db, day).map_err(io::Error::other)?;
    Ok(json!({"ok":true,"date":date,"statement":report}))
}

pub fn run(dir: &Path, id: Option<&str>, execute: bool) -> io::Result<Value> {
    let (dir, trust) = scope(dir)?;
    let path = dir.join("allocations.sqlite");
    guard_legacy_path(&path)?;
    if id.is_none() {
        if path.try_exists()? {
            return Err(held());
        }
        if !execute {
            return Ok(json!({"ok":true,"preview":true,"initialized":false}));
        }
        File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
    }
    let mut db = open(&path)?;
    let Some(id) = id else {
        trust.initialize(&mut db).map_err(io::Error::other)?;
        File::open(&dir)?.sync_all()?;
        return Ok(json!({"ok":true,"preview":false,"initialized":true}));
    };
    if !control::valid_id(id) {
        return Err(held());
    }
    let policy: Policy = serde_json::from_slice(&read(&dir, "rewards-policy.json", 16 * 1024)?)?;
    let review: Review =
        serde_json::from_slice(&read(&dir, &format!("review-{id}.json"), 96 * 1024)?)?;
    if review.award.id != id {
        return Err(held());
    }
    let output = dir.join(format!("reward-{id}.json"));
    guard_legacy_path(&output)?;
    let assignments: Option<Assignments> = if trust.require_assignments {
        Some(serde_json::from_slice(&read(
            &dir,
            &format!("assignments-{id}.json"),
            72 * 1024,
        )?)?)
    } else {
        None
    };
    let signer = authority_signer(&dir, execute)?;
    let result = trust
        .reserve_with_assignments(
            &mut db,
            &policy,
            &review,
            assignments.as_ref(),
            signer.as_ref(),
        )
        .map_err(io::Error::other)?;
    if let Some(claim) = result.claim {
        // On a lost response the journal can recover the exact signed document.
        // Never truncate an existing or partial output after an interruption.
        let bytes = serde_json::to_vec(&claim)?;
        write_document(&dir, &format!("reward-{id}.json"), &bytes, result.replayed)?;
    }
    Ok(
        json!({"ok":true,"preview":!execute,"reserved":execute || result.replayed,"replayed":result.replayed,"amount_mbp":result.amount_mbp}),
    )
}

pub(super) fn write_document(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    replayed: bool,
) -> io::Result<()> {
    let output = dir.join(name);
    guard_legacy_path(&output)?;
    match File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&output)
    {
        Ok(mut file) => {
            file.write_all(bytes)?;
            file.sync_all()?;
            File::open(dir)?.sync_all()?;
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && replayed => {
            if read(dir, name, 96 * 1024)?.as_slice() != bytes {
                return Err(held());
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}
