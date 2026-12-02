use async_trait::async_trait;
use monarr_core::config::ArrAppKind;
#[cfg(any(
    feature = "bt-native",
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
use monarr_core::DeletePolicy;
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
use monarr_core::{
    EventBus, ModuleDescriptor, ModuleId, ModuleState, MonarrConfig, MonarrError, Result,
};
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
#[cfg(any(feature = "mcp", feature = "web"))]
use monarr_mcp::McpServer;
#[cfg(any(
    feature = "media-tv",
    feature = "media-movies",
    feature = "media-music",
    feature = "media-books",
    feature = "media-subtitles"
))]
use monarr_media::{AddCatalogRequest, DiscoverLibraryRequest, MediaManager};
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
        let indexers = IndexerHub::from_configs_and_arr(
            &cfg.indexers,
            &cfg.arr_sync,
            db.clone(),
            events.clone(),
        )?;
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
            for qb_cfg in &cfg.clients.qbittorrent_instances {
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
        let media = Arc::new(MediaManager::with_discovery(
            cfg.media.clone(),
            cfg.storage.import_mode,
            cfg.media.discovery_roots.clone(),
            cfg.arr_sync.clone(),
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
        let mcp_server = McpServer::with_config_and_db(
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            cfg.mcp.clone(),
            runtime.db.clone(),
        );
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
            let mcp_opt = Some(McpServer::with_config_and_db(
                Arc::clone(&runtime) as Arc<dyn ControlPlane>,
                cfg.mcp.clone(),
                runtime.db.clone(),
            ));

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

    async fn ensure_mutations_allowed(&self, action: &str) -> Result<()> {
        if self.config.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy(format!(
                "runtime mutations are locked in config; '{action}' refused"
            )));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct LocalProbeOutcome {
    reachable: bool,
    status_code: Option<u16>,
    body: Option<String>,
    error: Option<String>,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> Option<usize> {
    for line in headers.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(len) = val.trim().parse::<usize>() {
                    return Some(len);
                }
            }
        }
    }
    None
}

async fn probe_local_http(port: u16, path: &str, api_key: Option<&str>) -> LocalProbeOutcome {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;

        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: Monarr/0.1.0\r\nAccept: application/json, */*\r\nConnection: close\r\n"
        );
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            req.push_str(&format!("X-Api-Key: {key}\r\n"));
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("write 127.0.0.1:{port}{path}: {e}"))?;

        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("read 127.0.0.1:{port}{path}: {e}"))?;
            if n == 0 {
                break;
            }
            let remaining = 65536usize.saturating_sub(buf.len());
            if remaining == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n.min(remaining)]);
            if let Some(hdr_end) = find_header_end(&buf) {
                let head = String::from_utf8_lossy(&buf[..hdr_end]);
                if let Some(cl) = parse_content_length(&head) {
                    if buf.len() >= hdr_end + 4 + cl {
                        break;
                    }
                } else if buf[hdr_end + 4..].ends_with(b"\r\n0\r\n\r\n") {
                    break;
                }
            }
            if buf.len() >= 65536 {
                break;
            }
        }
        Ok::<Vec<u8>, String>(buf)
    };

    match tokio::time::timeout(std::time::Duration::from_millis(1200), fut).await {
        Ok(Ok(raw)) => {
            let text = String::from_utf8_lossy(&raw);
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                return LocalProbeOutcome {
                    reachable: false,
                    status_code: None,
                    body: None,
                    error: Some("invalid HTTP response".into()),
                };
            };
            let status_code = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse::<u16>().ok());
            let reachable = status_code
                .map(|c| (200..400).contains(&c) || c == 401 || c == 403)
                .unwrap_or(false);
            LocalProbeOutcome {
                reachable,
                status_code,
                body: Some(body.to_string()),
                error: None,
            }
        }
        Ok(Err(e)) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(e),
        },
        Err(_) => LocalProbeOutcome {
            reachable: false,
            status_code: None,
            body: None,
            error: Some(format!("timeout probing 127.0.0.1:{port}{path}")),
        },
    }
}

fn parse_loopback_port(raw_url: &str) -> Option<u16> {
    let rest = raw_url
        .trim()
        .strip_prefix("http://")
        .or_else(|| raw_url.trim().strip_prefix("https://"))?;
    let authority = rest.split('/').next()?.split('@').next_back()?;
    let (host, port_str) = if let Some(stripped) = authority.strip_prefix('[') {
        let (h, tail) = stripped.split_once(']')?;
        let p = tail.strip_prefix(':')?;
        (h, p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p)
    } else {
        return None;
    };
    if host.eq_ignore_ascii_case("127.0.0.1")
        || host.eq_ignore_ascii_case("localhost")
        || host == "::1"
    {
        port_str.parse::<u16>().ok()
    } else {
        None
    }
}

fn arr_kind_for_slug(slug: &str) -> Option<ArrAppKind> {
    match slug {
        "prowlarr" => Some(ArrAppKind::Prowlarr),
        "sonarr" => Some(ArrAppKind::Sonarr),
        "radarr" => Some(ArrAppKind::Radarr),
        "lidarr" => Some(ArrAppKind::Lidarr),
        "bazarr" => Some(ArrAppKind::Bazarr),
        _ => None,
    }
}

fn arr_status_path_for_slug(slug: &str) -> Option<&'static str> {
    match slug {
        "prowlarr" | "lidarr" => Some("/api/v1/system/status"),
        "sonarr" | "radarr" => Some("/api/v3/system/status"),
        "bazarr" => Some("/api/system/status"),
        _ => None,
    }
}

fn extract_xml_attr(body: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = body.find(&needle)? + needle.len();
    let end = body[start..].find('"')?;
    let val = body[start..start + end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

#[derive(Debug, Default)]
#[allow(dead_code)]
struct PortLocalArrRequest {
    dry_run: bool,
    enable_matching_modules: bool,
    roots: Vec<std::path::PathBuf>,
}

impl PortLocalArrRequest {
    fn from_value(req: Value) -> Result<Self> {
        if req.is_null() {
            return Ok(Self::default());
        }
        let obj = req
            .as_object()
            .ok_or_else(|| MonarrError::Parse("arr port request must be a JSON object".into()))?;
        let dry_run = obj.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        let enable_matching_modules = obj
            .get("enable_matching_modules")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let roots = obj
            .get("roots")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(std::path::PathBuf::from))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            dry_run,
            enable_matching_modules,
            roots,
        })
    }
}

#[async_trait]
impl ControlPlane for MonarrRuntime {
    async fn status_json(&self) -> Result<Value> {
        let (instance_name, lock_runtime_mutations) = {
            let cfg = self.config.read().await;
            (
                cfg.general.instance_name.clone(),
                cfg.general.lock_runtime_mutations,
            )
        };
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

        #[allow(unused_mut)]
        let mut status = json!({
            "instance_name": instance_name,
            "version": env!("CARGO_PKG_VERSION"),
            "compiled_modules": compiled_count,
            "running_modules": running_count,
            "db_journal_mode": journal,
            "indexed_inodes": inodes,
            "runtime_mutations_locked": lock_runtime_mutations,
        });

        #[cfg(any(
            feature = "bt-native",
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            status["clients"] = serde_json::to_value(self.transfers.client_versions().await)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
        }

        Ok(status)
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        self.registry.list().await
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        self.ensure_mutations_allowed("toggle_module").await?;
        let desc = self.registry.set_enabled(id, enabled).await?;
        let mut cfg = self.config.write().await;
        cfg.modules.set_enabled(id, enabled);
        Ok(desc)
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        self.config.read().await.to_redacted_json()
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        self.ensure_mutations_allowed("patch_config").await?;
        let mut cfg = self.config.write().await;
        cfg.apply_json_patch(&patch)?;
        cfg.to_redacted_json()
    }

    #[cfg(feature = "indexers")]
    async fn list_indexers(&self) -> Result<Value> {
        Ok(self.indexers.status_report().await)
    }

    #[cfg(feature = "indexers")]
    async fn sync_indexers(&self) -> Result<Value> {
        let rep = self.indexers.sync_from_arr().await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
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
        self.ensure_mutations_allowed("add_transfer").await?;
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
        self.ensure_mutations_allowed("control_transfer").await?;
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
        self.ensure_mutations_allowed("add_library_item").await?;
        let parsed: AddCatalogRequest = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid library item payload: {e}")))?;
        self.media.add_item(parsed).await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn discover_library(&self, req: Value) -> Result<Value> {
        let parsed: DiscoverLibraryRequest = if req.is_null() {
            DiscoverLibraryRequest::default()
        } else {
            serde_json::from_value(req)
                .map_err(|e| MonarrError::Parse(format!("invalid library discover payload: {e}")))?
        };
        let rep = self.media.discover_and_catalog(parsed).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn discover_local_arr(&self) -> Result<Value> {
        let (arr_sync, has_qbit) = {
            let cfg = self.config.read().await;
            (
                cfg.arr_sync.clone(),
                cfg.clients.qbittorrent.is_some() || !cfg.clients.qbittorrent_instances.is_empty(),
            )
        };

        struct TargetSpec {
            id: &'static str,
            name: &'static str,
            default_port: u16,
            ping_path: &'static str,
            recommended_modules: &'static [&'static str],
        }

        const TARGETS: &[TargetSpec] = &[
            TargetSpec {
                id: "prowlarr",
                name: "Prowlarr",
                default_port: 9696,
                ping_path: "/ping",
                recommended_modules: &["indexers"],
            },
            TargetSpec {
                id: "sonarr",
                name: "Sonarr",
                default_port: 8989,
                ping_path: "/ping",
                recommended_modules: &["media-tv"],
            },
            TargetSpec {
                id: "radarr",
                name: "Radarr",
                default_port: 7878,
                ping_path: "/ping",
                recommended_modules: &["media-movies"],
            },
            TargetSpec {
                id: "lidarr",
                name: "Lidarr",
                default_port: 8686,
                ping_path: "/ping",
                recommended_modules: &["media-music"],
            },
            TargetSpec {
                id: "bazarr",
                name: "Bazarr",
                default_port: 6767,
                ping_path: "/api/system/ping",
                recommended_modules: &["media-subtitles"],
            },
            TargetSpec {
                id: "qbittorrent",
                name: "qBittorrent",
                default_port: 8085,
                ping_path: "/api/v2/app/version",
                recommended_modules: &["bt-external", "guardian"],
            },
            TargetSpec {
                id: "autobrr",
                name: "autobrr",
                default_port: 7474,
                ping_path: "/api/healthz/liveness",
                recommended_modules: &["racer"],
            },
            TargetSpec {
                id: "cross_seed",
                name: "cross-seed",
                default_port: 2468,
                ping_path: "/api/ping",
                recommended_modules: &["crossseed"],
            },
            TargetSpec {
                id: "plex",
                name: "Plex",
                default_port: 32400,
                ping_path: "/identity",
                recommended_modules: &["mediaserver"],
            },
        ];

        let mut join_set = tokio::task::JoinSet::new();
        for (idx, spec) in TARGETS.iter().enumerate() {
            let arr_matches: Vec<_> = arr_kind_for_slug(spec.id)
                .map(|k| {
                    arr_sync
                        .iter()
                        .filter(|s| s.enabled && s.kind == k)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();

            let probe_port = arr_matches
                .iter()
                .find_map(|s| parse_loopback_port(&s.url))
                .unwrap_or(spec.default_port);

            let api_key = arr_matches
                .iter()
                .find(|s| !s.api_key.is_empty())
                .map(|s| s.api_key.expose_secret().to_string());

            let configured = match spec.id {
                "qbittorrent" => has_qbit,
                "plex" => false,
                _ => !arr_matches.is_empty(),
            };
            let configured_ids: Vec<String> = arr_matches.iter().map(|s| s.id.clone()).collect();

            join_set.spawn(async move {
                let ping = probe_local_http(probe_port, spec.ping_path, None).await;
                let mut version: Option<String> = None;

                if spec.id == "qbittorrent" && ping.status_code == Some(200) {
                    if let Some(ref b) = ping.body {
                        let v = b.trim();
                        if !v.is_empty() && v.len() <= 64 {
                            version = Some(v.to_string());
                        }
                    }
                } else if spec.id == "plex" && ping.status_code == Some(200) {
                    if let Some(ref b) = ping.body {
                        version = extract_xml_attr(b, "version");
                    }
                } else if ping.reachable {
                    if let (Some(key), Some(status_path)) =
                        (api_key.as_deref(), arr_status_path_for_slug(spec.id))
                    {
                        let st = probe_local_http(probe_port, status_path, Some(key)).await;
                        if st.status_code == Some(200) {
                            if let Some(ref b) = st.body {
                                if let Ok(val) = serde_json::from_str::<Value>(b) {
                                    version = val
                                        .get("version")
                                        .and_then(|v| v.as_str())
                                        .map(ToOwned::to_owned);
                                }
                            }
                        }
                    }
                }

                (
                    idx,
                    json!({
                        "id": spec.id,
                        "name": spec.name,
                        "port": probe_port,
                        "ping_path": spec.ping_path,
                        "reachable": ping.reachable,
                        "status_code": ping.status_code,
                        "configured": configured,
                        "configured_ids": configured_ids,
                        "version": version,
                        "recommended_modules": spec.recommended_modules,
                        "error": if ping.reachable { None } else { ping.error },
                    }),
                )
            });
        }

        let mut ordered = vec![Value::Null; TARGETS.len()];
        while let Some(res) = join_set.join_next().await {
            if let Ok((idx, val)) = res {
                ordered[idx] = val;
            }
        }

        let mut detected_count = 0usize;
        let mut configured_count = 0usize;
        let mut recommended = std::collections::BTreeSet::new();
        for app in &ordered {
            let reachable = app.get("reachable").and_then(|v| v.as_bool()) == Some(true);
            let configured = app.get("configured").and_then(|v| v.as_bool()) == Some(true);
            if reachable {
                detected_count += 1;
            }
            if configured {
                configured_count += 1;
            }
            if reachable || configured {
                if let Some(mods) = app.get("recommended_modules").and_then(|v| v.as_array()) {
                    for m in mods.iter().filter_map(|x| x.as_str()) {
                        recommended.insert(m.to_string());
                    }
                }
            }
        }

        let ported_summary = self.db.get_kv("ported:summary").await.unwrap_or(None);

        Ok(json!({
            "apps": ordered,
            "detected_count": detected_count,
            "configured_count": configured_count,
            "recommended_modules": recommended.into_iter().collect::<Vec<_>>(),
            "ported_summary": ported_summary,
        }))
    }

    async fn port_local_arr(&self, req: Value) -> Result<Value> {
        let parsed = PortLocalArrRequest::from_value(req)?;

        let discovery = self.discover_local_arr().await?;

        #[cfg(feature = "indexers")]
        let indexers_sync = match self.sync_indexers().await {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(feature = "indexers"))]
        let indexers_sync = json!({
            "available": false,
            "reason": "indexers feature not compiled"
        });

        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        ))]
        let library_discover = match self
            .discover_library(json!({
                "roots": parsed.roots,
                "sync_arr": true,
                "dry_run": parsed.dry_run,
            }))
            .await
        {
            Ok(v) => v,
            Err(e) => json!({ "error": e.to_string() }),
        };
        #[cfg(not(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        )))]
        let library_discover = json!({
            "available": false,
            "reason": "media feature not compiled"
        });

        let mut modules_toggled: Vec<String> = Vec::new();
        let mut module_toggle_skipped_reason: Option<String> = None;

        if parsed.enable_matching_modules {
            let locked = self.config.read().await.general.lock_runtime_mutations;
            if locked {
                module_toggle_skipped_reason =
                    Some("runtime mutations are locked in shadow mode; modules not toggled".into());
            } else if let Some(recs) = discovery
                .get("recommended_modules")
                .and_then(|v| v.as_array())
            {
                for slug in recs.iter().filter_map(|v| v.as_str()) {
                    if let Some(id) = ModuleId::parse(slug) {
                        if self.registry.set_enabled(id, true).await.is_ok() {
                            self.config.write().await.modules.set_enabled(id, true);
                            modules_toggled.push(id.as_str().to_string());
                        }
                    }
                }
            }
        }

        let ported_at_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let summary = json!({
            "ported_at_unix": ported_at_unix,
            "dry_run": parsed.dry_run,
            "detected_count": discovery.get("detected_count").cloned().unwrap_or(json!(0)),
            "configured_count": discovery.get("configured_count").cloned().unwrap_or(json!(0)),
            "recommended_modules": discovery.get("recommended_modules").cloned().unwrap_or(json!([])),
            "modules_toggled": modules_toggled,
            "module_toggle_skipped_reason": module_toggle_skipped_reason,
            "indexers_sync": indexers_sync,
            "library_discover": library_discover,
        });

        if !parsed.dry_run {
            let _ = self.db.set_kv("ported:summary", &summary).await;
        }

        Ok(json!({
            "dry_run": parsed.dry_run,
            "discovery": discovery,
            "indexers_sync": summary["indexers_sync"],
            "library_discover": summary["library_discover"],
            "modules_toggled": summary["modules_toggled"],
            "module_toggle_skipped_reason": summary["module_toggle_skipped_reason"],
            "summary": summary,
        }))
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
