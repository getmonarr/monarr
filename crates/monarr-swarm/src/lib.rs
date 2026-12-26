#![forbid(unsafe_code)]
//! Monarr Mycelium (`ModuleId::Swarm`) runtime crate.
//!
//! Provides isolated single-writer SQLite actors (`swarm.db`, `swarm_catalog.db`),
//! the 4-wall BTN/PTP-isolated [`MonarrSwarmBackend`], and the lazy [`SwarmModule`]
//! lifecycle wrapper. When `[modules].swarm = false`, zero directories or SQLite
//! files are created on disk.

pub mod backend;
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
pub use db::{
    CatalogFileInput, CatalogReleaseInput, CatalogSearchResult, DbPragmaSnapshot,
    LedgerCommitOutcome, LedgerLegInput, LedgerTxInput, SwarmCatalogDb, SwarmDb,
    DEFAULT_TORRENT_CACHE_MAX_BYTES, SWARM_CATALOG_APPLICATION_ID, SWARM_CATALOG_SCHEMA_VERSION,
    SWARM_DB_APPLICATION_ID, SWARM_DB_SCHEMA_VERSION,
};
pub use peer_transport::{
    DownloadReport, PosChallengeOutcome, SwarmPeerTransport, SwarmTransportIdentity,
    TransportFrame, MAX_TRANSPORT_FRAME_BYTES,
};

use async_trait::async_trait;
use monarr_core::{EventBus, Module, ModuleId, Result, TransferBackend};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

struct SwarmOpenState {
    stop: CancellationToken,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    backend: Arc<MonarrSwarmBackend>,
}

/// Lifecycle controller for `ModuleId::Swarm`.
///
/// Construction via [`SwarmModule::new`] is strictly lazy: `swarm-data/` is never
/// created until [`SwarmModule::ensure_opened`] or [`Module::run`] executes.
pub struct SwarmModule {
    cfg: SwarmConfig,
    paths: SwarmPaths,
    _events: EventBus,
    state: Arc<RwLock<Option<SwarmOpenState>>>,
}

impl SwarmModule {
    pub fn new(cfg: SwarmConfig, events: EventBus) -> Self {
        let paths = SwarmPaths::new(cfg.data_dir.clone());
        Self {
            cfg,
            paths,
            _events: events,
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
            stop: CancellationToken::new(),
            swarm_db,
            catalog_db,
            backend: Arc::clone(&backend),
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

#[cfg(test)]
mod tests;
