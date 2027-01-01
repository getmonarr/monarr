//! A paired peer sees random export IDs and a dedicated manifest signer. The
//! private binding ID, storage ID, account and profile signer remain local.
use crate::control::{valid_id, Daemon};
use crate::journal::{Journal, Manifest, ReceiveContext, Result};
use crate::pair::Pair;
use monarr_swarm_crypto::{decode_ed25519_pubkey_b64, validate_hex32, verify_ed25519_b64};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub fn ttl() -> u32 {
    86_400
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "get", rename_all = "snake_case", deny_unknown_fields)]
pub enum Query {
    Manifest { id: String },
    Block { id: String, offset: u64 },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Manifest {
        file: TransferFile,
    },
    Block {
        id: String,
        offset: u64,
        data_base64: String,
        proof: Vec<[u8; 32]>,
    },
    Held,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferFile {
    id: String,
    sha256: String,
    pieces_root: String,
    size: u64,
    public_key: String,
    signature: String,
}

impl TransferFile {
    fn message(&self, sender: &str, recipient: &str, swarm: &str) -> Vec<u8> {
        json!([
            "mycelium.paired.manifest.v1",
            swarm,
            sender,
            recipient,
            self.id,
            self.sha256,
            self.pieces_root,
            self.size,
            self.public_key
        ])
        .to_string()
        .into_bytes()
    }

    fn from_binding(pair: &Pair, id: String, binding: &Manifest, swarm: &str) -> Self {
        let mut file = Self {
            id,
            sha256: binding.sha256.clone(),
            pieces_root: binding.pieces_root.clone(),
            size: binding.size,
            public_key: pair.signer.public_key_b64(),
            signature: String::new(),
        };
        file.signature =
            pair.signer
                .sign_b64(&file.message(&pair.local_pin, &pair.peer_pin, swarm));
        file
    }

    pub(super) fn verified(
        self,
        pair: &Pair,
        id: &str,
        digest: &str,
        swarm: &str,
    ) -> Result<Manifest> {
        let key = decode_ed25519_pubkey_b64(&self.public_key).map_err(|_| "invalid_signer")?;
        verify_ed25519_b64(
            &key,
            &self.message(&pair.peer_pin, &pair.local_pin, swarm),
            &self.signature,
        )
        .map_err(|_| "invalid_signature")?;
        if self.id != id
            || self.sha256 != digest
            || self.size == 0
            || self.size.div_ceil(monarr_storage::payload::BLOCK as u64) > u32::MAX as u64
            || validate_hex32(&self.pieces_root, "pieces_root").is_err()
        {
            return Err("unapproved_manifest");
        }
        Ok(Manifest {
            id: self.id,
            object_id: String::new(),
            sha256: self.sha256,
            pieces_root: self.pieces_root,
            size: self.size,
            public_key: self.public_key,
            signature: self.signature,
            paired: None,
        })
    }
}

impl ReceiveContext {
    fn for_pair(pair: &Pair, recipient: String) -> Self {
        // Same pin as Options::open, including the transport mode. The
        // remote manifest signer is authenticated separately in Entry.source.
        let tls = json!([
            pair.local_pin,
            pair.peer_pin,
            pair.signer.public_key_b64(),
            pair.isolated
        ])
        .to_string();
        Self { recipient, tls }
    }
}

#[derive(Serialize, Deserialize)]
struct Grant {
    id: String,
    binding: String,
    peer: String,
    subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff_tls: Option<String>,
    issued_at: i64,
    expires_at: i64,
    revoked: bool,
}

impl Journal {
    fn save_grant(&self, g: &Grant) -> Result<()> {
        let record = serde_json::to_string(g).map_err(|_| "invalid_grant")?;
        let signature = self
            .signer
            .sign_b64(format!("mycelium.export.v1/{record}").as_bytes());
        self.db
            .execute(
                "INSERT INTO paired_exports(id,record,signature) VALUES(?1,?2,?3)
             ON CONFLICT(id) DO UPDATE SET record=excluded.record,signature=excluded.signature",
                params![g.id, record, signature],
            )
            .map_err(|_| "journal_unavailable")?;
        Ok(())
    }

