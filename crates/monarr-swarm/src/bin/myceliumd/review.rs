//! Offline issuer review. The evidence and the operator's decision are
//! separate inputs. No member socket or allocation journal is opened here.
use crate::{allocation::write_document, control::valid_id, issuer::read, local};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::{
    allocation::{Assignments, Decision, Review, Trust},
    Check, Policy,
};
use monarr_swarm_crypto::SwarmSigningKey;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use zeroize::Zeroizing;

pub(crate) mod correction;
pub(crate) mod job;
pub(crate) mod offer;
#[cfg(test)]
mod offer_tests;

const REVIEW_LIMIT: u64 = 96 * 1024;
type Bytes = Zeroizing<Vec<u8>>;

fn held() -> io::Error {
    io::Error::other("rescue review held")
}

fn reviewer(dir: &Path) -> io::Result<File> {
    guard_legacy_path(dir)?;
    if !dir.is_absolute() || dir.canonicalize()?.as_os_str() != dir.as_os_str() {
        return Err(held());
    }
    local::check_dir(dir, local::uid()?, false)?;
    let handle = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::DIRECTORY).bits() as _)
        .open(dir)?;
    // Serialize local reviews without creating a lock file, even on preview.
    handle.try_lock().map_err(|_| held())?;
    Ok(handle)
}

fn reviewer_file(name: &str) -> bool {
    if matches!(
        name,
        "reward-trust.json" | "rewards-policy.json" | "issuer.pk8"
    ) {
        return true;
    }
    // An interrupted publication is private recovery state, never a job
    // or an offer. Accept only a known output type with a valid opaque ID.
    if let Some(pending) = name.strip_prefix("pending-") {
        return pending
            .strip_suffix(".json")
            .and_then(|s| s.split_once('-'))
            .is_some_and(|(kind, id)| {
                matches!(kind, "offer" | "nomination" | "job") && valid_id(id)
            });
    }
    if correction::reviewer_file(name) {
        return true;
    }
    name.strip_suffix(".json")
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(kind, id)| {
            matches!(
                kind,
                "decision"
                    | "assignments"
                    | "opening"
                    | "closing"
                    | "review"
                    | "candidate"
                    | "nomination"
                    | "quote"
                    | "offer"
                    | "draft"
                    | "acceptance"
                    | "commitment"
                    | "job"
            ) && valid_id(id)
        })
}

fn check_directory(dir: &Path, handle: &File) -> io::Result<()> {
    guard_legacy_path(dir)?;
    let uid = local::uid()?;
    local::check_dir(dir, uid, false)?;
    let pinned = handle.metadata()?;
    let current = dir.symlink_metadata()?;
    if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino())
        || dir.canonicalize()?.as_os_str() != dir.as_os_str()
    {
        return Err(held());
    }
    // A reviewer can hold several decisions. Reject mixed roles, including
    // authority keys, member profiles, bearer files and allocation journals.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !entry.file_name().to_str().is_some_and(reviewer_file)
            || !meta.is_file()
            || meta.uid() != uid
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
        {
            return Err(held());
        }
    }
    Ok(())
}

#[derive(PartialEq)]
struct Inputs {
    trust: Bytes,
    policy: Bytes,
    decision: Bytes,
    pair: Bytes,
    opening: Bytes,
    closing: Bytes,
    existing: Option<Bytes>,
    key: Option<Bytes>,
}

