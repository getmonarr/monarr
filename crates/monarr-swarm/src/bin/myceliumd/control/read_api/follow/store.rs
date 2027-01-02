//! The signed operation is also the durable outbox record. The projected
//! subscription set and the one-use confirmation commit in the same private
//! journal transaction. Readers never write an acknowledgement on delivery.
use super::super::{page::opaque_id, signed, verifies};
use super::{Pending, Session};
use crate::journal::Journal;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use mycelium_api::follow::{
    Action, Authorization, Change, Command, Event, Operation, Target, View, MAX_FOLLOWS,
    REPLAY_WINDOW,
};
use mycelium_api::{nonce, now, Error, Grant, Message, Product, Result, Signed};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

const INVALID: Error = Error::FollowJournalUnavailable;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    actor: String,
    sequence: u64,
    follows: Vec<Target>,
}
impl Message for Head {
    const DOMAIN: &'static str = "follow.head";
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    actor: String,
    product: Product,
    subject: String,
    grant_digest: String,
    authorization_digest: String,
    confirmation: String,
    operation: Operation,
}
impl Message for Record {
    const DOMAIN: &'static str = "follow.operation";
}

fn encode<T: Message>(db: &Journal, value: T) -> Result<String> {
    serde_json::to_string(&signed(db, value)).map_err(|_| INVALID)
}

fn decode<T: Message + DeserializeOwned>(db: &Journal, value: &str) -> Result<T> {
    if value.len() > 16 * 1024 {
        return Err(INVALID);
    }
    let record: Signed<T> = serde_json::from_str(value).map_err(|_| INVALID)?;
    if !verifies(&db.profile(), &record.body.bytes(), &record.signature) {
        return Err(INVALID);
    }
    Ok(record.body)
}

// Scope idempotency to this principal and installation, including on re-pair.
// Receipt visibility additionally requires the original active grant.
fn subject(db: &Journal, grant: &Grant) -> String {
    let product = match grant.product {
        Product::Mycelium => "mycelium",
        Product::Monarr => "monarr",
        Product::MonarrWeb => "monarr-web",
    };
    opaque_id(
        db,
        "follow.subject",
        &format!("{}:{product}:{}", grant.actor, grant.client),
    )
}

impl Head {
    fn load(db: &Journal, actor: &str) -> Result<Self> {
        let saved: Option<String> = db
            .db
            .query_row(
                "SELECT record FROM follow_heads WHERE actor=?1",
                [actor],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| INVALID)?;
        let Some(saved) = saved else {
            let exists: bool = db
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM follow_operations WHERE actor=?1)",
                    [actor],
                    |r| r.get(0),
                )
                .map_err(|_| INVALID)?;
            if exists {
                return Err(INVALID);
            }
            return Ok(Self {
                actor: actor.into(),
                sequence: 0,
                follows: vec![],
            });
        };
        let head: Self = decode(db, &saved)?;
        if head.actor != actor
            || !(1..=i64::MAX as u64).contains(&head.sequence)
            || head.follows.len() as u64 > head.sequence
            || head.follows.len() > MAX_FOLLOWS
            || !head.follows.iter().all(Target::valid)
            || head.follows.windows(2).any(|pair| pair[0].id >= pair[1].id)
        {
            return Err(INVALID);
        }
        Ok(head)
    }

    fn apply(&mut self, change: &Change) -> Result<()> {
        let position = self
            .follows
            .binary_search_by(|item| item.id.cmp(&change.target.id));
        match (position, change.action) {
            (Err(i), Action::Follow) => {
                if self.follows.len() >= MAX_FOLLOWS {
                    return Err(Error::FollowLimit);
                }
                self.follows.insert(i, change.target.clone());
            }
            (Ok(i), Action::Unfollow) if self.follows[i] == change.target => {
                self.follows.remove(i);
            }
            _ => return Err(Error::FollowUnchanged),
        }
        Ok(())
    }
}

