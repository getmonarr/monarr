//! Offline batch planning and funding. Per-member terms stay in private files.
use super::{authority_signer, held, journal, scope, Trust};
use crate::{control::valid_id, issuer::read};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::allocation::funding::{
    batch::{Plan, Request},
    Acceptance, Commitment,
};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const INPUT_LIMIT: u64 = 512 * 1024;

fn inputs(dir: &Path, id: &str) -> io::Result<(PathBuf, Trust, Request)> {
    if !valid_id(id) {
        return Err(held());
    }
    let (dir, trust) = scope(dir)?;
    let request: Request =
        serde_json::from_slice(&read(&dir, &format!("batch-{id}.json"), INPUT_LIMIT)?)?;
    if request.id != id {
        return Err(held());
    }
    Ok((dir, trust, request))
}

fn summary(plan: &Plan, execute: bool) -> Value {
    json!({
        "ok":true, "preview":!execute, "round":plan.round,
        "requests":plan.quotes.len() + plan.omitted.len(), "funded_offers":plan.quotes.len(),
        "requested_mbp":plan.requested_mbp, "allocated_mbp":plan.allocated_mbp
    })
}

// A crash can interrupt a batch between files. Publish only complete
// documents and accept a retry only if the existing private bytes match.
pub(crate) fn publish(dir: &Path, name: &str, document: &impl serde::Serialize) -> io::Result<()> {
    publish_checked(dir, name, document, || Ok(()))
}

pub(crate) fn publish_checked(
    dir: &Path,
    name: &str,
    document: &impl serde::Serialize,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let output = dir.join(name);
    guard_legacy_path(&output)?;
    let bytes = serde_json::to_vec(document)?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    check()?;
    if let Err(e) = staged.persist_noclobber(&output) {
        if e.error.kind() != io::ErrorKind::AlreadyExists
            || read(dir, name, bytes.len() as u64)?.as_slice() != bytes
        {
            return Err(held());
        }
    }
    File::open(dir)?.sync_all()
}

pub(crate) fn plan(dir: &Path, id: &str, execute: bool) -> io::Result<Value> {
    let (dir, trust, request) = inputs(dir, id)?;
    // Even --execute only publishes the plan. Never load the signing key.
    let mut db = journal(&dir.join("allocations.sqlite"), false)?;
    let plan = trust.plan_batch(&mut db, &request).map_err(|_| held())?;
    if execute {
        publish(&dir, &format!("plan-{id}.json"), &plan)?;
    }
    Ok(summary(&plan, execute))
}

fn commitment_name(slot: &str) -> io::Result<String> {
    if !valid_id(slot) {
        return Err(held());
    }
    Ok(format!("commitment-{slot}.json"))
}

pub(crate) fn fund(dir: &Path, id: &str, execute: bool) -> io::Result<Value> {
    let (dir, trust, request) = inputs(dir, id)?;
    let acceptances: Vec<Acceptance> =
        serde_json::from_slice(&read(&dir, &format!("acceptances-{id}.json"), INPUT_LIMIT)?)?;
    let mut existing = false;
    if execute {
        // Refuse unsafe or conflicting outputs before signing. A previous
        // attempt may already have delivered some of the commitments.
        for acceptance in &acceptances {
            let name = commitment_name(&acceptance.offer.quote.grant.reservation_id)?;
            match read(&dir, &name, 4096) {
                Ok(bytes) => {
                    let prior: Commitment = serde_json::from_slice(&bytes)?;
                    prior
                        .verify(&trust.authority_key, acceptance)
                        .map_err(|_| held())?;
                    existing = true;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    let mut db = journal(&dir.join("allocations.sqlite"), execute)?;
    // Even a genuine prior commitment cannot substitute for the original
    // journal. Never debit a fresh journal to recover an existing file.
    if existing
        && !trust
            .fund_batch(&mut db, &request, &acceptances, None)
            .map_err(|_| held())?
            .replayed
    {
        return Err(held());
    }
    let signer = authority_signer(&dir, execute)?;
    let result = trust
        .fund_batch(&mut db, &request, &acceptances, signer.as_ref())
        .map_err(|_| held())?;
    if execute {
        for (slot, commitment) in &result.commitments {
            publish(&dir, &commitment_name(slot)?, commitment)?;
        }
    }
    let mut reply = summary(&result.plan, execute);
    reply["replayed"] = result.replayed.into();
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt};

    #[tokio::test]
    async fn large_private_plan_replays_only_identical_unaliased_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let name = "plan.json";
        let path = dir.join(name);
        let plan = json!({"synthetic": "a".repeat(128 * 1024)});
        publish(&dir, name, &plan).unwrap();
        let original = path.metadata().unwrap();
        assert_eq!(original.mode() & 0o077, 0);
        publish(&dir, name, &plan).unwrap();
        assert!(publish(&dir, name, &json!({})).is_err());
        assert_eq!(original.ino(), path.metadata().unwrap().ino());
        assert_eq!(fs::read(&path).unwrap(), serde_json::to_vec(&plan).unwrap());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        symlink(&path, dir.join("alias")).unwrap();
        assert!(publish(&dir, "alias", &plan).is_err());
        fs::hard_link(&path, dir.join("link")).unwrap();
        assert!(publish(&dir, name, &plan).is_err());
        fs::write(dir.join(".monarr-storage-pool"), b"reserved").unwrap();
        assert!(publish(&dir, "other", &plan).is_err());
        assert!(!dir.join("other").exists());
    }
}