impl Inputs {
    fn read(dir: &Path, handle: &File, id: &str, execute: bool) -> io::Result<Self> {
        check_directory(dir, handle)?;
        let document = |kind: &str, limit| read(dir, &format!("{kind}-{id}.json"), limit);
        let existing = match dir.join(format!("review-{id}.json")).symlink_metadata() {
            Ok(_) => Some(document("review", REVIEW_LIMIT)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err(held()),
        };
        Ok(Self {
            trust: read(dir, "reward-trust.json", 4096)?,
            policy: read(dir, "rewards-policy.json", 16 * 1024)?,
            decision: document("decision", 16 * 1024)?,
            pair: document("assignments", 72 * 1024)?,
            opening: document("opening", REVIEW_LIMIT)?,
            closing: document("closing", REVIEW_LIMIT)?,
            existing,
            key: execute.then(|| read(dir, "issuer.pk8", 1024)).transpose()?,
        })
    }
}

pub fn run(dir: &Path, id: &str, execute: bool) -> io::Result<Value> {
    if !valid_id(id) {
        return Err(held());
    }
    let handle = reviewer(dir)?;
    let inputs = Inputs::read(dir, &handle, id, execute)?;
    let trust: Trust = serde_json::from_slice(&inputs.trust)?;
    let policy: Policy = serde_json::from_slice(&inputs.policy)?;
    let decision: Decision = serde_json::from_slice(&inputs.decision)?;
    let pair: Assignments = serde_json::from_slice(&inputs.pair)?;
    let opening: Check = serde_json::from_slice(&inputs.opening)?;
    let closing: Check = serde_json::from_slice(&inputs.closing)?;
    if decision.id != id || decision.authorized_mbp < 0 || decision.prior_service_seconds < 0 {
        return Err(held());
    }
    if let Some(raw) = &inputs.existing {
        let review: Review = serde_json::from_slice(raw)?;
        if serde_json::to_vec(&review)? != raw.as_slice() {
            return Err(held());
        }
        trust
            .verify_review(&policy, &decision, &pair, &opening, &closing, &review)
            .map_err(|_| held())?;
    }
    let signer = inputs
        .key
        .clone()
        .map(SwarmSigningKey::from_pkcs8_der)
        .transpose()
        .map_err(|_| held())?;
    // Re-read raw documents and the signer before signing and again before
    // release. Operator changes invalidate this attempt, including a retry.
    let unchanged = || {
        if Inputs::read(dir, &handle, id, execute)? != inputs {
            return Err(held());
        }
        Ok(())
    };
    if execute {
        unchanged()?;
    }
    let prepared = trust
        .prepare_review(
            &policy,
            &decision,
            &pair,
            &opening,
            &closing,
            signer.as_ref(),
        )
        .map_err(|_| held())?;
    unchanged()?;
    match (execute, prepared) {
        (true, Some(review)) => {
            let bytes = serde_json::to_vec(&review)?;
            if bytes.len() as u64 > REVIEW_LIMIT {
                return Err(held());
            }
            write_document(
                dir,
                &format!("review-{id}.json"),
                &bytes,
                inputs.existing.is_some(),
            )?;
        }
        (false, None) => {}
        _ => return Err(held()),
    }
    Ok(json!({"ok":true, "preview":!execute, "signed":execute,
        "amount_mbp":decision.authorized_mbp}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn directory() -> (tempfile::TempDir, std::path::PathBuf) {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().canonicalize().unwrap().join("reviewer");
        local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
        (parent, dir)
    }

    #[tokio::test]
    async fn private_inputs_preview_needs_no_key_and_rejects_mixed_roles() {
        let (_temp, dir) = directory();
        let id = "ab".repeat(16);
        for name in ["reward-trust.json", "rewards-policy.json"] {
            write_document(&dir, name, b"{}", false).unwrap();
        }
        for kind in ["decision", "assignments", "opening", "closing"] {
            write_document(&dir, &format!("{kind}-{id}.json"), b"{}", false).unwrap();
        }
        let handle = reviewer(&dir).unwrap();
        let preview = Inputs::read(&dir, &handle, &id, false).unwrap();
        assert!(preview.key.is_none() && preview.existing.is_none());
        assert!(Inputs::read(&dir, &handle, &id, true).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 6);
        for bad in [
            "authority.pk8",
            "allocations.sqlite",
            "bindings.db",
            "capmail.token",
        ] {
            write_document(&dir, bad, b"private", false).unwrap();
            assert!(check_directory(&dir, &handle).is_err());
            fs::remove_file(dir.join(bad)).unwrap();
        }
        fs::hard_link(dir.join("reward-trust.json"), dir.join("issuer.pk8")).unwrap();
        assert!(Inputs::read(&dir, &handle, &id, false).is_err());
    }

    #[tokio::test]
    async fn reviewer_rejects_aliases_swapped_directory_and_storage_pool() {
        let (_temp, dir) = directory();
        let alias = dir.with_file_name("alias");
        symlink(&dir, &alias).unwrap();
        assert!(reviewer(&alias).is_err());
        assert!(reviewer(&dir.join("../reviewer")).is_err());
        let handle = reviewer(&dir).unwrap();
        symlink(dir.join("missing"), dir.join("issuer.pk8")).unwrap();
        assert!(check_directory(&dir, &handle).is_err());
        fs::rename(&dir, dir.with_file_name("previous")).unwrap();
        local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
        assert!(check_directory(&dir, &handle).is_err());
        fs::write(dir.join(".monarr-storage-pool"), b"reserved").unwrap();
        assert!(reviewer(&dir).is_err());
    }
}
