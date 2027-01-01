//! Membership is independent of mailbox activity. The runtime can recover
//! after expiry using the long-lived enrolled node key and a dedicated issuer.
//! No witness keys are stored here. Only a signed package can advance standing.
use super::*;
use chrono::{DateTime, Utc};
use monarr_core::SecretVault;
use monarr_db::Database;
use monarr_swarm_crypto::{canonical_json_bytes, certs::SwarmStandingLease, SwarmSigningKey};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use uuid::Uuid;

#[cfg(unix)]
mod standalone;
pub(crate) mod timing;
#[cfg(unix)]
pub use standalone::ProfileRenewalStage;

const SOURCE: &str = "swarm.renewal_source";
const PENDING: &str = "swarm.renewal_pending";
const NODE: &str = "swarm.node_ed25519_pkcs8";
const MAILBOX: &str = "swarm.capmail_token";
const LEASE: &str = "swarm.standing_lease";
const PSK: &str = "swarm.epoch_psk";
const MAX_BUNDLE: usize = 256 * 1024;
const MAX_PENDING: usize = MAX_BUNDLE + 512; // Version and Vault snapshot wrapper.

#[derive(Clone, Serialize)]
pub(crate) struct RenewalStatus {
    pub checked_at: Option<DateTime<Utc>>,
    pub transport_ready: bool,
    state: &'static str,
    source_configured: bool,
    last_attempt: Option<DateTime<Utc>>,
    governance_generation: Option<u64>,
    last_governance_sync: Option<DateTime<Utc>>,
    last_installed: Option<DateTime<Utc>>,
    // Only this process can attest to installing the response from its
    // own issuer request. Recovery or a manual Vault change is different.
    #[serde(skip)]
    pub(crate) last_issuer_lease: Option<Uuid>,
    next_check: Option<DateTime<Utc>>,
}
impl Default for RenewalStatus {
    fn default() -> Self {
        Self {
            checked_at: None,
            transport_ready: false,
            state: "not_started",
            source_configured: false,
            last_attempt: None,
            governance_generation: None,
            last_governance_sync: None,
            last_installed: None,
            last_issuer_lease: None,
            next_check: None,
        }
    }
}

fn denied(msg: &str) -> MonarrError {
    MonarrError::Policy(msg.into())
}
fn database(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source<'a> {
    #[serde(default)]
    sync_governance: bool,
    url: &'a str,
    token: &'a str,
    #[serde(borrow)]
    tls_root_der: Option<&'a str>,
}

impl<'a> Source<'a> {
    fn parse(secret: &'a SecretString) -> Result<Self> {
        let invalid = || denied("invalid renewal service configuration");
        let s: Self = serde_json::from_str(secret.expose_secret()).map_err(|_| invalid())?;
        s.validate()?;
        Ok(s)
    }

    fn validate(&self) -> Result<()> {
        let invalid = || denied("invalid renewal service configuration");
        let s = self;
        let url = url::Url::parse(s.url).map_err(|_| invalid())?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (s.sync_governance && (url.path() != "/renew" || !s.url.ends_with("/renew")))
            || s.url.trim() != s.url
            || s.url.contains('\\')
            || s.token.len() < 32
            || s.token.len() > 4096
            || !s.token.bytes().all(|b| b.is_ascii_graphic())
            || ["cap1.", "scap1.", "svch1."]
                .iter()
                .any(|prefix| s.token.starts_with(prefix))
        {
            return Err(invalid());
        }
        Ok(())
    }

    async fn request(&self, request: Value) -> Result<SecretString> {
        self.request_with_hint(request).await.map(|(body, _)| body)
    }

