#[allow(unused_imports)]
use super::*;

#[cfg(all(feature = "crossseed", feature = "indexers"))]
pub(super) struct RuntimeCrossSeedIndexerSource {
    pub(super) hub: IndexerHub,
}

#[cfg(all(feature = "crossseed", feature = "indexers"))]
#[async_trait]
impl monarr_crossseed::CrossSeedIndexerSource for RuntimeCrossSeedIndexerSource {
    async fn search_with_intent(
        &self,
        query: &SearchQuery,
        intent: monarr_core::IndexerSearchIntent,
    ) -> Result<monarr_indexers::FanoutSearchReport> {
        Ok(self.hub.search_with_intent(query, intent).await)
    }

    async fn download_torrent_bytes(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        self.hub
            .download_torrent_bytes(indexer_id, download_url, max_bytes)
            .await
    }

    async fn recent_rss_items(
        &self,
        indexer_id: Option<&str>,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<monarr_core::ReleaseCandidate>> {
        Ok(self.hub.recent_rss_items(indexer_id, since).await)
    }

    async fn indexer_domains(&self) -> std::collections::HashMap<String, String> {
        self.hub.indexer_domains().await
    }
}

#[cfg(all(feature = "indexers", feature = "racer"))]
pub(super) struct CompositeAnnounceResolver {
    pub(super) hub: IndexerHub,
    pub(super) racer_resolver: Arc<monarr_racer::RacerAnnounceResolver>,
}

#[cfg(all(feature = "indexers", feature = "racer"))]
#[async_trait]
impl monarr_core::AnnounceDownloadResolver for CompositeAnnounceResolver {
    async fn resolve_announced_download_url(
        &self,
        announce_url: &str,
    ) -> Result<monarr_core::irc_locator::ResolvedDownloadSpec> {
        let trimmed = announce_url.trim();
        if trimmed.starts_with("irc://staged/")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
        {
            return self
                .racer_resolver
                .resolve_announced_download_url(announce_url)
                .await;
        }
        match self.hub.resolve_announced_download_url(announce_url).await {
            Ok(spec) => Ok(spec),
            Err(_) => {
                self.racer_resolver
                    .resolve_announced_download_url(announce_url)
                    .await
            }
        }
    }

