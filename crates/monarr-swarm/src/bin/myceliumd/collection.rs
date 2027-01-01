//! Private evidence intake. No issuer key, wallet or payment authority.
//! Offline by default. Explicit retrieval uses dedicated transport credentials.
//! It pairs the issuer's archived assignments with the witnesses' verbatim
//! checks and receipts, ready for independent review.
pub(crate) mod delivery;

use crate::{allocation::write_document, control::valid_id, issuer::read, witness::files};
use monarr_swarm::rewards::{
    allocation::{Assignments, Boundary, Trust},
    assignment::Job,
    Check, Policy,
};
use monarr_swarm_crypto::{canonical_json_bytes, SigEnvelope, MAX_ENVELOPE_BYTES};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;
use zeroize::Zeroizing;

const CHECK_LIMIT: u64 = 96 * 1024;
const PAIR_LIMIT: u64 = 72 * 1024;
type Bytes = Zeroizing<Vec<u8>>;

fn held() -> io::Error {
    io::Error::other("rescue collection held")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    // Subsequent awards can have their own ID within the original reservation.
    reservation_id: Option<String>,
    opening: Job,
    closing: Job,
}

// Keep an exclusive lock on the directory inode (including on preview).
// No persistent lock file. Pin the operator inputs before waiting and each
// response as soon as it arrives. Only a genuinely absent response can wait.
struct Inbox {
    dir: PathBuf,
    lock: File,
    inputs: BTreeMap<String, Bytes>,
}

impl Inbox {
    fn open(dir: &Path) -> io::Result<Self> {
        let dir = files::directory(dir)?;
        let lock = File::options()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::DIRECTORY).bits() as _,
            )
            .open(&dir)?;
        lock.try_lock().map_err(|_| held())?;
        let inbox = Self {
            dir,
            lock,
            inputs: BTreeMap::new(),
        };
        inbox.current()?;
        Ok(inbox)
    }

    fn current(&self) -> io::Result<()> {
        files::directory(&self.dir)?;
        let a = self.lock.metadata()?;
        let b = self.dir.symlink_metadata()?;
        if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
            return Err(held());
        }
        Ok(())
    }

    fn pin(&mut self, name: &str, limit: u64) -> io::Result<&[u8]> {
        let bytes = read(&self.dir, name, limit)?;
        if self.inputs.get(name).is_some_and(|prior| *prior != bytes) {
            return Err(held());
        }
        Ok(self.inputs.entry(name.to_owned()).or_insert(bytes))
    }

    fn sample(&mut self, name: &str, limit: u64) -> io::Result<bool> {
        match self.dir.join(name).symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !self.inputs.contains_key(name) => {
                Ok(false)
            }
            Err(_) => Err(held()),
            Ok(_) => self.pin(name, limit).map(|_| true),
        }
    }

    fn unchanged(&self) -> io::Result<()> {
        self.current()?;
        for (name, prior) in &self.inputs {
            if read(&self.dir, name, prior.len() as u64)? != *prior {
                return Err(held());
            }
        }
        Ok(())
    }

    // One interval per private inbox. Never accept role secrets, wallets or
    // extra job files as part of the evidence handoff.
    fn layout(&self, output: &str, stage: Option<&Path>) -> io::Result<()> {
        self.unchanged()?;
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let name = path.file_name().and_then(|v| v.to_str()).ok_or_else(held)?;
            if self.inputs.contains_key(name) || stage == Some(path.as_path()) {
                continue;
            }
            if name != output || stage.is_some() {
                return Err(held());
            }
        }
        Ok(())
    }

    async fn gather(&mut self, ids: [&str; 2], until: Option<Instant>) -> io::Result<()> {
        loop {
            self.unchanged()?;
            let mut ready = true;
            for id in ids {
                ready &= self.sample(&format!("receipt-{id}.json"), MAX_ENVELOPE_BYTES as u64)?;
                ready &= self.sample(&format!("check-{id}.json"), CHECK_LIMIT)?;
            }
            if until.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(held());
            }
            if ready {
                return Ok(());
            }
            let deadline = until.ok_or_else(held)?;
            tokio::time::sleep_until(deadline.min(Instant::now() + Duration::from_millis(100)))
                .await;
        }
    }

    fn boundary(&self, job: Job) -> io::Result<(Boundary, Check)> {
        let id = &job.payload.id;
        let raw = self
            .inputs
            .get(&format!("check-{id}.json"))
            .ok_or_else(held)?;
        let seal = self
            .inputs
            .get(&format!("receipt-{id}.json"))
            .ok_or_else(held)?;
        decode(job, raw, seal)
    }
}

fn decode(job: Job, raw: &[u8], seal: &[u8]) -> io::Result<(Boundary, Check)> {
    let check: Check = serde_json::from_slice(raw)?;
    let receipt = SigEnvelope::from_bounded_json(seal).map_err(|_| held())?;
    // Never launder a changed byte stream through reserialization.
    if canonical_json_bytes(&check).map_err(|_| held())? != raw
        || receipt.to_bounded_json().map_err(|_| held())? != seal
    {
        return Err(held());
    }
    Ok((Boundary { job, receipt }, check))
}

struct Evidence {
    name: String,
    items: [(String, Vec<u8>); 3],
}

