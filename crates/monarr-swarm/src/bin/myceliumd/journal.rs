//! Private metadata only. The profile signer attests to a local binding, never
//! to membership, publication rights, independent supply or service credit.

use crate::local::private_file;
use monarr_storage::payload::Object;
use monarr_swarm_crypto::{decode_ed25519_pubkey_b64, verify_ed25519_b64, SwarmSigningKey};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use zeroize::Zeroizing;

mod follows;
mod reuse;

pub type Result<T> = std::result::Result<T, &'static str>;

fn key(profile: &Path) -> io::Result<SwarmSigningKey> {
    let path = profile.join("local-signing-key.pk8");
    if path.try_exists()? {
        let mut bytes = Zeroizing::new(Vec::new());
        private_file(&path, false)?
            .take(1024)
            .read_to_end(&mut bytes)?;
        return SwarmSigningKey::from_pkcs8_der(bytes)
            .map_err(|_| io::Error::other("invalid local signing key"));
    }
    // Never implicitly adopt an old Monarr-managed profile or replace a missing
    // key after restore. A separate, exclusive migration must authorize that.
    for db in ["swarm.db", "swarm_catalog.db", "bindings.db"] {
        if profile.join(db).try_exists()? {
            return Err(io::Error::other(
                "unrecognized profile requires offline review",
            ));
        }
    }
    let key =
        SwarmSigningKey::generate().map_err(|_| io::Error::other("local signer unavailable"))?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(key.pkcs8_der())?;
    file.sync_all()?;
    File::open(profile)?.sync_all()?;
    Ok(key)
}

/// Stable local authority for one paired receive. Never take this from a
/// peer's manifest. A new lease, approval or export ID need not change the
/// authenticated member, two TLS certificates or export signing key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiveContext {
    pub recipient: String,
    pub tls: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub object_id: String,
    pub sha256: String,
    pub pieces_root: String,
    pub size: u64,
    pub public_key: String,
    pub signature: String,
    #[serde(skip)]
    pub paired: Option<ReceiveContext>,
}

impl Manifest {
    pub fn origin(&self) -> String {
        // A newly authorized paired grant can resume the same signed file
        // after a previous grant expired. Its random export ID is transient.
        let identifier = if self.object_id.is_empty() {
            "paired"
        } else {
            &self.id
        };
        format!(
            "peer:{}:{}:{}",
            self.public_key, identifier, self.pieces_root
        )
    }

    fn message(&self) -> Vec<u8> {
        monarr_swarm_crypto::local_binding::message(
            &self.id,
            &self.object_id,
            &self.sha256,
            &self.pieces_root,
            self.size,
            &self.public_key,
        )
    }

    pub fn verify(&self) -> Result<()> {
        let key = decode_ed25519_pubkey_b64(&self.public_key).map_err(|_| "invalid_signer")?;
        verify_ed25519_b64(&key, &self.message(), &self.signature).map_err(|_| "invalid_signature")
    }

    pub fn matches(&self, obj: &Object) -> bool {
        self.object_id == obj.object_id
            && self.sha256 == obj.sha256
            && self.pieces_root == obj.pieces_root
            && self.size == obj.size
    }

    pub fn projection(&self, obj: &Object) -> Result<Value> {
        if !self.matches(obj) {
            return Err("binding_changed");
        }
        self.verify()?;
        let mut value = serde_json::to_value(self).map_err(|_| "invalid_binding")?;
        value["local_only"] = json!(true);
        value["verified"] = json!(true);
        value["bindings"] = json!(obj.bindings);
        Ok(value)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Reserving,
    Receiving,
    Verified,
    Releasing,
    Detached,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub pool: String,
    pub digest: String,
    pub source: String,
    // Preserve a manual bind as the origin of the bytes. A later member
    // receive can independently authorize reuse without transferring them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reuse_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<ReceiveContext>,
    pub phase: Phase,
    pub offset: u64,
    pub size: u64,
    pub manifest: Option<Manifest>,
}

impl Entry {
    pub fn owner(&self) -> String {
        format!("mycelium:{}", self.id)
    }
    pub fn active(&self) -> Result<&Manifest> {
        if self.phase != Phase::Verified {
            return Err("binding_not_active");
        }
        self.manifest.as_ref().ok_or("binding_incomplete")
    }