    async fn request_with_hint(
        &self,
        request: Value,
    ) -> Result<(SecretString, Option<governance::EpochHint>)> {
        let mut builder = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8));
        if let Some(der) = self.tls_root_der {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(der)
                .map_err(|_| denied("invalid issuer TLS pin"))?;
            let cert = reqwest::Certificate::from_der(&bytes)
                .map_err(|_| denied("invalid issuer TLS pin"))?;
            builder = builder
                .tls_built_in_root_certs(false)
                .add_root_certificate(cert);
        }
        let client = builder
            .build()
            .map_err(|_| denied("renewal client unavailable"))?;
        self.fetch(&client, request).await
    }

    async fn fetch(
        &self,
        client: &reqwest::Client,
        request: Value,
    ) -> Result<(SecretString, Option<governance::EpochHint>)> {
        let failed = || denied("renewal source unavailable");
        let mut response = client
            .post(self.url)
            .bearer_auth(self.token)
            .header("Cache-Control", "no-store")
            .json(&request)
            .send()
            .await
            .map_err(|_| failed())?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .content_length()
                .is_some_and(|s| s > MAX_BUNDLE as u64)
        {
            return Err(failed());
        }
        let hint = self.epoch_hint(response.headers());
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(part) = response.chunk().await.map_err(|_| failed())? {
            if bytes.len() + part.len() > MAX_BUNDLE {
                return Err(failed());
            }
            bytes.extend_from_slice(&part);
        }
        let body = SecretString::new(std::str::from_utf8(&bytes).map_err(|_| failed())?);
        Ok((body, hint))
    }
}

#[derive(Serialize)]
struct Request {
    domain: &'static str,
    swarm_id: String,
    member_id: String,
    previous_lease_id: Option<String>,
    governance_generation: u64,
    epoch_day: i64,
    issued_at: i64,
    nonce: Uuid,
}
impl SwarmDb {
    async fn renewal_request(&self, node: &SecretString) -> Result<Option<Value>> {
        self.signed_request(node, renewal::REQUEST_DOMAIN).await
    }

    async fn signed_request(
        &self,
        node: &SecretString,
        domain: &'static str,
    ) -> Result<Option<Value>> {
        let now = Utc::now().timestamp();
        let row=self.call_conn(move |c| c.query_row(
            "SELECT i.swarm_id, i.member_id, i.node_pubkey_b64,
               (SELECT lease_id FROM swarm_standing_leases l WHERE l.member_id=i.member_id
                 AND revoked_at IS NULL ORDER BY julianday(issued_at) DESC LIMIT 1),
               (SELECT MAX(epoch_num) FROM swarm_governance_epochs)
             FROM swarm_identity i JOIN swarm_controls c USING(singleton)
             WHERE c.cryo=0 AND NOT EXISTS (SELECT 1 FROM swarm_revocation_deltas
                WHERE target_id IN (i.member_id,i.node_pubkey_b64,i.cluster_supernode_id,i.sponsor_cert_id))",
            [],|r|Ok((r.get::<_,String>(2)?, Request{
                domain,swarm_id:r.get(0)?,member_id:r.get(1)?,
                previous_lease_id:r.get(3)?,governance_generation:r.get(4)?,
                epoch_day: now.div_euclid(86400),issued_at:now,nonce:Uuid::new_v4()
            }))).optional().map_err(database)).await?;
        let Some((pk, payload)) = row else {
            return Ok(None);
        };
        let invalid = || denied("renewal requires the enrolled node key");
        let der = base64::engine::general_purpose::STANDARD
            .decode(node.expose_secret().trim())
            .map_err(|_| invalid())?;
        let signer = SwarmSigningKey::from_pkcs8_der(Zeroizing::new(der)).map_err(|_| invalid())?;
        if signer.public_key_b64() != pk {
            return Err(invalid());
        }
        let bytes = canonical_json_bytes(&payload).map_err(|_| invalid())?;
        Ok(Some(
            json!({"payload":payload,"signature":signer.sign_b64(&bytes)}),
        ))
    }
}

struct Sealed {
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
}

// Read the mailbox alongside the four renewal inputs in one SQLite snapshot.
// Mailbox rotation has no bearing on staged renewal validity. A re-seal of the same
// plaintext is a new operator decision too. Bind the row name and lengths
// so that absence, insertion and replacement all change the stamp.
struct Snapshot {
    slots: BTreeMap<String, Sealed>,
    stamp: [u8; 32],
}

