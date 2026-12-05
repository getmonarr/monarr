//! Dedicated Live IPTV, Streaming EPG, 1-to-N MPEG-TS Proxy, Failover & Tuner Emulation crate.
//!
//! Strictly Layer-2 (`monarr-core`, `monarr-db`, `monarr-kernel`, `monarr-storage`) with zero
//! dependencies on other Layer-2 sibling crates and `#![forbid(unsafe_code)]`.

use async_trait::async_trait;
use axum::Router;
use monarr_core::{EventBus, LiveTvModuleConfig, Module, ModuleId, Result, SecretVault};
use monarr_db::Database;
use monarr_kernel::{HttpClientPool, MemoryPressureMonitor, SharedAdmissionController};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Runtime skeleton for the Live TV engine (implemented fully in Stage 2).
#[derive(Clone)]
pub struct LiveTvEngine {
    cfg: LiveTvModuleConfig,
    data_dir: PathBuf,
    db: Database,
    vault: SecretVault,
    http: HttpClientPool,
    admission: SharedAdmissionController,
    memory: Arc<MemoryPressureMonitor>,
    events: EventBus,
}

impl LiveTvEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: LiveTvModuleConfig,
        data_dir: PathBuf,
        db: Database,
        vault: SecretVault,
        http: HttpClientPool,
        admission: SharedAdmissionController,
        memory: Arc<MemoryPressureMonitor>,
        events: EventBus,
    ) -> Self {
        Self {
            cfg,
            data_dir,
            db,
            vault,
            http,
            admission,
            memory,
            events,
        }
    }

    pub fn config(&self) -> &LiveTvModuleConfig {
        &self.cfg
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    pub fn vault(&self) -> &SecretVault {
        &self.vault
    }

    pub fn http(&self) -> &HttpClientPool {
        &self.http
    }

    pub fn admission(&self) -> &SharedAdmissionController {
        &self.admission
    }

    pub fn memory(&self) -> &Arc<MemoryPressureMonitor> {
        &self.memory
    }

    pub fn events(&self) -> &EventBus {
        &self.events
    }

    /// Downstream protocol router (`/hdhr/*`, `/xc/*`, `/livetv/*`) mounted by `bin/monarr`.
    pub fn protocol_router(&self) -> Router {
        Router::new()
    }

    /// Optional Jellyfin-compatible Live TV router (`/LiveTv/*`) merged under `/media`.
    pub fn jellyfin_livetv_router(&self) -> Router {
        Router::new()
    }
}

#[async_trait]
impl Module for LiveTvEngine {
    fn id(&self) -> ModuleId {
        ModuleId::LiveTv
    }

    fn display_name(&self) -> &'static str {
        "Live IPTV & Virtual Tuner Proxy (Dispatcharr)"
    }

    fn description(&self) -> &'static str {
        "Pure-Rust 1-to-N IPTV proxy, streaming XMLTV EPG, HDHomeRun & Xtream Codes server"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            epg_refresh_secs = self.cfg.epg_refresh_secs,
            max_active_channels = self.cfg.max_active_channels,
            "monarr-livetv module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
