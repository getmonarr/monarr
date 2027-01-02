//! Only the existing operator channel can invite, approve or revoke.
//! Pending offers die on restart. Only an approved, signed record in the
//! owner's FULL-synchronous journal authorizes a read.
use super::{Daemon, Readers};
use crate::journal::{Journal, Result};
use monarr_swarm_crypto::{decode_ed25519_pubkey_b64, verify_ed25519_b64};
use mycelium_api::{is_id, nonce, now, Grant, Invitation, Message, Product, Signed, PAIR_SECONDS};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const UNAVAILABLE: &str = "reader_journal_unavailable";
const INVALID: &str = "invalid_invitation";
const MAX_PENDING: usize = 16;
const MAX_ACTIVE: usize = 256;

pub(super) type Pending = HashMap<String, (Grant, Instant)>;

impl Readers {
    fn pending(&self) -> Result<MutexGuard<'_, Pending>> {
        let mut pending = self.pending.lock().map_err(|_| UNAVAILABLE)?;
        let now = now().map_err(|_| INVALID)?;
        pending.retain(|_, (g, created)| {
            g.confirm_by > now && created.elapsed() < Duration::from_secs(PAIR_SECONDS)
        });
        Ok(pending)
    }
}

pub(super) fn verifies(client: &str, bytes: &[u8], signature: &str) -> bool {
    decode_ed25519_pubkey_b64(client)
        .and_then(|key| verify_ed25519_b64(&key, bytes, signature))
        .is_ok()
}

pub(super) fn signed<T: Message>(journal: &Journal, body: T) -> Signed<T> {
    Signed {
        signature: journal.signer.sign_b64(&body.bytes()),
        body,
    }
}

// An invitation signature alone must never be usable as an activation record.
fn active_record(grant: &Grant) -> Vec<u8> {
    format!("mycelium.reader.v1.active\0{}", grant.fingerprint()).into_bytes()
}