    async fn fetch_announced_torrent_bytes(
        &self,
        announce_url: &str,
        max_bytes: usize,
    ) -> Result<monarr_core::ResolvedTorrentBytes> {
        let trimmed = announce_url.trim();
        if trimmed.starts_with("irc://staged/")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
        {
            return self
                .racer_resolver
                .fetch_announced_torrent_bytes(announce_url, max_bytes)
                .await;
        }
        match self
            .hub
            .fetch_announced_torrent_bytes(announce_url, max_bytes)
            .await
        {
            Ok(bytes) => Ok(bytes),
            Err(_) => {
                self.racer_resolver
                    .fetch_announced_torrent_bytes(announce_url, max_bytes)
                    .await
            }
        }
    }
}

#[cfg(all(feature = "racer", feature = "notifications"))]
pub(super) struct RuntimeRacerNotificationSink {
    pub(super) notifiarr: NotificationsEngine,
    pub(super) registry: ModuleRegistry,
}

#[cfg(all(feature = "racer", feature = "notifications"))]
#[async_trait]
impl monarr_racer::RacerNotificationSink for RuntimeRacerNotificationSink {
    async fn dispatch_webhook(&self, req: monarr_racer::RacerWebhookDispatch) -> Result<()> {
        self.registry.require_enabled(ModuleId::Notifications)?;
        let severity = match req.severity.trim().to_ascii_lowercase().as_str() {
            "warning" | "warn" => monarr_core::NotificationSeverity::Warning,
            "error" | "critical" => monarr_core::NotificationSeverity::Error,
            _ => monarr_core::NotificationSeverity::Info,
        };
        let mut notif = monarr_arr::ops::notifiarr::OutboundNotification::simple(
            req.event_kind,
            req.title,
            req.message,
        );
        notif.severity = severity;
        notif.dedup_key = Some(req.dedup_key);
        if !req.channel_ids.is_empty() {
            notif.channel_ids = Some(req.channel_ids);
        }
        notif.payload_override = req.payload_override;
        let _ = self.notifiarr.dispatch_structured(notif, None).await?;
        Ok(())
    }
}

#[cfg(all(feature = "racer", feature = "crossseed"))]
pub(super) struct RuntimeRacerCrossSeedSink {
    pub(super) crossseed: CrossSeedEngine,
    pub(super) registry: ModuleRegistry,
}

#[cfg(all(feature = "racer", feature = "crossseed"))]
#[async_trait]
impl monarr_racer::RacerCrossSeedSink for RuntimeRacerCrossSeedSink {
    async fn trigger_cross_seed(&self, req: monarr_racer::RacerCrossSeedRequest) -> Result<Value> {
        self.registry.require_enabled(ModuleId::CrossSeed)?;
        let rep = self
            .crossseed
            .handle_announce_url(&req.download_url, req.dry_run)
            .await?;
        serde_json::to_value(rep).map_err(|e| MonarrError::Internal(e.to_string()))
    }
}

#[cfg(feature = "notifications")]
pub(super) struct RuntimeEmailDeliveryAdapter {
    pub(super) config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(feature = "notifications")]
#[async_trait]
impl EmailDeliveryAdapter for RuntimeEmailDeliveryAdapter {
    async fn send_notification(
        &self,
        req: &EmailNotificationRequest,
    ) -> std::result::Result<(), String> {
        let email_cfg = self.config.read().await.email.clone();
        let to_override = req
            .recipient_override
            .as_deref()
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        let rendered = req
            .event
            .as_ref()
            .and_then(|ev| crate::email_template::render_event_notification(ev, None))
            .unwrap_or_else(|| {
                crate::email_template::render_generic_email(&req.title, &req.message)
            });
        crate::email::send_smtp_email_html(
            &email_cfg,
            to_override,
            &rendered.subject,
            &rendered.text,
            Some(&rendered.html),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    async fn auto_email_enabled(&self) -> bool {
        let cfg = self.config.read().await;
        cfg.email.enabled && cfg.email.notify_on_events && !cfg.email.notify_to.is_empty()
    }
}

#[cfg(all(feature = "collections", feature = "plex"))]
pub(super) struct RuntimePlexCollectionTransport {
    pub(super) plex: PlexEngine,
}

#[cfg(all(feature = "collections", feature = "plex"))]
#[async_trait]
impl monarr_arr::postops::kometa::sync::PlexCollectionTransport for RuntimePlexCollectionTransport {
    async fn machine_id(&self) -> Result<String> {
        let client = self.plex.build_client()?;
        Ok(client.identity().await?.machine_identifier)
    }

    async fn list_sections(
        &self,
    ) -> Result<Vec<monarr_arr::postops::kometa::sync::TransportSectionInfo>> {
        let client = self.plex.build_client()?;
        let secs = client.sections().await?;
        Ok(secs
            .into_iter()
            .map(
                |s| monarr_arr::postops::kometa::sync::TransportSectionInfo {
                    key: s.key,
                    title: s.title,
                    section_type: s.section_type,
                },
            )
            .collect())
    }

    async fn list_collections(
        &self,
        section_key: &str,
    ) -> Result<Vec<monarr_arr::postops::kometa::sync::TransportCollectionInfo>> {
        let client = self.plex.build_client()?;
        let cols = client.list_collections(section_key).await?;
        Ok(cols
            .into_iter()
            .map(
                |c| monarr_arr::postops::kometa::sync::TransportCollectionInfo {
                    rating_key: c.rating_key,
                    title: c.title,
                    section_key: c.section_key,
                    child_count: c.child_count,
                    smart: c.smart,
                },
            )
            .collect())
    }

    async fn collection_items(&self, collection_rating_key: &str) -> Result<Vec<String>> {
        let client = self.plex.build_client()?;
        client.collection_items(collection_rating_key).await
    }

    async fn create_collection(
        &self,
        machine_id: &str,
        section_key: &str,
        plex_type: u8,
        title: &str,
        initial_rating_keys: &[String],
    ) -> Result<monarr_arr::postops::kometa::sync::TransportCollectionInfo> {
        let client = self.plex.build_client()?;
        let c = client
            .create_collection(
                machine_id,
                section_key,
                plex_type,
                title,
                initial_rating_keys,
            )
            .await?;
        Ok(monarr_arr::postops::kometa::sync::TransportCollectionInfo {
            rating_key: c.rating_key,
            title: c.title,
            section_key: c.section_key,
            child_count: c.child_count,
            smart: c.smart,
        })
    }

    async fn add_items_to_collection(
        &self,
        machine_id: &str,
        collection_rating_key: &str,
        rating_keys: &[String],
    ) -> Result<usize> {
        let client = self.plex.build_client()?;
        client
            .add_items_to_collection(machine_id, collection_rating_key, rating_keys)
            .await
    }

    async fn remove_item_from_collection(
        &self,
        collection_rating_key: &str,
        item_rating_key: &str,
    ) -> Result<()> {
        let client = self.plex.build_client()?;
        client
            .remove_item_from_collection(collection_rating_key, item_rating_key)
            .await
    }

    async fn delete_collection(&self, collection_rating_key: &str) -> Result<()> {
        let client = self.plex.build_client()?;
        client.delete_collection(collection_rating_key).await
    }

    async fn update_collection_metadata(
        &self,
        collection_rating_key: &str,
        summary: Option<&str>,
        sort_title: Option<&str>,
        collection_mode: Option<i32>,
        collection_sort: Option<i32>,
    ) -> Result<()> {
        let client = self.plex.build_client()?;
        client
            .update_collection_metadata(
                collection_rating_key,
                summary,
                sort_title,
                collection_mode,
                collection_sort,
            )
            .await
    }

    async fn sync_collection_labels(
        &self,
        section_key: &str,
        collection_rating_key: &str,
        labels: &[String],
    ) -> Result<()> {
        let client = self.plex.build_client()?;
        client
            .sync_collection_labels(section_key, collection_rating_key, labels)
            .await
    }

    async fn fetch_overlay_source_poster(
        &self,
        thumb_path: &str,
        max_w: u32,
        max_h: u32,
    ) -> Result<(Vec<u8>, String)> {
        self.plex
            .fetch_overlay_source_poster(thumb_path, max_w, max_h)
            .await
    }

    async fn upload_poster(
        &self,
        rating_key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<Option<String>> {
        self.plex
            .upload_item_poster(rating_key, bytes, content_type)
            .await
    }

    fn should_defer_maintenance(&self) -> Option<String> {
        self.plex.should_defer_maintenance()
    }
}

#[cfg(all(feature = "retention", feature = "guardian"))]
pub(super) struct RuntimeRetentionSafetyChecker {
    pub(super) guardian: GuardianEngine,
    pub(super) db: Database,
    pub(super) transfers: TransferRouter,
}

#[cfg(all(feature = "retention", feature = "guardian"))]
#[async_trait]
impl monarr_arr::ops::maintainerr::RetentionSafetyChecker for RuntimeRetentionSafetyChecker {
    async fn is_hnr_protected(&self, catalog_item_id: &str) -> Result<bool> {
        let bindings = self
            .db
            .list_transfer_bindings_for_item(catalog_item_id)
            .await?;
        if bindings.is_empty() {
            return Ok(false);
        }
        let Ok(transfers) = self.transfers.list_transfers().await else {
            return Ok(bindings.iter().any(|b| b.hnr_protected));
        };
        let now = chrono::Utc::now();
        for b in &bindings {
            if b.hnr_protected {
                return Ok(true);
            }
            if let Some(tr) = transfers
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(&b.info_hash))
            {
                if !self.guardian.is_hnr_satisfied(tr, now) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(all(feature = "collections", feature = "plex"))]
pub(super) struct KometaPostProcessHandler {
    pub(super) kometa: CollectionsEngine,
    pub(super) plex: PlexEngine,
    pub(super) admission: SharedAdmissionController,
}

#[cfg(all(feature = "collections", feature = "plex"))]
#[async_trait]
impl monarr_postprocess::PostProcessJobHandler for KometaPostProcessHandler {
    fn module_id(&self) -> &'static str {
        "collections"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &[
            "kometa_collection_sync",
            "kometa_overlay_render",
            "kometa_overlay_reset",
        ]
    }

    fn defer_during_plex_streams(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _ctx: &monarr_postprocess::JobContext,
        job: &monarr_postprocess::PostProcessJobRecord,
    ) -> monarr_postprocess::JobOutcome {
        let _permit = if job.job_kind == "kometa_overlay_render" {
            match self
                .admission
                .acquire(monarr_kernel::AdmissionKind::OverlayRender)
                .await
            {
                Ok(p) => Some(p),
                Err(e) => {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    };
                }
            }
        } else {
            None
        };
        let tx = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        match self
            .kometa
            .handle_postprocess_job(&job.job_kind, &job.detail_json, job.dry_run, Some(&tx))
            .await
        {
            Ok(result_json) => monarr_postprocess::JobOutcome::Succeeded { result_json },
            Err(MonarrError::Policy(reason)) if reason.contains("deferred") => {
                monarr_postprocess::JobOutcome::Retry {
                    reason,
                    retry_after: Some(std::time::Duration::from_secs(120)),
                }
            }
            Err(MonarrError::Config(reason))
            | Err(MonarrError::Parse(reason))
            | Err(MonarrError::NotFound(reason))
            | Err(MonarrError::Policy(reason)) => {
                monarr_postprocess::JobOutcome::PermanentFail { reason }
            }
            Err(e) => monarr_postprocess::JobOutcome::Retry {
                reason: e.to_string(),
                retry_after: None,
            },
        }
    }
}

#[cfg(all(
    feature = "requests",
    any(feature = "media-tv", feature = "media-movies")
))]
pub(super) struct MediaRequestProvisioner {
    pub(super) media: Arc<monarr_media::MediaManager>,
    pub(super) config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(all(
    feature = "requests",
    any(feature = "media-tv", feature = "media-movies")
))]
#[async_trait]
impl RequestCatalogProvisioner for MediaRequestProvisioner {
    async fn provision_request(&self, req: &monarr_core::MediaRequestRecord) -> Result<String> {
        let root_path = {
            let cfg = self.config.read().await;
            let p = match req.kind {
                MediaKind::Tv => cfg.media.tv_root.clone(),
                MediaKind::Movie => cfg.media.movie_root.clone(),
                MediaKind::Music => cfg.media.music_root.clone(),
                MediaKind::Book => cfg.media.book_root.clone(),
                _ => cfg.general.data_dir.join("media").join(req.kind.as_str()),
            };
            Some(p)
        };
        let mut hints = monarr_media::metadata::AddItemMetadataHints::default();
        if let Some(ext) = req.external_id.as_deref().map(str::trim) {
            if let Some(id) = ext
                .strip_prefix("tmdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                hints.tmdb_id = Some(id);
            } else if let Some(id) = ext
                .strip_prefix("tvdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                hints.tvdb_id = Some(id);
            } else if let Some(id) = ext
                .strip_prefix("tvmaze:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                hints.tvmaze_id = Some(id);
            } else if let Some(id) = ext.strip_prefix("imdb:") {
                hints.imdb_id = Some(id.to_string());
            } else if req.kind == MediaKind::Movie {
                if let Ok(id) = ext.parse::<u64>() {
                    hints.tmdb_id = Some(id);
                }
            } else if req.kind == MediaKind::Tv {
                if let Ok(id) = ext.parse::<u64>() {
                    hints.tvdb_id = Some(id);
                }
            }
        }
        let item = self
            .media
            .add_item_with_hints(
                monarr_media::AddCatalogRequest {
                    kind: req.kind,
                    title: req.title.clone(),
                    year: None,
                    external_id: req.external_id.clone(),
                    quality_profile: if req.kind == MediaKind::Music {
                        Some("lossless-flac".to_string())
                    } else {
                        Some("default".to_string())
                    },
                    monitored: true,
                    root_path,
                },
                hints,
            )
            .await?;
        Ok(item.id)
    }

