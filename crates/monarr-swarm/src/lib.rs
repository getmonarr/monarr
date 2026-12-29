#![forbid(unsafe_code)]
//! Monarr Mycelium (`ModuleId::Swarm`) runtime crate.
//!
//! Provides isolated single-writer SQLite actors (`swarm.db`, `swarm_catalog.db`),
//! the 4-wall BTN/PTP-isolated [`MonarrSwarmBackend`], and the lazy [`SwarmModule`]
//! lifecycle wrapper. When `[modules].swarm = false`, zero directories or SQLite
//! files are created on disk.

pub mod backend;
pub mod capmail_bridge;
pub mod catalog;
mod control;
pub mod db;
pub mod flagging;
pub mod ingest;
pub mod mirror;
pub mod peer_transport;
pub mod pos;
pub mod quorum;
pub mod requests;

pub use backend::{
    is_swarm_manifest_uri, open_seed_nofollow, strict_swarm_bt_config, validate_swarm_metainfo,
    validate_swarm_request, MonarrSwarmBackend, SwarmConfig, SwarmPaths, DEFAULT_SWARM_LISTEN_ADDR,
    DEFAULT_SWARM_SHUTDOWN_DRAIN_SECS, SWARM_INFO_SOURCE_PREFIX, SWARM_MANIFEST_SCHEME,
};
pub use capmail_bridge::{
    CapmailPeerSnapshot, CapmailStatusSnapshot, SwarmCapmailBridge, SwarmCapmailConfig,
    CAPMAIL_ENVELOPE_PREFIX, DOMAIN_SWARM_CAPMAIL,
};
pub use db::{
    CatalogFileInput, CatalogReleaseInput, CatalogSearchResult, DbPragmaSnapshot,
    LedgerCommitOutcome, LedgerLegInput, LedgerTxInput, SwarmCatalogDb, SwarmDb,
    DEFAULT_TORRENT_CACHE_MAX_BYTES, SWARM_CATALOG_APPLICATION_ID, SWARM_CATALOG_SCHEMA_VERSION,
    SWARM_DB_APPLICATION_ID, SWARM_DB_SCHEMA_VERSION,
};
pub use peer_transport::{
    DownloadReport, PosChallengeOutcome, SwarmPeerTransport, SwarmTransportIdentity,
    TransportFrame, MAX_BINARY_FRAME_BYTES, MAX_TRANSPORT_FRAME_BYTES,
};

use async_trait::async_trait;
use base64::Engine as _;
use monarr_core::{EventBus, Module, ModuleId, MonarrError, Result, SecretString, TransferBackend};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zeroize::Zeroizing;

struct SwarmOpenState {
    stop: CancellationToken,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    backend: Arc<MonarrSwarmBackend>,
    capmail: RwLock<Option<Arc<SwarmCapmailBridge>>>,
}

/// Lifecycle controller for `ModuleId::Swarm`.
///
/// Construction via [`SwarmModule::new`] is strictly lazy: `swarm-data/` is never
/// created until [`SwarmModule::ensure_opened`] or [`Module::run`] executes.
pub struct SwarmModule {
    cfg: SwarmConfig,
    paths: SwarmPaths,
    _events: EventBus,
    ingest_lock: tokio::sync::Mutex<()>,
    state: Arc<RwLock<Option<SwarmOpenState>>>,
}

impl SwarmModule {
    pub fn new(cfg: SwarmConfig, events: EventBus) -> Self {
        let paths = SwarmPaths::new(cfg.data_dir.clone());
        Self {
            cfg,
            paths,
            _events: events,
            ingest_lock: tokio::sync::Mutex::new(()),
            state: Arc::new(RwLock::new(None)),
        }
    }

    pub fn paths(&self) -> &SwarmPaths {
        &self.paths
    }

    pub fn config(&self) -> &SwarmConfig {
        &self.cfg
    }