pub(super) fn preview_sequence(db: &Journal, grant: &Grant, change: &Change) -> Result<u64> {
    let mut head = Head::load(db, &grant.actor)?;
    head.apply(change)?;
    Ok(head.sequence)
}

/// Resolve retries before looking for an unexpired in-memory quote. This
/// works after a crash, catalog withdrawal or a lost commit response.
pub(super) fn prior(db: &Journal, grant: &Grant, command: &Command) -> Result<Option<View>> {
    let request = match command {
        Command::PreviewAction { request_id, .. }
        | Command::CommitAction { request_id, .. }
        | Command::GetOperation { request_id } => request_id,
        _ => return Err(Error::InvalidRequest),
    };
    let subject = subject(db, grant);
    let row: Option<(String, u64, String, String)> = db
        .db
        .query_row(
            "SELECT record,sequence,actor,confirmation FROM follow_operations
         WHERE subject=?1 AND request_id=?2",
            params![subject, request],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|_| INVALID)?;
    if let Some((raw, sequence, actor, confirmation)) = row {
        let saved: Record = decode(db, &raw)?;
        let op = saved.operation;
        if saved.subject != subject
            || saved.product != grant.product
            || saved.actor != grant.actor
            || saved.actor != actor
            || op.event.sequence != sequence
            || op.request_id != *request
            || saved.confirmation != confirmation
            || !op.valid()
        {
            return Err(INVALID);
        }
        if saved.grant_digest != grant.fingerprint() {
            return Err(Error::OperationNotFound);
        }
        if matches!(command, Command::PreviewAction { .. }) {
            return Err(Error::RequestConflict);
        }
        if let Command::CommitAction {
            confirmation,
            digest,
            ..
        } = command
        {
            if *confirmation != saved.confirmation || *digest != op.digest {
                return Err(Error::RequestConflict);
            }
        }
        return Ok(Some(View::Operation(op)));
    }
    if let Command::CommitAction { confirmation, .. } = command {
        let used: bool = db.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM follow_operations WHERE subject=?1 AND confirmation=?2)",
            params![subject, confirmation], |r| r.get(0)
        ).map_err(|_| INVALID)?;
        if used {
            return Err(Error::ConfirmationUsed);
        }
    }
    Ok(None)
}

pub(super) fn commit(
    db: &Journal,
    session: &Session,
    proof: &Authorization,
    pending: &Pending,
) -> Result<View> {
    let grant = &session.grant;
    let plan = &pending.plan;
    let tx =
        Transaction::new_unchecked(&db.db, TransactionBehavior::Immediate).map_err(|_| INVALID)?;
    let mut head = Head::load(db, &grant.actor)?;
    if head.sequence != plan.base_sequence {
        return Err(Error::StalePreview);
    }
    // Never allocate on a gap in the ledger, even if a receipt was removed.
    let (count, last): (u64, u64) = tx
        .query_row(
            "SELECT COUNT(*), COALESCE(MAX(sequence),0) FROM follow_operations WHERE actor=?1",
            [&grant.actor],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| INVALID)?;
    if count != head.sequence || last != count {
        return Err(INVALID);
    }
    head.apply(&plan.change)?;
    head.sequence = head.sequence.checked_add(1).ok_or(INVALID)?;
    let subject = subject(db, grant);
    let op = Operation {
        request_id: plan.request_id.clone(),
        digest: plan.fingerprint(),
        committed_at: now()?,
        event: Event {
            id: nonce(),
            sequence: head.sequence,
            change: plan.change.clone(),
        },
    };
    let record = encode(
        db,
        Record {
            actor: grant.actor.clone(),
            product: grant.product,
            subject: subject.clone(),
            grant_digest: grant.fingerprint(),
            authorization_digest: proof.fingerprint(),
            confirmation: plan.confirmation.clone(),
            operation: op.clone(),
        },
    )?;
    let current = encode(db, head)?;
    tx.execute(
        "INSERT INTO follow_operations (actor,sequence,subject,request_id,confirmation,record)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            grant.actor,
            op.event.sequence,
            subject,
            op.request_id,
            plan.confirmation,
            record
        ],
    )
    .map_err(|_| INVALID)?;
    tx.execute(
        "INSERT INTO follow_heads (actor,record) VALUES (?1,?2)
         ON CONFLICT(actor) DO UPDATE SET record=excluded.record",
        params![grant.actor, current],
    )
    .map_err(|_| INVALID)?;
    // Do the final time checks after SQLite and signing work, while rollback
    // can still undo both writes. The journal lock excludes grant revocation.
    let current = now()?;
    proof.validate(grant, current)?;
    if session.welcome.expires_at <= current {
        return Err(Error::StaleSession);
    }
    if !pending.live(current) {
        return Err(Error::StalePreview);
    }
    tx.commit().map_err(|_| INVALID)?;
    Ok(View::Operation(op))
}