impl Snapshot {
    fn load(conn: &rusqlite::Connection) -> Result<Self> {
        let mut stmt = conn
            .prepare("SELECT key,nonce,ciphertext FROM secrets_vault WHERE key IN (?1,?2,?3,?4,?5) ORDER BY key")
            .map_err(database)?;
        let mut rows = stmt
            .query([SOURCE, NODE, LEASE, PSK, MAILBOX])
            .map_err(database)?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"monarr.swarm.renewal.vault.v1");
        let mut slots = BTreeMap::new();
        while let Some(row) = rows.next().map_err(database)? {
            let name: String = row.get(0).map_err(database)?;
            let sealed = Sealed {
                nonce: row.get(1).map_err(database)?,
                ciphertext: row.get(2).map_err(database)?,
            };
            if name != MAILBOX {
                for field in [name.as_bytes(), &sealed.nonce, &sealed.ciphertext] {
                    hash.update(&(field.len() as u64).to_le_bytes());
                    hash.update(field);
                }
            }
            slots.insert(name, sealed);
        }
        Ok(Self {
            slots,
            stamp: *hash.finalize().as_bytes(),
        })
    }

    fn open(&self, vault: &SecretVault, name: &str) -> Result<Option<SecretString>> {
        self.slots
            .get(name)
            .map(|slot| vault.open(name, &slot.ciphertext, &slot.nonce))
            .transpose()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    version: u8,
    stamp: [u8; 32],
    package: Value,
}

struct Store<'a> {
    db: &'a Database,
    vault: &'a SecretVault,
    swarm: &'a SwarmDb,
}
impl Store<'_> {
    async fn snapshot(&self) -> Result<Snapshot> {
        self.db.with_conn(|c| Snapshot::load(c)).await
    }

    #[cfg(test)]
    async fn read(&self, name: &str) -> Result<Option<SecretString>> {
        let blob = self.db.get_vault_secret_blob(name).await?;
        blob.map(|row| self.vault.open(name, &row.ciphertext, &row.nonce))
            .transpose()
    }

    // The two SQLite databases have different writers. Make the encrypted
    // package durable first. A restart can revalidate and replay it either
    // side of the swarm commit. Promotion of both active secrets is atomic.
    async fn stage(
        &self,
        node: &SecretString,
        raw: &SecretString,
        stamp: [u8; 32],
    ) -> Result<bool> {
        let body = bundle(raw)?;
        self.swarm
            .install_renewal(&body, node, Utc::now(), true)
            .await?;
        let pending = Pending {
            version: 1,
            stamp,
            package: body,
        };
        let encoded = Zeroizing::new(
            serde_json::to_string(&pending).map_err(|_| denied("invalid renewal package"))?,
        );
        if encoded.len() > MAX_PENDING {
            return Err(denied("pending renewal exceeds limit"));
        }
        let (ct, nonce) = self.vault.seal(PENDING, &encoded)?;
        self.db
            .with_conn(move |c| {
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(database)?;
                if Snapshot::load(&tx)?.stamp != stamp {
                    return Ok(false);
                }
                Database::upsert_vault_secret_on_conn(
                    &tx,
                    PENDING,
                    &ct,
                    &nonce,
                    "Pending Mycelium renewal",
                    "",
                )?;
                tx.commit().map_err(database)?;
                Ok(true)
            })
            .await
    }

    async fn promote(&self, node: &SecretString) -> Result<bool> {
        let Some(blob) = self.db.get_vault_secret_blob(PENDING).await? else {
            return Ok(false);
        };
        let raw = self.vault.open(PENDING, &blob.ciphertext, &blob.nonce)?;
        if raw.expose_secret().len() > MAX_PENDING {
            return Err(denied("pending renewal exceeds limit"));
        }
        let Pending {
            version,
            stamp,
            package: body,
        } = serde_json::from_str(raw.expose_secret())
            .map_err(|_| denied("invalid pending renewal"))?;
        if version != 1 || self.snapshot().await?.stamp != stamp {
            return Err(denied("pending renewal inputs changed"));
        }
        let mut slots = Vec::new();
        for (name, field) in [(LEASE, "lease"), (PSK, "epoch_psk")] {
            let value = body[field]
                .as_str()
                .ok_or_else(|| denied("missing renewal material"))?;
            let (ct, nonce) = self.vault.seal(name, value)?;
            slots.push((name, ct, nonce));
        }
        self.swarm
            .install_renewal(&body, node, Utc::now(), false)
            .await?;
        self.db
            .with_conn(move |c| {
                // Recheck under the Vault write lock. Operator edits may
                // have landed while the separate swarm commit was running.
                let tx = c
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(database)?;
                if Snapshot::load(&tx)?.stamp != stamp {
                    return Err(denied("pending renewal inputs changed"));
                }
                if tx
                    .execute(
                        "DELETE FROM secrets_vault WHERE key=?1 AND nonce=?2 AND ciphertext=?3",
                        rusqlite::params![PENDING, blob.nonce, blob.ciphertext],
                    )
                    .map_err(database)?
                    != 1
                {
                    return Err(denied("pending renewal changed"));
                }
                for (name, ct, nonce) in slots {
                    let spec = monarr_core::vault::lookup_known_secret(name)
                        .ok_or_else(|| denied("unknown renewal slot"))?;
                    Database::upsert_vault_secret_on_conn(&tx, name, &ct, &nonce, spec.label, "")?;
                }
                tx.commit().map_err(database)
            })
            .await?;
        Ok(true)
    }
}

