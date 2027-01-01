//! The reviewer has only the independently delivered original claim,
//! recipient acknowledgment, decision and (for appeals) earlier reversal.
//! A review never opens either the allocation or wallet database.
use super::{
    check_directory, held, read, reviewer, valid_id, write_document, Bytes, Trust, REVIEW_LIMIT,
};
use monarr_swarm::rewards::{
    correction::{Action, Decision, Order, Review},
    delivery::Acknowledgment,
    Claim,
};
use monarr_swarm_crypto::SwarmSigningKey;
use serde_json::{json, Value};
use std::fs::File;
use std::io;
use std::path::Path;

pub(super) fn reviewer_file(name: &str) -> bool {
    name.strip_suffix(".json")
        .and_then(|s| s.rsplit_once('-'))
        .is_some_and(|(kind, id)| {
            valid_id(id)
                && matches!(
                    kind,
                    "reward"
                        | "ack"
                        | "correction-reverse"
                        | "correction-decision-reverse"
                        | "correction-decision-restore"
                        | "correction-review-reverse"
                        | "correction-review-restore"
                )
        })
}

#[derive(PartialEq)]
struct Inputs {
    trust: Bytes,
    claim: Bytes,
    ack: Bytes,
    decision: Bytes,
    previous: Option<Bytes>,
    existing: Option<Bytes>,
    key: Option<Bytes>,
}

impl Inputs {
    fn read(
        dir: &Path,
        handle: &File,
        id: &str,
        action: Action,
        execute: bool,
    ) -> io::Result<Self> {
        check_directory(dir, handle)?;
        let label = action.as_str();
        let name = format!("correction-review-{label}-{id}.json");
        let existing = match dir.join(&name).symlink_metadata() {
            Ok(_) => Some(read(dir, &name, 16 * 1024)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err(held()),
        };
        Ok(Self {
            trust: read(dir, "reward-trust.json", 4096)?,
            claim: read(dir, &format!("reward-{id}.json"), REVIEW_LIMIT)?,
            ack: read(dir, &format!("ack-{id}.json"), 4096)?,
            decision: read(dir, &format!("correction-decision-{label}-{id}.json"), 4096)?,
            previous: (action == Action::Restore)
                .then(|| read(dir, &format!("correction-reverse-{id}.json"), 16 * 1024))
                .transpose()?,
            existing,
            key: execute.then(|| read(dir, "issuer.pk8", 1024)).transpose()?,
        })
    }
}

pub fn run(dir: &Path, id: &str, action: Action, execute: bool) -> io::Result<Value> {
    if !valid_id(id) {
        return Err(held());
    }
    let handle = reviewer(dir)?;
    let inputs = Inputs::read(dir, &handle, id, action, execute)?;
    let trust: Trust = serde_json::from_slice(&inputs.trust)?;
    let claim: Claim = serde_json::from_slice(&inputs.claim)?;
    let ack: Acknowledgment = serde_json::from_slice(&inputs.ack)?;
    let decision: Decision = serde_json::from_slice(&inputs.decision)?;
    if decision.id != id || decision.action != action || claim.award.id != id || ack.id != id {
        return Err(held());
    }
    let earlier: Option<Order> = inputs
        .previous
        .as_ref()
        .map(|bytes| serde_json::from_slice(bytes))
        .transpose()?;
    if let Some(raw) = &inputs.existing {
        let review: Review = serde_json::from_slice(raw)?;
        if serde_json::to_vec(&review)? != raw.as_slice() {
            return Err(held());
        }
        trust
            .verify_correction_review(&claim, &ack, &decision, earlier.as_ref(), &review)
            .map_err(|_| held())?;
    }
    let signer = inputs
        .key
        .clone()
        .map(SwarmSigningKey::from_pkcs8_der)
        .transpose()
        .map_err(|_| held())?;
    let unchanged = || {
        if Inputs::read(dir, &handle, id, action, execute)? != inputs {
            return Err(held());
        }
        Ok(())
    };
    if execute {
        unchanged()?;
    }
    let signed = trust
        .review_correction(&claim, &ack, &decision, earlier.as_ref(), signer.as_ref())
        .map_err(|_| held())?;
    unchanged()?;
    let replayed = inputs.existing.is_some();
    match (signed, execute) {
        (Some(review), true) => {
            let name = format!("correction-review-{}-{id}.json", action.as_str());
            write_document(dir, &name, &serde_json::to_vec(&review)?, replayed)?;
        }
        (None, false) => {}
        _ => return Err(held()),
    }
    Ok(
        json!({"ok":true,"id":id,"action":action,"amount_mbp":ack.amount_mbp,
        "preview":!execute,"replayed":replayed}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn review_inputs_are_separate_and_require_the_prior_order_only_for_restore() {
        let parent = tempfile::TempDir::new().unwrap();
        let dir = parent.path().canonicalize().unwrap().join("corrections");
        crate::local::check_dir(&dir, crate::local::uid().unwrap(), true).unwrap();
        let id = "ab".repeat(16);
        let handle = reviewer(&dir).unwrap();
        write_document(&dir, "reward-trust.json", b"{}", false).unwrap();
        for kind in [
            "reward",
            "ack",
            "correction-decision-reverse",
            "correction-decision-restore",
        ] {
            write_document(&dir, &format!("{kind}-{id}.json"), b"{}", false).unwrap();
        }
        let preview = |action| Inputs::read(&dir, &handle, &id, action, false);
        let inputs = preview(Action::Reverse).unwrap();
        assert!(inputs.key.is_none() && inputs.previous.is_none());
        assert!(Inputs::read(&dir, &handle, &id, Action::Reverse, true).is_err());
        assert!(preview(Action::Restore).is_err());
        write_document(&dir, &format!("correction-reverse-{id}.json"), b"{}", false).unwrap();
        assert!(preview(Action::Restore).unwrap().previous.is_some());
        // A receiving wallet's private result does not belong to the reviewer.
        write_document(
            &dir,
            &format!("correction-ack-reverse-{id}.json"),
            b"{}",
            false,
        )
        .unwrap();
        assert!(preview(Action::Reverse).is_err());
        assert!(!reviewer_file("correction-review-restore-../other.json"));
    }
}
