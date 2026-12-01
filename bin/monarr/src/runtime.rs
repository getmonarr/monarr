use async_trait::async_trait;
#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
use monarr_core::DeletePolicy;
#[cfg(any(
    feature = "indexers",
    feature = "media-tv",
    feature = "media-movies",
    feature = "media-music",
    feature = "media-books",
    feature = "media-subtitles",
    feature = "crossseed",
    feature = "guardian",
    feature = "mediaserver"
))]
use monarr_core::MonarrError;
#[cfg(feature = "indexers")]
use monarr_core::SearchQuery;
#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
use monarr_core::{AddTransferRequest, TransferAction, TransferInfo};
#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    feature = "media-music",
    feature = "media-books",
    feature = "media-subtitles"
))]
use monarr_core::{CatalogItem, MediaKind};
use monarr_core::{EventBus, ModuleDescriptor, ModuleId, ModuleState, MonarrConfig, Result};
use monarr_db::Database;
use monarr_kernel::{ControlPlane, ModuleRegistry};
#[cfg(any(
    feature = "bt-native",
    feature = "media-tv",
    feature = "media-movies",
    feature = "media-music",
    feature = "media-books",
    feature = "media-subtitles",
    feature = "crossseed"
))]
use monarr_storage::StorageEngine;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "bt-native")]
use monarr_bt::NativeBtEngine;
#[cfg(all(
    not(feature = "bt-external"),
    any(
        feature = "bt-native",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    )
))]
use monarr_clients::TransferRouter;
#[cfg(feature = "bt-external")]
use monarr_clients::{
    ExternalClientsModule, QbittorrentBackend, TransferRouter, TransmissionBackend,
};
#[cfg(feature = "crossseed")]
use monarr_crossseed::CrossSeedEngine;
#[cfg(feature = "guardian")]
use monarr_guardian::GuardianEngine;
#[cfg(feature = "indexers")]
use monarr_indexers::IndexerHub;
#[cfg(feature = "maker")]
use monarr_maker::MakerEngine;
#[cfg(feature = "mcp")]
use monarr_mcp::McpServer;
#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    feature = "media-music",
    feature = "media-books",
    feature = "media-subtitles"
))]
use monarr_media::{AddCatalogRequest, MediaManager};
#[cfg(feature = "mediaserver")]
use monarr_mediaserver::MediaServerEngine;
#[cfg(feature = "racer")]
use monarr_racer::RacerEngine;
#[cfg(feature = "unpack")]
use monarr_unpack::UnpackEngine;
#[cfg(feature = "usenet")]
use monarr_usenet::UsenetEngine;
#[cfg(feature = "web")]
use monarr_web::{WebAppState, WebServerModule};

#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
use monarr_core::TransferBackend;

pub struct MonarrRuntime {
    pub config: Arc<RwLock<MonarrConfig>>,
    pub db: Database,
    pub registry: ModuleRegistry,

    #[cfg(feature = "indexers")]
    pub indexers: IndexerHub,
    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    pub transfers: TransferRouter,
    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    pub media: Arc<MediaManager>,
    #[cfg(feature = "crossseed")]
    pub crossseed: CrossSeedEngine,
    #[cfg(feature = "guardian")]
    pub guardian: GuardianEngine,
    #[cfg(feature = "mediaserver")]
    pub mediaserver: MediaServerEngine,
}

