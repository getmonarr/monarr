pub(crate) mod read_api;

use crate::journal::{Entry, Journal, Phase, Result};
use crate::season::{ExpectedFile, SeasonFile};
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::Subcommand;
use monarr_storage::payload::{Client, Health, Object, BLOCK, MAX_READ};
use monarr_swarm::catalog::{CatalogQuery, SwarmCatalogEngine};
use monarr_swarm::SwarmModule;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Subcommand, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Issue a two-minute invitation for status.read. Add catalog.read explicitly.
    InviteReader {
        #[arg(long, allow_hyphen_values = true)]
        client: String,
        #[arg(long)]
        product: mycelium_api::Product,
        #[arg(long)]
        #[serde(default)]
        catalog: bool,
        /// Also delegate private follows to this independent operator public key.
        #[arg(long, requires = "catalog", allow_hyphen_values = true)]
        follow_operator: Option<String>,
        /// Required only for monarr-web. Compare with the signed-in administrator's pairing view.
        #[arg(long, conflicts_with = "follow_operator")]
        web_subject: Option<String>,
    },
    /// Activate a matching reader challenge after confirming it on both sides.
    ApproveReader {
        #[arg(long)]
        confirm: String,
        #[arg(long, allow_hyphen_values = true)]
        acceptance: String,
        /// Separate operator signature, required only for a follow delegation.
        #[arg(long, allow_hyphen_values = true)]
        operator_proof: Option<String>,
    },
    /// Withdraw an invitation or grant. Safe to repeat.
    RevokeReader {
        #[arg(long)]
        id: String,
    },
    /// List active local reader grants for review or revocation.
    Readers {},
    /// Renew the configured local CAPMail membership.
    Authenticate {},
    /// Verify one issuer-approved catalog entry. Install locally only with --execute.
    ImportRescueManifest {
        #[arg(long)]
        id: String,
        #[arg(long)]
        #[serde(default)]
        execute: bool,
    },
    /// Check one operator-approved assignment. Serve one proof only with --execute.
    AnswerRescue {
        #[arg(long)]
        id: String,
        #[arg(long)]
        #[serde(default)]
        execute: bool,
    },
    /// Inspect or settle authenticated, witnessed service evidence.
    Rewards {
        #[command(subcommand)]
        command: crate::rewards::Command,
    },
    /// Authorize this exact binding for the single pinned paired recipient.
    Grant {
        #[arg(long)]
        id: String,
        #[arg(long,default_value_t=crate::export::ttl())]
        #[serde(default = "crate::export::ttl")]
        ttl_seconds: u32,
    },
    /// Persistently withdraw a paired export by its export ID.
    Revoke {
        #[arg(long)]
        id: String,
    },
    /// Inspect paired export grants and their expiration times.
    Exports {
        #[arg(long)]
        after: Option<String>,
    },
    /// Inspect local readiness and service capabilities.
    Status {},
    /// Search active records in the local private catalog.
    Catalog {
        #[arg(long, default_value = "")]
        #[serde(default)]
        query: String,
    },
    /// Authorize local read-only service for a broker-verified file.
    Bind {
        #[arg(long)]
        object_id: String,
        #[arg(long)]
        sha256: String,
    },
    /// Verify a local receipt and its broker reference.
    Inspect {
        #[arg(long)]
        id: String,
    },
    /// List up to 50 binding records, starting after an optional opaque id.
    Bindings {
        #[arg(long)]
        after: Option<String>,
    },
    /// List transfers including resumable ones. No raw paths.
    Transfers {
        #[arg(long)]
        after: Option<String>,
    },
    /// Read up to 256 KiB from a verified file.
    Read {
        #[arg(long)]
        id: String,
        #[arg(long)]
        offset: u64,
        #[arg(long)]
        length: u32,
    },
    /// Serve one proof-bearing block to an explicitly connected local peer.
    Block {
        #[arg(long)]
        id: String,
        #[arg(long)]
        offset: u64,
    },
    /// Receive a file from the configured local peer. Retry to resume in place.
    Receive {
        #[arg(long)]
        id: String,
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        max_blocks: Option<u32>,
    },
    /// Preview or receive a group of ID:SHA256 files, in the requested order.
    Season {
        #[arg(long = "file", required = true)]
        files: Vec<SeasonFile>,
        // An IPC caller can pin the complete ordered preview. The operator
        // CLI keeps accepting the original --file ID:SHA256 arguments.
        #[arg(skip)]
        #[serde(
            default,
            deserialize_with = "crate::season::read_layout",
            skip_serializing_if = "Option::is_none"
        )]
        expected_layout: Option<Vec<ExpectedFile>>,
        #[arg(long)]
        #[serde(default)]
        execute: bool,
        #[arg(long)]
        max_blocks: Option<u32>,
    },
    /// Retire the local reference only. Existing files are retained.
    Detach {
        #[arg(long)]
        id: String,
    },
}