    /// Lazily create `swarm-data/` (`0o700`), open `swarm.db` and `swarm_catalog.db`
    /// with `EXCLUSIVE` + `WAL` + `synchronous=FULL` (zero `*-shm` files), and build
    /// the isolated [`MonarrSwarmBackend`].
    pub async fn ensure_opened(&self) -> Result<Arc<MonarrSwarmBackend>> {
        let mut guard = self.state.write().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(&existing.backend));
        }
        self.paths.ensure_dirs_0700()?;
        let swarm_db = SwarmDb::open(&self.paths.swarm_db_path())?;
        let catalog_db = SwarmCatalogDb::open_with_cache_limit(
            &self.paths.catalog_db_path(),
            self.cfg.catalog_cache_max_bytes,
        )?;
        // The exclusive database was just opened. No previous worker can
        // still own a download or a verification. Require explicit resumption.
        swarm_db.call_conn(|conn| {
            let tx = conn.transaction().map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute_batch(
                "UPDATE swarm_file_repairs SET state='interrupted',updated_at=unixepoch() WHERE state='running';
                 UPDATE swarm_staged_torrents SET state='paused', generation=lower(hex(randomblob(16))),
                     last_error='Interrupted. Check the saved files before resuming.'
                 WHERE state IN ('downloading','verifying');"
            ).map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit().map_err(|e| MonarrError::Database(e.to_string()))
        }).await?;
        let backend = Arc::new(MonarrSwarmBackend::new(
            self.paths.clone(),
            &self.cfg,
            swarm_db.clone(),
            catalog_db.clone(),
        )?);
        info!(
            data_dir = %self.paths.root().display(),
            listen_addr = %self.cfg.listen_addr,
            auto_ingest = self.cfg.auto_ingest,
            "Monarr Mycelium module opened with isolated swarm-data/"
        );
        *guard = Some(SwarmOpenState {
            stop: backend.stop.clone(),
            swarm_db,
            catalog_db,
            backend: Arc::clone(&backend),
            capmail: RwLock::new(None),
        });
        Ok(backend)
    }

    /// Returns the active backend if the module has been opened.
    pub async fn backend_if_open(&self) -> Option<Arc<MonarrSwarmBackend>> {
        self.state
            .read()
            .await
            .as_ref()
            .map(|s| Arc::clone(&s.backend))
    }

    /// Returns the attached CAPMail bridge if active.
    pub async fn capmail_bridge_if_open(&self) -> Option<Arc<SwarmCapmailBridge>> {
        let guard = self.state.read().await;
        let state = guard.as_ref()?;
        let bridge = state.capmail.read().await.clone();
        bridge
    }

    /// Attach a [`SwarmCapmailBridge`] to the opened module state.
    pub async fn attach_capmail_bridge(&self, bridge: Arc<SwarmCapmailBridge>) {
        if let Some(state) = self.state.read().await.as_ref() {
            *state.capmail.write().await = Some(bridge);
        }
    }

    /// Attempt to start live `SwarmPeerTransport` and `SwarmCapmailBridge` from persisted
    /// enrollment state and Vault credentials. Fails softly (`Ok(false)`) when the node is
    /// disabled, not enrolled, missing an operational epoch, or missing required Vault slots.
    pub async fn try_start_live_services(
        &self,
        node_key: Option<&SecretString>,
        capmail_token: Option<&SecretString>,
        standing_lease: Option<&SecretString>,
        epoch_psk: Option<&SecretString>,
        cancel: CancellationToken,
    ) -> Result<bool> {
        if !self.config().enabled {
            return Ok(false);
        }
        let backend = self.ensure_opened().await?;
        let (stop, db, catalog_db, already_capmail) = {
            let guard = self.state.read().await;
            let Some(state) = guard.as_ref() else {
                return Ok(false);
            };
            let has_capmail = state.capmail.read().await.is_some();
            (
                state.stop.clone(),
                state.swarm_db.clone(),
                state.catalog_db.clone(),
                has_capmail,
            )
        };
        let (Some(node_key_s), Some(lease_s), Some(psk_s)) = (node_key, standing_lease, epoch_psk)
        else {
            return Ok(false);
        };
        let identity_opt = db
            .call_conn(|conn| {
                use rusqlite::OptionalExtension;
                let row: Option<(String, String, String)> = conn
                    .query_row(
                        "SELECT swarm_id, member_id, node_pubkey_b64 FROM swarm_identity WHERE singleton=1",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                let Some((swarm_id_hex, member_id, node_pub_b64)) = row else {
                    return Ok(None);
                };
                let roster_json: Option<String> = conn
                    .query_row(
                        "SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                let epoch_day: Option<i64> = conn
                    .query_row(
                        "SELECT MAX(epoch_day) FROM swarm_operational_epochs",
                        [],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?
                    .flatten();
                let rev_seq: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(seq), 0) FROM swarm_revocation_deltas",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                let known_peers: Vec<(String, String, Option<String>)> = {
                    let mut stmt = conn
                        .prepare(
                            "SELECT mk.member_id, mk.node_pubkey_b64, cp.p2p_addr \
                             FROM swarm_member_keys mk \
                             LEFT JOIN swarm_capmail_peers cp ON cp.member_id = mk.member_id",
                        )
                        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                    let rows = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                    rows
                };
                Ok(Some((
                    swarm_id_hex,
                    member_id,
                    node_pub_b64,
                    roster_json,
                    epoch_day,
                    rev_seq,
                    known_peers,
                )))
            })
            .await?;
        let Some((
            swarm_id_hex,
            member_id,
            node_pub_b64,
            Some(roster_json),
            Some(epoch_day),
            rev_seq,
            known_peers,
        )) = identity_opt
        else {
            return Ok(false);
        };
        let swarm_id_vec = hex::decode(&swarm_id_hex)
            .map_err(|_| monarr_core::MonarrError::Policy("invalid stored swarm_id hex".into()))?;
        let swarm_id: [u8; 32] = swarm_id_vec.try_into().map_err(|_| {
            monarr_core::MonarrError::Policy("stored swarm_id must be 32 bytes".into())
        })?;
        let der = base64::engine::general_purpose::STANDARD
            .decode(node_key_s.expose_secret().trim())
            .map_err(|_| {
                monarr_core::MonarrError::Policy("invalid base64 node PKCS#8 key".into())
            })?;
        let signer = monarr_swarm_crypto::SwarmSigningKey::from_pkcs8_der(Zeroizing::new(der))
            .map_err(|_| monarr_core::MonarrError::Policy("invalid Ed25519 node key".into()))?;
        if signer.public_key_b64() != node_pub_b64 {
            return Err(monarr_core::MonarrError::Policy(
                "vault node key does not match enrolled membership".into(),
            ));
        }
        let lease_raw = lease_s.expose_secret().trim().to_string();
        let lease =
            monarr_swarm_crypto::certs::SwarmStandingLease::decode(&lease_raw).map_err(|_| {
                monarr_core::MonarrError::Policy("invalid stored scap1 standing lease".into())
            })?;
        if lease.swarm_id_hex != swarm_id_hex
            || !lease
                .member_cert_id
                .to_string()
                .eq_ignore_ascii_case(&member_id)
        {
            return Err(monarr_core::MonarrError::Policy(
                "vault standing lease does not match enrolled membership".into(),
            ));
        }
        let epoch_psk_bytes = decode_psk_32(psk_s.expose_secret().trim())?;
        let witness_roster: Vec<monarr_swarm_crypto::certs::SwarmSupernodeCert> =
            serde_json::from_str(&roster_json).map_err(|_| {
                monarr_core::MonarrError::Policy("invalid stored witness roster".into())
            })?;

        let mut started_any = false;
        let transport_opt = if backend.has_live_transport() {
            backend.live_transport_arc()
        } else {
            let listen_addr: SocketAddr = self.config().listen_addr.parse().map_err(|_| {
                monarr_core::MonarrError::Policy("invalid Swarm listen_addr".into())
            })?;
            let id = SwarmTransportIdentity {
                swarm_id,
                member_id: member_id.clone(),
                local_signer: signer.clone(),
                standing_lease_b64: lease_raw,
                epoch_psk: *epoch_psk_bytes,
                prev_epoch_psk: None,
                epoch_day: u64::try_from(epoch_day.max(0)).unwrap_or(0),
                witness_roster,
                revocation_delta_seq: u64::try_from(rev_seq.max(0)).unwrap_or(0),
                sunset_policy: None,
                handshake_timeout: peer_transport::DEFAULT_HANDSHAKE_TIMEOUT,
                is_revoked: None,
            };
            let transport = Arc::new(SwarmPeerTransport::new(
                id,
                self.paths().clone(),
                self.config(),
                db.clone(),
                catalog_db.clone(),
            )?);
            let bound = transport.bind(listen_addr).await?;
            for (pm_id, pk_b64, p2p_opt) in &known_peers {
                if let Ok(pk) = monarr_swarm_crypto::decode_ed25519_pubkey_b64(pk_b64) {
                    let _ = transport.register_peer_pubkey(pm_id, pk).await;
                }
                if let Some(raw_addr) = p2p_opt.as_deref() {
                    transport.register_peer_endpoint(raw_addr).await;
                }
            }
            backend.attach_live_transport(Arc::clone(&transport)).await;
            let loop_cancel = child_cancel_pair(&stop, &cancel);
            let loop_transport = Arc::clone(&transport);
            tokio::spawn(async move {
                if let Err(err) = loop_transport.run_accept_loop(loop_cancel).await {
                    warn!(error = %err, "SwarmPeerTransport accept loop exited with error");
                }
            });
            info!(listen = %bound, "Monarr Mycelium live SwarmPeerTransport started");
            started_any = true;
            Some(transport)
        };

        if !already_capmail {
            if let (Some(cm_cfg), Some(cm_tok)) = (SwarmCapmailConfig::from_env(), capmail_token) {
                let bridge = Arc::new(SwarmCapmailBridge::new(
                    cm_cfg,
                    swarm_id_hex,
                    member_id,
                    signer,
                    cm_tok.clone(),
                    db,
                    catalog_db,
                    self.paths(),
                    self.config(),
                )?);
                if let Some(t) = transport_opt {
                    bridge.attach_transport(t);
                }
                self.attach_capmail_bridge(Arc::clone(&bridge)).await;
                let loop_cancel = child_cancel_pair(&stop, &cancel);
                let loop_bridge = Arc::clone(&bridge);
                tokio::spawn(async move {
                    loop_bridge.run_loop(loop_cancel).await;
                });
                info!("Monarr Mycelium CAPMail bridge started");
                started_any = true;
            }
        }
        Ok(started_any)
    }

    /// Gracefully drain and checkpoint both SQLite DBs within `timeout` (capped at `8s`).
    /// Idempotent: calling when already closed is a fast no-op.
    pub async fn shutdown_graceful(&self, timeout: Duration) {
        let drain_budget = timeout
            .min(Duration::from_secs(DEFAULT_SWARM_SHUTDOWN_DRAIN_SECS))
            .max(Duration::from_millis(200));
        let open = self.state.write().await.take();
        let Some(state) = open else {
            return;
        };
        state.stop.cancel();
        let deadline = tokio::time::Instant::now() + drain_budget;
        let half = drain_budget.mul_f64(0.5);

        match tokio::time::timeout(half, state.swarm_db.checkpoint_truncate()).await {
            Ok(Ok((busy, log, ckpt))) => {
                info!(busy, log, ckpt, "swarm.db WAL truncated on shutdown");
            }
            Ok(Err(e)) => warn!(error = %e, "swarm.db checkpoint failed on shutdown"),
            Err(_) => warn!("swarm.db checkpoint timed out during shutdown"),
        }
        let rem = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_millis(100));
        match tokio::time::timeout(rem, state.catalog_db.checkpoint_truncate()).await {
            Ok(Ok((busy, log, ckpt))) => {
                info!(
                    busy,
                    log, ckpt, "swarm_catalog.db WAL truncated on shutdown"
                );
            }
            Ok(Err(e)) => warn!(error = %e, "swarm_catalog.db checkpoint failed on shutdown"),
            Err(_) => warn!("swarm_catalog.db checkpoint timed out during shutdown"),
        }
        drop(state);
    }
}