// Unlike catalog paging, event positions survive restart. The grant digest
// pins the owner, operator, installation key, product, scopes, pool and grant.
fn cursor_input(grant: &Grant, sequence: u64) -> String {
    format!(
        "mycelium.reader.v1.follow.cursor\0{}\0{sequence}",
        grant.fingerprint()
    )
}

fn cursor(db: &Journal, grant: &Grant, sequence: u64) -> String {
    let mut bytes = sequence.to_be_bytes().to_vec();
    bytes.extend_from_slice(&db.signer.sign(cursor_input(grant, sequence).as_bytes()));
    URL_SAFE_NO_PAD.encode(bytes)
}

fn position(db: &Journal, grant: &Grant, value: &str) -> Result<u64> {
    let raw = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| Error::SnapshotRequired)?;
    let bytes: [u8; 8] = raw
        .get(..8)
        .and_then(|b| b.try_into().ok())
        .ok_or(Error::SnapshotRequired)?;
    let sequence = u64::from_be_bytes(bytes);
    let signature = raw[8..].try_into().map_err(|_| Error::SnapshotRequired)?;
    monarr_swarm_crypto::verify_ed25519_strict(
        &db.signer.public_key_bytes(),
        cursor_input(grant, sequence).as_bytes(),
        &signature,
    )
    .map_err(|_| Error::SnapshotRequired)?;
    Ok(sequence)
}

pub(super) fn snapshot(db: &Journal, grant: &Grant) -> Result<View> {
    let head = Head::load(db, &grant.actor)?;
    Ok(View::Snapshot {
        sequence: head.sequence,
        follows: head.follows,
        cursor: cursor(db, grant, head.sequence),
    })
}

pub(super) fn events(db: &Journal, grant: &Grant, after: &str, limit: u8) -> Result<View> {
    let from = position(db, grant, after)?;
    let last = Head::load(db, &grant.actor)?.sequence;
    if from > last || last - from > REPLAY_WINDOW {
        return Err(Error::SnapshotRequired);
    }
    let through = last.min(from.saturating_add(limit.into()));
    let mut stmt = db
        .db
        .prepare(
            "SELECT sequence,record FROM follow_operations
         WHERE actor=?1 AND sequence>?2 AND sequence<=?3 ORDER BY sequence",
        )
        .map_err(|_| INVALID)?;
    let mut rows = stmt
        .query(params![grant.actor, from, through])
        .map_err(|_| INVALID)?;
    let mut events = Vec::with_capacity(limit.into());
    for expected in from + 1..=through {
        let row = rows
            .next()
            .map_err(|_| INVALID)?
            .ok_or(Error::SnapshotRequired)?;
        let saved: Record = decode(db, &row.get::<_, String>(1).map_err(|_| INVALID)?)?;
        if row.get::<_, u64>(0).map_err(|_| INVALID)? != expected
            || saved.actor != grant.actor
            || saved.operation.event.sequence != expected
            || !saved.operation.valid()
        {
            return Err(Error::SnapshotRequired);
        }
        events.push(saved.operation.event);
    }
    Ok(View::Events {
        from,
        through,
        events,
        cursor: cursor(db, grant, through),
        more: through < last,
    })
}