    fn receipt_origin(&self) -> &str {
        self.reuse_origin.as_deref().unwrap_or(&self.source)
    }

    pub(crate) fn paired_source(&self) -> bool {
        self.receipt_origin()
            .strip_prefix("peer:")
            .and_then(|peer| peer.split_once(':'))
            .is_some_and(|(_, rest)| rest.starts_with("paired:"))
    }

    pub fn check_source(&self, source: &Manifest) -> Result<()> {
        if self.size != source.size
            || self.receipt_origin() != source.origin()
            || self.paired_source() != source.paired.is_some()
            || (self.paired.is_some() && self.paired != source.paired)
        {
            return Err("conflicting_reservation");
        }
        Ok(())
    }
}

pub struct Journal {
    pub(super) db: Connection,
    pub(super) signer: SwarmSigningKey,
}

impl Journal {
    pub fn open(profile: &Path) -> io::Result<Self> {
        let signer = key(profile)?;
        // A copied profile must not acquire the original profile's signed
        // storage slots just by using a different lock file.
        let dir = profile.symlink_metadata()?;
        let directory = signer.sign_b64(
            json!(["mycelium.local.directory.v1", dir.dev(), dir.ino()])
                .to_string()
                .as_bytes(),
        );
        let path = profile.join("bindings.db");
        let new = !path.try_exists()?;
        if new
            && (profile.join("swarm.db").try_exists()?
                || profile.join("swarm_catalog.db").try_exists()?)
        {
            return Err(io::Error::other(
                "missing binding journal requires offline review",
            ));
        }
        for name in ["bindings.db-journal", "bindings.db-wal", "bindings.db-shm"] {
            let file = profile.join(name);
            if file.try_exists()? {
                private_file(&file, false)?;
            }
        }
        private_file(&path, true)?;
        let db = Connection::open(path).map_err(io::Error::other)?;
        db.execute_batch(
            "PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL;
                          PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;",
        )
        .map_err(io::Error::other)?;
        if new {
            db.execute_batch("BEGIN IMMEDIATE;
                  CREATE TABLE identity(profile TEXT PRIMARY KEY NOT NULL, directory TEXT NOT NULL);
                  CREATE TABLE pins(kind TEXT PRIMARY KEY NOT NULL, signature TEXT NOT NULL);
                  CREATE TABLE entries(id TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL, signature TEXT NOT NULL);
                  PRAGMA user_version=1;").map_err(io::Error::other)?;
            db.execute(
                "INSERT INTO identity VALUES (?1,?2)",
                params![signer.public_key_b64(), directory],
            )
            .map_err(io::Error::other)?;
            db.execute_batch("COMMIT").map_err(io::Error::other)?;
            File::open(profile)?.sync_all()?;
        }
        let valid: bool = db
            .query_row(
                "SELECT (SELECT user_version FROM pragma_user_version) IN (1,2)
            AND (SELECT COUNT(*) FROM identity)=1 AND (SELECT profile FROM identity)=?1
            AND (SELECT directory FROM identity)=?2",
                params![signer.public_key_b64(), directory],
                |r| r.get(0),
            )
            .map_err(io::Error::other)?;
        if !valid {
            return Err(io::Error::other(
                "unsupported binding journal or signer mismatch",
            ));
        }
        let journal = Self { db, signer };
        journal.check_follow_format().map_err(io::Error::other)?;
        journal
            .db
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS paired_exports(
            id TEXT PRIMARY KEY NOT NULL,record TEXT NOT NULL,signature TEXT NOT NULL
        );",
            )
            .map_err(io::Error::other)?;
        // Check all saved intents, including tombstones, before serving a
        // count or querying a filtered view. No storage connection is needed.
        journal.audit().map_err(io::Error::other)?;
        Ok(journal)
    }