pub struct Daemon {
    pub(crate) auth: crate::auth::Auth,
    pub(crate) rewards: crate::rewards::Rewards,
    pub(crate) pair: Option<crate::pair::Pair>,
    swarm: Arc<SwarmModule>,
    db: Mutex<Journal>,
    mutations: tokio::sync::Mutex<()>,
    storage: Option<Client>,
    responder: Option<crate::responder::Responder>,
    readers: Option<read_api::Readers>,
    pub(crate) peer: Option<PathBuf>,
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

const STORAGE: &str = "storage_unavailable";

impl Daemon {
    pub fn new(
        swarm: Arc<SwarmModule>,
        journal: Journal,
        storage: Option<PathBuf>,
        peer: Option<PathBuf>,
        pair: Option<crate::pair::Pair>,
        auth: crate::auth::Auth,
        rewards: crate::rewards::Rewards,
    ) -> std::io::Result<Self> {
        let storage = storage.map(Client::new);
        // All saved entries (including partials and detached bindings)
        // were authenticated against a single pool on Journal::open.
        // Restore it before even a status probe can select the wrong pool.
        if let Some(client) = &storage {
            if let Some(entry) = journal
                .list("", 1, None)
                .map_err(std::io::Error::other)?
                .first()
            {
                client.pin_pool(&entry.pool)?;
            }
        }
        Ok(Self {
            pair,
            auth,
            rewards,
            swarm,
            db: Mutex::new(journal),
            mutations: tokio::sync::Mutex::new(()),
            storage,
            responder: None,
            readers: None,
            peer,
        })
    }

    pub(crate) fn local_only(&self) -> bool {
        self.pair.is_none() && self.responder.is_none()
    }

    pub(crate) fn responder_only(&self) -> bool {
        self.responder.is_some() && self.pair.is_none() && self.peer.is_none()
    }

    pub(crate) fn with_responder(mut self, responder: Option<crate::responder::Responder>) -> Self {
        self.responder = responder;
        self
    }

    pub(crate) fn journal(&self) -> Result<MutexGuard<'_, Journal>> {
        self.db.lock().map_err(|_| "journal_unavailable")
    }

    pub(crate) async fn broker(&self) -> Result<(&Client, Health)> {
        let client = self.storage.as_ref().ok_or("storage_not_configured")?;
        let health = client.health().await.map_err(|error| {
            if error.kind() == ErrorKind::PermissionDenied {
                "storage_pool_changed"
            } else {
                STORAGE
            }
        })?;
        self.journal()?.check_pool(&health.pool_id)?;
        Ok((client, health))
    }

    async fn confirmed_absent(&self, client: &Client, entry: &Entry) -> bool {
        // A missing socket also reports NotFound. Confirm the live authority
        // before forgetting an intent or finalizing a detach.
        client
            .inspect(&entry.owner())
            .await
            .is_err_and(|e| e.kind() == ErrorKind::NotFound)
            && self
                .broker()
                .await
                .is_ok_and(|(_, h)| h.pool_id == entry.pool)
    }

    pub(crate) fn get(&self, id: &str) -> Result<Entry> {
        if !valid_id(id) {
            return Err("invalid_id");
        }
        self.journal()?.load(id)?.ok_or("missing_binding")
    }

    pub(crate) async fn check(&self, entry: &Entry) -> Result<(Object, Value)> {
        let manifest = entry.active()?;
        let (client, health) = self.broker().await?;
        if entry.pool != health.pool_id {
            return Err("storage_pool_changed");
        }
        let obj = client
            .inspect(&entry.owner())
            .await
            .map_err(|_| "binding_unavailable")?;
        let reply = manifest.projection(&obj)?;
        Ok((obj, reply))
    }

