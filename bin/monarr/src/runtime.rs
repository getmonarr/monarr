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
use monarr_storage::StorageEngine;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "bt-external")]
use monarr_arr::lifecycle::cleanuperr::CleanuperrEngine;
#[cfg(feature = "live-tv")]
use monarr_arr::ops::dispatcharr::LiveTvEngine;
#[cfg(feature = "retention")]
use monarr_arr::ops::maintainerr::RetentionEngine;
#[cfg(feature = "notifications")]
use monarr_arr::ops::notifiarr::NotificationsEngine;
#[cfg(feature = "requests")]
use monarr_arr::ops::seerr::{RequestsEngine, SubmitRequestInput};
#[cfg(feature = "telemetry")]
use monarr_arr::ops::tautulli::TelemetryEngine;
#[cfg(feature = "invites")]
use monarr_arr::ops::wizarr::InvitesEngine;
#[cfg(feature = "policy-sync")]
use monarr_arr::policy::recyclarr::PolicySyncEngine;
#[cfg(feature = "media-subtitles")]
use monarr_arr::postops::bazarr::BazarrEngine;
#[cfg(feature = "integrity")]
use monarr_arr::postops::checkrr::IntegrityEngine;
#[cfg(feature = "collections")]
use monarr_arr::postops::kometa::CollectionsEngine;
#[cfg(feature = "transcode")]
use monarr_arr::postops::tdarr::TranscodeEngine;
#[cfg(feature = "hunter")]
use monarr_arr::signal::huntarr::HuntarrEngine;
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
#[cfg(feature = "horizon")]
use monarr_horizon::{HorizonEngine, ResolveConflictInput};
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
    pub storage: StorageEngine,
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
    #[cfg(feature = "hunter")]
    pub huntarr: HuntarrEngine,
    #[cfg(feature = "media-subtitles")]
    pub bazarr: BazarrEngine,
    #[cfg(feature = "transcode")]
    pub tdarr: TranscodeEngine,
    #[cfg(feature = "integrity")]
    pub checkrr: IntegrityEngine,
    #[cfg(feature = "collections")]
    pub kometa: CollectionsEngine,
    #[cfg(feature = "policy-sync")]
    pub recyclarr: PolicySyncEngine,
    #[cfg(feature = "requests")]
    pub seerr: RequestsEngine,
    #[cfg(feature = "retention")]
    pub maintainerr: RetentionEngine,
    #[cfg(feature = "telemetry")]
    pub tautulli: TelemetryEngine,
    #[cfg(feature = "notifications")]
    pub notifiarr: NotificationsEngine,
    #[cfg(feature = "invites")]
    pub wizarr: InvitesEngine,
    #[cfg(feature = "live-tv")]
    pub dispatcharr: LiveTvEngine,
    #[cfg(feature = "horizon")]
    pub horizon: Arc<HorizonEngine>,
}