    fn audit(&self) -> Result<()> {
        let mut cursor = String::new();
        loop {
            let rows = self.list(&cursor, 128, None)?;
            if rows.is_empty() {
                return Ok(());
            }
            for entry in rows {
                if entry.offset > entry.size || !self.check_pin("storage", &entry.pool)? {
                    return Err("invalid_binding_journal");
                }
                if entry.reuse_origin.is_some() && !entry.valid_reuse() {
                    return Err("invalid_saved_peer");
                }
                if let Some(peer) = entry.receipt_origin().strip_prefix("peer:") {
                    let (key, _) = peer.split_once(':').ok_or("invalid_saved_peer")?;
                    if !self.check_pin("peer", key)? {
                        return Err("missing_peer_pin");
                    }
                }
                if entry.paired_source() {
                    if let Some(context) = &entry.paired {
                        self.check_context(context, true)?;
                    } else {
                        // Pre-context entries only have the profile's signed
                        // pins. Require them before Options::open could enroll
                        // a replacement. Verify both with the actual values
                        // before upgrading a partial in begin_receive.
                        for pin in ["tls", "recipient"] {
                            if self.pin_signature(pin)?.is_none() {
                                return Err("missing_receive_pin");
                            }
                        }
                    }
                } else if entry.paired.is_some() {
                    return Err("invalid_saved_peer");
                }
                if let Some(receipt) = &entry.manifest {
                    if receipt.id != entry.id
                        || receipt.sha256 != entry.digest
                        || receipt.size != entry.size
                        || receipt.public_key != self.profile()
                    {
                        return Err("wrong_binding");
                    }
                    receipt.verify()?;
                } else if !matches!(entry.phase, Phase::Reserving | Phase::Receiving) {
                    return Err("binding_incomplete");
                }
                cursor = entry.id;
            }
        }
    }

    pub fn profile(&self) -> String {
        self.signer.public_key_b64()
    }

    // Keep using the exact same broker and sender across crashes. Restoring
    // or replacing these authorities requires a separate offline decision.
    fn pin_signature(&self, kind: &str) -> Result<Option<String>> {
        self.db
            .query_row("SELECT signature FROM pins WHERE kind=?1", [kind], |r| {
                r.get(0)
            })
            .optional()
            .map_err(|_| "journal_unavailable")
    }

    pub fn check_pin(&self, kind: &str, value: &str) -> Result<bool> {
        let Some(signature) = self.pin_signature(kind)? else {
            return Ok(false);
        };
        let body = json!(["mycelium.local.authority.v1", kind, value]).to_string();
        verify_ed25519_b64(&self.signer.public_key_bytes(), body.as_bytes(), &signature).map_err(
            |_| {
                if kind == "storage" {
                    "storage_pool_changed"
                } else {
                    "peer_changed"
                }
            },
        )?;
        Ok(true)
    }

    fn check_context(&self, context: &ReceiveContext, required: bool) -> Result<()> {
        // TLS is pinned when the transport is opened, even on a first receive.
        if !self.check_pin("tls", &context.tls)?
            || (!self.check_pin("recipient", &context.recipient)? && required)
        {
            return Err("missing_receive_pin");
        }
        Ok(())
    }

    pub fn check_pool(&self, pool: &str) -> Result<()> {
        self.check_pin("storage", pool).map(|_| ())
    }

    pub fn pin(&self, kind: &str, value: &str) -> Result<()> {
        if !self.check_pin(kind, value)? {
            let body = json!(["mycelium.local.authority.v1", kind, value]).to_string();
            let signature = self.signer.sign_b64(body.as_bytes());
            self.db
                .execute("INSERT INTO pins VALUES (?1,?2)", params![kind, signature])
                .map_err(|_| "journal_unavailable")?;
        }
        Ok(())
    }

    pub fn count(&self) -> Result<u64> {
        self.db
            .query_row(
                "SELECT COUNT(*) FROM entries WHERE json_extract(record,'$.phase')='verified'",
                [],
                |row| row.get(0),
            )
            .map_err(|_| "journal_unavailable")
    }