impl Evidence {
    fn verify(&self, dir: &Path) -> io::Result<()> {
        files::directory(dir)?;
        let mut count = 0;
        for entry in fs::read_dir(dir)? {
            // Some supported filesystems accept differently cased lookups.
            // A transfer to a case-sensitive reviewer must still work.
            let actual = entry?.file_name();
            if !self.items.iter().any(|(name, _)| actual == name.as_str()) {
                return Err(held());
            }
            count += 1;
        }
        if count != self.items.len() {
            return Err(held());
        }
        for (name, bytes) in &self.items {
            if read(dir, name, bytes.len() as u64)?.as_slice() != bytes {
                return Err(held());
            }
        }
        Ok(())
    }

    fn publish(&self, inbox: &Inbox, execute: bool) -> io::Result<bool> {
        inbox.layout(&self.name, None)?;
        let output = inbox.dir.join(&self.name);
        match output.symlink_metadata() {
            Ok(_) => {
                self.verify(&output)?;
                inbox.layout(&self.name, None)?;
                if execute {
                    inbox.lock.sync_all()?;
                }
                return Ok(execute);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(held()),
        }
        if !execute {
            return Ok(false);
        }
        // Only signed metadata goes into this directory. The reviewer either
        // sees a complete fsynced trio or no published result at all.
        let stage = tempfile::Builder::new()
            .prefix(".collect-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&inbox.dir)?;
        for (name, bytes) in &self.items {
            write_document(stage.path(), name, bytes, false)?;
        }
        self.verify(stage.path())?;
        inbox.layout(&self.name, Some(stage.path()))?;
        publish_directory(&inbox.lock, stage.path(), &self.name)?;
        let _ = stage.keep();
        inbox.lock.sync_all()?;
        self.verify(&output)?;
        inbox.layout(&self.name, None)?;
        Ok(false)
    }
}

fn publish_directory(lock: &File, stage: &Path, name: &str) -> io::Result<()> {
    files::publish_new(lock, stage.file_name().ok_or_else(held)?, lock, name)
}

pub async fn run(
    dir: &Path,
    id: &str,
    execute: bool,
    wait_seconds: Option<u64>,
    fetch_from: Option<&Path>,
) -> io::Result<Value> {
    if !valid_id(id)
        || (fetch_from.is_some() && (!execute || wait_seconds.is_some()))
        || wait_seconds.is_some_and(|s| !execute || !(1..=300).contains(&s))
    {
        return Err(held());
    }
    let until = wait_seconds.map(|s| Instant::now() + Duration::from_secs(s));
    let mut inbox = Inbox::open(dir)?;
    let trust: Trust = serde_json::from_slice(inbox.pin("reward-trust.json", 4096)?)?;
    trust.validate().map_err(|_| held())?;
    if !trust.require_assignments || !trust.require_bound_review {
        return Err(held());
    }
    let policy: Policy = serde_json::from_slice(inbox.pin("rewards-policy.json", 16 * 1024)?)?;
    let jobs: Archive =
        serde_json::from_slice(inbox.pin(&format!("collection-{id}.json"), PAIR_LIMIT)?)?;
    let reservation = jobs.reservation_id.as_deref().unwrap_or(id);
    trust
        .verify_archive(&policy, reservation, &jobs.opening, &jobs.closing)
        .map_err(|_| held())?;
    let ids = [
        jobs.opening.payload.id.as_str(),
        jobs.closing.payload.id.as_str(),
    ];
    let name = format!("evidence-{id}");
    let routes = if let Some(dir) = fetch_from {
        // Reject mixed local/network evidence and unrelated files before
        // making any connection. The operator supplies endpoints separately.
        inbox.layout(&name, None)?;
        Some(delivery::Routes::open(dir, &inbox.dir, ids)?)
    } else {
        inbox.gather(ids, until).await?;
        None
    };
    let received = match &routes {
        Some(routes) => Some(routes.fetch().await?),
        None => None,
    };
    let [(a, opening), (b, closing)] = if let Some([first, last]) = &received {
        [first.decode(jobs.opening)?, last.decode(jobs.closing)?]
    } else {
        [inbox.boundary(jobs.opening)?, inbox.boundary(jobs.closing)?]
    };
    let pair = Assignments {
        opening: a,
        closing: b,
    };
    trust
        .verify_collection(&policy, reservation, &pair, &opening, &closing)
        .map_err(|_| held())?;
    let pair_bytes = canonical_json_bytes(&pair).map_err(|_| held())?;
    if pair_bytes.len() as u64 > PAIR_LIMIT {
        return Err(held());
    }
    let evidence = Evidence {
        name,
        items: [
            (
                format!("opening-{id}.json"),
                canonical_json_bytes(&opening).map_err(|_| held())?,
            ),
            (
                format!("closing-{id}.json"),
                canonical_json_bytes(&closing).map_err(|_| held())?,
            ),
            (format!("assignments-{id}.json"), pair_bytes),
        ],
    };
    if let Some(routes) = &routes {
        routes.unchanged()?;
    }
    let replayed = evidence.publish(&inbox, execute)?;
    let mut result = json!({
        "ok":true, "preview":!execute, "collected":execute, "replayed":replayed,
        "observed_seconds":closing.observation.at-opening.observation.at
    });
    if let Some([first, last]) = received {
        // An interrupted acknowledgment is recoverable. Only acknowledge
        // after verifying and syncing the complete pair, including on retry.
        routes.as_ref().ok_or_else(held)?.unchanged()?;
        tokio::try_join!(first.confirm(), last.confirm())?;
        result["fetched"] = json!(2);
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