pub(super) fn active(journal: &Journal, id: &str) -> Result<Grant> {
    if !is_id(id) {
        return Err("invalid_reader");
    }
    let (record, signature): (String, String) = journal
        .db
        .query_row(
            "SELECT record, signature FROM reader_grants WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| UNAVAILABLE)?
        .ok_or("reader_denied")?;
    let grant: Grant = serde_json::from_str(&record).map_err(|_| UNAVAILABLE)?;
    if !grant.valid()
        || grant.id != id
        || grant.profile != journal.profile()
        || !verifies(&grant.profile, &active_record(&grant), &signature)
    {
        return Err(UNAVAILABLE);
    }
    Ok(grant)
}

fn summary(g: &Grant) -> Value {
    json!({"id":g.id, "product":g.product, "scopes":g.scopes()})
}

impl Daemon {
    pub(crate) fn with_readers(mut self, enabled: bool) -> io::Result<Self> {
        if enabled {
            self.journal()
                .map_err(io::Error::other)?
                .db
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS reader_grants(
                 id TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL, signature TEXT NOT NULL);",
                )
                .map_err(io::Error::other)?;
            self.readers = Some(Readers {
                generation: nonce(),
                pending: Mutex::new(HashMap::new()),
                follows: None,
            });
        }
        Ok(self)
    }

    fn readers(&self) -> Result<&Readers> {
        self.readers.as_ref().ok_or("reader_disabled")
    }

    async fn pairing_pool(&self) -> Result<Option<String>> {
        if self.storage.is_none() {
            return Ok(None);
        }
        self.broker().await.map(|(_, health)| Some(health.pool_id))
    }

    pub(in crate::control) async fn invite_reader(
        &self,
        client: String,
        product: Product,
        catalog: bool,
        follow_operator: Option<String>,
        web_subject: Option<String>,
    ) -> Result<Value> {
        let readers = self.readers()?;
        decode_ed25519_pubkey_b64(&client).map_err(|_| "invalid_reader")?;
        if (product == Product::MonarrWeb) != web_subject.is_some()
            || web_subject
                .as_ref()
                .is_some_and(|subject| !is_id(subject) || follow_operator.is_some())
        {
            return Err("invalid_reader");
        }
        if let Some(operator) = follow_operator.as_deref() {
            if readers.follows.is_none() {
                return Err("follow_disabled");
            }
            decode_ed25519_pubkey_b64(operator).map_err(|_| "invalid_reader")?;
            if !catalog || operator == client {
                return Err("invalid_reader");
            }
        }
        let pool = self.pairing_pool().await?;
        let mut pending = readers.pending()?;
        if pending.len() >= MAX_PENDING {
            return Err("reader_limit");
        }
        let journal = self.journal()?;
        let grant = Grant {
            id: nonce(),
            actor: match (web_subject, &follow_operator) {
                (Some(subject), _) => subject,
                (_, Some(key)) => super::page::opaque_id(&journal, "principal", key),
                _ => nonce(),
            },
            product,
            client,
            profile: journal.profile(),
            pool,
            catalog,
            confirm_by: now().map_err(|_| INVALID)?.saturating_add(PAIR_SECONDS),
            follow_operator,
        };
        if !grant.valid() {
            return Err("invalid_reader");
        }
        let challenge = grant.challenge();
        pending.insert(challenge.clone(), (grant.clone(), Instant::now()));
        serde_json::to_value(Invitation {
            ok: true,
            challenge,
            invitation: signed(&journal, grant),
        })
        .map_err(|_| INVALID)
    }

    pub(in crate::control) async fn approve_reader(
        &self,
        confirm: String,
        acceptance: String,
        operator_proof: Option<String>,
    ) -> Result<Value> {
        let readers = self.readers()?;
        let pool = self.pairing_pool().await?;
        // Keep the pending lock through activation. A racing revoke must
        // cancel the invitation or delete the committed row before returning.
        let mut pending = readers.pending()?;
        let (grant, created) = pending.get(&confirm).ok_or(INVALID)?;
        if grant.pool != pool || !verifies(&grant.client, &grant.acceptance(), &acceptance) {
            return Err(INVALID);
        }
        match (&grant.follow_operator, operator_proof) {
            (None, None) => {}
            (Some(key), Some(proof))
                if readers.follows.is_some()
                    && verifies(key, &grant.operator_acceptance(), &proof) => {}
            _ => return Err(INVALID),
        }
        let journal = self.journal()?;
        let record = serde_json::to_string(grant).map_err(|_| INVALID)?;
        let signature = journal.signer.sign_b64(&active_record(grant));
        let tx = Transaction::new_unchecked(&journal.db, TransactionBehavior::Immediate)
            .map_err(|_| UNAVAILABLE)?;
        let changed = tx
            .execute(
                "INSERT INTO reader_grants(id,record,signature)
             SELECT ?1, ?2, ?3 WHERE (SELECT COUNT(*) FROM reader_grants) < ?4",
                params![grant.id, record, signature, MAX_ACTIVE],
            )
            .map_err(|_| UNAVAILABLE)?;
        if changed != 1 {
            return Err("reader_limit");
        }
        if grant.follow_operator.is_some() || grant.product == Product::MonarrWeb {
            journal.enable_follow_format()?;
        }
        if grant.confirm_by <= now().map_err(|_| INVALID)?
            || created.elapsed() >= Duration::from_secs(PAIR_SECONDS)
        {
            return Err(INVALID);
        }
        tx.commit().map_err(|_| UNAVAILABLE)?;
        let reply = json!({"ok": true, "reader":summary(grant)});
        pending.remove(&confirm);
        Ok(reply)
    }

    // An operator can review or revoke old grants with the reader off.
    // Preserve the schema on profiles that never enabled the reader.
    fn existing_grants(&self) -> Result<MutexGuard<'_, Journal>> {
        let journal = self.journal()?;
        if self.readers.is_none() && !journal.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='reader_grants')",
            [], |r| r.get::<_,bool>(0),
        ).map_err(|_| UNAVAILABLE)? {
            return Err("reader_disabled");
        }
        Ok(journal)
    }

    pub(in crate::control) fn revoke_reader(&self, id: String) -> Result<Value> {
        if !is_id(&id) {
            return Err("invalid_reader");
        }
        let mut pending = self.readers.as_ref().map(Readers::pending).transpose()?;
        if let Some(offers) = &mut pending {
            offers.retain(|_, (g, _)| g.id != id);
        }
        let journal = self.existing_grants()?;
        journal
            .db
            .execute("DELETE FROM reader_grants WHERE id=?1", [&id])
            .map_err(|_| UNAVAILABLE)?;
        if let Some(follows) = self.readers.as_ref().and_then(|r| r.follows.as_ref()) {
            follows.forget(&id);
        }
        Ok(json!({"ok":true, "revoked":id}))
    }

    pub(in crate::control) fn list_readers(&self) -> Result<Value> {
        let journal = self.existing_grants()?;
        let mut stmt = journal
            .db
            .prepare("SELECT id FROM reader_grants ORDER BY id")
            .map_err(|_| UNAVAILABLE)?;
        let mut readers = Vec::new();
        for id in stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|_| UNAVAILABLE)?
        {
            if readers.len() >= MAX_ACTIVE {
                return Err(UNAVAILABLE);
            }
            readers.push(summary(&active(&journal, &id.map_err(|_| UNAVAILABLE)?)?));
        }
        Ok(json!({"ok":true, "readers":readers}))
    }
}