    /// Valid only for checks on this live journal. Its SQLite connection
    /// holds an exclusive lock for the lifetime of the daemon.
    pub(crate) fn changes(&self) -> u64 {
        self.db.total_changes()
    }

    pub fn binding_id(&self, digest: &str) -> String {
        let signed = self
            .signer
            .sign(format!("mycelium.local.slot.v1/{digest}").as_bytes());
        hex::encode(&signed[..16])
    }

    fn decode(&self, id: &str, record: &str, signature: &str) -> Result<Entry> {
        verify_ed25519_b64(
            &self.signer.public_key_bytes(),
            record.as_bytes(),
            signature,
        )
        .map_err(|_| "bad_journal_signature")?;
        let entry: Entry = serde_json::from_str(record).map_err(|_| "bad_journal_record")?;
        if entry.id != id || self.binding_id(&entry.digest) != id {
            return Err("wrong_binding");
        }
        Ok(entry)
    }

    pub fn load(&self, id: &str) -> Result<Option<Entry>> {
        let record: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT record,signature FROM entries WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|_| "journal_unavailable")?;
        record
            .map(|(body, sig)| self.decode(id, &body, &sig))
            .transpose()
    }

    pub fn list(&self, after: &str, limit: u32, filter: Option<&str>) -> Result<Vec<Entry>> {
        let mut query = self
            .db
            .prepare(
                "SELECT id,record,signature FROM entries
            WHERE id>?1 AND (?3 IS NULL OR (
              json_extract(record,'$.phase')='verified' AND (
                 instr(id,?3)>0 OR instr(json_extract(record,'$.digest'),?3)>0 OR
                 instr(json_extract(record,'$.manifest.object_id'),?3)>0)))
            ORDER BY id LIMIT ?2",
            )
            .map_err(|_| "journal_unavailable")?;
        let rows = query
            .query_map(params![after, limit, filter], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(|_| "journal_unavailable")?;
        rows.map(|r| {
            let (id, body, sig) = r.map_err(|_| "invalid_journal")?;
            self.decode(&id, &body, &sig)
        })
        .collect()
    }

    pub fn save(&self, entry: &Entry) -> Result<()> {
        let body = serde_json::to_string(entry).map_err(|_| "invalid_binding")?;
        let sig = self.signer.sign_b64(body.as_bytes());
        self.db
            .execute(
                "INSERT INTO entries VALUES (?1,?2,?3)
            ON CONFLICT(id) DO UPDATE SET record=excluded.record,signature=excluded.signature",
                params![entry.id, body, sig],
            )
            .map_err(|_| "journal_unavailable")?;
        Ok(())
    }

    pub fn begin(&self, pool: String, digest: String, source: String, size: u64) -> Result<Entry> {
        self.begin_intent(pool, digest, source, size, None)
    }

    pub fn check_receive(&self, pool: &str, source: &Manifest) -> Result<Option<Entry>> {
        self.check_intent(
            pool,
            &source.sha256,
            &source.origin(),
            source.size,
            Some(source),
        )
    }

    pub fn begin_receive(&self, pool: String, source: &Manifest) -> Result<Entry> {
        self.begin_intent(
            pool,
            source.sha256.clone(),
            source.origin(),
            source.size,
            Some(source),
        )
    }

    // Preflight is side-effect free. Repeat it after broker I/O before
    // pinning a peer or saving the receive to the durable journal.
    fn check_intent(
        &self,
        pool: &str,
        digest: &str,
        source: &str,
        size: u64,
        incoming: Option<&Manifest>,
    ) -> Result<Option<Entry>> {
        if incoming.is_some_and(|m| m.object_id.is_empty() != m.paired.is_some()) {
            return Err("invalid_saved_peer");
        }
        let id = self.binding_id(digest);
        let saved = self.load(&id)?;
        if let Some(entry) = &saved {
            if entry.pool != pool || !self.check_pin("storage", pool)? {
                return Err("storage_pool_changed");
            }
            match entry.phase {
                Phase::Releasing | Phase::Detached => return Err("binding_released"),
                Phase::Reserving | Phase::Receiving => {
                    if let Some(manifest) = incoming {
                        entry.check_source(manifest)?;
                    } else if source != entry.source || size != entry.size {
                        return Err("conflicting_reservation");
                    }
                }
                Phase::Verified => {
                    if let Some(manifest) = incoming {
                        let receipt = entry.active()?;
                        if receipt.sha256 != manifest.sha256
                            || receipt.pieces_root != manifest.pieces_root
                            || receipt.size != manifest.size
                        {
                            return Err("manifest_changed");
                        }
                        if entry.paired_source() {
                            entry.check_source(manifest)?;
                        }
                    }
                }
            }
        }
        let paired = incoming.and_then(|m| m.paired.as_ref());
        if let Some(manifest) = incoming {
            let existing = saved.as_ref().is_some_and(Entry::paired_source);
            if !self.check_pin("peer", &manifest.public_key)? && existing {
                return Err("missing_peer_pin");
            }
            if let Some(context) = paired {
                self.check_context(context, existing)?;
            }
            self.check_pool(pool)?;
        }
        Ok(saved)
    }

    fn begin_intent(
        &self,
        pool: String,
        digest: String,
        source: String,
        size: u64,
        incoming: Option<&Manifest>,
    ) -> Result<Entry> {
        let saved = self.check_intent(&pool, &digest, &source, size, incoming)?;
        let paired = incoming.and_then(|m| m.paired.as_ref());
        if let Some(manifest) = incoming {
            if let Some(context) = paired {
                self.pin("recipient", &context.recipient)?;
            }
            self.pin("peer", &manifest.public_key)?;
        }
        self.pin("storage", &pool)?;
        if let Some(mut entry) = saved {
            if matches!(entry.phase, Phase::Reserving | Phase::Receiving)
                && entry.paired.is_none()
                && paired.is_some()
            {
                entry.paired = paired.cloned();
                self.save(&entry)?;
            }
            return Ok(entry);
        }
        let entry = Entry {
            id: self.binding_id(&digest),
            pool,
            digest,
            source,
            reuse_origin: None,
            paired: paired.cloned(),
            phase: Phase::Reserving,
            offset: 0,
            size,
            manifest: None,
        };
        self.save(&entry)?;
        Ok(entry)
    }

    // Only call after a definitive broker refusal and an explicit
    // not-found result for the slot. An ambiguous reply stays resumable.
    pub fn abandon_refused_bind(&self, entry: &Entry) -> Result<()> {
        if entry.phase == Phase::Reserving && entry.source.starts_with("bind:") {
            self.db
                .execute("DELETE FROM entries WHERE id=?1", [&entry.id])
                .map_err(|_| "journal_unavailable")?;
        }
        Ok(())
    }

    pub fn complete(&self, entry: &mut Entry, object: &Object) -> Result<()> {
        if object.sha256 != entry.digest || (entry.size != 0 && entry.size != object.size) {
            return Err("digest_or_size_mismatch");
        }
        let mut manifest = Manifest {
            id: entry.id.clone(),
            object_id: object.object_id.clone(),
            sha256: object.sha256.clone(),
            pieces_root: object.pieces_root.clone(),
            size: object.size,
            public_key: self.profile(),
            signature: String::new(),
            paired: None,
        };
        manifest.signature = self.signer.sign_b64(&manifest.message());
        manifest.verify()?;
        entry.manifest = Some(manifest);
        entry.phase = Phase::Verified;
        entry.size = object.size;
        entry.offset = object.size;
        self.save(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paired_source() -> Manifest {
        Manifest {
            id: "01".repeat(16),
            object_id: String::new(),
            sha256: "02".repeat(32),
            pieces_root: "03".repeat(32),
            size: 131072,
            public_key: SwarmSigningKey::generate().unwrap().public_key_b64(),
            signature: String::new(),
            paired: Some(ReceiveContext {
                recipient: "04".repeat(32),
                tls: "pinned transport".into(),
            }),
        }
    }

    fn partial(journal: &Journal, source: &Manifest, legacy: bool) -> Entry {
        let context = source.paired.as_ref().unwrap();
        journal.pin("tls", &context.tls).unwrap();
        let mut entry = journal.begin_receive("pool".into(), source).unwrap();
        entry.phase = Phase::Receiving;
        entry.offset = 65536;
        if legacy {
            entry.paired = None;
        }
        journal.save(&entry).unwrap();
        entry
    }

    #[tokio::test]
    async fn paired_regrant_preserves_one_slot_and_upgrades_authenticated_legacy_partial() {
        let dir = tempfile::tempdir().unwrap();
        let mut source = paired_source();
        let prior = partial(&Journal::open(dir.path()).unwrap(), &source, true);
        assert!(json!(source).get("paired").is_none());
        source.id = "05".repeat(16);
        source.signature = "replacement grant".into();
        let journal = Journal::open(dir.path()).unwrap();
        let resumed = journal.begin_receive("pool".into(), &source).unwrap();
        assert_eq!(resumed.id, prior.id);
        assert_eq!(resumed.offset, prior.offset);
        assert_eq!(resumed.paired, source.paired);
        drop(journal);
        let journal = Journal::open(dir.path()).unwrap();
        let saved = journal.load(&prior.id).unwrap().unwrap();
        assert_eq!(saved.paired, source.paired);
        assert_eq!(journal.list("", 8, None).unwrap().len(), 1);
        assert_eq!(
            journal
                .begin_receive("pool".into(), &source)
                .unwrap()
                .offset,
            prior.offset
        );
    }

    #[tokio::test]
    async fn paired_partial_rejects_context_or_size_change_before_resume() {
        for legacy in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let journal = Journal::open(dir.path()).unwrap();
            let source = paired_source();
            let prior = partial(&journal, &source, legacy);
            for change in 0..6 {
                let mut next = source.clone();
                match change {
                    0 => next.size += 1,
                    1 => next.paired.as_mut().unwrap().recipient = "06".repeat(32),
                    2 => next.paired.as_mut().unwrap().tls = "other transport".into(),
                    3 => next.paired = None,
                    4 => next.public_key = SwarmSigningKey::generate().unwrap().public_key_b64(),
                    _ => next.pieces_root = "07".repeat(32),
                }
                assert!(journal.begin_receive("pool".into(), &next).is_err());
                let saved = journal.load(&prior.id).unwrap().unwrap();
                assert_eq!(saved.paired, prior.paired);
                assert_eq!(saved.offset, prior.offset);
            }
        }
    }

    #[tokio::test]
    async fn paired_partial_never_reenrolls_a_missing_pin() {
        for legacy in [true, false] {
            for kind in ["recipient", "tls", "peer", "storage"] {
                let dir = tempfile::tempdir().unwrap();
                let journal = Journal::open(dir.path()).unwrap();
                let source = paired_source();
                partial(&journal, &source, legacy);
                journal
                    .db
                    .execute("DELETE FROM pins WHERE kind=?1", [kind])
                    .unwrap();
                assert!(journal.begin_receive("pool".into(), &source).is_err());
                assert!(journal.pin_signature(kind).unwrap().is_none());
                drop(journal);
                assert!(Journal::open(dir.path()).is_err());
            }
        }
    }

    #[tokio::test]
    async fn signed_partial_does_not_follow_replaced_authority_pins() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let mut source = paired_source();
        partial(&journal, &source, false);
        journal
            .db
            .execute("DELETE FROM pins WHERE kind='recipient'", [])
            .unwrap();
        let recipient = &mut source.paired.as_mut().unwrap().recipient;
        *recipient = "08".repeat(32);
        journal.pin("recipient", recipient).unwrap();
        assert!(journal.begin_receive("pool".into(), &source).is_err());
        drop(journal);
        assert!(Journal::open(dir.path()).is_err());
    }
}