#[async_trait]
impl Module for SwarmModule {
    fn id(&self) -> ModuleId {
        ModuleId::Swarm
    }

    fn display_name(&self) -> &'static str {
        "Monarr Mycelium"
    }

    fn description(&self) -> &'static str {
        "Isolated private peer-to-peer swarm (separate swarm-data/, zero BTN/PTP crossover)."
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        self.ensure_opened().await?;
        let Some((stop, service)) = self.state.read().await.as_ref().map(|open| {
            (
                open.stop.clone(),
                requests::SwarmRequestService::new(open.swarm_db.clone()),
            )
        }) else {
            return Ok(());
        };
        // First tick catches overdue refunds after downtime. Keep each transaction
        // bounded and run in this task so cancellation cannot orphan a worker.
        let mut timer = tokio::time::interval(Duration::from_secs(60));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(()),
                _ = cancel.cancelled() => break,
                _ = timer.tick() => {
                    // Only unfilled requests have an unconditional expiry. A pending
                    // hold needs verified witness evidence, never elapsed time alone.
                    match service.expire_due_batch(chrono::Utc::now().timestamp(), 64).await {
                        Ok(ids) if !ids.is_empty() => info!(refunded = ids.len(), "expired Mycelium requests refunded"),
                        Ok(_) => {},
                        Err(_) => warn!("Mycelium request refunds deferred until the next maintenance pass"),
                    }
                }
            }
        }
        drop(service);
        self.shutdown_graceful(Duration::from_secs(DEFAULT_SWARM_SHUTDOWN_DRAIN_SECS))
            .await;
        Ok(())
    }

    async fn health_check(&self) -> Result<String> {
        let Some(backend) = self.backend_if_open().await else {
            return Ok("disabled".to_string());
        };
        backend.health_check().await?;
        if backend.has_live_transport() {
            Ok("storage and peer transport ready".to_string())
        } else {
            Ok("storage ready, peer transport unavailable".to_string())
        }
    }
}

fn child_cancel_pair(stop: &CancellationToken, parent: &CancellationToken) -> CancellationToken {
    let combined = CancellationToken::new();
    let s = stop.clone();
    let p = parent.clone();
    let c = combined.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = s.cancelled() => c.cancel(),
            _ = p.cancelled() => c.cancel(),
            _ = c.cancelled() => {}
        }
    });
    combined
}

fn decode_psk_32(raw: &str) -> Result<Zeroizing<[u8; 32]>> {
    if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes = hex::decode(raw)
            .map_err(|_| monarr_core::MonarrError::Policy("invalid hex epoch PSK".into()))?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| monarr_core::MonarrError::Policy("epoch PSK must be 32 bytes".into()))?;
        return Ok(Zeroizing::new(arr));
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(raw))
        .map_err(|_| {
            monarr_core::MonarrError::Policy(
                "epoch PSK must be 64 hex chars or base64-encoded 32 bytes".into(),
            )
        })?;
    let arr: [u8; 32] = decoded.try_into().map_err(|_| {
        monarr_core::MonarrError::Policy("epoch PSK must decode to 32 bytes".into())
    })?;
    Ok(Zeroizing::new(arr))
}

#[cfg(test)]
mod tests;