    async fn status(&self) -> Result<Value> {
        let (catalog, seq, _) = self
            .swarm
            .catalog_status()
            .await
            .map_err(|_| "catalog_unavailable")?;
        let health = self.broker().await.ok().map(|(_, h)| h);
        let transport = self
            .swarm
            .backend_if_open()
            .await
            .is_some_and(|b| b.has_live_transport());
        let cursor = match self.swarm.backend_if_open().await {
            Some(backend) => SwarmCatalogEngine::from_db(backend.catalog_db().clone())
                .sync_state()
                .await
                .ok()
                .map(|state| state.log_seq),
            None => None,
        };
        let journal = self.journal()?;
        // Sample only after the asynchronous checks. A peer must still present
        // its own reciprocal issuer approval on the authenticated connection.
        let pair = self.pair.as_ref();
        let pins = pair.map(|p| (p.local_pin.as_str(), p.peer_pin.as_str()));
        let (capmail, receive, export) = self.auth.status_matching(pins, |role, member, permit| {
            pair.is_some_and(|p| p.allows_member(role, member, permit))
        });
        let can_receive = pair.is_some_and(|p| p.peer.is_some() && (p.isolated || receive));
        let can_export = pair.is_some_and(|p| p.listen.is_some() && (p.isolated || export));
        Ok(json!({
            "catalog_sync_cursor":cursor,
            "ok":true, "version":1,"service":"myceliumd","ready":catalog,"local_only":self.local_only(),
            "rescue_responder_configured":self.responder.is_some(),
            "control_local_only":true,"capmail":capmail,
            "paired_ready":self.pair.is_some(),"paired_listen":self.pair.as_ref().and_then(|p|p.listen),
            "member_transport_version":2,"local_receive_authorized":can_receive,"local_export_authorized":can_export,
            "paired_peer":self.pair.as_ref().is_some_and(|p|p.peer.is_some()),
            "isolated_pair":self.pair.as_ref().is_some_and(|p|p.isolated),
            "handoff":pair.is_some_and(|p|p.handoff),
            "tls_certificate_sha256":self.pair.as_ref().map(|p|&p.local_pin),
            "tls_peer_sha256":self.pair.as_ref().map(|p|&p.peer_pin),
            "profile_id":journal.profile(), "catalog_ready":catalog, "catalog_sequence":seq,
            "storage_ready":health.is_some(),"transport_ready":transport,
            "storage_pool_id":health.as_ref().map(|h|&h.pool_id),
            "storage_writable":health.is_some_and(|h|h.allow_writes),
            "peer_configured":self.peer.is_some() || self.pair.as_ref().is_some_and(|p|p.peer.is_some()),"binding_count":journal.count()?,
        }))
    }

    async fn catalog(&self, query: String) -> Result<Value> {
        if query.len() > 256 || query.chars().any(char::is_control) {
            return Err("invalid_query");
        }
        let backend = self
            .swarm
            .backend_if_open()
            .await
            .ok_or("catalog_unavailable")?;
        let engine = SwarmCatalogEngine::from_db(backend.catalog_db().clone());
        let local_query = query.trim().to_ascii_lowercase();
        let filter = CatalogQuery {
            fts: (!query.trim().is_empty()).then_some(query),
            limit: 50,
            ..Default::default()
        };
        let hits = engine
            .search(filter)
            .await
            .map_err(|_| "catalog_search_failed")?;
        let releases: Vec<_> = hits
            .into_iter()
            .filter(|h| h.quarantined_state == "active")
            .map(|h| {
                json!({"id":h.log_seq,"title":h.title,"size":h.total_bytes,
                "media_kind":h.media_kind,"season":h.season,"episode":h.episode,
                "freeleech":h.is_freeleech})
            })
            .collect();
        // Local availability cannot confer catalog approval, membership or
        // service credit. An unavailable broker must not hide catalog hits.
        let mut local = vec![];
        let mut unavailable = false;
        if self.storage.is_some() {
            let entries = self.journal()?.list("", 50, Some(&local_query))?;
            for entry in entries {
                match self.check(&entry).await {
                    Ok((_, verified)) => local.push(verified),
                    Err(_) => unavailable = true,
                }
            }
        }
        Ok(json!({"ok":true,"releases":releases,"local_matches":local,
            "local_unavailable":unavailable,
            "local_note":"Verified local files only. No swarm approval, publication, or service credit."}))
    }

    async fn list(&self, after: Option<String>, transfers: bool) -> Result<Value> {
        if after.as_deref().is_some_and(|s| !valid_id(s)) {
            return Err("invalid_cursor");
        }
        let mut entries = self.journal()?.list(
            after.as_deref().unwrap_or(""),
            51,
            (!transfers).then_some(""),
        )?;
        let cursor = if entries.len() > 50 {
            entries.pop();
            entries.last().map(|e| e.id.clone())
        } else {
            None
        };
        let mut rows = vec![];
        for entry in entries {
            if transfers {
                rows.push(
                    json!({"id":entry.id,"state":entry.phase,"offset":entry.offset,
                    "size":entry.size,"received":entry.source.starts_with("peer:")}),
                );
            } else if entry.phase == Phase::Verified {
                rows.push(self.check(&entry).await?.1);
            }
        }
        Ok(if transfers {
            json!({"ok":true,"transfers":rows,"next":cursor})
        } else {
            json!({"ok":true,"bindings":rows,"next":cursor})
        })
    }

