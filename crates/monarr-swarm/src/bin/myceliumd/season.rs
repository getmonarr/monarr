//! A season is an ordered list of signed files. It has no destination of its
//! own. Each transfer uses the same durable slot as an individual receive.
use super::control::{valid_id, Daemon};
use super::journal::{Manifest, Phase, Result};
use super::receive::Coverage;
use monarr_storage::payload::{Client, BLOCK};
use monarr_swarm_crypto::validate_hex32;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::str::FromStr;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeasonFile {
    id: String,
    sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedFile {
    id: String,
    sha256: String,
    size: u64,
    pieces_root: String,
}

impl ExpectedFile {
    fn matches(&self, source: &Manifest) -> bool {
        self.id == source.id
            && self.sha256 == source.sha256
            && self.size == source.size
            && self.pieces_root == source.pieces_root
    }
}

// Missing is the legacy command. Explicit null must not disable a guard.
pub(crate) fn read_layout<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<Vec<ExpectedFile>>, D::Error> {
    Vec::deserialize(input).map(Some)
}

impl FromStr for SeasonFile {
    type Err = &'static str;
    fn from_str(raw: &str) -> Result<Self> {
        let (id, sha256) = raw.split_once(':').ok_or("expected ID:SHA256")?;
        if !valid_id(id) || validate_hex32(sha256, "sha256").is_err() {
            return Err("expected lowercase hexadecimal ID:SHA256");
        }
        Ok(Self {
            id: id.into(),
            sha256: sha256.into(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Bound,
    Available,
    Resumable,
    Missing,
    Held,
}

// The initial inventory remains in `files`. Only a verified binding or a
// durable broker offset advances execution progress for a content identity.
#[derive(Serialize)]
struct Progress {
    state: State,
    remaining_bytes: u64,
}

impl Daemon {
    async fn preview_file(
        &self,
        client: &Client,
        pool: &str,
        source: &Manifest,
        earlier: &[(u64, String)],
    ) -> Result<(State, u64)> {
        let entry = self.journal()?.check_receive(pool, source)?;
        if let Some(ref entry) = entry {
            match entry.phase {
                Phase::Detached | Phase::Releasing => return Err("binding_released"),
                Phase::Verified => {
                    let (obj, _) = self.check(entry).await?;
                    if obj.sha256 != source.sha256
                        || obj.size != source.size
                        || obj.pieces_root != source.pieces_root
                    {
                        return Err("manifest_changed");
                    }
                    return Ok((State::Bound, source.size));
                }
                Phase::Receiving => return Ok((State::Resumable, entry.offset)),
                Phase::Reserving => {}
            }
        }
        match client
            .lookup_after(source.size, &source.pieces_root, &source.sha256, earlier)
            .await
        {
            Ok(obj)
                if obj.sha256 == source.sha256
                    && obj.size == source.size
                    && obj.pieces_root == source.pieces_root =>
            {
                Ok((State::Available, source.size))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok((State::Missing, 0)),
            // The process may have stopped after broker reserve but before
            // its first checkpoint. Retry the original slot, never a new one.
            Err(e) if e.kind() == ErrorKind::WouldBlock && entry.is_some() => {
                Ok((State::Resumable, 0))
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => Err("reservation_held"),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Err("adoption_required"),
            _ => Err("content_match_held"),
        }
    }

    pub async fn season(
        &self,
        files: Vec<SeasonFile>,
        expected_layout: Option<Vec<ExpectedFile>>,
        execute: bool,
        mut max_blocks: Option<u32>,
    ) -> Result<Value> {
        if !(1..=100).contains(&files.len()) {
            return Err("invalid_file_count");
        }
        if expected_layout
            .as_ref()
            .is_some_and(|rows| rows.len() != files.len())
        {
            return Err("season_layout_changed");
        }
        if max_blocks == Some(0) {
            return Err("invalid_block_limit");
        }
        let (client, health) = self.broker().await?;
        let mut planned: Vec<(Manifest, State)> = Vec::with_capacity(files.len());
        let mut rows = vec![];
        let mut earlier = Vec::new();
        let mut progress = HashMap::new();
        let mut held = None;
        let mut size = 0u64;
        let mut local = 0u64;
        // No reservations, writer changes or new references until every file
        // has passed authentication and nonmutating inventory checks.
        for (index, file) in files.into_iter().enumerate() {
            let source = self.source(&file.id, &file.sha256).await?;
            // Compare the verified manifest itself, including repeated
            // references and any row beyond this invocation's block budget.
            if expected_layout
                .as_ref()
                .is_some_and(|rows| !rows[index].matches(&source))
            {
                return Err("season_layout_changed");
            }
            if planned.first().is_some_and(|(first, _)| {
                first.public_key != source.public_key || first.paired != source.paired
            }) {
                return Err("peer_changed");
            }
            if planned.iter().any(|(prior, _)| {
                prior.sha256 == source.sha256
                    && (prior.size != source.size || prior.pieces_root != source.pieces_root)
            }) {
                return Err("season_layout_changed");
            }
            let (state, available) = match self
                .preview_file(client, &health.pool_id, &source, &earlier)
                .await
            {
                // The only physical copy of this episode may be another
                // release paused at exactly its length. Finish validating
                // the entire request before recording any protection.
                Err(reason @ ("adoption_required" | "reservation_held"))
                    if execute && health.allow_writes =>
                {
                    held.get_or_insert(reason);
                    planned.push((source, State::Held));
                    continue;
                }
                result => result?,
            };
            if state == State::Resumable {
                earlier.push((source.size, source.pieces_root.clone()));
            }
            let remaining_bytes = source
                .size
                .checked_sub(available)
                .ok_or("invalid_progress")?;
            rows.push(
                json!({"id":source.id,"sha256":source.sha256,"size":source.size,
                "pieces_root":source.pieces_root,
                "state":state,"remaining_bytes":remaining_bytes}),
            );
            // Repeated references (e.g. a two-episode file) share one durable
            // object. Report costs once while preserving the original order.
            progress.entry(file.sha256).or_insert_with(|| {
                size += source.size;
                local += available;
                Progress {
                    state,
                    remaining_bytes,
                }
            });
            planned.push((source, state));
        }
        let mut reply = json!({"ok":true,"preview":!execute,"complete":false,"files":rows,
            "bindings":[],"received_bytes":0,"total_bytes":size,"reusable_bytes":local,
            "remaining_bytes":size-local,"storage_writable":health.allow_writes});
        if !execute {
            return Ok(reply);
        }
        let needs_write = planned
            .iter()
            .any(|(_, state)| matches!(state, State::Resumable | State::Missing | State::Held));
        if !health.allow_writes && needs_write {
            return Err("storage_read_only");
        }
        // All manifests above share the same peer and recipient context.
        // Authority may have changed during the last inventory check.
        self.check_recipient(&planned[0].0)?;
        if held.is_none() {
            self.journal()?.pin("storage", &health.pool_id)?;
        }
        if needs_write {
            // A paused earlier download can itself be the whole of a
            // later episode. Protect the entire authenticated list before
            // any per-file acquisition, even with a one-block budget.
            let identities: Vec<_> = planned
                .iter()
                .map(|(entry, _)| (entry.size, entry.pieces_root.clone()))
                .collect();
            client
                .protect_files(&identities)
                .await
                .map_err(|_| "season_protection_failed")?;
        }
        if let Some(reason) = held {
            // Only the protected identities survive a refused execution.
            // Do not start even the unblocked files in this season.
            return Err(reason);
        }
        let mut received = 0u64;
        let mut bindings = vec![];
        for (index, (expected, state)) in planned.iter().enumerate() {
            let current = progress
                .get_mut(&expected.sha256)
                .ok_or("invalid_progress")?;
            let reuse_only =
                current.state == State::Bound || matches!(state, State::Bound | State::Available);
            if max_blocks == Some(0) && !reuse_only {
                break;
            }
            // A previously inspected file can be detached during a long
            // season transfer. Recheck authority before starting each file.
            let fresh = self.source(&expected.id, &expected.sha256).await?;
            if fresh.signature != expected.signature || fresh.paired != expected.paired {
                return Err("manifest_changed");
            }
            let mut answer = self
                .receive_verified(
                    fresh,
                    if reuse_only { Some(0) } else { max_blocks },
                    Coverage::Season,
                )
                .await?;
            let bytes = answer["received_bytes"]
                .as_u64()
                .ok_or("invalid_progress")?;
            received += bytes;
            if let Some(remaining) = &mut max_blocks {
                *remaining = remaining
                    .checked_sub(bytes.div_ceil(BLOCK as u64) as u32)
                    .ok_or("invalid_progress")?;
            }
            if answer["complete"] != true {
                if reuse_only {
                    return Err("content_match_changed");
                }
                let offset = answer["offset"].as_u64().ok_or("invalid_progress")?;
                current.state = State::Resumable;
                current.remaining_bytes = expected
                    .size
                    .checked_sub(offset)
                    .ok_or("invalid_progress")?;
                reply["paused"] =
                    json!({"index":index,"offset":answer["offset"],"id":answer["id"]});
                break;
            }
            current.state = State::Bound;
            current.remaining_bytes = 0;
            bindings.push(answer["binding"].take());
        }
        // The broker can be ahead of the local journal after a lost write
        // reply. A different profile can also finish a file after preview.
        // Neither case represents new network traffic for this invocation.
        let remaining: u64 = progress.values().map(|item| item.remaining_bytes).sum();
        let reconciled = (size - local)
            .checked_sub(remaining)
            .and_then(|advanced| advanced.checked_sub(received))
            .ok_or("invalid_progress")?;
        reply["progress"] = json!(planned
            .iter()
            .map(|(m, _)| &progress[&m.sha256])
            .collect::<Vec<_>>());
        reply["complete"] = json!(bindings.len() == planned.len());
        reply["received_bytes"] = json!(received);
        reply["reconciled_bytes"] = json!(reconciled);
        reply["remaining_bytes"] = json!(remaining);
        reply["bindings"] = Value::Array(bindings);
        Ok(reply)
    }
}