    async fn provision_rich_request(
        &self,
        req: &monarr_core::MediaRequestRecord,
        override_exclusion: bool,
    ) -> Result<monarr_arr::ops::seerr::ProvisionRequestOutcome> {
        let mut tmdb_id = req.tmdb_id;
        let mut tvdb_id = req.tvdb_id;
        let mut imdb_id = None;
        if let Some(ext) = req.external_id.as_deref().map(str::trim) {
            if let Some(id) = ext
                .strip_prefix("tmdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                tmdb_id = tmdb_id.or(Some(id));
            } else if let Some(id) = ext
                .strip_prefix("tvdb:")
                .and_then(|s| s.parse::<u64>().ok())
            {
                tvdb_id = tvdb_id.or(Some(id));
            } else if let Some(id) = ext.strip_prefix("imdb:") {
                imdb_id = Some(id.to_string());
            } else if req.kind == MediaKind::Movie {
                if let Ok(id) = ext.parse::<u64>() {
                    tmdb_id = tmdb_id.or(Some(id));
                }
            } else if req.kind == MediaKind::Tv {
                if let Ok(id) = ext.parse::<u64>() {
                    tvdb_id = tvdb_id.or(Some(id));
                }
            }
        }
        #[cfg(feature = "media-tv")]
        if req.kind == MediaKind::Tv {
            let res = self
                .media
                .provision_tv_request(monarr_media::tv_automation::ProvisionTvRequest {
                    title: req.title.clone(),
                    year: None,
                    tvdb_id,
                    tmdb_id,
                    imdb_id,
                    seasons: req.season_numbers.clone().unwrap_or_default(),
                    quality_profile: req.quality_profile.clone(),
                    root_path: req.root_path.clone(),
                    search_now: true,
                })
                .await?;
            return Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
                catalog_item_id: res.catalog_item_id,
                blocked_by_exclusion: false,
                message: Some(format!(
                    "provisioned TV request ({} monitored seasons, {} grabbed)",
                    res.monitored_seasons.len(),
                    res.grabbed_count
                )),
            });
        }
        #[cfg(feature = "media-movies")]
        if req.kind == MediaKind::Movie {
            if let Some(tid) = tmdb_id {
                match self
                    .media
                    .provision_requested_movie(
                        monarr_media::domain_automation::ProvisionMovieRequest {
                            tmdb_id: tid,
                            title: req.title.clone(),
                            year: None,
                            imdb_id: imdb_id.clone(),
                            quality_profile: req.quality_profile.clone(),
                            root_path: req.root_path.as_ref().map(std::path::PathBuf::from),
                            is_4k: req.is_4k,
                            bypass_exclusion: override_exclusion,
                            search_now: true,
                            minimum_availability: None,
                        },
                    )
                    .await
                {
                    Ok(out) => {
                        return Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
                            catalog_item_id: out.catalog_item_id,
                            blocked_by_exclusion: false,
                            message: Some(format!(
                                "provisioned movie request (created={}, upgraded_profile={}, search_triggered={})",
                                out.created, out.upgraded_profile, out.search_triggered
                            )),
                        });
                    }
                    Err(MonarrError::Policy(msg)) if msg.contains("exclusion") => {
                        return Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
                            catalog_item_id: String::new(),
                            blocked_by_exclusion: true,
                            message: Some(msg),
                        });
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let id = self.provision_request(req).await?;
        Ok(monarr_arr::ops::seerr::ProvisionRequestOutcome {
            catalog_item_id: id,
            blocked_by_exclusion: false,
            message: None,
        })
    }
}