impl MonarrRuntime {
    pub async fn build(cfg: MonarrConfig) -> Result<Arc<Self>> {
        let db = Database::open(&cfg.resolved_db_path())?;
        #[cfg(any(
            feature = "bt-native",
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles",
            feature = "crossseed"
        ))]
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let cancel = CancellationToken::new();
        let registry = ModuleRegistry::new(events.clone(), cancel);

        #[cfg(feature = "indexers")]
        let indexers = IndexerHub::from_configs(&cfg.indexers, db.clone(), events.clone())?;
        #[cfg(feature = "indexers")]
        registry
            .register(
                Arc::new(indexers.clone()),
                cfg.modules.is_enabled(ModuleId::Indexers),
            )
            .await;

        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        let transfers = TransferRouter::new(cfg.clients.clone());

        #[cfg(feature = "bt-native")]
        {
            let bt = NativeBtEngine::new(
                cfg.bt_native.clone(),
                db.clone(),
                storage.clone(),
                events.clone(),
            )?;
            transfers.register_backend(Arc::new(bt.clone())).await;
            registry
                .register(Arc::new(bt), cfg.modules.is_enabled(ModuleId::BtNative))
                .await;
        }

        #[cfg(feature = "bt-external")]
        {
            if let Some(ref qb_cfg) = cfg.clients.qbittorrent {
                let qb = QbittorrentBackend::new(qb_cfg.clone())?;
                transfers.register_backend(Arc::new(qb)).await;
            }
            if let Some(ref tr_cfg) = cfg.clients.transmission {
                let tr = TransmissionBackend::new(tr_cfg.clone())?;
                transfers.register_backend(Arc::new(tr)).await;
            }
            registry
                .register(
                    Arc::new(ExternalClientsModule::new(transfers.clone())),
                    cfg.modules.is_enabled(ModuleId::BtExternal),
                )
                .await;
        }

        #[cfg(feature = "usenet")]
        {
            let usenet = UsenetEngine::new(cfg.usenet.clone());
            transfers.register_backend(Arc::new(usenet.clone())).await;
            registry
                .register(Arc::new(usenet), cfg.modules.is_enabled(ModuleId::Usenet))
                .await;
        }

        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        ))]
        let media = Arc::new(MediaManager::new(
            cfg.media.clone(),
            cfg.storage.import_mode,
            db.clone(),
            storage.clone(),
            indexers.clone(),
            transfers.clone(),
            events.clone(),
        ));

        #[cfg(feature = "media-tv")]
        registry
            .register(
                Arc::new(monarr_media::TvMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaTv),
            )
            .await;

        #[cfg(feature = "media-movies")]
        registry
            .register(
                Arc::new(monarr_media::MovieMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaMovies),
            )
            .await;

        #[cfg(feature = "media-music")]
        registry
            .register(
                Arc::new(monarr_media::MusicMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaMusic),
            )
            .await;

        #[cfg(feature = "media-books")]
        registry
            .register(
                Arc::new(monarr_media::BookMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaBooks),
            )
            .await;

        #[cfg(feature = "media-subtitles")]
        registry
            .register(
                Arc::new(monarr_media::SubtitleMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaSubtitles),
            )
            .await;

        #[cfg(feature = "crossseed")]
        let crossseed = CrossSeedEngine::new(
            cfg.crossseed.clone(),
            db.clone(),
            storage.clone(),
            transfers.clone(),
            events.clone(),
        );
        #[cfg(feature = "crossseed")]
        registry
            .register(
                Arc::new(crossseed.clone()),
                cfg.modules.is_enabled(ModuleId::CrossSeed),
            )
            .await;

        #[cfg(feature = "guardian")]
        let guardian = GuardianEngine::new(
            cfg.guardian.clone(),
            cfg.storage.download_roots.clone(),
            db.clone(),
            transfers.clone(),
            events.clone(),
        );
        #[cfg(feature = "guardian")]
        registry
            .register(
                Arc::new(guardian.clone()),
                cfg.modules.is_enabled(ModuleId::Guardian),
            )
            .await;

        #[cfg(feature = "racer")]
        registry
            .register(
                Arc::new(RacerEngine::new(cfg.racer.clone(), events.clone())),
                cfg.modules.is_enabled(ModuleId::Racer),
            )
            .await;

        #[cfg(feature = "unpack")]
        registry
            .register(
                Arc::new(UnpackEngine::new(cfg.unpack.clone())),
                cfg.modules.is_enabled(ModuleId::Unpack),
            )
            .await;

        #[cfg(feature = "maker")]
        registry
            .register(
                Arc::new(MakerEngine::new(cfg.maker.clone())),
                cfg.modules.is_enabled(ModuleId::Maker),
            )
            .await;

        #[cfg(feature = "mediaserver")]
        let mediaserver = MediaServerEngine::new(cfg.mediaserver.clone(), db.clone());
        #[cfg(feature = "mediaserver")]
        registry
            .register(
                Arc::new(mediaserver.clone()),
                cfg.modules.is_enabled(ModuleId::MediaServer),
            )
            .await;

        let runtime = Arc::new(Self {
            config: Arc::new(RwLock::new(cfg.clone())),
            db,
            registry: registry.clone(),
            #[cfg(feature = "indexers")]
            indexers,
            #[cfg(any(
                feature = "bt-native",
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            transfers,
            #[cfg(any(
                feature = "media-tv",
                feature = "media-movies",
                feature = "media-music",
                feature = "media-books",
                feature = "media-subtitles"
            ))]
            media,
            #[cfg(feature = "crossseed")]
            crossseed,
            #[cfg(feature = "guardian")]
            guardian,
            #[cfg(feature = "mediaserver")]
            mediaserver,
        });

        #[cfg(feature = "mcp")]
        let mcp_server = McpServer::new(Arc::clone(&runtime) as Arc<dyn ControlPlane>);
        #[cfg(feature = "mcp")]
        registry
            .register(
                Arc::new(mcp_server.clone()),
                cfg.modules.is_enabled(ModuleId::Mcp),
            )
            .await;

        #[cfg(feature = "web")]
        {
            #[cfg(feature = "mediaserver")]
            let media_router = Some(runtime.mediaserver.clone().router());
            #[cfg(not(feature = "mediaserver"))]
            let media_router = None;

            #[cfg(feature = "mcp")]
            let mcp_opt = Some(mcp_server);
            #[cfg(not(feature = "mcp"))]
            let mcp_opt = Some(McpServer::new(Arc::clone(&runtime) as Arc<dyn ControlPlane>));

            let web_mod = WebServerModule::new(
                WebAppState {
                    cfg: cfg.web.clone(),
                    control: Arc::clone(&runtime) as Arc<dyn ControlPlane>,
                    mcp: mcp_opt,
                    events,
                },
                media_router,
            );
            registry
                .register(Arc::new(web_mod), cfg.modules.is_enabled(ModuleId::Web))
                .await;
        }

        Ok(runtime)
    }
}

