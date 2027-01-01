//! Offline settlement authority. Read only the original allocation journal
//! and the matching signed review or wallet confirmation.
use super::{authority_signer, control, held, journal, read, scope, write_document};
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::correction::{Action, Confirmation, Review};
use serde_json::{json, Value};
use std::io;
use std::path::Path;

pub fn order(dir: &Path, id: &str, action: Action, execute: bool) -> io::Result<Value> {
    if !control::valid_id(id) {
        return Err(held());
    }
    let (dir, trust) = scope(dir)?;
    let label = action.as_str();
    let review: Review = serde_json::from_slice(&read(
        &dir,
        &format!("correction-review-{label}-{id}.json"),
        16 * 1024,
    )?)?;
    if review.decision.id != id || review.decision.action != action {
        return Err(held());
    }
    let output = format!("correction-{label}-{id}.json");
    guard_legacy_path(dir.join(&output))?;
    let mut db = journal(&dir.join("allocations.sqlite"), execute)?;
    let signer = authority_signer(&dir, execute)?;
    let (replayed, order) = trust
        .order_correction(&mut db, &review, signer.as_ref())
        .map_err(|_| held())?;
    if execute {
        // The signed order is already durable in the authority journal.
        // On a retry recover the exact original bytes, never reprice.
        let bytes = serde_json::to_vec(&order.ok_or_else(held)?)?;
        write_document(&dir, &output, &bytes, replayed)?;
    }
    Ok(
        json!({"ok":true,"id":id,"action":action,"amount_mbp":review.ack.amount_mbp,
        "preview":!execute,"replayed":replayed}),
    )
}

pub fn reconcile(dir: &Path, id: &str, action: Action, execute: bool) -> io::Result<Value> {
    if !control::valid_id(id) {
        return Err(held());
    }
    let (dir, trust) = scope(dir)?;
    let label = action.as_str();
    let ack: Confirmation = serde_json::from_slice(&read(
        &dir,
        &format!("correction-ack-{label}-{id}.json"),
        4096,
    )?)?;
    if ack.id != id || ack.action != action {
        return Err(held());
    }
    let mut db = journal(&dir.join("allocations.sqlite"), execute)?;
    let replayed = trust
        .reconcile_correction(&mut db, &ack, execute)
        .map_err(|_| held())?;
    Ok(
        json!({"ok":true,"id":id,"action":action,"amount_mbp":ack.amount_mbp,
        "preview":!execute,"replayed":replayed}),
    )
}