    fn grant(&self, id: &str) -> Result<Grant> {
        if !valid_id(id) {
            return Err("missing_grant");
        }
        let (body, sig): (String, String) = self
            .db
            .query_row(
                "SELECT record,signature FROM paired_exports WHERE id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| "journal_unavailable")?
            .ok_or("missing_grant")?;
        verify_ed25519_b64(
            &self.signer.public_key_bytes(),
            format!("mycelium.export.v1/{body}").as_bytes(),
            &sig,
        )
        .map_err(|_| "invalid_grant")?;
        let grant: Grant = serde_json::from_str(&body).map_err(|_| "invalid_grant")?;
        if grant.id != id {
            return Err("invalid_grant");
        }
        Ok(grant)
    }

    fn existing_grant(&self, binding: &str) -> Result<Option<Grant>> {
        let id = self
            .db
            .query_row(
                "SELECT id FROM paired_exports
            WHERE json_extract(record,'$.binding')=?1
            AND json_extract(record,'$.revoked')=0
            AND json_extract(record,'$.expires_at')>?2 LIMIT 1",
                params![binding, now()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| "journal_unavailable")?;
        id.map(|id| self.grant(&id)).transpose()
    }

    fn grants(&self, after: &str) -> Result<Vec<Grant>> {
        let mut q = self
            .db
            .prepare("SELECT id FROM paired_exports WHERE id>?1 ORDER BY id LIMIT 101")
            .map_err(|_| "journal_unavailable")?;
        let rows = q
            .query_map([after], |r| r.get::<_, String>(0))
            .map_err(|_| "journal_unavailable")?;
        rows.map(|row| self.grant(&row.map_err(|_| "invalid_grant")?))
            .collect()
    }
}

impl Daemon {
    pub(crate) fn paired_authority(&self, role: &str) -> Result<(&Pair, String, String)> {
        let pair = self.pair.as_ref().ok_or("paired_transport_disabled")?;
        if pair.isolated {
            return Ok((pair, "isolated".to_owned(), "isolated".to_owned()));
        }
        let (member, _, _) = pair.approval(&self.auth, role)?;
        let subject = member.transport_subject();
        Ok((pair, subject, member.swarm_id))
    }

    pub(crate) async fn grant(&self, id: String, ttl_seconds: u32) -> Result<Value> {
        if !(1..=7 * ttl()).contains(&ttl_seconds) {
            return Err("invalid_grant_lifetime");
        }
        let entry = self.get(&id)?;
        let (obj, _) = self.check(&entry).await?;
        let (pair, subject, _) = self.paired_authority("export")?;
        if pair.listen.is_none() {
            return Err("paired_listener_disabled");
        }
        let journal = self.journal()?;
        pair.check_handoff(&entry, &subject)?;
        if let Some(existing) = journal.existing_grant(&id)? {
            if existing.issued_at > now()
                || existing.peer != pair.peer_pin
                || existing.subject != subject
                || existing.handoff_tls.as_deref()
                    != pair.handoff.then_some(pair.local_pin.as_str())
                || existing.expires_at - existing.issued_at != i64::from(ttl_seconds)
            {
                return Err("grant_active");
            }
            return Ok(json!({"ok":true,"reused":true,"export_id":existing.id,
                "expires_at":existing.expires_at,"size":obj.size,"sha256":obj.sha256}));
        }
        let mut bytes = [0u8; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| "randomness_unavailable")?;
        let issued_at = now();
        let grant = Grant {
            id: hex::encode(bytes),
            binding: id,
            peer: pair.peer_pin.clone(),
            subject,
            handoff_tls: pair.handoff.then(|| pair.local_pin.clone()),
            issued_at,
            expires_at: issued_at + i64::from(ttl_seconds),
            revoked: false,
        };
        journal.save_grant(&grant)?;
        Ok(
            json!({"ok":true,"reused":false,"export_id":grant.id,"expires_at":grant.expires_at,
            "size":obj.size,"sha256":obj.sha256}),
        )
    }

    pub(crate) fn revoke(&self, id: String) -> Result<Value> {
        // Revoke remains available with a disconnected, expired or disabled peer.
        let journal = self.journal()?;
        let mut grant = journal.grant(&id)?;
        if !grant.revoked {
            grant.revoked = true;
            journal.save_grant(&grant)?;
        }
        Ok(json!({"ok":true,"export_id":id,"revoked":true}))
    }

    pub(crate) fn exports(&self, after: Option<String>) -> Result<Value> {
        if after.as_ref().is_some_and(|id| !valid_id(id)) {
            return Err("invalid_cursor");
        }
        let mut grants = self.journal()?.grants(after.as_deref().unwrap_or(""))?;
        let next = if grants.len() > 100 {
            grants.pop();
            grants.last().map(|g| g.id.clone())
        } else {
            None
        };
        let rows: Vec<_> = grants
            .into_iter()
            .map(|g| {
                let active = self.allowed(&g.id).is_ok();
                json!({"export_id":g.id,"binding_id":g.binding,"expires_at":g.expires_at,
                "active":active,"revoked":g.revoked})
            })
            .collect();
        Ok(json!({"ok":true,"exports":rows,"next":next}))
    }

    fn allowed(&self, id: &str) -> Result<Grant> {
        let (pair, subject, _) = self.paired_authority("export")?;
        let grant = self.journal()?.grant(id)?;
        if grant.revoked
            || grant.issued_at > now()
            || grant.expires_at <= now()
            || grant.subject != subject
            || grant.handoff_tls.as_deref() != pair.handoff.then_some(pair.local_pin.as_str())
            || grant.peer != pair.peer_pin
            || pair.listen.is_none()
        {
            return Err("grant_inactive");
        }
        let entry = self.get(&grant.binding)?;
        entry.active()?;
        pair.check_handoff(&entry, &subject)?;
        Ok(grant)
    }

    pub(crate) async fn export(&self, query: Query) -> Result<Reply> {
        let id = match &query {
            Query::Manifest { id } | Query::Block { id, .. } => id.clone(),
        };
        let grant = self.allowed(&id)?;
        let reply = match query {
            Query::Manifest { id } => {
                let entry = self.get(&grant.binding)?;
                self.check(&entry).await?;
                let (pair, _, swarm) = self.paired_authority("export")?;
                Reply::Manifest {
                    file: TransferFile::from_binding(pair, id, entry.active()?, &swarm),
                }
            }
            Query::Block { id, offset } => {
                let mut block = self.read(grant.binding, offset, None).await?;
                Reply::Block {
                    id,
                    offset,
                    data_base64: block["data_base64"]
                        .as_str()
                        .ok_or("read_unavailable")?
                        .to_owned(),
                    proof: serde_json::from_value(block["proof"].take())
                        .map_err(|_| "proof_unavailable")?,
                }
            }
        };
        // A revocation racing storage I/O must withhold the pending reply.
        self.allowed(&id)?;
        Ok(reply)
    }

    pub(crate) async fn remote_source(&self, id: &str, digest: &str) -> Result<Manifest> {
        let (pair, subject, swarm) = self.paired_authority("receive")?;
        if pair.peer.is_none() {
            return Err("no_configured_peer");
        }
        let Reply::Manifest { file } = pair
            .request(&self.auth, Query::Manifest { id: id.into() })
            .await?
        else {
            return Err("invalid_manifest");
        };
        let mut source = file.verified(pair, id, digest, &swarm)?;
        let context = ReceiveContext::for_pair(pair, subject);
        self.journal()?.check_pin("recipient", &context.recipient)?;
        self.journal()?.check_pin("peer", &source.public_key)?;
        source.paired = Some(context);
        self.check_recipient(&source)?;
        Ok(source)
    }

    pub(crate) fn check_recipient(&self, source: &Manifest) -> Result<()> {
        match (&self.pair, &source.paired) {
            (None, None) => Ok(()),
            (Some(_), Some(expected)) => {
                let (pair, subject, _) = self.paired_authority("receive")?;
                if &ReceiveContext::for_pair(pair, subject) != expected {
                    return Err("authority_changed");
                }
                Ok(())
            }
            _ => Err("authority_changed"),
        }
    }

    pub(crate) async fn remote_block(&self, id: &str, offset: u64) -> Result<Value> {
        let (pair, subject, _) = self.paired_authority("receive")?;
        if !self.journal()?.check_pin("recipient", &subject)? {
            return Err("authority_changed");
        }
        let Reply::Block {
            id,
            offset,
            data_base64,
            proof,
        } = pair
            .request(
                &self.auth,
                Query::Block {
                    id: id.into(),
                    offset,
                },
            )
            .await?
        else {
            return Err("invalid_block");
        };
        if self.paired_authority("receive")?.1 != subject {
            return Err("authority_changed");
        }
        Ok(json!({"id":id,"offset":offset,"data_base64":data_base64,"proof":proof}))
    }
}