fn bundle(raw: &SecretString) -> Result<Value> {
    if raw.expose_secret().len() > MAX_BUNDLE {
        return Err(denied("renewal exceeds limit"));
    }
    serde_json::from_str(raw.expose_secret()).map_err(|_| denied("invalid renewal package"))
}

fn renewal_due(lease: Option<&SecretString>, ready: bool, now: DateTime<Utc>) -> bool {
    if !ready {
        return true;
    }
    let Some(token) = lease.and_then(|v| SwarmStandingLease::decode(v.expose_secret().trim()).ok())
    else {
        return true;
    };
    token.needs_renewal(now)
        || i64::try_from(token.operational_epoch_day).ok()
            != Some(now.timestamp().div_euclid(86400))
}

// A fresh mailbox token does not change the signed renewal threshold. The
// embedded lease verifier rounds its half-life down to whole seconds.
fn membership_wake(
    now: DateTime<Utc>,
    window: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> DateTime<Utc> {
    let midnight = now
        + chrono::Duration::milliseconds(
            86_400_000 - now.timestamp_millis().rem_euclid(86_400_000),
        );
    let normal = midnight.min(now + chrono::Duration::seconds(30));
    let Some((start, end)) = window.filter(|(start, end)| start < end && now < *end) else {
        return normal;
    };
    let midpoint = start + chrono::Duration::seconds((end - start).num_seconds() / 2);
    if now < midpoint {
        normal.min(midpoint)
    } else {
        // Leave time for a second request if a short lease outlives a failed
        // renewal. Hold a one-second floor so a failed issuer cannot spin.
        normal.min(now + ((end - now) / 2).max(chrono::Duration::seconds(1)))
    }
}

impl RenewalStatus {
    fn schedule(&mut self, lease: Option<&SecretString>) {
        let window = lease
            .filter(|_| self.transport_ready)
            .and_then(|v| SwarmStandingLease::decode(v.expose_secret().trim()).ok())
            .map(|lease| (lease.issued_at, lease.expires_at));
        self.next_check = Some(membership_wake(Utc::now(), window));
    }
}

impl SwarmModule {
    async fn hold_node(&self, backend: &MonarrSwarmBackend) {
        if let Some(bridge) = self.capmail_bridge_if_open().await {
            bridge.refresh_token(None).await;
        }
        if let Some(t) = backend.live_transport_arc() {
            t.hold_membership();
        }
    }

    /// Reconcile at boot, then every 30s or sooner for short leases and UTC rollover. The caller
    /// provides a fresh transition guard per pass. Never hold it while sleeping.
    pub async fn run_membership_worker<G, F, T>(
        &self,
        db: &Database,
        vault: &SecretVault,
        stop: CancellationToken,
        guard: G,
    ) where
        G: Fn() -> F,
        F: std::future::Future<Output = Option<T>>,
    {
        if !self.cfg.enabled {
            return;
        }
        loop {
            let pass = async {
                if let Some(_guard) = guard().await {
                    self.reconcile_membership(db, vault, stop.clone()).await;
                    self.renewal_status.read().await.next_check
                } else {
                    None
                }
            };
            let next = tokio::select! {
                biased;
                _=stop.cancelled()=>return,
                result=pass=>result,
            };
            let now = Utc::now();
            let latest = membership_wake(now, None);
            let delay = (next.unwrap_or(latest).min(latest) - now)
                .to_std()
                .unwrap_or_default();
            tokio::select! {
                _=stop.cancelled()=>return,
                _=tokio::time::sleep(delay)=>{}
            }
        }
    }

    /// One cancellable pass. The owning runtime serializes calls under its
    /// mutation guard. An unavailable issuer does not invalidate a good pair.
    pub async fn reconcile_membership(
        &self,
        db: &Database,
        vault: &SecretVault,
        cancel: CancellationToken,
    ) {
        if !self.cfg.enabled || cancel.is_cancelled() {
            return;
        }
        let _guard = self.renewal_lock.lock().await;
        let mut status = self.renewal_status.read().await.clone();
        let now = Utc::now();
        status.checked_at = Some(now);
        status.next_check = None;
        status.governance_generation = None;
        status.transport_ready = false;
        status.source_configured = false;
        status.state = match self.reconcile_once(db, vault, cancel, &mut status).await {
            Ok(state) => state,
            Err(_) => {
                // A failed snapshot/decryption or node-key check can happen
                // before live activation has had a chance to replace tokens.
                status.transport_ready = false;
                if let Some(backend) = self.backend_if_open().await {
                    self.hold_node(&backend).await;
                }
                "storage_unavailable"
            }
        };
        let finished = Utc::now();
        if now.date_naive() != finished.date_naive() {
            // An in-flight poll may have been signed for yesterday.
            status.next_check = Some(finished);
        } else if status.next_check.is_none() {
            status.next_check = Some(membership_wake(finished, None));
        }
        let mut last = self.renewal_status.write().await;
        if last.state != status.state || last.transport_ready != status.transport_ready {
            info!(
                state = status.state,
                ready = status.transport_ready,
                "Mycelium membership check"
            );
        }
        *last = status;
    }

    async fn reconcile_once(
        &self,
        db: &Database,
        vault: &SecretVault,
        cancel: CancellationToken,
        status: &mut RenewalStatus,
    ) -> Result<&'static str> {
        let backend = self.ensure_opened().await?;
        let store = Store {
            db,
            vault,
            swarm: backend.swarm_db(),
        };
        let mut expected = store.snapshot().await?;
        let Some(node) = expected.open(vault, NODE)? else {
            self.hold_node(&backend).await;
            return Ok("node_key_missing");
        };
        let mailbox = expected.open(vault, MAILBOX).ok().flatten();
        if let Some(bridge) = self.capmail_bridge_if_open().await {
            // Withdraw a stale bearer before waiting on governance or issuer
            // HTTP. A valid mailbox remains usable without a current lease.
            store
                .swarm
                .refresh_live_node(Some(&node), mailbox.as_ref(), Some(&bridge))
                .await?;
        }
        let sync = store
            .poll_governance(&node, mailbox.as_ref(), &expected, &cancel, status)
            .await?;
        if matches!(sync, Err("configuration_changed")) {
            self.hold_node(&backend).await;
            return Ok("configuration_changed");
        }
        let mut request = store.swarm.renewal_request(&node).await?;
        status.governance_generation = request
            .as_ref()
            .and_then(|r| r["payload"]["governance_generation"].as_u64());
        let recovered = if request.is_some() && sync.is_ok() {
            store.promote(&node).await
        } else {
            Ok(false)
        };
        // Both governance I/O and pending recovery can outlast an operator
        // edit. Never reactivate an earlier mailbox or node snapshot.
        let latest = store.snapshot().await?;
        if latest.open(vault, NODE)?.as_ref() != Some(&node)
            || (!matches!(recovered, Ok(true)) && latest.stamp != expected.stamp)
        {
            self.hold_node(&backend).await;
            return Ok("configuration_changed");
        }
        expected = latest;
        if matches!(recovered, Ok(true)) {
            request = store.swarm.renewal_request(&node).await?;
            status.last_installed = Some(Utc::now());
            status.last_issuer_lease = None;
        }
        let mailbox = expected.open(vault, MAILBOX).ok().flatten();
        let lease = expected.open(vault, LEASE).ok().flatten();
        let key = expected.open(vault, PSK).ok().flatten();
        status.transport_ready = self
            .try_start_live_services(
                Some(&node),
                mailbox.as_ref(),
                lease.as_ref(),
                key.as_ref(),
                cancel.clone(),
            )
            .await
            .unwrap_or(false);
        status.schedule(lease.as_ref());
        let source = expected.open(vault, SOURCE);
        status.source_configured = matches!(source, Ok(Some(_)));
        let hint = match sync {
            Ok(hint) => hint,
            Err(error) => return Ok(error),
        };
        let Some(request) = request else {
            return Ok("not_enrolled_or_held");
        };
        let now = Utc::now();
        // A stale pending package cannot block an urgent same-day rekey.
        // Only a fresh, fully verified response may replace the staged bytes.
        let due = renewal_due(lease.as_ref(), status.transport_ready, now)
            || hint.is_some_and(|h| h.advances(lease.as_ref(), now));
        if !due {
            if recovered.is_err() {
                return Ok("pending_rejected");
            }
            return Ok(match source {
                Ok(Some(ref src)) if Source::parse(src).is_ok() => "current",
                Ok(None) => "current_no_source",
                _ => "source_invalid",
            });
        }
        let source = match source {
            Ok(Some(s)) => s,
            Ok(None) if recovered.is_err() => return Ok("pending_rejected"),
            Ok(None) => return Ok("source_missing"),
            Err(_) => return Ok("source_invalid"),
        };
        let Ok(endpoint) = Source::parse(&source) else {
            return Ok("source_invalid");
        };
        if endpoint.reused(&node, mailbox.as_ref(), key.as_ref()) {
            return Ok("source_invalid");
        }
        status.last_attempt = Some(now);
        status.last_issuer_lease = None;
        let requested_day = request["payload"]["epoch_day"].as_u64();
        let package = endpoint.request(request).await;
        // Keep the response private until the signed start time. Re-read
        // the vault and recheck cancellation *after* any clock difference.
        let ready = match &package {
            Ok(raw) => tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                ready = timing::await_lease(raw, requested_day) => ready,
            },
            Err(_) => false,
        };
        if cancel.is_cancelled() {
            status.transport_ready = false;
            self.hold_node(&backend).await;
            return Ok("configuration_changed");
        }

        // Even a failed request can outlast the current authority. Recheck
        // the live pair after I/O and discard a response that would overwrite
        // a credential the operator replaced or withdrew during the request.
        status.transport_ready = false;
        let current = store.snapshot().await?;
        if current.open(vault, NODE)?.as_ref() != Some(&node) {
            self.hold_node(&backend).await;
            return Ok("configuration_changed");
        }
        let current_lease = current.open(vault, LEASE).ok().flatten();
        let current_key = current.open(vault, PSK).ok().flatten();
        let mailbox = current.open(vault, MAILBOX).ok().flatten();
        status.transport_ready = self
            .try_start_live_services(
                Some(&node),
                mailbox.as_ref(),
                current_lease.as_ref(),
                current_key.as_ref(),
                cancel.clone(),
            )
            .await
            .unwrap_or(false);
        status.schedule(current_lease.as_ref());
        status.source_configured = current.slots.contains_key(SOURCE);
        if current.stamp != expected.stamp {
            return Ok("configuration_changed");
        }
        let Ok(package) = package else {
            return Ok("issuer_unavailable");
        };
        if !ready {
            return Ok("bundle_rejected");
        }
        match store.stage(&node, &package, expected.stamp).await {
            Err(_) => return Ok("bundle_rejected"),
            Ok(false) => {
                status.transport_ready = false;
                self.hold_node(&backend).await;
                return Ok("configuration_changed");
            }
            Ok(true) => {}
        }
        status.transport_ready = false;
        if !store.promote(&node).await? {
            self.hold_node(&backend).await;
            return Ok("pending_changed");
        }
        status.last_installed = Some(Utc::now());
        let installed = store.snapshot().await?;
        if installed.open(vault, NODE)?.as_ref() != Some(&node) {
            self.hold_node(&backend).await;
            return Ok("configuration_changed");
        }
        let lease = installed.open(vault, LEASE)?;
        let psk = installed.open(vault, PSK)?;
        let mailbox = installed.open(vault, MAILBOX).ok().flatten();
        status.transport_ready = self
            .try_start_live_services(
                Some(&node),
                mailbox.as_ref(),
                lease.as_ref(),
                psk.as_ref(),
                cancel,
            )
            .await
            .unwrap_or(false);
        status.schedule(lease.as_ref());
        if status.transport_ready {
            // Derive the tag from the verified issuer reply, independently
            // of whichever lease is current after promotion. The projection
            // compares it against the actual live handshake credentials.
            status.last_issuer_lease = bundle(&package).ok().and_then(|body| {
                SwarmStandingLease::decode(body["lease"].as_str()?)
                    .ok()
                    .map(|grant| grant.lease_id)
            });
        }
        Ok(if !status.transport_ready {
            "activation_held"
        } else if renewal_due(lease.as_ref(), true, Utc::now()) {
            "newer_bundle_needed"
        } else {
            "current"
        })
    }
}
mod governance;
#[cfg(test)]
mod tests;