#[cfg(feature = "media-feeds")]
pub(super) struct FeedsPostProcessHandler {
    pub(super) db: Database,
    pub(super) cfg: Arc<RwLock<MonarrConfig>>,
    pub(super) admission: SharedAdmissionController,
    pub(super) http_pool: HttpClientPool,
    pub(super) rss_feeds: monarr_arr::domains::feeds::RssFeedEngine,
}

#[cfg(feature = "media-feeds")]
#[async_trait]
impl monarr_postprocess::PostProcessJobHandler for FeedsPostProcessHandler {
    fn module_id(&self) -> &'static str {
        "media_feeds"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &[
            "feed_mediainfo_probe",
            "feed_artwork_fetch",
            "rss_enclosure_download",
        ]
    }

    fn max_concurrency(&self) -> usize {
        2
    }

    async fn execute(
        &self,
        _ctx: &monarr_postprocess::JobContext,
        job: &monarr_postprocess::PostProcessJobRecord,
    ) -> monarr_postprocess::JobOutcome {
        match job.parsed_kind() {
            monarr_core::PostProcessJobKind::FeedMediainfoProbe => {
                let path_str = job
                    .detail_json
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let media_file_id = job.media_file_id.as_deref();
                let resolved_path = if let Some(p) = path_str {
                    std::path::PathBuf::from(p)
                } else if let Some(mf_id) = media_file_id {
                    match self.db.get_media_file(mf_id).await {
                        Ok(Some(mf)) => mf.path,
                        Ok(None) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: format!("media file '{mf_id}' not found"),
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    }
                } else {
                    return monarr_postprocess::JobOutcome::PermanentFail {
                        reason: "feed_mediainfo_probe missing path and media_file_id".into(),
                    };
                };
                if job.dry_run {
                    return monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "dry_run": true, "path": resolved_path }),
                    };
                }
                #[cfg(feature = "media-tv")]
                {
                    let ffprobe_bin = self.cfg.read().await.media.ffprobe_bin.clone();
                    match monarr_media::tv_automation::probe_mediainfo_file(
                        &resolved_path,
                        &ffprobe_bin,
                        Some(&self.admission),
                    )
                    .await
                    {
                        Ok(summary) => {
                            if let Some(mf_id) = media_file_id {
                                let meta = std::fs::metadata(&resolved_path).ok();
                                #[cfg(unix)]
                                let (dev, ino) = {
                                    use std::os::unix::fs::MetadataExt;
                                    meta.as_ref().map(|m| (m.dev(), m.ino())).unwrap_or((0, 0))
                                };
                                #[cfg(not(unix))]
                                let (dev, ino) = (0u64, 0u64);
                                let sz = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                                let mtime = meta
                                    .as_ref()
                                    .and_then(|m| m.modified().ok())
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs() as i64)
                                    .unwrap_or(0);
                                let fp = monarr_core::mediainfo::mediainfo_fingerprint(
                                    dev, ino, sz, mtime,
                                );
                                let _ =
                                    self.db.upsert_youtube_mediainfo(mf_id, &summary, &fp).await;
                            }
                            return monarr_postprocess::JobOutcome::Succeeded {
                                result_json: serde_json::to_value(&summary)
                                    .unwrap_or_else(|_| json!({})),
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    }
                }
                #[cfg(not(feature = "media-tv"))]
                {
                    let _ = (&self.cfg, &self.admission);
                    monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "path": resolved_path, "probed": false }),
                    }
                }
            }
            monarr_core::PostProcessJobKind::FeedArtworkFetch => {
                if job.dry_run {
                    return monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "dry_run": true }),
                    };
                }
                let mut targets: Vec<(String, Option<std::path::PathBuf>, &str)> = Vec::new();
                if let Some(url) = job.detail_json.get("artwork_url").and_then(Value::as_str) {
                    targets.push((url.to_string(), None, "poster"));
                }
                if let Some(url) = job.detail_json.get("thumbnail_url").and_then(Value::as_str) {
                    let p = job
                        .detail_json
                        .get("poster_path")
                        .and_then(Value::as_str)
                        .map(std::path::PathBuf::from);
                    targets.push((url.to_string(), p, "poster"));
                }
                if let Some(url) = job.detail_json.get("fanart_url").and_then(Value::as_str) {
                    let p = job
                        .detail_json
                        .get("fanart_path")
                        .and_then(Value::as_str)
                        .map(std::path::PathBuf::from);
                    targets.push((url.to_string(), p, "fanart"));
                }
                if targets.is_empty() {
                    return monarr_postprocess::JobOutcome::PermanentFail {
                        reason: "feed_artwork_fetch missing artwork_url/thumbnail_url/fanart_url"
                            .into(),
                    };
                }
                let mut fetched = Vec::new();
                for (raw_url, dest_opt, kind_label) in targets {
                    let parsed = match monarr_kernel::http::validate_http_url(&raw_url, false) {
                        Ok(u) => u,
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: format!("unsafe artwork URL rejected: {e}"),
                            };
                        }
                    };
                    let resp = match self
                        .http_pool
                        .standard()
                        .get(parsed)
                        .timeout(std::time::Duration::from_secs(12))
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: format!("artwork HTTP {}", r.status().as_u16()),
                                retry_after: None,
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    };
                    let bytes = match resp.bytes().await {
                        Ok(b) if b.len() <= 8 * 1024 * 1024 => b.to_vec(),
                        Ok(_) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: "artwork exceeds 8 MiB limit".into(),
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    };
                    if monarr_storage::artwork::validate_image_magic(&bytes).is_none() {
                        return monarr_postprocess::JobOutcome::PermanentFail {
                            reason: "fetched artwork failed image magic validation".into(),
                        };
                    }
                    if let Some(dest) = dest_opt {
                        if let Some(parent) = dest.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        let tmp = dest.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
                        if let Err(e) = tokio::fs::write(&tmp, &bytes).await {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                        if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                        if let Some(ref cid) = job.catalog_item_id {
                            let _ = self
                                .db
                                .upsert_catalog_artwork(
                                    &monarr_db::CatalogArtworkRow {
                                        catalog_item_id: cid.clone(),
                                        kind: kind_label.to_string(),
                                        season_number: 0,
                                        source: "sidecar".to_string(),
                                        source_ref: dest.to_string_lossy().to_string(),
                                        cache_key: None,
                                        pinned: false,
                                        width: None,
                                        height: None,
                                        etag: None,
                                        updated_at: chrono::Utc::now(),
                                    },
                                    true,
                                )
                                .await;
                        }
                    }
                    fetched.push(kind_label.to_string());
                }
                monarr_postprocess::JobOutcome::Succeeded {
                    result_json: json!({ "fetched": fetched }),
                }
            }
            monarr_core::PostProcessJobKind::RssEnclosureDownload => {
                if job.dry_run {
                    return monarr_postprocess::JobOutcome::Succeeded {
                        result_json: json!({ "dry_run": true }),
                    };
                }
                if let Some(item_id) = job.detail_json.get("item_id").and_then(Value::as_str) {
                    let _ = self.rss_feeds.item_action(item_id, "download").await;
                }
                match self.rss_feeds.process_queue_batch(4).await {
                    Ok(result_json) => monarr_postprocess::JobOutcome::Succeeded { result_json },
                    Err(e) => monarr_postprocess::JobOutcome::Retry {
                        reason: e.to_string(),
                        retry_after: None,
                    },
                }
            }
            other => monarr_postprocess::JobOutcome::PermanentFail {
                reason: format!("unsupported media_feeds job kind '{}'", other.as_str()),
            },
        }
    }
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
pub(super) struct RuntimeCollectionMetadataProvider {
    pub(super) media: Arc<MediaManager>,
    pub(super) config: Arc<RwLock<MonarrConfig>>,
    pub(super) db: Database,
    pub(super) vault: SecretVault,
    pub(super) http_pool: HttpClientPool,
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
pub(super) struct RuntimeMissingMediaAdder {
    pub(super) media: Arc<MediaManager>,
    pub(super) config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(all(
    feature = "collections",
    any(feature = "media-tv", feature = "media-movies")
))]
#[async_trait]
impl monarr_arr::postops::kometa::connectors::MissingMediaAdder for RuntimeMissingMediaAdder {
    async fn add_missing_candidates(
        &self,
        kind: MediaKind,
        candidates: &[monarr_arr::postops::kometa::connectors::ExternalMediaCandidate],
        dry_run: bool,
    ) -> Result<usize> {
        if dry_run || candidates.is_empty() {
            return Ok(0);
        }
        let policy = self.config.read().await.general.mutation_policy();
        if !policy.allows_kind(kind) {
            return Err(MonarrError::Policy(format!(
                "mutations are locked for {} while adding missing collection candidates",
                kind.as_str()
            )));
        }
        let tmdb_client = self.media.tmdb_client();
        let mut added = 0usize;
        for cand in candidates {
            let ext_id = cand.external_id.trim();
            let numeric_id = ext_id
                .strip_prefix("tmdb:")
                .or_else(|| ext_id.strip_prefix("tvdb:"))
                .unwrap_or(ext_id)
                .parse::<u64>()
                .ok();
            #[cfg(feature = "media-movies")]
            if kind == MediaKind::Movie {
                let Some(tmdb_id) = numeric_id else { continue };
                let (title, year, imdb_id) = if cand.title.trim().is_empty() {
                    if let Some(ref tc) = tmdb_client {
                        match tc.movie_detail(tmdb_id).await {
                            Ok(d) => (d.title, d.year, d.imdb_id),
                            Err(_) => (format!("tmdb:{tmdb_id}"), cand.year, None),
                        }
                    } else {
                        (format!("tmdb:{tmdb_id}"), cand.year, None)
                    }
                } else {
                    (cand.title.clone(), cand.year, None)
                };
                if self
                    .media
                    .provision_requested_movie(
                        monarr_media::domain_automation::ProvisionMovieRequest {
                            tmdb_id,
                            title,
                            year,
                            imdb_id,
                            quality_profile: None,
                            root_path: None,
                            is_4k: false,
                            bypass_exclusion: false,
                            search_now: true,
                            minimum_availability: None,
                        },
                    )
                    .await
                    .is_ok()
                {
                    added += 1;
                }
                continue;
            }
            #[cfg(feature = "media-tv")]
            if kind == MediaKind::Tv {
                let is_tvdb = cand.scheme.eq_ignore_ascii_case("tvdb");
                let (tmdb_id, tvdb_id) = if is_tvdb {
                    (None, numeric_id)
                } else {
                    (numeric_id, None)
                };
                let (title, year, imdb_id) = if cand.title.trim().is_empty() {
                    if let (Some(ref tc), Some(tid)) = (&tmdb_client, tmdb_id) {
                        match tc.tv_detail(tid).await {
                            Ok(d) => (d.title, d.year, d.imdb_id),
                            Err(_) => (format!("tmdb:{tid}"), cand.year, None),
                        }
                    } else {
                        (cand.external_id.clone(), cand.year, None)
                    }
                } else {
                    (cand.title.clone(), cand.year, None)
                };
                if self
                    .media
                    .provision_tv_request(monarr_media::tv_automation::ProvisionTvRequest {
                        title,
                        year,
                        tvdb_id,
                        tmdb_id,
                        imdb_id,
                        seasons: Vec::new(),
                        quality_profile: None,
                        root_path: None,
                        search_now: true,
                    })
                    .await
                    .is_ok()
                {
                    added += 1;
                }
            }
        }
        Ok(added)
    }
}