impl MonarrRuntime {
    pub async fn build(cfg: MonarrConfig) -> Result<Arc<Self>> {
        let db = Database::open(&cfg.resolved_db_path())?;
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

        #[cfg(feature = "media-comics")]
        registry
            .register(
                Arc::new(monarr_arr::domains::kapowarr::ComicsMediaModule::new(
                    db.clone(),
                )),
                cfg.modules.is_enabled(ModuleId::MediaComics),
            )
            .await;
        #[cfg(feature = "media-manga")]
        registry
            .register(
                Arc::new(monarr_arr::domains::kaizoku::MangaMediaModule::new(
                    db.clone(),
                )),
                cfg.modules.is_enabled(ModuleId::MediaManga),
            )
            .await;
        #[cfg(feature = "media-adult")]
        registry
            .register(
                Arc::new(monarr_arr::domains::whisparr::AdultMediaModule::new(
                    db.clone(),
                    cfg.arr.adult.clone(),
                )),
                cfg.modules.is_enabled(ModuleId::MediaAdult),
            )
            .await;
        #[cfg(feature = "media-feeds")]
        registry
            .register(
                Arc::new(monarr_arr::domains::feeds::FeedsMediaModule::new(
                    db.clone(),
                    cfg.arr.feeds.clone(),
                )),
                cfg.modules.is_enabled(ModuleId::MediaFeeds),
            )
            .await;

        #[cfg(feature = "hunter")]
        let huntarr = HuntarrEngine::new(cfg.arr.hunter.clone(), db.clone(), events.clone());
        #[cfg(feature = "hunter")]
        registry
            .register(
                Arc::new(huntarr.clone()),
                cfg.modules.is_enabled(ModuleId::Hunter),
            )
            .await;

        #[cfg(feature = "media-subtitles")]
        let bazarr = BazarrEngine::new(db.clone(), cfg.media.subtitle_languages.clone());

        #[cfg(feature = "transcode")]
        let tdarr = TranscodeEngine::new(cfg.arr.transcode.clone(), db.clone(), events.clone());
        #[cfg(feature = "transcode")]
        registry
            .register(
                Arc::new(tdarr.clone()),
                cfg.modules.is_enabled(ModuleId::Transcode),
            )
            .await;

        #[cfg(feature = "integrity")]
        let checkrr = IntegrityEngine::new(cfg.arr.integrity.clone(), db.clone(), events.clone());
        #[cfg(feature = "integrity")]
        registry
            .register(
                Arc::new(checkrr.clone()),
                cfg.modules.is_enabled(ModuleId::Integrity),
            )
            .await;

        #[cfg(feature = "collections")]
        let kometa = CollectionsEngine::new(cfg.arr.collections.clone(), db.clone());
        #[cfg(feature = "collections")]
        registry
            .register(
                Arc::new(kometa.clone()),
                cfg.modules.is_enabled(ModuleId::Collections),
            )
            .await;

        #[cfg(feature = "policy-sync")]
        let recyclarr =
            PolicySyncEngine::new(cfg.arr.policy_sync.clone(), db.clone(), events.clone());
        #[cfg(feature = "policy-sync")]
        registry
            .register(
                Arc::new(recyclarr.clone()),
                cfg.modules.is_enabled(ModuleId::PolicySync),
            )
            .await;

        #[cfg(feature = "requests")]
        let seerr = RequestsEngine::new(cfg.arr.requests.clone(), db.clone(), events.clone());
        #[cfg(feature = "requests")]
        registry
            .register(
                Arc::new(seerr.clone()),
                cfg.modules.is_enabled(ModuleId::Requests),
            )
            .await;

        #[cfg(feature = "retention")]
        let maintainerr =
            RetentionEngine::new(cfg.arr.retention.clone(), db.clone(), events.clone());
        #[cfg(feature = "retention")]
        registry
            .register(
                Arc::new(maintainerr.clone()),
                cfg.modules.is_enabled(ModuleId::Retention),
            )
            .await;

        #[cfg(feature = "telemetry")]
        let tautulli = TelemetryEngine::new(cfg.arr.telemetry.clone(), db.clone(), events.clone());
        #[cfg(feature = "telemetry")]
        registry
            .register(
                Arc::new(tautulli.clone()),
                cfg.modules.is_enabled(ModuleId::Telemetry),
            )
            .await;

        #[cfg(feature = "notifications")]
        let notifiarr =
            NotificationsEngine::new(cfg.arr.notifications.clone(), db.clone(), events.clone());
        #[cfg(feature = "notifications")]
        registry
            .register(
                Arc::new(notifiarr.clone()),
                cfg.modules.is_enabled(ModuleId::Notifications),
            )
            .await;

        #[cfg(feature = "invites")]
        let wizarr = InvitesEngine::new(cfg.arr.invites.clone(), db.clone());
        #[cfg(feature = "invites")]
        registry
            .register(
                Arc::new(wizarr.clone()),
                cfg.modules.is_enabled(ModuleId::Invites),
            )
            .await;

        #[cfg(feature = "live-tv")]
        let dispatcharr = LiveTvEngine::new(cfg.arr.live_tv.clone(), db.clone());
        #[cfg(feature = "live-tv")]
        registry
            .register(
                Arc::new(dispatcharr.clone()),
                cfg.modules.is_enabled(ModuleId::LiveTv),
            )
            .await;

        let shared_cfg = Arc::new(RwLock::new(cfg.clone()));

        #[cfg(feature = "horizon")]
        let horizon = Arc::new(HorizonEngine::new(Arc::clone(&shared_cfg), db.clone())?);
        #[cfg(feature = "horizon")]
        registry
            .register(
                Arc::clone(&horizon) as Arc<dyn monarr_core::Module>,
                cfg.modules.is_enabled(ModuleId::Horizon),
            )
            .await;

        let runtime = Arc::new(Self {
            config: shared_cfg,
            db,
            storage,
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
            #[cfg(feature = "hunter")]
            huntarr,
            #[cfg(feature = "media-subtitles")]
            bazarr,
            #[cfg(feature = "transcode")]
            tdarr,
            #[cfg(feature = "integrity")]
            checkrr,
            #[cfg(feature = "collections")]
            kometa,
            #[cfg(feature = "policy-sync")]
            recyclarr,
            #[cfg(feature = "requests")]
            seerr,
            #[cfg(feature = "retention")]
            maintainerr,
            #[cfg(feature = "telemetry")]
            tautulli,
            #[cfg(feature = "notifications")]
            notifiarr,
            #[cfg(feature = "invites")]
            wizarr,
            #[cfg(feature = "live-tv")]
            dispatcharr,
            #[cfg(feature = "horizon")]
            horizon,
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

    pub async fn configured_scan_roots(&self) -> Vec<std::path::PathBuf> {
        let cfg = self.config.read().await;
        let mut roots = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let media_roots = if cfg.storage.media_roots.is_empty() {
            &cfg.media.discovery_roots
        } else {
            &cfg.storage.media_roots
        };
        for p in media_roots.iter().chain(cfg.storage.download_roots.iter()) {
            if seen.insert(p.clone()) {
                roots.push(p.clone());
            }
        }
        roots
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
        "chaptarr" => Some(ArrAppKind::Chaptarr),
        "kapowarr" => Some(ArrAppKind::Kapowarr),
        "whisparr" => Some(ArrAppKind::Whisparr),
        "seerr" => Some(ArrAppKind::Seerr),
        "maintainerr" => Some(ArrAppKind::Maintainerr),
        "tautulli" => Some(ArrAppKind::Tautulli),
        "tdarr" => Some(ArrAppKind::Tdarr),
        _ => None,
    }
}

fn arr_status_path_for_slug(slug: &str) -> Option<&'static str> {
    match slug {
        "prowlarr" | "lidarr" | "chaptarr" => Some("/api/v1/system/status"),
        "sonarr" | "radarr" | "whisparr" => Some("/api/v3/system/status"),
        "bazarr" | "kapowarr" => Some("/api/system/status"),
        "seerr" => Some("/api/v1/status"),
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
        let inode_stats = self.db.inode_stats().await.unwrap_or_default();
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
            "indexed_inodes": inode_stats.total_files,
            "inode_stats": inode_stats,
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

    async fn storage_stats(&self) -> Result<Value> {
        let (media_roots, download_roots) = {
            let cfg = self.config.read().await;
            (
                cfg.storage.media_roots.clone(),
                cfg.storage.download_roots.clone(),
            )
        };
        let effective_roots = self.configured_scan_roots().await;
        let stats = self.db.inode_stats().await?;
        Ok(json!({
            "stats": stats,
            "media_roots": media_roots,
            "download_roots": download_roots,
            "effective_roots": effective_roots,
        }))
    }

    async fn storage_scan(&self, req: Value) -> Result<Value> {
        let compute_fingerprints = req
            .get("compute_fingerprints")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let requested_roots: Vec<std::path::PathBuf> = req
            .get("roots")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let roots = if requested_roots.is_empty() {
            self.configured_scan_roots().await
        } else {
            requested_roots
        };
        let rep = self
            .storage
            .scan_roots(&roots, compute_fingerprints)
            .await?;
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
            TargetSpec {
                id: "chaptarr",
                name: "Chaptarr",
                default_port: 8789,
                ping_path: "/ping",
                recommended_modules: &["media-books"],
            },
            TargetSpec {
                id: "kapowarr",
                name: "Kapowarr",
                default_port: 5656,
                ping_path: "/api/system/status",
                recommended_modules: &["media-comics"],
            },
            TargetSpec {
                id: "whisparr",
                name: "Whisparr",
                default_port: 6969,
                ping_path: "/ping",
                recommended_modules: &["media-adult"],
            },
            TargetSpec {
                id: "seerr",
                name: "Seerr / Overseerr",
                default_port: 5055,
                ping_path: "/api/v1/status",
                recommended_modules: &["requests"],
            },
            TargetSpec {
                id: "maintainerr",
                name: "Maintainerr",
                default_port: 6246,
                ping_path: "/api/app/status",
                recommended_modules: &["retention"],
            },
            TargetSpec {
                id: "tautulli",
                name: "Tautulli",
                default_port: 8181,
                ping_path: "/status",
                recommended_modules: &["telemetry"],
            },
            TargetSpec {
                id: "tdarr",
                name: "Tdarr",
                default_port: 8265,
                ping_path: "/api/v2/status",
                recommended_modules: &["transcode"],
            },
            TargetSpec {
                id: "dispatcharr",
                name: "Dispatcharr",
                default_port: 9191,
                ping_path: "/api/health",
                recommended_modules: &["live-tv"],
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

    async fn ecosystem_overview(&self) -> Result<Value> {
        let live = self.registry.list().await;
        #[cfg(any(
            feature = "bt-external",
            feature = "media-subtitles",
            feature = "media-comics",
            feature = "media-manga",
            feature = "media-adult",
            feature = "media-feeds",
            feature = "hunter",
            feature = "transcode",
            feature = "integrity",
            feature = "collections",
            feature = "policy-sync",
            feature = "requests",
            feature = "retention",
            feature = "telemetry",
            feature = "notifications",
            feature = "invites",
            feature = "live-tv"
        ))]
        {
            Ok(monarr_arr::ArrEcosystemRegistry::ecosystem_json(&live))
        }
        #[cfg(not(any(
            feature = "bt-external",
            feature = "media-subtitles",
            feature = "media-comics",
            feature = "media-manga",
            feature = "media-adult",
            feature = "media-feeds",
            feature = "hunter",
            feature = "transcode",
            feature = "integrity",
            feature = "collections",
            feature = "policy-sync",
            feature = "requests",
            feature = "retention",
            feature = "telemetry",
            feature = "notifications",
            feature = "invites",
            feature = "live-tv"
        )))]
        {
            Ok(json!({
                "total_modules": live.len(),
                "archetypes": [],
                "modules": live,
            }))
        }
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
        let prov = self.media.provenance_for_item(item_id).await?;
        serde_json::to_value(prov).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn library_item_search(&self, item_id: &str, profile: Option<&str>) -> Result<Value> {
        let ranked = self
            .media
            .search_and_rank_with_profile(item_id, profile)
            .await?;
        serde_json::to_value(ranked).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn library_item_grab(&self, item_id: &str, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("library_item_grab").await?;
        let candidate: monarr_core::ReleaseCandidate =
            serde_json::from_value(req.get("candidate").cloned().unwrap_or_else(|| req.clone()))
                .map_err(|e| MonarrError::Parse(format!("invalid candidate payload: {e}")))?;
        let profile_name = req
            .get("profile")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let profile = self.media.resolve_profile(profile_name).await;
        let eval = monarr_scoring::evaluate_release(&candidate.title, &profile);
        let node_ids: Vec<String> = req
            .get("node_ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let category = req
            .get("category")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let binding = self
            .media
            .grab_candidate_for_item(item_id, node_ids, &candidate, &eval, category)
            .await?;
        serde_json::to_value(binding).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn library_item_nodes(&self, item_id: &str) -> Result<Value> {
        let nodes = self.media.list_nodes(item_id).await?;
        serde_json::to_value(nodes).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn add_library_node(&self, item_id: &str, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("add_library_node").await?;
        let now = chrono::Utc::now();
        let kind_s = req
            .get("node_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("episode");
        let status_s = req
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("wanted");
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing node 'title'".into()))?
            .to_string();
        let air_or_release_at = req
            .get("air_or_release_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&chrono::Utc));
        let node = monarr_core::CatalogNode {
            id: req
                .get("id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            catalog_item_id: item_id.to_string(),
            parent_node_id: req
                .get("parent_node_id")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned),
            node_kind: monarr_core::CatalogNodeKind::parse(kind_s),
            index_number: req
                .get("index_number")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            secondary_index: req
                .get("secondary_index")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            title,
            monitored: req
                .get("monitored")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            air_or_release_at,
            status: monarr_core::NodeStatus::parse(status_s),
            cutoff_met: req
                .get("cutoff_met")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            domain_meta: req.get("domain_meta").cloned().unwrap_or_else(|| json!({})),
            created_at: now,
            updated_at: now,
        };
        let saved = self.media.add_node(node).await?;
        serde_json::to_value(saved).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn add_external_id(&self, item_id: &str, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("add_external_id").await?;
        let scheme = req
            .get("scheme")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'scheme'".into()))?;
        let value = req
            .get("value")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'value'".into()))?;
        let ext = monarr_core::ExternalIdRef {
            catalog_item_id: item_id.to_string(),
            scheme: monarr_core::ExternalIdScheme::parse(scheme),
            value: value.to_string(),
        };
        self.media.add_external_id(ext.clone()).await?;
        serde_json::to_value(ext).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn blocklist_transfer(&self, info_hash: &str, reason: &str) -> Result<Value> {
        self.ensure_mutations_allowed("blocklist_transfer").await?;
        let updated = self.media.blocklist_transfer(info_hash, reason).await?;
        Ok(
            json!({ "ok": true, "info_hash": info_hash, "updated_bindings": updated, "reason": reason }),
        )
    }

    #[cfg(feature = "hunter")]
    async fn run_hunt_cycle(&self, execute_searches: bool) -> Result<Value> {
        let plan = self.huntarr.plan_hunt_cycle(execute_searches).await?;
        #[cfg(feature = "indexers")]
        let mut executed = Vec::new();
        #[cfg(feature = "indexers")]
        if execute_searches {
            for target in &plan.targets {
                let rep = self
                    .indexers
                    .search_with_intent(
                        &target.query,
                        monarr_core::IndexerSearchIntent::BacklogHunt,
                    )
                    .await;
                executed.push(json!({
                    "catalog_item_id": target.catalog_item_id,
                    "title": target.title,
                    "results_count": rep.results.len(),
                    "errors": rep.errors,
                }));
            }
        }
        #[cfg(not(feature = "indexers"))]
        let executed: Vec<Value> = Vec::new();

        Ok(json!({
            "plan": plan,
            "executed_searches": executed,
        }))
    }

    #[cfg(feature = "bt-external")]
    async fn evaluate_queue_hygiene(&self, dry_run: bool) -> Result<Value> {
        let transfers = self.transfers.list_transfers().await?;
        let mut bindings = Vec::new();
        for t in &transfers {
            if let Ok(found) = self.db.find_transfer_bindings_by_hash(&t.info_hash).await {
                bindings.extend(found);
            }
        }
        let rep = CleanuperrEngine::default().evaluate(&transfers, &bindings, dry_run);
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-subtitles")]
    async fn scan_subtitles(&self, dry_run: bool) -> Result<Value> {
        let rep = self.bazarr.scan_library(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "transcode")]
    async fn plan_transcode(&self, dry_run: Option<bool>) -> Result<Value> {
        let rep = self.tdarr.plan_library_transcodes(dry_run).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check(&self) -> Result<Value> {
        self.run_integrity_check_with_options(None, None).await
    }

    #[cfg(feature = "integrity")]
    async fn run_integrity_check_with_options(
        &self,
        limit: Option<usize>,
        time_budget_ms: Option<u64>,
    ) -> Result<Value> {
        let eff_limit = limit.unwrap_or(100).clamp(1, 2000);
        let eff_budget = time_budget_ms.unwrap_or(4_000).clamp(250, 10_000);
        let rep = self
            .checkrr
            .scan_bounded(Some(eff_limit), Some(eff_budget))
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "collections")]
    async fn evaluate_collections(&self) -> Result<Value> {
        let cols = self.kometa.evaluate_collections(None).await?;
        serde_json::to_value(cols).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "policy-sync")]
    async fn list_policy_bundles(&self) -> Result<Value> {
        let list = self.recyclarr.list_bundles_with_drift().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "policy-sync")]
    async fn sync_policy_bundle(&self, bundle_id: &str, dry_run: Option<bool>) -> Result<Value> {
        if dry_run == Some(false) {
            self.ensure_mutations_allowed("sync_policy_bundle").await?;
        }
        let res = self.recyclarr.sync_bundle(bundle_id, dry_run).await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn list_requests(&self) -> Result<Value> {
        let list = self.seerr.list_requests().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn submit_request(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("submit_request").await?;
        let kind_s = req.get("kind").and_then(|v| v.as_str()).unwrap_or("movie");
        let kind = monarr_core::MediaKind::parse(kind_s)
            .ok_or_else(|| MonarrError::Parse(format!("unknown media kind '{kind_s}'")))?;
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'title'".into()))?
            .to_string();
        let requested_by = req
            .get("requested_by")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_string();
        let external_id = req
            .get("external_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let rec = self
            .seerr
            .submit_request(SubmitRequestInput {
                kind,
                title,
                external_id,
                requested_by,
            })
            .await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn approve_request(&self, request_id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("approve_request").await?;
        let rec = self.seerr.approve_request(request_id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "requests")]
    async fn decline_request(&self, request_id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("decline_request").await?;
        let rec = self.seerr.decline_request(request_id).await?;
        serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "retention")]
    async fn evaluate_retention(
        &self,
        min_unwatched_days: Option<u32>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        let rep = self
            .maintainerr
            .evaluate_retention(min_unwatched_days, dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "telemetry")]
    async fn record_watch_event(&self, req: Value) -> Result<Value> {
        let catalog_item_id = req
            .get("catalog_item_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| MonarrError::Parse("missing 'catalog_item_id'".into()))?;
        let media_file_id = req
            .get("media_file_id")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let profile_name = req
            .get("profile_name")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let position_secs = req
            .get("position_secs")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let duration_secs = req
            .get("duration_secs")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let completed = req
            .get("completed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let ev = self
            .tautulli
            .record_watch_event(
                catalog_item_id,
                media_file_id,
                profile_name,
                position_secs,
                duration_secs,
                completed,
            )
            .await?;
        serde_json::to_value(ev).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "telemetry")]
    async fn telemetry_summary(&self) -> Result<Value> {
        let s = self.tautulli.summary().await?;
        serde_json::to_value(s).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn notification_history(&self) -> Result<Value> {
        let h = self.notifiarr.history().await?;
        serde_json::to_value(h).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "notifications")]
    async fn send_test_notification(&self, req: Value) -> Result<Value> {
        let channel = req
            .get("channel")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let title = req
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Monarr Test Notification");
        let message = req
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Test event from Monarr Notifiarr module");
        let dry_run = req.get("dry_run").and_then(|v| v.as_bool());
        let res = self
            .notifiarr
            .dispatch(channel, "manual_test", title, message, dry_run)
            .await?;
        serde_json::to_value(res).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "invites")]
    async fn list_invites(&self) -> Result<Value> {
        let list = self.wizarr.list_invites().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "invites")]
    async fn create_invite(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("create_invite").await?;
        let created_by = req
            .get("created_by")
            .and_then(|v| v.as_str())
            .unwrap_or("admin");
        let max_uses = req
            .get("max_uses")
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let expiry_hours = req.get("expiry_hours").and_then(|v| v.as_u64());
        let inv = self
            .wizarr
            .create_invite(created_by, max_uses, expiry_hours)
            .await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "invites")]
    async fn redeem_invite(&self, code: &str) -> Result<Value> {
        self.ensure_mutations_allowed("redeem_invite").await?;
        let inv = self.wizarr.redeem_invite(code).await?;
        serde_json::to_value(inv).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "live-tv")]
    async fn list_live_channels(&self) -> Result<Value> {
        let list = self.dispatcharr.list_channels().await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "live-tv")]
    async fn upsert_live_channel(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("upsert_live_channel").await?;
        let ch: monarr_core::LiveChannelSpec = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid channel payload: {e}")))?;
        let list = self.dispatcharr.upsert_channel(ch).await?;
        serde_json::to_value(list).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_m3u(&self) -> Result<String> {
        self.dispatcharr.generate_m3u().await
    }

    #[cfg(feature = "live-tv")]
    async fn livetv_xmltv(&self) -> Result<String> {
        self.dispatcharr.generate_xmltv().await
    }

    // -------------------------------------------------------------------------
    // Sonarr v4 & Radarr v5 fidelity surface
    // -------------------------------------------------------------------------

    #[cfg(feature = "media-tv")]
    async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
        if !self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaTv)
        {
            return Err(MonarrError::ModuleUnavailable("media-tv".into()));
        }
        self.media.series_detail(item_id).await
    }

    #[cfg(feature = "media-tv")]
    async fn tv_apply_monitoring(&self, item_id: &str, monitor_type: &str) -> Result<Value> {
        if !self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaTv)
        {
            return Err(MonarrError::ModuleUnavailable("media-tv".into()));
        }
        self.ensure_mutations_allowed("tv_apply_monitoring").await?;
        self.media
            .apply_series_monitoring(item_id, monitor_type)
            .await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn library_node_monitor(
        &self,
        item_id: &str,
        node_id: &str,
        monitored: bool,
    ) -> Result<Value> {
        self.ensure_mutations_allowed("library_node_monitor")
            .await?;
        let node = self
            .media
            .set_node_monitored(item_id, node_id, monitored)
            .await?;
        serde_json::to_value(node).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "media-movies")]
    async fn movie_detail(&self, item_id: &str) -> Result<Value> {
        if !self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaMovies)
        {
            return Err(MonarrError::ModuleUnavailable("media-movies".into()));
        }
        self.media.movie_detail(item_id).await
    }

    #[cfg(feature = "media-movies")]
    async fn movie_collections_list(&self) -> Result<Value> {
        if !self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::MediaMovies)
        {
            return Err(MonarrError::ModuleUnavailable("media-movies".into()));
        }
        let rows = self.db.list_movie_collections().await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn interactive_search(&self, item_id: &str, req: Value) -> Result<Value> {
        let parsed: monarr_media::sonarr_radarr::InteractiveSearchRequest = if req.is_null() {
            Default::default()
        } else {
            serde_json::from_value(req).map_err(|e| {
                MonarrError::Parse(format!("invalid interactive_search payload: {e}"))
            })?
        };
        let report = self.media.interactive_search(item_id, parsed).await?;
        serde_json::to_value(report).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn wanted_missing(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.media.list_wanted_missing(kind).await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn wanted_cutoff(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        self.media.list_wanted_cutoff(kind).await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn wanted_unreleased(
        &self,
        kind: Option<monarr_core::MediaKind>,
        stage: Option<&str>,
    ) -> Result<Value> {
        self.media.list_wanted_unreleased(kind, stage).await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn activity_queue(&self) -> Result<Value> {
        self.media.list_activity_queue().await
    }

    async fn activity_history(&self, item_id: Option<&str>, limit: usize) -> Result<Value> {
        let rows = self
            .db
            .list_recent_grab_history(item_id, limit.clamp(1, 500))
            .await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn blocklist_list(&self, item_id: Option<&str>) -> Result<Value> {
        let rows = self.db.list_blocklist_entries(item_id).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn blocklist_remove(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("blocklist_remove").await?;
        let deleted = self.db.delete_blocklist_entry(id).await?;
        Ok(serde_json::json!({ "deleted": deleted, "id": id }))
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn calendar_events(
        &self,
        start: Option<&str>,
        end: Option<&str>,
        include_unmonitored: bool,
    ) -> Result<Value> {
        let parse_dt = |s: &str, end_of_day: bool| -> Result<chrono::DateTime<chrono::Utc>> {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                return Ok(dt.with_timezone(&chrono::Utc));
            }
            if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
                let opt = if end_of_day {
                    d.and_hms_opt(23, 59, 59)
                } else {
                    d.and_hms_opt(0, 0, 0)
                };
                if let Some(ndt) = opt {
                    return Ok(chrono::DateTime::from_naive_utc_and_offset(
                        ndt,
                        chrono::Utc,
                    ));
                }
            }
            Err(MonarrError::Parse(format!(
                "invalid calendar timestamp: {s}"
            )))
        };
        let start_dt = start.map(|s| parse_dt(s, false)).transpose()?;
        let end_dt = end.map(|s| parse_dt(s, true)).transpose()?;
        let mut cal = self
            .media
            .get_calendar_events(start_dt, end_dt, include_unmonitored)
            .await?;

        #[cfg(feature = "horizon")]
        {
            let (merge_cal, dop_enabled) = {
                let cfg = self.config.read().await;
                (
                    cfg.horizon.merge_into_calendar,
                    cfg.modules.is_enabled(ModuleId::Horizon),
                )
            };
            if merge_cal && dop_enabled {
                let s_dt =
                    start_dt.unwrap_or_else(|| chrono::Utc::now() - chrono::Duration::days(1));
                let e_dt =
                    end_dt.unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::days(14));
                if let Ok(extra) = self
                    .horizon
                    .calendar_entries_for_window(s_dt, e_dt, include_unmonitored)
                    .await
                {
                    if let Some(items) = cal.get_mut("items").and_then(Value::as_array_mut) {
                        let existing_keys: std::collections::HashSet<(String, String)> = items
                            .iter()
                            .filter_map(|it| {
                                let cid = it.get("catalog_item_id")?.as_str()?.to_string();
                                let rd = it.get("release_date")?.as_str()?.to_string();
                                Some((cid, rd))
                            })
                            .collect();
                        for ev in extra {
                            let dup = ev
                                .get("catalog_item_id")
                                .and_then(Value::as_str)
                                .zip(ev.get("release_date").and_then(Value::as_str))
                                .is_some_and(|(c, d)| {
                                    existing_keys.contains(&(c.to_string(), d.to_string()))
                                });
                            if !dup {
                                items.push(ev);
                            }
                        }
                        items.sort_by(|a, b| {
                            let da = a.get("release_date").and_then(Value::as_str).unwrap_or("");
                            let db_s = b.get("release_date").and_then(Value::as_str).unwrap_or("");
                            da.cmp(db_s)
                        });
                        let new_len = items.len();
                        if let Some(obj) = cal.as_object_mut() {
                            obj.insert("count".to_string(), Value::from(new_len));
                        }
                    }
                }
            }
        }

        Ok(cal)
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn rename_preview(&self, item_id: &str) -> Result<Value> {
        self.media.preview_rename(item_id).await
    }

    #[cfg(any(
        feature = "media-tv",
        feature = "media-movies",
        feature = "media-music",
        feature = "media-books",
        feature = "media-subtitles"
    ))]
    async fn rename_apply(&self, item_id: &str, dry_run: bool) -> Result<Value> {
        if !dry_run {
            self.ensure_mutations_allowed("rename_apply").await?;
        }
        self.media.apply_rename(item_id, dry_run).await
    }

    async fn quality_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        let rows = self.db.list_quality_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("quality_profile_upsert")
            .await?;
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing quality profile name".into()))?
            .to_string();
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("monarr:{}:{}", kind.as_str(), name.to_lowercase()));
        let row = monarr_db::QualityProfileRow {
            id,
            name,
            kind,
            source_app: req
                .get("source_app")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            profile_json: req
                .get("profile_json")
                .cloned()
                .unwrap_or_else(|| req.clone()),
            updated_at: chrono::Utc::now(),
        };
        self.db.upsert_quality_profile(&row).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn custom_formats_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        let rows = self.db.list_custom_formats(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("custom_format_upsert")
            .await?;
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing custom format name".into()))?
            .to_string();
        let kind_str = req.get("kind").and_then(Value::as_str).unwrap_or("tv");
        let kind = monarr_core::MediaKind::parse(kind_str)
            .ok_or_else(|| MonarrError::Parse(format!("invalid media kind: {kind_str}")))?;
        let id = req
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("monarr:cf:{}:{}", kind.as_str(), name.to_lowercase()));
        let row = monarr_db::CustomFormatRow {
            id,
            name,
            kind,
            include_when_renaming: req
                .get("include_when_renaming")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            specs_json: req
                .get("specs_json")
                .or_else(|| req.get("specifications"))
                .cloned()
                .unwrap_or_else(|| serde_json::json!([])),
            updated_at: chrono::Utc::now(),
        };
        self.db.upsert_custom_format(&row).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn delay_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        let rows = self.db.list_delay_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn release_profiles_list(&self, kind: Option<monarr_core::MediaKind>) -> Result<Value> {
        let rows = self.db.list_release_profiles(kind).await?;
        serde_json::to_value(rows).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn naming_config_get(&self, kind: monarr_core::MediaKind) -> Result<Value> {
        if let Some(cfg) = self.db.get_naming_config(kind).await? {
            return Ok(cfg);
        }
        #[cfg(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        ))]
        {
            return match kind {
                monarr_core::MediaKind::Tv => {
                    serde_json::to_value(self.media.load_sonarr_naming().await)
                        .map_err(|e| MonarrError::Internal(e.to_string()))
                }
                monarr_core::MediaKind::Movie => {
                    serde_json::to_value(self.media.load_radarr_naming().await)
                        .map_err(|e| MonarrError::Internal(e.to_string()))
                }
                _ => Ok(serde_json::json!({})),
            };
        }
        #[cfg(not(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-music",
            feature = "media-books",
            feature = "media-subtitles"
        )))]
        Ok(serde_json::json!({}))
    }

    async fn naming_config_set(&self, kind: monarr_core::MediaKind, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("naming_config_set").await?;
        self.db.upsert_naming_config(kind, &req).await?;
        Ok(req)
    }

    #[cfg(feature = "horizon")]
    async fn horizon_status(&self) -> Result<Value> {
        let st = self.horizon.status().await?;
        serde_json::to_value(st).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_next(&self, query: Value) -> Result<Value> {
        let kind = query
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let milestone = query
            .get("milestone")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let in_library_only = query
            .get("in_library")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let days = query.get("days").and_then(Value::as_u64).map(|d| d as u16);
        let q = query.get("q").and_then(Value::as_str).map(str::to_string);
        let limit = query
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(100);
        let offset = query
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(0);

        let (items, total) = self
            .horizon
            .list_next(kind, milestone, in_library_only, days, q, limit, offset)
            .await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "limit": limit,
            "offset": offset,
            "items": items,
        }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_conflicts(&self, status: Option<&str>, limit: usize) -> Result<Value> {
        let items = self.horizon.list_conflicts(status, limit).await?;
        Ok(json!({ "count": items.len(), "items": items }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_sync(&self, sources: Option<Vec<String>>) -> Result<Value> {
        if !self
            .config
            .read()
            .await
            .modules
            .is_enabled(ModuleId::Horizon)
        {
            return Err(MonarrError::ModuleUnavailable("horizon".into()));
        }
        let rep = self.horizon.sync_all(sources).await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_curate(
        &self,
        dry_run: bool,
        limit: Option<usize>,
        backend_override: Option<String>,
    ) -> Result<Value> {
        if !dry_run {
            self.ensure_mutations_allowed("horizon_curate").await?;
        }
        let rep = self
            .horizon
            .curate_open_conflicts(dry_run, limit, backend_override)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_resolve_conflict(&self, conflict_id: &str, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("horizon_resolve_conflict")
            .await?;
        let parsed: ResolveConflictInput = serde_json::from_value(req)
            .map_err(|e| MonarrError::Parse(format!("invalid resolve payload: {e}")))?;
        let updated = self
            .horizon
            .resolve_conflict_human(conflict_id, parsed)
            .await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_audit(&self, limit: usize) -> Result<Value> {
        let rows = self.horizon.audit_log(limit).await?;
        Ok(json!({ "count": rows.len(), "items": rows }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_recent(&self, query: Value) -> Result<Value> {
        use monarr_db::horizon::HorizonRecentQuery;
        let q_struct = HorizonRecentQuery {
            kind: query
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            genre: query
                .get("genre")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            network: query
                .get("network")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            in_library_only: query
                .get("in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hide_in_library: query
                .get("hide_in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            include_ignored: query
                .get("include_ignored")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            q: query.get("q").and_then(Value::as_str).map(str::to_string),
            sort: query
                .get("sort")
                .and_then(Value::as_str)
                .map(str::to_string),
            limit: query
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(48),
            offset: query
                .get("offset")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0),
        };
        let (items, total, networks, genres) = self.horizon.list_recent_additions(q_struct).await?;
        Ok(json!({
            "total": total,
            "count": items.len(),
            "items": items,
            "available_networks": networks,
            "available_genres": genres,
        }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_premieres(&self, query: Value) -> Result<Value> {
        use chrono::Datelike;
        use monarr_db::horizon::HorizonPremieresQuery;
        let now = chrono::Utc::now();
        let (year, month) = if let Some(m_str) = query.get("month").and_then(Value::as_str) {
            let parts: Vec<&str> = m_str.trim().split('-').collect();
            if parts.len() == 2 {
                let y = parts[0]
                    .parse::<i32>()
                    .map_err(|_| MonarrError::Parse(format!("invalid month '{m_str}'")))?;
                let m = parts[1]
                    .parse::<u32>()
                    .map_err(|_| MonarrError::Parse(format!("invalid month '{m_str}'")))?;
                (y, m)
            } else {
                (now.year(), now.month())
            }
        } else {
            (now.year(), now.month())
        };
        let pq = HorizonPremieresQuery {
            year,
            month,
            kind: query
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            milestone: query
                .get("milestone")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            network: query
                .get("network")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            genre: query
                .get("genre")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            hide_in_library: query
                .get("hide_in_library")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            sort: query
                .get("sort")
                .and_then(Value::as_str)
                .map(str::to_string),
            q: query.get("q").and_then(Value::as_str).map(str::to_string),
        };
        let view = self.horizon.list_monthly_premieres(pq).await?;
        serde_json::to_value(view).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_track_title(&self, title_id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("horizon_track_title").await?;
        let t = self.horizon.get_title(title_id).await?.ok_or_else(|| {
            MonarrError::NotFound(format!("horizon title '{title_id}' not found"))
        })?;
        if let Some(ref existing_cat) = t.catalog_item_id {
            return Ok(json!({
                "already_tracked": true,
                "title_id": t.id,
                "catalog_item_id": existing_cat,
            }));
        }
        let external_id = if t.kind == "tv" {
            t.tvdb_id
                .map(|id| format!("tvdb:{id}"))
                .or_else(|| t.imdb_id.as_ref().map(|id| format!("imdb:{id}")))
                .or_else(|| t.tmdb_id.map(|id| format!("tmdb:{id}")))
        } else {
            t.tmdb_id
                .map(|id| format!("tmdb:{id}"))
                .or_else(|| t.imdb_id.as_ref().map(|id| format!("imdb:{id}")))
        };
        let item = self
            .add_library_item(json!({
                "kind": t.kind,
                "title": t.title,
                "year": t.year,
                "external_id": external_id,
                "monitored": true,
            }))
            .await?;
        self.horizon.link_title_to_catalog(&t.id, &item.id).await?;
        Ok(json!({
            "tracked": true,
            "title_id": t.id,
            "catalog_item_id": item.id,
            "item": item,
        }))
    }

    #[cfg(feature = "horizon")]
    async fn horizon_set_title_state(&self, title_id: &str, state: &str) -> Result<Value> {
        self.ensure_mutations_allowed("horizon_set_title_state")
            .await?;
        self.horizon
            .set_title_curation_state(title_id, state)
            .await?;
        Ok(json!({ "ok": true, "title_id": title_id, "curation_state": state }))
    }
}