    async fn bind(&self, object_id: String, digest: String) -> Result<Value> {
        if !valid_id(&object_id) || monarr_swarm_crypto::validate_hex32(&digest, "sha256").is_err()
        {
            return Err("invalid_object_or_digest");
        }
        let (client, health) = self.broker().await?;
        let mut entry =
            self.journal()?
                .begin(health.pool_id, digest, format!("bind:{object_id}"), 0)?;
        if entry.phase == Phase::Verified {
            let (obj, binding) = self.check(&entry).await?;
            if obj.object_id != object_id {
                return Err("object_conflict");
            }
            return Ok(json!({"ok":true,"binding":binding,"reused":true}));
        }
        let obj = match client
            .bind_if(&entry.owner(), &object_id, &entry.digest)
            .await
        {
            Ok(obj) => obj,
            Err(error) => {
                if matches!(error.kind(), ErrorKind::InvalidData | ErrorKind::NotFound)
                    && self.confirmed_absent(client, &entry).await
                {
                    self.journal()?.abandon_refused_bind(&entry)?;
                }
                return Err("binding_refused");
            }
        };
        if obj.object_id != object_id {
            return Err("object_conflict");
        }
        self.journal()?.complete(&mut entry, &obj)?;
        Ok(json!({"ok":true,"binding":entry.active()?.projection(&obj)?,"reused":false}))
    }

    async fn detach(&self, id: String) -> Result<Value> {
        let mut entry = self.get(&id)?;
        if entry.phase != Phase::Detached {
            if !matches!(entry.phase, Phase::Verified | Phase::Releasing) {
                return Err("binding_not_active");
            }
            let (client, health) = self.broker().await?;
            if entry.pool != health.pool_id {
                return Err("storage_pool_changed");
            }
            entry.phase = Phase::Releasing;
            self.journal()?.save(&entry)?;
            match client.detach(&entry.owner()).await {
                Ok(_) => {}
                Err(e)
                    if e.kind() == ErrorKind::NotFound
                        && self.confirmed_absent(client, &entry).await => {}
                Err(_) => return Err("detach_pending"),
            }
            entry.phase = Phase::Detached;
            self.journal()?.save(&entry)?;
        }
        Ok(json!({"ok":true,"id":id,"detached":true}))
    }

    pub(crate) async fn read(&self, id: String, offset: u64, length: Option<u32>) -> Result<Value> {
        let entry = self.get(&id)?;
        let (object, _) = self.check(&entry).await?;
        let block = length.is_none();
        if block && !offset.is_multiple_of(BLOCK as u64) {
            return Err("invalid_offset");
        }
        let n =
            length.unwrap_or_else(|| object.size.saturating_sub(offset).min(BLOCK as u64) as u32);
        if n == 0
            || n > MAX_READ
            || offset
                .checked_add(n as u64)
                .is_none_or(|end| end > object.size)
        {
            return Err("invalid_range");
        }
        let client = self.storage.as_ref().ok_or(STORAGE)?;
        let bytes = client
            .read(&entry.owner(), offset, n)
            .await
            .map_err(|_| "read_unavailable")?;
        let proof = if block {
            Some(
                client
                    .proof(&entry.owner(), offset)
                    .await
                    .map_err(|_| "proof_unavailable")?,
            )
        } else {
            None
        };
        // Respect a revocation that arrived while the data was being read.
        self.get(&id)?.active()?;
        Ok(
            json!({"ok":true,"id":id,"offset":offset,"size":n,"data_base64":STANDARD.encode(bytes),"proof":proof}),
        )
    }

    async fn rescue(
        &self,
        id: &str,
        action: crate::responder::Action,
        execute: bool,
    ) -> Result<Value> {
        let responder = self.responder.as_ref().ok_or("rescue_not_configured")?;
        if !valid_id(id) {
            return Err("invalid_id");
        }
        let backend = self
            .swarm
            .backend_if_open()
            .await
            .ok_or("catalog_unavailable")?;
        if matches!(action, crate::responder::Action::Answer) && execute {
            self.broker().await?;
        }
        responder
            .handle(
                &self.auth,
                &self.db,
                backend.catalog_db().clone(),
                id,
                action,
                execute,
            )
            .await
    }