#[async_trait]
impl ControlPlane for MonarrRuntime {
    async fn status_json(&self) -> Result<Value> {
        let cfg = self.config.read().await;
        let mods = self.registry.list().await;
        let compiled_count = mods.iter().filter(|m| m.compiled).count();
        let running_count = mods
            .iter()
            .filter(|m| m.state == ModuleState::Running)
            .count();
        let inodes = self.db.count_inodes().await.unwrap_or(0);
        let journal = self
            .db
            .journal_mode()
            .await
            .unwrap_or_else(|_| "unknown".into());

        Ok(json!({
            "instance_name": cfg.general.instance_name,
            "version": env!("CARGO_PKG_VERSION"),
            "compiled_modules": compiled_count,
            "running_modules": running_count,
            "db_journal_mode": journal,
            "indexed_inodes": inodes,
        }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        self.registry.list().await
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        let desc = self.registry.set_enabled(id, enabled).await?;
        let mut cfg = self.config.write().await;
        cfg.modules.set_enabled(id, enabled);
        Ok(desc)
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        self.config.read().await.to_redacted_json()
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        let mut cfg = self.config.write().await;
        cfg.apply_json_patch(&patch)?;
        cfg.to_redacted_json()
    }

    #[cfg(feature = "indexers")]
    async fn list_indexers(&self) -> Result<Value> {
        Ok(json!({ "indexers": self.indexers.list_status() }))
    }

    #[cfg(feature = "indexers")]
    async fn test_indexer(&self, id: &str) -> Result<String> {
        self.indexers.test_indexer(id).await
    }

    #[cfg(feature = "indexers")]
    async fn search_indexers(&self, query: SearchQuery) -> Result<Value> {
        let rep = self.indexers.search(&query).await;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.transfers.list_transfers().await
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.transfers.add_transfer(req).await
    }

    #[cfg(any(
        feature = "bt-native",
        feature = "bt-external",
        feature = "usenet",
        feature = "crossseed",
        feature = "guardian"
    ))]
    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.transfers
            .control_transfer(info_hash, action, delete_policy)
            .await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        self.media.list_items(kind).await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn add_library_item(&self, req: Value) -> Result<CatalogItem> {
        let parsed: AddCatalogRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid library item payload: {e}")))?;
        self.media.add_item(parsed).await
    }

    #[cfg(feature = "crossseed")]
    async fn crossseed_scan(&self, torrent_bytes: Vec<u8>, dry_run: bool) -> Result<Value> {
        let rep = self
            .crossseed
            .try_match_and_inject(&torrent_bytes, dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_audit(&self) -> Result<Value> {
        let rep = self.guardian.audit().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "guardian")]
    async fn guardian_prune(
        &self,
        dry_run: Option<bool>,
        policy: Option<DeletePolicy>,
    ) -> Result<Value> {
        let rep = self.guardian.prune(dry_run, policy).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "mediaserver")]
    async fn mediaserver_status(&self) -> Result<Value> {
        let st = self.mediaserver.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}