    pub async fn execute(&self, request: Request) -> Result<Value> {
        if self.responder_only()
            && matches!(request, Request::Receive { .. } | Request::Season { .. })
        {
            return Err("no_configured_peer");
        }
        let _writer = match request {
            Request::Detach { .. } | Request::Bind { .. } | Request::Grant { .. } => Some(
                self.mutations
                    .try_lock()
                    .map_err(|_| "mutation_in_progress")?,
            ),
            // Let a concurrent retry reconcile a completed transfer instead
            // of prematurely surfacing a collision. Never queue a revocation.
            Request::Receive { .. } | Request::Season { execute: true, .. } => Some(
                tokio::time::timeout(std::time::Duration::from_secs(5), self.mutations.lock())
                    .await
                    .map_err(|_| "mutation_in_progress")?,
            ),
            _ => None,
        };
        match request {
            Request::InviteReader {
                client,
                product,
                catalog,
                follow_operator,
                web_subject,
            } => {
                self.invite_reader(client, product, catalog, follow_operator, web_subject)
                    .await
            }
            Request::ApproveReader {
                confirm,
                acceptance,
                operator_proof,
            } => {
                self.approve_reader(confirm, acceptance, operator_proof)
                    .await
            }
            Request::RevokeReader { id } => self.revoke_reader(id),
            Request::Readers {} => self.list_readers(),
            Request::AnswerRescue { id, execute } => {
                self.rescue(&id, crate::responder::Action::Answer, execute)
                    .await
            }
            Request::ImportRescueManifest { id, execute } => {
                self.rescue(&id, crate::responder::Action::Import, execute)
                    .await
            }
            Request::Authenticate {} => self.auth.refresh().await,
            Request::Rewards { command } => {
                self.rewards
                    .execute(command, &self.auth, &self.swarm, &self.db)
                    .await
            }
            Request::Grant { id, ttl_seconds } => self.grant(id, ttl_seconds).await,
            Request::Exports { after } => self.exports(after),
            Request::Revoke { id } => self.revoke(id),
            Request::Status {} => self.status().await,
            Request::Catalog { query } => self.catalog(query).await,
            Request::Bind { object_id, sha256 } => self.bind(object_id, sha256).await,
            Request::Inspect { id } => {
                let entry = self.get(&id)?;
                Ok(
                    json!({"ok":true,"storage_pool_id":entry.pool,"binding":self.check(&entry).await?.1}),
                )
            }
            Request::Bindings { after } => self.list(after, false).await,
            Request::Transfers { after } => self.list(after, true).await,
            Request::Read { id, offset, length } => self.read(id, offset, Some(length)).await,
            Request::Block { id, offset } => self.read(id, offset, None).await,
            Request::Receive {
                id,
                sha256,
                max_blocks,
            } => self.receive(id, sha256, max_blocks).await,
            Request::Season {
                files,
                expected_layout,
                execute,
                max_blocks,
            } => {
                self.season(files, expected_layout, execute, max_blocks)
                    .await
            }
            Request::Detach { id } => self.detach(id).await,
        }
    }
}

#[cfg(test)]
mod status_tests {
    #[tokio::test]
    async fn paired_permissions_follow_the_active_mailbox_session_and_both_pins() {
        let profile = tempfile::tempdir().unwrap();
        let db = monarr_swarm::SwarmDb::open(&profile.path().join("swarm.db")).unwrap();
        let signer = monarr_swarm_crypto::SwarmSigningKey::generate().unwrap();
        let local = "13".repeat(32);
        let peer = "24".repeat(32);
        let auth = crate::auth::fixture_with_peer(
            profile.path(),
            db,
            signer.public_key_b64(),
            peer.clone(),
            local.clone(),
            vec!["receive".into(), "export".into()],
        )
        .await;
        let pins = Some((local.as_str(), peer.as_str()));
        let (capmail, receive, export) = auth.status_with_pair(pins);
        assert_eq!(capmail["authenticated"], true);
        assert!(receive && export);
        for mismatched in [
            None,
            Some((peer.as_str(), peer.as_str())),
            Some((local.as_str(), local.as_str())),
        ] {
            let (current, receive, export) = auth.status_with_pair(mismatched);
            assert_eq!(current, capmail);
            assert!(!receive && !export);
        }

        // This fixture has no on-disk mailbox credentials. A failed refresh
        // invalidates both permissions even though the permit hasn't expired.
        assert!(auth.refresh().await.is_err());
        let (inactive, receive, export) = auth.status_with_pair(pins);
        assert_eq!(inactive["authenticated"], false);
        assert!(!receive && !export);
    }
}
