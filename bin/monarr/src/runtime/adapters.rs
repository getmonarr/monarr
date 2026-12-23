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

    async fn download_torrent_bytes_with_intent(
        &self,
        indexer_id: Option<&str>,
        download_url: &str,
        max_bytes: usize,
        intent: monarr_core::IndexerSearchIntent,
    ) -> Result<Vec<u8>> {
        self.hub
            .download_torrent_bytes_with_intent(indexer_id, download_url, max_bytes, intent)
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

    async fn default_recipients(&self) -> Vec<String> {
        self.config.read().await.email.notify_to.clone()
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

#[cfg(all(test, feature = "retention", feature = "guardian"))]
mod retention_owner;

#[cfg(all(feature = "retention", feature = "guardian"))]
#[async_trait]
impl monarr_arr::ops::maintainerr::RetentionSafetyChecker for RuntimeRetentionSafetyChecker {
    async fn is_hnr_protected(&self, catalog_item_id: &str) -> Result<bool> {
        use monarr_core::{TransferBindingState, TransferState};

        let bindings = self
            .db
            .list_transfer_bindings_for_item(catalog_item_id)
            .await?;
        if bindings.is_empty() {
            return Ok(false);
        }
        // The dashboard inventory may silently omit an unreachable instance.
        // Destructive decisions require a complete, fresh view instead.
        let transfers = self.transfers.list_transfers_for_prune(false).await?;
        let now = chrono::Utc::now();
        for b in &bindings {
            if b.hnr_protected
                || b.blocklisted
                || !matches!(
                    b.state,
                    TransferBindingState::Imported | TransferBindingState::Seeding
                )
            {
                return Ok(true);
            }
            let mut matching = transfers
                .iter()
                .filter(|t| t.info_hash.eq_ignore_ascii_case(&b.info_hash));
            let Some(tr) = matching.next() else {
                return Ok(true);
            };
            if matching.next().is_some()
                || tr.progress != 1.0
                || !matches!(
                    tr.state,
                    TransferState::Seeding | TransferState::Completed | TransferState::Paused
                )
            {
                return Ok(true);
            }
            // A sole observed hash can still be a sibling or a re-added torrent.
            // Prove the current generation and this item's exact binding before
            // granting any credit for a client's reported seeding history.
            let owners = self.db.torrent_attempts_for_hash(&b.info_hash).await?;
            if tr.backend == TransferBackendKind::Usenet {
                if !owners.is_empty()
                    || tr.state != TransferState::Completed
                    || self.db.usenet_content_fingerprint(tr).await?.is_none()
                    || self.db.external_usenet_requires_generation(tr).await?
                {
                    return Ok(true);
                }
            } else {
                let [owner] = owners.as_slice() else {
                    return Ok(true);
                };
                if !owner.owns_live_row(tr)
                    || !self
                        .db
                        .bindings_for_attempt(&b.info_hash, Some(&owner.job_id))
                        .await?
                        .iter()
                        .any(|current| {
                            current.id == b.id
                                && current.catalog_item_id == catalog_item_id
                                && current.updated_at == b.updated_at
                        })
                {
                    return Ok(true);
                }
            }
            if !self.guardian.is_hnr_satisfied(tr, now) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(all(feature = "collections", feature = "plex"))]
const KOMETA_CLAIM_LOST_REASON: &str = "postprocess job lost its claim";

#[cfg(all(feature = "collections", feature = "plex"))]
pub(super) struct ClaimedPlexCollectionTransport<'a, T: ?Sized = RuntimePlexCollectionTransport> {
    pub(super) inner: &'a T,
    pub(super) ctx: &'a monarr_postprocess::JobContext,
}

#[cfg(all(feature = "collections", feature = "plex"))]
impl<'a, T> ClaimedPlexCollectionTransport<'a, T>
where
    T: monarr_arr::postops::kometa::sync::PlexCollectionTransport + ?Sized,
{
    async fn ensure_claim_active(&self) -> Result<()> {
        if !self.ctx.is_claim_active().await {
            return Err(MonarrError::Policy(KOMETA_CLAIM_LOST_REASON.into()));
        }
        Ok(())
    }
}

#[cfg(all(feature = "collections", feature = "plex"))]
#[async_trait]
impl<'a, T> monarr_arr::postops::kometa::sync::PlexCollectionTransport
    for ClaimedPlexCollectionTransport<'a, T>
where
    T: monarr_arr::postops::kometa::sync::PlexCollectionTransport + ?Sized,
{
    async fn machine_id(&self) -> Result<String> {
        self.inner.machine_id().await
    }

    async fn list_sections(
        &self,
    ) -> Result<Vec<monarr_arr::postops::kometa::sync::TransportSectionInfo>> {
        self.inner.list_sections().await
    }

    async fn list_collections(
        &self,
        section_key: &str,
    ) -> Result<Vec<monarr_arr::postops::kometa::sync::TransportCollectionInfo>> {
        self.inner.list_collections(section_key).await
    }

    async fn collection_items(&self, collection_rating_key: &str) -> Result<Vec<String>> {
        self.inner.collection_items(collection_rating_key).await
    }

    async fn create_collection(
        &self,
        machine_id: &str,
        section_key: &str,
        plex_type: u8,
        title: &str,
        initial_rating_keys: &[String],
    ) -> Result<monarr_arr::postops::kometa::sync::TransportCollectionInfo> {
        self.ensure_claim_active().await?;
        self.inner
            .create_collection(
                machine_id,
                section_key,
                plex_type,
                title,
                initial_rating_keys,
            )
            .await
    }

    async fn add_items_to_collection(
        &self,
        machine_id: &str,
        collection_rating_key: &str,
        rating_keys: &[String],
    ) -> Result<usize> {
        self.ensure_claim_active().await?;
        self.inner
            .add_items_to_collection(machine_id, collection_rating_key, rating_keys)
            .await
    }

    async fn remove_item_from_collection(
        &self,
        collection_rating_key: &str,
        item_rating_key: &str,
    ) -> Result<()> {
        self.ensure_claim_active().await?;
        self.inner
            .remove_item_from_collection(collection_rating_key, item_rating_key)
            .await
    }

    async fn delete_collection(&self, collection_rating_key: &str) -> Result<()> {
        self.ensure_claim_active().await?;
        self.inner.delete_collection(collection_rating_key).await
    }

    async fn update_collection_metadata(
        &self,
        collection_rating_key: &str,
        summary: Option<&str>,
        sort_title: Option<&str>,
        collection_mode: Option<i32>,
        collection_sort: Option<i32>,
    ) -> Result<()> {
        self.ensure_claim_active().await?;
        self.inner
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
        self.ensure_claim_active().await?;
        self.inner
            .sync_collection_labels(section_key, collection_rating_key, labels)
            .await
    }

    async fn fetch_overlay_source_poster(
        &self,
        thumb_path: &str,
        max_w: u32,
        max_h: u32,
    ) -> Result<(Vec<u8>, String)> {
        self.inner
            .fetch_overlay_source_poster(thumb_path, max_w, max_h)
            .await
    }

    async fn upload_poster(
        &self,
        rating_key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<Option<String>> {
        self.ensure_claim_active().await?;
        self.inner
            .upload_poster(rating_key, bytes, content_type)
            .await
    }

    fn should_defer_maintenance(&self) -> Option<String> {
        self.inner.should_defer_maintenance()
    }

    fn job_claim(&self) -> Option<monarr_arr::postops::kometa::claim::KometaClaim> {
        Some(monarr_arr::postops::kometa::claim::KometaClaim {
            job_id: self.ctx.job_id.clone(),
            lease_owner: self.ctx.lease_owner.clone(),
            cancel: self.ctx.cancel.clone(),
        })
    }
}

#[cfg(all(feature = "collections", feature = "plex"))]
pub(super) struct KometaPostProcessHandler {
    pub(super) kometa: CollectionsEngine,
    pub(super) plex: PlexEngine,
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
        ctx: &monarr_postprocess::JobContext,
        job: &monarr_postprocess::PostProcessJobRecord,
    ) -> monarr_postprocess::JobOutcome {
        if !job.dry_run && !ctx.is_claim_active().await {
            return monarr_postprocess::JobOutcome::Retry {
                reason: format!("{} lost its claim", job.job_kind),
                retry_after: None,
            };
        }
        let inner = RuntimePlexCollectionTransport {
            plex: self.plex.clone(),
        };
        let tx = ClaimedPlexCollectionTransport { inner: &inner, ctx };
        let res = self
            .kometa
            .handle_postprocess_job(&job.job_kind, &job.detail_json, job.dry_run, Some(&tx))
            .await;
        if !job.dry_run && !ctx.is_claim_active().await {
            let reason = match res {
                Err(MonarrError::Policy(reason)) if reason == KOMETA_CLAIM_LOST_REASON => reason,
                _ => format!("{} lost its claim", job.job_kind),
            };
            return monarr_postprocess::JobOutcome::Retry {
                reason,
                retry_after: None,
            };
        }
        match res {
            Ok(result_json) => monarr_postprocess::JobOutcome::Succeeded { result_json },
            Err(MonarrError::Policy(reason)) if reason == KOMETA_CLAIM_LOST_REASON => {
                monarr_postprocess::JobOutcome::Retry {
                    reason,
                    retry_after: None,
                }
            }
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

#[cfg(all(feature = "requests", feature = "media-library"))]
pub(super) struct MediaRequestProvisioner {
    pub(super) media: Arc<monarr_media::MediaManager>,
    pub(super) config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(all(feature = "requests", feature = "media-library"))]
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
        let search_on_approve = self.config.read().await.arr.requests.search_on_approve;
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
                .for_request_provision(req)
                .provision_tv_request(monarr_media::tv_automation::ProvisionTvRequest {
                    title: req.title.clone(),
                    year: req.year,
                    catalog_item_id: req.catalog_item_id.clone(),
                    tvdb_id,
                    tmdb_id,
                    imdb_id,
                    seasons: req.season_numbers.clone().unwrap_or_default(),
                    quality_profile: req.quality_profile.clone(),
                    root_path: req.root_path.clone(),
                    search_now: search_on_approve,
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
                    .for_request_provision(req)
                    .provision_requested_movie(
                        monarr_media::domain_automation::ProvisionMovieRequest {
                            tmdb_id: tid,
                            title: req.title.clone(),
                            year: req.year,
                            imdb_id: imdb_id.clone(),
                            quality_profile: req.quality_profile.clone(),
                            root_path: req.root_path.as_ref().map(std::path::PathBuf::from),
                            is_4k: req.is_4k,
                            bypass_exclusion: override_exclusion,
                            search_now: search_on_approve,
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

#[cfg(all(feature = "requests", feature = "media-library"))]
pub(super) struct RuntimeWatchlistSubmitter {
    pub(super) seerr: RequestsEngine,
    pub(super) auth_service: AuthService,
    pub(super) registry: ModuleRegistry,
    pub(super) config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(all(feature = "requests", feature = "media-library"))]
fn parse_watchlist_external_id(raw: &str) -> Result<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) || raw.starts_with('0') {
        return Err(MonarrError::Parse(format!(
            "watchlist candidate external_id '{raw}' must be a positive decimal <= i64::MAX"
        )));
    }
    let id = raw.parse::<i64>().map_err(|_| {
        MonarrError::Parse(format!(
            "watchlist candidate external_id '{raw}' exceeds i64::MAX"
        ))
    })?;
    if id <= 0 {
        return Err(MonarrError::Parse(format!(
            "watchlist candidate external_id '{raw}' must be positive"
        )));
    }
    Ok(id as u64)
}

#[cfg(all(feature = "requests", feature = "media-library"))]
#[async_trait]
impl monarr_media::WatchlistSubmitter for RuntimeWatchlistSubmitter {
    async fn submit(
        &self,
        list: &monarr_media::tv_automation::ImportListRecord,
        candidate: &monarr_media::tv_automation::ImportListCandidate,
        user_id: &str,
    ) -> Result<()> {
        if !list.enabled {
            return Err(MonarrError::Policy(
                "watchlist import list is disabled".into(),
            ));
        }
        if !list.provider.trim().eq_ignore_ascii_case("plex_watchlist") {
            return Err(MonarrError::Policy(format!(
                "watchlist requests path only supports plex_watchlist, got '{}'",
                list.provider
            )));
        }
        if list.enable_auto_add {
            return Err(MonarrError::Policy(
                "watchlist requests path requires enable_auto_add=false".into(),
            ));
        }
        let configured_user_id = list
            .config_json
            .get("request_user_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                MonarrError::Policy(
                    "watchlist import list missing string config_json.request_user_id".into(),
                )
            })?;
        if configured_user_id.is_empty()
            || configured_user_id.trim() != configured_user_id
            || uuid::Uuid::parse_str(configured_user_id).is_err()
        {
            return Err(MonarrError::Policy(
                "watchlist import list config_json.request_user_id must be an exact UUID".into(),
            ));
        }
        if configured_user_id != user_id {
            return Err(MonarrError::Policy(
                "watchlist request user_id does not match import list config_json.request_user_id"
                    .into(),
            ));
        }

        let list_kind = list.kind.trim().to_ascii_lowercase();
        match list_kind.as_str() {
            "tv" if candidate.kind != MediaKind::Tv => {
                return Err(MonarrError::Policy(
                    "watchlist candidate kind does not match TV import list".into(),
                ));
            }
            "movie" if candidate.kind != MediaKind::Movie => {
                return Err(MonarrError::Policy(
                    "watchlist candidate kind does not match Movie import list".into(),
                ));
            }
            "tv" | "movie" | "any" => {}
            other => {
                return Err(MonarrError::Policy(format!(
                    "unsupported watchlist import list kind '{other}'"
                )));
            }
        }

        if candidate.title.trim().is_empty() {
            return Err(MonarrError::Parse(
                "watchlist candidate missing non-empty title".into(),
            ));
        }

        let (tmdb_id, tvdb_id, external_id) = match candidate.kind {
            MediaKind::Tv => {
                if !candidate.scheme.trim().eq_ignore_ascii_case("tvdb") {
                    return Err(MonarrError::Policy(format!(
                        "watchlist TV requests require tvdb external ID, got '{}'",
                        candidate.scheme
                    )));
                }
                let id = parse_watchlist_external_id(&candidate.external_id)?;
                (None, Some(id), Some(format!("tvdb:{id}")))
            }
            MediaKind::Movie => {
                if !candidate.scheme.trim().eq_ignore_ascii_case("tmdb") {
                    return Err(MonarrError::Policy(format!(
                        "watchlist Movie requests require tmdb external ID, got '{}'",
                        candidate.scheme
                    )));
                }
                let id = parse_watchlist_external_id(&candidate.external_id)?;
                (Some(id), None, Some(format!("tmdb:{id}")))
            }
            _ => {
                return Err(MonarrError::Policy(
                    "watchlist requests only support TV and Movie items".into(),
                ));
            }
        };

        self.registry.require_enabled(ModuleId::Requests)?;
        match candidate.kind {
            MediaKind::Tv => self.registry.require_enabled(ModuleId::MediaTv)?,
            MediaKind::Movie => self.registry.require_enabled(ModuleId::MediaMovies)?,
            _ => unreachable!(),
        }
        self.config
            .read()
            .await
            .general
            .mutation_policy()
            .ensure_allowed(candidate.kind, "watchlist_request_submit")?;

        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("watchlist request user '{user_id}' not found"))
            })?;
        if user.id != user_id {
            return Err(MonarrError::Policy(
                "watchlist request user record mismatch".into(),
            ));
        }
        if !user.enabled {
            return Err(MonarrError::Policy(format!(
                "watchlist request user '{user_id}' is disabled"
            )));
        }
        if !user.can_request(false) {
            return Err(MonarrError::Policy(format!(
                "watchlist request user '{user_id}' lacks request permission"
            )));
        }

        let input = monarr_arr::ops::seerr::SubmitRichRequestInput {
            kind: candidate.kind,
            title: candidate.title.clone(),
            year: candidate.year,
            tmdb_id,
            tvdb_id,
            external_id,
            season_numbers: None,
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            poster_url: None,
        };
        let _ = self
            .seerr
            .submit_watchlist_request(&user, &list.id, list.updated_at, input)
            .await?;
        Ok(())
    }
}

#[cfg(feature = "media-feeds")]
const FEED_ARTWORK_MAX_BYTES: usize = 8 * 1024 * 1024;

#[cfg(feature = "media-feeds")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct FeedArtworkDest {
    canon_root: std::path::PathBuf,
    canon_parent: std::path::PathBuf,
    dest_path: std::path::PathBuf,
    #[cfg(unix)]
    root_dev_ino: (u64, u64),
    #[cfg(unix)]
    parent_dev_ino: (u64, u64),
}

#[cfg(all(feature = "media-feeds", unix))]
fn dir_dev_ino(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(feature = "media-feeds")]
fn reject_parent_traversal(path: &std::path::Path, label: &str) -> Result<()> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(MonarrError::Policy(format!(
            "{label} must be a non-empty absolute path"
        )));
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(MonarrError::Policy(format!(
            "{label} must not contain '..' traversal components"
        )));
    }
    Ok(())
}

#[cfg(feature = "media-feeds")]
fn validate_feed_artwork_dest(
    item_root: &std::path::Path,
    dest: &std::path::Path,
    create_missing_parents: bool,
) -> Result<FeedArtworkDest> {
    reject_parent_traversal(item_root, "catalog item root")?;
    reject_parent_traversal(dest, "artwork destination")?;

    let file_name = dest
        .file_name()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| MonarrError::Parse("artwork destination missing file name".into()))?;
    let dest_parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("artwork destination missing parent directory".into()))?;

    let root_link_meta = std::fs::symlink_metadata(item_root).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MonarrError::NotFound("catalog item root directory does not exist".into())
        } else {
            MonarrError::Storage(e.to_string())
        }
    })?;
    if root_link_meta.file_type().is_symlink() || !root_link_meta.file_type().is_dir() {
        return Err(MonarrError::Policy(
            "catalog item root must be a non-symlink directory".into(),
        ));
    }
    let canon_root = std::fs::canonicalize(item_root)?;
    let canon_root_meta = std::fs::symlink_metadata(&canon_root)?;
    if canon_root_meta.file_type().is_symlink() || !canon_root_meta.file_type().is_dir() {
        return Err(MonarrError::Policy(
            "catalog item root must be a directory".into(),
        ));
    }

    // Walk ancestors of dest_parent up to canon_root, rejecting any symlink parent.
    let mut reached_root = false;
    let mut cur = Some(dest_parent);
    while let Some(anc) = cur {
        match std::fs::symlink_metadata(anc) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Policy(
                        "artwork destination must not traverse symlink parent".into(),
                    ));
                }
                if !meta.file_type().is_dir() {
                    return Err(MonarrError::Policy(
                        "artwork destination parent is not a directory".into(),
                    ));
                }
                let canon_anc = std::fs::canonicalize(anc)?;
                if canon_anc == canon_root {
                    reached_root = true;
                    break;
                }
                if !canon_anc.starts_with(&canon_root) {
                    return Err(MonarrError::Policy(
                        "artwork destination escapes catalog item root".into(),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(MonarrError::Storage(e.to_string())),
        }
        cur = anc.parent();
    }
    if !reached_root {
        return Err(MonarrError::Policy(
            "artwork destination is outside catalog item root".into(),
        ));
    }

    match std::fs::symlink_metadata(dest_parent) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create_missing_parents {
                std::fs::create_dir_all(dest_parent)?;
            } else {
                return Err(MonarrError::NotFound(
                    "artwork destination parent directory does not exist".into(),
                ));
            }
        }
        Err(e) => return Err(MonarrError::Storage(e.to_string())),
    }

    let parent_link_meta = std::fs::symlink_metadata(dest_parent)?;
    if parent_link_meta.file_type().is_symlink() || !parent_link_meta.file_type().is_dir() {
        return Err(MonarrError::Policy(
            "artwork destination parent must be a non-symlink directory".into(),
        ));
    }
    let canon_parent = std::fs::canonicalize(dest_parent)?;
    if !canon_parent.starts_with(&canon_root) {
        return Err(MonarrError::Policy(
            "artwork destination escapes catalog item root".into(),
        ));
    }
    let canon_parent_meta = std::fs::symlink_metadata(&canon_parent)?;
    if canon_parent_meta.file_type().is_symlink() || !canon_parent_meta.file_type().is_dir() {
        return Err(MonarrError::Policy(
            "artwork destination parent must be a non-symlink directory".into(),
        ));
    }

    let dest_path = canon_parent.join(file_name);
    for candidate in [dest, dest_path.as_path()] {
        match std::fs::symlink_metadata(candidate) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Policy(
                        "artwork destination must not be a symlink".into(),
                    ));
                }
                if !meta.file_type().is_file() {
                    return Err(MonarrError::Policy(
                        "artwork destination must be a regular file".into(),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(MonarrError::Storage(e.to_string())),
        }
    }

    Ok(FeedArtworkDest {
        canon_root,
        canon_parent,
        dest_path,
        #[cfg(unix)]
        root_dev_ino: dir_dev_ino(&canon_root_meta),
        #[cfg(unix)]
        parent_dev_ino: dir_dev_ino(&canon_parent_meta),
    })
}

#[cfg(feature = "media-feeds")]
fn revalidate_artwork_dir_identity(validated: &FeedArtworkDest) -> Result<()> {
    let root_meta = std::fs::symlink_metadata(&validated.canon_root)?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(MonarrError::Policy(
            "catalog item root directory changed or became a symlink".into(),
        ));
    }
    #[cfg(unix)]
    if dir_dev_ino(&root_meta) != validated.root_dev_ino {
        return Err(MonarrError::Policy(
            "catalog item root directory identity changed".into(),
        ));
    }

    let parent_meta = std::fs::symlink_metadata(&validated.canon_parent)?;
    if parent_meta.file_type().is_symlink() || !parent_meta.file_type().is_dir() {
        return Err(MonarrError::Policy(
            "artwork parent directory changed or became a symlink".into(),
        ));
    }
    #[cfg(unix)]
    if dir_dev_ino(&parent_meta) != validated.parent_dev_ino {
        return Err(MonarrError::Policy(
            "artwork parent directory identity changed".into(),
        ));
    }

    let re_canon = std::fs::canonicalize(&validated.canon_parent)?;
    if re_canon != validated.canon_parent || !re_canon.starts_with(&validated.canon_root) {
        return Err(MonarrError::Policy(
            "artwork parent directory escaped catalog item root".into(),
        ));
    }

    match std::fs::symlink_metadata(&validated.dest_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(
                    "artwork destination became a symlink".into(),
                ));
            }
            if !meta.file_type().is_file() {
                return Err(MonarrError::Policy(
                    "artwork destination is not a regular file".into(),
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(MonarrError::Storage(e.to_string())),
    }

    Ok(())
}

#[cfg(feature = "media-feeds")]
fn stage_artwork_temp(parent: &std::path::Path, bytes: &[u8]) -> Result<std::path::PathBuf> {
    use std::io::Write;
    let tmp_path = parent.join(format!(".monarr-artwork-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)?;
    let staged = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = staged {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(tmp_path)
}

#[cfg(feature = "media-feeds")]
fn install_staged_artwork(validated: &FeedArtworkDest, tmp_path: &std::path::Path) -> Result<bool> {
    revalidate_artwork_dir_identity(validated)?;
    let tmp_meta = std::fs::symlink_metadata(tmp_path)?;
    if tmp_meta.file_type().is_symlink() || !tmp_meta.file_type().is_file() {
        return Err(MonarrError::Policy(
            "staged artwork temp file is invalid".into(),
        ));
    }
    match std::fs::symlink_metadata(&validated.dest_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MonarrError::Policy(
                    "artwork destination became a symlink".into(),
                ));
            }
            // Do not clobber existing user edits on disk.
            let _ = std::fs::remove_file(tmp_path);
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(tmp_path, &validated.dest_path)?;
            Ok(true)
        }
        Err(e) => Err(MonarrError::Storage(e.to_string())),
    }
}

#[cfg(feature = "media-feeds")]
fn normalize_feed_artwork_kind(kind_label: &str) -> Result<&'static str> {
    match kind_label.trim().to_ascii_lowercase().as_str() {
        "poster" | "thumbnail" => Ok("poster"),
        "fanart" | "backdrop" => Ok("fanart"),
        "season_poster" | "season" => Ok("season_poster"),
        other => Err(MonarrError::Parse(format!(
            "unsupported catalog artwork kind '{other}'"
        ))),
    }
}

#[cfg(feature = "media-feeds")]
async fn install_staged_artwork_in_claim(
    ctx: &monarr_postprocess::JobContext,
    validated: &FeedArtworkDest,
    tmp_path: &std::path::Path,
    catalog_item_id: Option<&str>,
    kind_label: &str,
) -> Result<bool> {
    let kind = match normalize_feed_artwork_kind(kind_label) {
        Ok(canonical) => canonical.to_string(),
        Err(e) => {
            let _ = std::fs::remove_file(tmp_path);
            return Err(e);
        }
    };
    let installed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let installed_flag = Arc::clone(&installed);
    let validated_clone = validated.clone();
    let tmp_clone = tmp_path.to_path_buf();
    let catalog_item_id = catalog_item_id.map(ToOwned::to_owned);
    let install_res = ctx
        .install_in_claim(move |tx| -> monarr_core::Result<()> {
            let did_install = install_staged_artwork(&validated_clone, &tmp_clone)?;
            if did_install {
                if let Some(ref cid) = catalog_item_id {
                    let row = monarr_db::CatalogArtworkRow {
                        catalog_item_id: cid.clone(),
                        kind,
                        season_number: 0,
                        source: "sidecar".to_string(),
                        source_ref: validated_clone.dest_path.to_string_lossy().to_string(),
                        cache_key: None,
                        pinned: false,
                        width: None,
                        height: None,
                        etag: None,
                        updated_at: chrono::Utc::now(),
                    };
                    let _ = monarr_db::Database::upsert_catalog_artwork_in(tx, &row, true)?;
                }
            }
            installed_flag.store(did_install, std::sync::atomic::Ordering::Release);
            Ok(())
        })
        .await;
    if let Err(e) = install_res {
        let _ = std::fs::remove_file(tmp_path);
        return Err(e);
    }
    let did_install = installed.load(std::sync::atomic::Ordering::Acquire);
    if !did_install {
        let _ = std::fs::remove_file(tmp_path);
    }
    Ok(did_install)
}

#[cfg(feature = "media-feeds")]
fn map_artwork_err_to_outcome(err: MonarrError) -> monarr_postprocess::JobOutcome {
    match err {
        MonarrError::Policy(reason)
            if reason.contains("lost its claim") || reason.contains("lease identity") =>
        {
            monarr_postprocess::JobOutcome::Retry {
                reason,
                retry_after: None,
            }
        }
        MonarrError::Policy(reason)
        | MonarrError::Parse(reason)
        | MonarrError::NotFound(reason) => monarr_postprocess::JobOutcome::PermanentFail { reason },
        other => monarr_postprocess::JobOutcome::Retry {
            reason: other.to_string(),
            retry_after: None,
        },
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
        ctx: &monarr_postprocess::JobContext,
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
                let media_file_id = job
                    .media_file_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if !job.dry_run && !ctx.is_claim_active().await {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: "feed_mediainfo_probe lost its claim".into(),
                        retry_after: None,
                    };
                }
                let (bound_file, resolved_path) = if let Some(mf_id) = media_file_id {
                    match self.db.verified_media_file(mf_id).await {
                        Ok(Some(mf)) => {
                            if let Some(p) = path_str {
                                if mf.path != std::path::Path::new(p) {
                                    return monarr_postprocess::JobOutcome::PermanentFail {
                                        reason: format!(
                                            "feed_mediainfo_probe path mismatch for media file '{mf_id}'"
                                        ),
                                    };
                                }
                            }
                            let path = mf.path.clone();
                            (Some(mf), path)
                        }
                        Ok(None) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: format!("media file '{mf_id}' not found or unverified"),
                            };
                        }
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    }
                } else if let Some(p) = path_str {
                    (None, std::path::PathBuf::from(p))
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
                    let before_rev = if let Some(ref mf) = bound_file {
                        match Database::capture_media_revision(mf).await {
                            Ok(rev) => Some(rev),
                            Err(MonarrError::Policy(reason))
                            | Err(MonarrError::NotFound(reason)) => {
                                return monarr_postprocess::JobOutcome::PermanentFail { reason };
                            }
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
                    let ffprobe_bin = self.cfg.read().await.media.ffprobe_bin.clone();
                    if !ctx.is_claim_active().await {
                        return monarr_postprocess::JobOutcome::Retry {
                            reason: "feed_mediainfo_probe lost its claim".into(),
                            retry_after: None,
                        };
                    }
                    let summary = match monarr_media::tv_automation::probe_mediainfo_file(
                        &resolved_path,
                        &ffprobe_bin,
                        Some(&self.admission),
                    )
                    .await
                    {
                        Ok(summary) => summary,
                        Err(e) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: e.to_string(),
                                retry_after: None,
                            };
                        }
                    };
                    if !ctx.is_claim_active().await {
                        return monarr_postprocess::JobOutcome::Retry {
                            reason: "feed_mediainfo_probe lost its claim".into(),
                            retry_after: None,
                        };
                    }
                    if let (Some(mf_id), Some(before_mf), Some(before_rev)) =
                        (media_file_id, bound_file.as_ref(), before_rev.as_ref())
                    {
                        let after_mf = match self.db.verified_media_file(mf_id).await {
                            Ok(Some(mf)) => mf,
                            Ok(None) => {
                                return monarr_postprocess::JobOutcome::PermanentFail {
                                    reason: format!(
                                        "media file '{mf_id}' missing or unverified after probe"
                                    ),
                                };
                            }
                            Err(e) => {
                                return monarr_postprocess::JobOutcome::Retry {
                                    reason: e.to_string(),
                                    retry_after: None,
                                };
                            }
                        };
                        if after_mf.path != before_mf.path
                            || after_mf.dev != before_mf.dev
                            || after_mf.ino != before_mf.ino
                            || after_mf.size_bytes != before_mf.size_bytes
                        {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: format!("media file '{mf_id}' changed during probe"),
                            };
                        }
                        let after_rev = match Database::capture_media_revision(&after_mf).await {
                            Ok(rev) => rev,
                            Err(MonarrError::Policy(reason))
                            | Err(MonarrError::NotFound(reason)) => {
                                return monarr_postprocess::JobOutcome::PermanentFail { reason };
                            }
                            Err(e) => {
                                return monarr_postprocess::JobOutcome::Retry {
                                    reason: e.to_string(),
                                    retry_after: None,
                                };
                            }
                        };
                        if after_rev.sha256() != before_rev.sha256() {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: format!(
                                    "media file '{mf_id}' revision changed during probe"
                                ),
                            };
                        }
                        let meta = match std::fs::metadata(&after_mf.path) {
                            Ok(m) => m,
                            Err(e) => {
                                return monarr_postprocess::JobOutcome::PermanentFail {
                                    reason: format!(
                                        "media file '{mf_id}' metadata unavailable: {e}"
                                    ),
                                };
                            }
                        };
                        #[cfg(unix)]
                        let (dev, ino) = {
                            use std::os::unix::fs::MetadataExt;
                            (meta.dev(), meta.ino())
                        };
                        #[cfg(not(unix))]
                        let (dev, ino) = (0u64, 0u64);
                        let sz = meta.len();
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        let fp = monarr_core::mediainfo::mediainfo_fingerprint(dev, ino, sz, mtime);
                        let cancel = ctx.cancel.clone();
                        if let Err(e) = self
                            .db
                            .save_verified_mediainfo_fenced(
                                mf_id,
                                &summary,
                                &fp,
                                &ctx.job_id,
                                &ctx.lease_owner,
                                move || cancel.is_cancelled(),
                            )
                            .await
                        {
                            return match e {
                                MonarrError::NotFound(reason) => {
                                    monarr_postprocess::JobOutcome::PermanentFail { reason }
                                }
                                MonarrError::Policy(reason)
                                    if reason.contains("lost its claim")
                                        || reason.contains("lease identity") =>
                                {
                                    monarr_postprocess::JobOutcome::Retry {
                                        reason,
                                        retry_after: None,
                                    }
                                }
                                MonarrError::Policy(reason) => {
                                    monarr_postprocess::JobOutcome::PermanentFail { reason }
                                }
                                other => monarr_postprocess::JobOutcome::Retry {
                                    reason: other.to_string(),
                                    retry_after: None,
                                },
                            };
                        }
                    }
                    monarr_postprocess::JobOutcome::Succeeded {
                        result_json: serde_json::to_value(&summary).unwrap_or_else(|_| json!({})),
                    }
                }
                #[cfg(not(feature = "media-tv"))]
                {
                    let _ = (&self.cfg, &self.admission, &bound_file);
                    if !ctx.is_claim_active().await {
                        return monarr_postprocess::JobOutcome::Retry {
                            reason: "feed_mediainfo_probe lost its claim".into(),
                            retry_after: None,
                        };
                    }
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
                if !ctx.is_claim_active().await {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: "feed_artwork_fetch lost its claim".into(),
                        retry_after: None,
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
                let catalog_item = if targets.iter().any(|(_, dest, _)| dest.is_some()) {
                    let Some(cid) = job
                        .catalog_item_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        return monarr_postprocess::JobOutcome::PermanentFail {
                            reason:
                                "feed_artwork_fetch destination requires trusted catalog_item_id"
                                    .into(),
                        };
                    };
                    match self.db.get_catalog_item(cid).await {
                        Ok(Some(item)) => Some(item),
                        Ok(None) => {
                            return monarr_postprocess::JobOutcome::PermanentFail {
                                reason: "catalog item not found for feed_artwork_fetch".into(),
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
                    None
                };
                let mut fetched = Vec::new();
                for (raw_url, dest_opt, raw_kind_label) in targets {
                    let kind_label = match normalize_feed_artwork_kind(raw_kind_label) {
                        Ok(k) => k,
                        Err(e) => return map_artwork_err_to_outcome(e),
                    };
                    let validated_opt = if let Some(dest) = dest_opt {
                        let item = catalog_item
                            .as_ref()
                            .expect("catalog_item resolved when dest is present");
                        let validated =
                            match validate_feed_artwork_dest(&item.root_path, &dest, true) {
                                Ok(v) => v,
                                Err(e) => return map_artwork_err_to_outcome(e),
                            };
                        match self.db.get_catalog_artwork(&item.id, kind_label, 0).await {
                            Ok(Some(existing)) if existing.pinned => continue,
                            Ok(_) => {}
                            Err(e) => {
                                return monarr_postprocess::JobOutcome::Retry {
                                    reason: e.to_string(),
                                    retry_after: None,
                                };
                            }
                        }
                        if std::fs::symlink_metadata(&validated.dest_path).is_ok() {
                            continue;
                        }
                        Some(validated)
                    } else {
                        None
                    };
                    if !ctx.is_claim_active().await {
                        return monarr_postprocess::JobOutcome::Retry {
                            reason: "feed_artwork_fetch lost its claim".into(),
                            retry_after: None,
                        };
                    }
                    let resp = match monarr_kernel::http::send_with_ssrf_redirects_with_policy(
                        &self.http_pool,
                        reqwest::Method::GET,
                        &raw_url,
                        monarr_kernel::http::IpScopePolicy::PublicOnly,
                        true,
                        monarr_kernel::http::MAX_SSRF_REDIRECT_HOPS,
                        |req, _| req.timeout(std::time::Duration::from_secs(12)),
                    )
                    .await
                    {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) => {
                            return monarr_postprocess::JobOutcome::Retry {
                                reason: format!("artwork HTTP {}", r.status().as_u16()),
                                retry_after: None,
                            };
                        }
                        Err(e) => return map_artwork_err_to_outcome(e),
                    };
                    let bytes =
                        match monarr_kernel::http::read_bounded_bytes(resp, FEED_ARTWORK_MAX_BYTES)
                            .await
                        {
                            Ok(b) => b,
                            Err(e) => return map_artwork_err_to_outcome(e),
                        };
                    if monarr_storage::artwork::validate_image_magic(&bytes).is_none() {
                        return monarr_postprocess::JobOutcome::PermanentFail {
                            reason: "fetched artwork failed image magic validation".into(),
                        };
                    }
                    if let Some(validated) = validated_opt {
                        let tmp_path = match stage_artwork_temp(&validated.canon_parent, &bytes) {
                            Ok(p) => p,
                            Err(e) => return map_artwork_err_to_outcome(e),
                        };
                        let catalog_item_id = catalog_item.as_ref().map(|item| item.id.as_str());
                        match install_staged_artwork_in_claim(
                            ctx,
                            &validated,
                            &tmp_path,
                            catalog_item_id,
                            kind_label,
                        )
                        .await
                        {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(e) => return map_artwork_err_to_outcome(e),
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
                if !ctx.is_claim_active().await {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: "rss_enclosure_download lost its claim".into(),
                        retry_after: None,
                    };
                }
                let Some(item_id) = job
                    .detail_json
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return monarr_postprocess::JobOutcome::PermanentFail {
                        reason: "rss_enclosure_download missing item_id".into(),
                    };
                };
                let cancel = ctx.cancel.clone();
                match self
                    .db
                    .enqueue_rss_if_claimed(item_id, &ctx.job_id, &ctx.lease_owner, move || {
                        cancel.is_cancelled()
                    })
                    .await
                {
                    Ok(status) => {
                        if status == "queued" {
                            self.rss_feeds.wake_download_queue();
                        }
                        monarr_postprocess::JobOutcome::Succeeded {
                            result_json: json!({
                                "item_id": item_id,
                                "status": status,
                                "handoff": true,
                            }),
                        }
                    }
                    Err(e) => match e {
                        MonarrError::NotFound(reason) => {
                            monarr_postprocess::JobOutcome::PermanentFail { reason }
                        }
                        MonarrError::Policy(reason)
                            if reason.contains("lost its claim")
                                || reason.contains("lease identity") =>
                        {
                            monarr_postprocess::JobOutcome::Retry {
                                reason,
                                retry_after: None,
                            }
                        }
                        MonarrError::Policy(reason)
                        | MonarrError::Parse(reason)
                        | MonarrError::Config(reason) => {
                            monarr_postprocess::JobOutcome::PermanentFail { reason }
                        }
                        other => monarr_postprocess::JobOutcome::Retry {
                            reason: other.to_string(),
                            retry_after: None,
                        },
                    },
                }
            }
            other => monarr_postprocess::JobOutcome::PermanentFail {
                reason: format!("unsupported media_feeds job kind '{}'", other.as_str()),
            },
        }
    }
}

#[cfg(any(feature = "transcode", feature = "integrity"))]
fn postprocess_record_to_v2_row(
    job: &monarr_postprocess::PostProcessJobRecord,
    lease_owner: &str,
) -> monarr_db::PostprocessJobV2Row {
    monarr_db::PostprocessJobV2Row {
        id: job.id.clone(),
        module_id: job.module_id.clone(),
        catalog_item_id: job.catalog_item_id.clone(),
        media_file_id: job.media_file_id.clone(),
        job_kind: job.job_kind.clone(),
        status: job.status.as_str().to_string(),
        priority: job.priority,
        attempts: job.attempts,
        max_attempts: job.max_attempts,
        next_run_at: job.next_run_at,
        started_at: job.started_at,
        finished_at: job.finished_at,
        lease_owner: Some(lease_owner.to_string()),
        lease_expires_at: job.lease_expires_at,
        last_error: job.last_error.clone(),
        inode_lock_checked: job.inode_lock_checked,
        dry_run: job.dry_run,
        detail_json: job.detail_json.clone(),
        result_json: job.result_json.clone(),
        created_at: job.created_at,
        updated_at: job.updated_at,
    }
}

#[cfg(any(feature = "transcode", feature = "integrity"))]
fn map_claimed_postop_err(err: MonarrError) -> monarr_postprocess::JobOutcome {
    match err {
        MonarrError::Policy(reason)
            if reason.contains("lost its claim")
                || reason.contains("lease identity")
                || reason.contains("cancelled") =>
        {
            monarr_postprocess::JobOutcome::Retry {
                reason,
                retry_after: None,
            }
        }
        MonarrError::Policy(reason)
        | MonarrError::Parse(reason)
        | MonarrError::NotFound(reason)
        | MonarrError::Config(reason) => monarr_postprocess::JobOutcome::PermanentFail { reason },
        other => monarr_postprocess::JobOutcome::Retry {
            reason: other.to_string(),
            retry_after: None,
        },
    }
}

#[cfg(feature = "transcode")]
pub(super) struct TranscodePostProcessHandler {
    pub(super) tdarr: TranscodeEngine,
    pub(super) cfg: Arc<RwLock<MonarrConfig>>,
    pub(super) admission: SharedAdmissionController,
}

#[cfg(feature = "transcode")]
#[async_trait]
impl monarr_postprocess::PostProcessJobHandler for TranscodePostProcessHandler {
    fn module_id(&self) -> &'static str {
        "transcode"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["transcode"]
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["ffmpeg", "ffprobe", "transcode"]
    }

    fn defer_during_plex_streams(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: &monarr_postprocess::JobContext,
        job: &monarr_postprocess::PostProcessJobRecord,
    ) -> monarr_postprocess::JobOutcome {
        let (default_dry_run, lock_mutations, ffmpeg_bin, ffprobe_bin, roots) = {
            let cfg = self.cfg.read().await;
            let roots = cfg
                .storage
                .media_roots
                .iter()
                .chain(cfg.media.discovery_roots.iter())
                .chain([&cfg.media.tv_root, &cfg.media.movie_root])
                .filter(|p| !p.as_os_str().is_empty())
                .cloned()
                .collect::<Vec<_>>();
            (
                cfg.arr.transcode.dry_run,
                cfg.general.lock_runtime_mutations,
                cfg.mediaserver.ffmpeg_bin.clone(),
                cfg.media.ffprobe_bin.clone(),
                roots,
            )
        };
        let effective_dry_run = default_dry_run || job.dry_run;
        if !effective_dry_run && lock_mutations {
            return monarr_postprocess::JobOutcome::Blocked {
                reason: "runtime mutations are locked".into(),
            };
        }
        if !effective_dry_run && !ctx.is_claim_active().await {
            return monarr_postprocess::JobOutcome::Retry {
                reason: "transcode job lost its claim".into(),
                retry_after: None,
            };
        }

        let _permit = if effective_dry_run {
            None
        } else {
            let permit = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: "transcode cancelled".into(),
                        retry_after: None,
                    };
                }
                res = self.admission.acquire_offline_transcode() => match res {
                    Ok(p) => p,
                    Err(e) => {
                        return monarr_postprocess::JobOutcome::Retry {
                            reason: e.to_string(),
                            retry_after: None,
                        };
                    }
                },
            };
            if !ctx.is_claim_active().await {
                return monarr_postprocess::JobOutcome::Retry {
                    reason: "transcode job lost its claim while awaiting admission".into(),
                    retry_after: None,
                };
            }
            Some(permit)
        };

        // Never allow caller-controlled binary or media-root overrides from job detail_json.
        let ffmpeg_path = std::path::PathBuf::from(ffmpeg_bin);
        let ffprobe_path = std::path::PathBuf::from(ffprobe_bin);

        let mut v2_row = postprocess_record_to_v2_row(job, &ctx.lease_owner);
        v2_row.dry_run = effective_dry_run;
        match self
            .tdarr
            .execute_claimed_postprocess_job_with_tools(
                &v2_row,
                &ffmpeg_path,
                &ffprobe_path,
                Some(&roots),
                &ctx.cancel,
            )
            .await
        {
            Ok(val) => {
                let is_held = val.get("held").and_then(Value::as_bool) == Some(true)
                    || val.get("status").and_then(Value::as_str) == Some("held")
                    || val.get("outcome").and_then(Value::as_str) == Some("held");
                if is_held {
                    let reason = val
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("transcode preset held pending supported conversion recipe")
                        .to_string();
                    return monarr_postprocess::JobOutcome::Blocked { reason };
                }
                let is_blocked = val.get("outcome").and_then(Value::as_str) == Some("blocked")
                    || matches!(
                        val.get("status").and_then(Value::as_str),
                        Some("blocked" | "blocked_hardlink_or_hnr")
                    );
                if is_blocked {
                    let reason = val
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("transcode blocked by hardlink or HnR seed protection")
                        .to_string();
                    return monarr_postprocess::JobOutcome::Blocked { reason };
                }
                if !effective_dry_run && !ctx.is_claim_active().await {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: "transcode job lost its claim".into(),
                        retry_after: None,
                    };
                }
                monarr_postprocess::JobOutcome::Succeeded { result_json: val }
            }
            Err(err) => map_claimed_postop_err(err),
        }
    }
}

#[cfg(feature = "integrity")]
pub(super) struct IntegrityPostProcessHandler {
    pub(super) checkrr: IntegrityEngine,
    pub(super) cfg: Arc<RwLock<MonarrConfig>>,
}

#[cfg(feature = "integrity")]
#[async_trait]
impl monarr_postprocess::PostProcessJobHandler for IntegrityPostProcessHandler {
    fn module_id(&self) -> &'static str {
        "integrity"
    }

    fn job_kinds(&self) -> &'static [&'static str] {
        &["integrity_check"]
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["ffprobe", "ffmpeg", "integrity"]
    }

    fn defer_during_plex_streams(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: &monarr_postprocess::JobContext,
        job: &monarr_postprocess::PostProcessJobRecord,
    ) -> monarr_postprocess::JobOutcome {
        if !job.dry_run && !ctx.is_claim_active().await {
            return monarr_postprocess::JobOutcome::Retry {
                reason: "integrity_check lost its claim".into(),
                retry_after: None,
            };
        }
        let use_ffprobe = job
            .detail_json
            .get("use_ffprobe")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let (cfg_ffprobe, cfg_ffmpeg) = {
            let cfg = self.cfg.read().await;
            (
                cfg.media.ffprobe_bin.clone(),
                cfg.mediaserver.ffmpeg_bin.clone(),
            )
        };
        // Never allow caller-controlled binary overrides from job detail_json.
        let ffprobe_path = use_ffprobe.then(|| std::path::PathBuf::from(cfg_ffprobe));
        let ffmpeg_path = use_ffprobe.then(|| std::path::PathBuf::from(cfg_ffmpeg));

        let v2_row = postprocess_record_to_v2_row(job, &ctx.lease_owner);
        match self
            .checkrr
            .execute_claimed_postprocess_job_with_tools(
                &v2_row,
                ffprobe_path.as_deref(),
                ffmpeg_path.as_deref(),
                &ctx.cancel,
            )
            .await
        {
            Ok(val) => {
                if !job.dry_run && !ctx.is_claim_active().await {
                    return monarr_postprocess::JobOutcome::Retry {
                        reason: "integrity_check lost its claim".into(),
                        retry_after: None,
                    };
                }
                monarr_postprocess::JobOutcome::Succeeded { result_json: val }
            }
            Err(err) => map_claimed_postop_err(err),
        }
    }
}

#[cfg(all(feature = "collections", feature = "media-library"))]
pub(super) struct RuntimeCollectionMetadataProvider {
    pub(super) media: Arc<MediaManager>,
    pub(super) config: Arc<RwLock<MonarrConfig>>,
    pub(super) db: Database,
    pub(super) vault: SecretVault,
    pub(super) http_pool: HttpClientPool,
}

#[cfg(all(feature = "collections", feature = "media-library"))]
pub(super) struct RuntimeMissingMediaAdder {
    pub(super) media: Arc<MediaManager>,
    pub(super) config: Arc<RwLock<MonarrConfig>>,
}

#[cfg(all(feature = "collections", feature = "media-library"))]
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
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        let added = {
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
                            catalog_item_id: None,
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
            added
        };
        #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
        let added = {
            let _ = &self.media;
            0usize
        };
        Ok(added)
    }
}

#[cfg(all(test, feature = "media-feeds"))]
mod feeds_postprocess_tests {
    use super::{
        install_staged_artwork, install_staged_artwork_in_claim, map_artwork_err_to_outcome,
        normalize_feed_artwork_kind, revalidate_artwork_dir_identity, stage_artwork_temp,
        validate_feed_artwork_dest,
    };

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("monarr-feed-art-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn feed_artwork_dest_allows_valid_path_within_item_root() {
        let base = TestDir::new();
        let root = base.0.join("show");
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("Season 01").join("poster.jpg");
        let validated = validate_feed_artwork_dest(&root, &dest, true).unwrap();
        assert!(validated.canon_parent.starts_with(&validated.canon_root));
        assert_eq!(
            validated.dest_path,
            validated.canon_parent.join("poster.jpg")
        );
    }

    #[test]
    fn feed_artwork_dest_rejects_traversal_and_outside_root() {
        let base = TestDir::new();
        let root = base.0.join("show");
        let other = base.0.join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let traversal = root.join("..").join("other").join("poster.jpg");
        assert!(validate_feed_artwork_dest(&root, &traversal, false).is_err());

        let outside = other.join("poster.jpg");
        assert!(validate_feed_artwork_dest(&root, &outside, false).is_err());

        let rel = std::path::Path::new("poster.jpg");
        assert!(validate_feed_artwork_dest(&root, rel, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn feed_artwork_dest_rejects_symlink_parent_and_target() {
        let base = TestDir::new();
        let root = base.0.join("show");
        let outside = base.0.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let link_parent = root.join("linked_dir");
        std::os::unix::fs::symlink(&outside, &link_parent).unwrap();
        let via_link_parent = link_parent.join("poster.jpg");
        assert!(validate_feed_artwork_dest(&root, &via_link_parent, false).is_err());

        let real_target = outside.join("real.jpg");
        std::fs::write(&real_target, b"existing").unwrap();
        let link_target = root.join("poster.jpg");
        std::os::unix::fs::symlink(&real_target, &link_target).unwrap();
        assert!(validate_feed_artwork_dest(&root, &link_target, false).is_err());
    }

    #[test]
    fn feed_artwork_stage_and_install_preserves_existing_user_edit_and_cleans_temp() {
        let base = TestDir::new();
        let root = base.0.join("show");
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("poster.jpg");
        let validated = validate_feed_artwork_dest(&root, &dest, false).unwrap();

        // First install succeeds and removes temp file.
        let tmp1 = stage_artwork_temp(&validated.canon_parent, b"new-art").unwrap();
        assert!(tmp1.exists());
        let installed1 = install_staged_artwork(&validated, &tmp1).unwrap();
        assert!(installed1);
        assert!(!tmp1.exists());
        assert_eq!(std::fs::read(&validated.dest_path).unwrap(), b"new-art");

        // Existing file (user edit) must not be clobbered, and temp file must be cleaned.
        std::fs::write(&validated.dest_path, b"user-edit").unwrap();
        let tmp2 = stage_artwork_temp(&validated.canon_parent, b"overwrite-attempt").unwrap();
        let installed2 = install_staged_artwork(&validated, &tmp2).unwrap();
        assert!(!installed2);
        assert!(!tmp2.exists());
        assert_eq!(std::fs::read(&validated.dest_path).unwrap(), b"user-edit");
    }

    #[cfg(unix)]
    #[test]
    fn feed_artwork_revalidate_detects_directory_identity_swap() {
        let base = TestDir::new();
        let root = base.0.join("show");
        let sub = root.join("sub");
        let replacement = base.0.join("replacement");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&replacement).unwrap();
        let dest = sub.join("poster.jpg");
        let validated = validate_feed_artwork_dest(&root, &dest, false).unwrap();

        std::fs::remove_dir(&sub).unwrap();
        std::os::unix::fs::symlink(&replacement, &sub).unwrap();
        assert!(revalidate_artwork_dir_identity(&validated).is_err());
    }

    struct CaptureArtworkClaimHandler {
        tx: tokio::sync::Mutex<
            Option<
                tokio::sync::oneshot::Sender<(
                    monarr_postprocess::JobContext,
                    monarr_postprocess::PostProcessJobRecord,
                )>,
            >,
        >,
        release: std::sync::Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl monarr_postprocess::PostProcessJobHandler for CaptureArtworkClaimHandler {
        fn module_id(&self) -> &'static str {
            "media_feeds"
        }

        fn job_kinds(&self) -> &'static [&'static str] {
            &["feed_artwork_fetch"]
        }

        async fn execute(
            &self,
            ctx: &monarr_postprocess::JobContext,
            job: &monarr_postprocess::PostProcessJobRecord,
        ) -> monarr_postprocess::JobOutcome {
            if let Some(tx) = self.tx.lock().await.take() {
                let _ = tx.send((ctx.clone(), job.clone()));
            }
            self.release.notified().await;
            monarr_postprocess::JobOutcome::Succeeded {
                result_json: serde_json::json!({ "captured": true }),
            }
        }
    }

    async fn setup_artwork_claim(
        db: &monarr_db::Database,
        job_id: &str,
        root_cancel: &tokio_util::sync::CancellationToken,
    ) -> (
        monarr_postprocess::JobContext,
        std::sync::Arc<tokio::sync::Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        let worker = monarr_postprocess::PostProcessWorker::new(
            db.clone(),
            monarr_core::config::PostProcessWorkerConfig::default(),
            monarr_kernel::SharedAdmissionController::detect(),
            monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(None),
        );
        let (tx, rx) = tokio::sync::oneshot::channel();
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        worker.register_handler(std::sync::Arc::new(CaptureArtworkClaimHandler {
            tx: tokio::sync::Mutex::new(Some(tx)),
            release: std::sync::Arc::clone(&release),
        }));
        let enq = monarr_postprocess::EnqueuePostprocessJob::new(
            job_id,
            "media_feeds",
            monarr_core::PostProcessJobKind::FeedArtworkFetch,
            false,
        );
        worker.enqueue(&enq).await.expect("enqueue artwork job");
        let cancel_clone = root_cancel.clone();
        let handle = tokio::spawn(async move {
            let _ = worker.process_once(&cancel_clone).await;
        });
        let (ctx, _job) = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .expect("capture timeout")
            .expect("capture channel");
        (ctx, release, handle)
    }

    #[tokio::test]
    async fn feed_artwork_install_in_claim_fences_stale_writes_and_preserves_existing_and_pins() {
        let base = TestDir::new();
        let root = base.0.join("show");
        std::fs::create_dir_all(&root).unwrap();
        let db = monarr_db::Database::open(&base.0.join("feed_artwork.db")).expect("open db");
        let now = chrono::Utc::now();
        let item = monarr_core::CatalogItem {
            id: "item-art-1".to_string(),
            kind: monarr_core::MediaKind::Tv,
            title: "Artwork Show".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: root.clone(),
            status: "available".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.register_discovered_media(std::slice::from_ref(&item), vec![])
            .await
            .expect("seed catalog item");

        // 1. Stale/lost claim must fail with Retry, leave disk untouched, clean temp, and skip DB write.
        let cancel_stale = tokio_util::sync::CancellationToken::new();
        let (stale_ctx, stale_release, stale_handle) =
            setup_artwork_claim(&db, "feed:art:stale", &cancel_stale).await;
        monarr_postprocess::cancel_postprocess_job(&db, "feed:art:stale")
            .await
            .unwrap();
        let poster_dest = root.join("poster.jpg");
        let poster_validated = validate_feed_artwork_dest(&root, &poster_dest, false).unwrap();
        let stale_tmp = stage_artwork_temp(&poster_validated.canon_parent, b"stale-bytes").unwrap();
        let stale_err = install_staged_artwork_in_claim(
            &stale_ctx,
            &poster_validated,
            &stale_tmp,
            Some(&item.id),
            "poster",
        )
        .await
        .expect_err("stale claim should fail");
        assert!(matches!(
            map_artwork_err_to_outcome(stale_err),
            monarr_postprocess::JobOutcome::Retry { .. }
        ));
        assert!(!stale_tmp.exists());
        assert!(!poster_validated.dest_path.exists());
        assert!(db
            .get_catalog_artwork(&item.id, "poster", 0)
            .await
            .unwrap()
            .is_none());
        stale_release.notify_one();
        let _ = stale_handle.await;

        // 2. Active claim installs file and upserts catalog_artwork atomically.
        let cancel_active = tokio_util::sync::CancellationToken::new();
        let (active_ctx, active_release, active_handle) =
            setup_artwork_claim(&db, "feed:art:active", &cancel_active).await;
        let active_tmp = stage_artwork_temp(&poster_validated.canon_parent, b"fresh-art").unwrap();
        let did_install = install_staged_artwork_in_claim(
            &active_ctx,
            &poster_validated,
            &active_tmp,
            Some(&item.id),
            "poster",
        )
        .await
        .expect("active claim should succeed");
        assert!(did_install);
        assert!(!active_tmp.exists());
        assert_eq!(
            std::fs::read(&poster_validated.dest_path).unwrap(),
            b"fresh-art"
        );
        let row = db
            .get_catalog_artwork(&item.id, "poster", 0)
            .await
            .unwrap()
            .expect("catalog_artwork row inserted");
        assert_eq!(row.source, "sidecar");
        assert_eq!(
            row.source_ref,
            poster_validated.dest_path.to_string_lossy().as_ref()
        );

        // 3. Existing artwork on disk is not clobbered and does not write catalog_artwork.
        let fanart_dest = root.join("fanart.jpg");
        std::fs::write(&fanart_dest, b"existing-user-fanart").unwrap();
        let fanart_validated = validate_feed_artwork_dest(&root, &fanart_dest, false).unwrap();
        let fanart_tmp = stage_artwork_temp(&fanart_validated.canon_parent, b"new-fanart").unwrap();
        let fanart_installed = install_staged_artwork_in_claim(
            &active_ctx,
            &fanart_validated,
            &fanart_tmp,
            Some(&item.id),
            "fanart",
        )
        .await
        .expect("existing artwork should return Ok(false)");
        assert!(!fanart_installed);
        assert!(!fanart_tmp.exists());
        assert_eq!(
            std::fs::read(&fanart_validated.dest_path).unwrap(),
            b"existing-user-fanart"
        );
        assert!(db
            .get_catalog_artwork(&item.id, "fanart", 0)
            .await
            .unwrap()
            .is_none());

        // 4. Pinned catalog_artwork row is preserved by upsert_catalog_artwork_in(..., true).
        db.upsert_catalog_artwork(
            &monarr_db::CatalogArtworkRow {
                catalog_item_id: item.id.clone(),
                kind: "season_poster".to_string(),
                season_number: 0,
                source: "custom".to_string(),
                source_ref: "pinned-season-poster-ref".to_string(),
                cache_key: None,
                pinned: true,
                width: None,
                height: None,
                etag: None,
                updated_at: now,
            },
            false,
        )
        .await
        .unwrap();
        let season_dest = root.join("season01-poster.jpg");
        let season_validated = validate_feed_artwork_dest(&root, &season_dest, false).unwrap();
        let season_tmp =
            stage_artwork_temp(&season_validated.canon_parent, b"season-poster-bytes").unwrap();
        let season_installed = install_staged_artwork_in_claim(
            &active_ctx,
            &season_validated,
            &season_tmp,
            Some(&item.id),
            "season_poster",
        )
        .await
        .expect("pinned row should not error");
        assert!(season_installed);
        let pinned_row = db
            .get_catalog_artwork(&item.id, "season_poster", 0)
            .await
            .unwrap()
            .expect("pinned row exists");
        assert!(pinned_row.pinned);
        assert_eq!(pinned_row.source, "custom");
        assert_eq!(pinned_row.source_ref, "pinned-season-poster-ref");

        // Re-attempting install over existing pinned artwork preserves existing bytes and pin.
        let season_retry_tmp =
            stage_artwork_temp(&season_validated.canon_parent, b"overwrite-pinned-bytes").unwrap();
        let season_retry_installed = install_staged_artwork_in_claim(
            &active_ctx,
            &season_validated,
            &season_retry_tmp,
            Some(&item.id),
            "season_poster",
        )
        .await
        .expect("existing pinned artwork should return Ok(false)");
        assert!(!season_retry_installed);
        assert!(!season_retry_tmp.exists());
        assert_eq!(
            std::fs::read(&season_validated.dest_path).unwrap(),
            b"season-poster-bytes"
        );

        active_release.notify_one();
        let _ = active_handle.await;
    }

    #[tokio::test]
    async fn feed_artwork_normalizes_thumbnail_and_rejects_unsupported_kind_before_disk_install() {
        assert_eq!(normalize_feed_artwork_kind("thumbnail").unwrap(), "poster");
        assert_eq!(normalize_feed_artwork_kind("backdrop").unwrap(), "fanart");
        assert_eq!(
            normalize_feed_artwork_kind("season_poster").unwrap(),
            "season_poster"
        );
        assert!(normalize_feed_artwork_kind("banner").is_err());
        assert!(normalize_feed_artwork_kind("").is_err());

        let base = TestDir::new();
        let root = base.0.join("show");
        std::fs::create_dir_all(&root).unwrap();
        let db = monarr_db::Database::open(&base.0.join("feed_artwork_kinds.db")).expect("open db");
        let now = chrono::Utc::now();
        let item = monarr_core::CatalogItem {
            id: "item-art-kind-1".to_string(),
            kind: monarr_core::MediaKind::Tv,
            title: "Artwork Kind Show".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: root.clone(),
            status: "available".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.register_discovered_media(std::slice::from_ref(&item), vec![])
            .await
            .expect("seed catalog item");

        let cancel = tokio_util::sync::CancellationToken::new();
        let (ctx, release, handle) = setup_artwork_claim(&db, "feed:art:kinds", &cancel).await;

        // Unsupported kind must fail before touching disk, leaving missing dest absent and temp cleaned.
        let banner_dest = root.join("banner.jpg");
        let banner_validated = validate_feed_artwork_dest(&root, &banner_dest, false).unwrap();
        let banner_tmp =
            stage_artwork_temp(&banner_validated.canon_parent, b"banner-bytes").unwrap();
        let err = install_staged_artwork_in_claim(
            &ctx,
            &banner_validated,
            &banner_tmp,
            Some(&item.id),
            "banner",
        )
        .await
        .expect_err("unsupported kind should fail before disk install");
        assert!(matches!(err, monarr_core::MonarrError::Parse(_)));
        assert!(!banner_tmp.exists());
        assert!(!banner_validated.dest_path.exists());

        // Unsupported kind must also preserve existing bytes at destination.
        std::fs::write(&banner_dest, b"existing-banner-bytes").unwrap();
        let banner_tmp2 =
            stage_artwork_temp(&banner_validated.canon_parent, b"new-banner-bytes").unwrap();
        let err2 = install_staged_artwork_in_claim(
            &ctx,
            &banner_validated,
            &banner_tmp2,
            Some(&item.id),
            "banner",
        )
        .await
        .expect_err("unsupported kind should fail before disk install");
        assert!(matches!(err2, monarr_core::MonarrError::Parse(_)));
        assert!(!banner_tmp2.exists());
        assert_eq!(
            std::fs::read(&banner_validated.dest_path).unwrap(),
            b"existing-banner-bytes"
        );

        // "thumbnail" normalizes to canonical "poster" for DB storage.
        let thumb_dest = root.join("poster.jpg");
        let thumb_validated = validate_feed_artwork_dest(&root, &thumb_dest, false).unwrap();
        let thumb_tmp = stage_artwork_temp(&thumb_validated.canon_parent, b"thumb-bytes").unwrap();
        let installed = install_staged_artwork_in_claim(
            &ctx,
            &thumb_validated,
            &thumb_tmp,
            Some(&item.id),
            "thumbnail",
        )
        .await
        .expect("thumbnail should map to poster");
        assert!(installed);
        assert!(!thumb_tmp.exists());
        assert_eq!(
            std::fs::read(&thumb_validated.dest_path).unwrap(),
            b"thumb-bytes"
        );
        let row = db
            .get_catalog_artwork(&item.id, "poster", 0)
            .await
            .unwrap()
            .expect("thumbnail stored under canonical poster kind");
        assert_eq!(row.kind, "poster");

        release.notify_one();
        let _ = handle.await;
    }
}

#[cfg(all(test, feature = "collections", feature = "plex"))]
#[path = "claim_transport_tests.rs"]
mod claim_transport_tests;

#[cfg(all(test, feature = "media-feeds"))]
#[path = "feed_mediainfo_test.rs"]
mod feed_mediainfo_test;

#[cfg(all(test, feature = "requests", feature = "media-library"))]
mod watchlist_submitter_tests {
    use super::{parse_watchlist_external_id, RuntimeWatchlistSubmitter};
    use async_trait::async_trait;
    use monarr_arr::ops::seerr::{
        auth::{AuthService, CreateUserInput, UpdateUserInput, UserRole},
        RequestsEngine,
    };
    use monarr_core::{EventBus, MediaKind, Module, ModuleId, MonarrConfig, MonarrError, Result};
    use monarr_kernel::ModuleRegistry;
    use monarr_media::tv_automation::{
        ImportListCandidate, ImportListRecord, ImportListUpsertRequest,
    };
    use monarr_media::WatchlistSubmitter;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::RwLock;
    use tokio_util::sync::CancellationToken;

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("monarr-watchlist-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct StubModule(ModuleId);

    #[async_trait]
    impl Module for StubModule {
        fn id(&self) -> ModuleId {
            self.0
        }

        fn display_name(&self) -> &'static str {
            "stub"
        }

        fn description(&self) -> &'static str {
            "stub"
        }

        async fn run(&self, cancel: CancellationToken) -> Result<()> {
            cancel.cancelled().await;
            Ok(())
        }
    }

    fn make_list(user_id: &str) -> ImportListRecord {
        let now = chrono::Utc::now();
        ImportListRecord {
            id: "list-1".to_string(),
            name: "Plex Watchlist".to_string(),
            kind: "any".to_string(),
            provider: "plex_watchlist".to_string(),
            enabled: true,
            enable_auto_add: false,
            search_on_add: false,
            monitor_mode: "all".to_string(),
            quality_profile: "HD-1080p".to_string(),
            root_path: String::new(),
            tags: Vec::new(),
            config_json: json!({ "request_user_id": user_id }),
            vault_secret_key: None,
            sync_interval_secs: 21600,
            last_synced_at: None,
            last_error: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn make_candidate(kind: MediaKind, scheme: &str, external_id: &str) -> ImportListCandidate {
        ImportListCandidate {
            scheme: scheme.to_string(),
            external_id: external_id.to_string(),
            kind,
            title: "Example Title".to_string(),
            year: Some(2024),
            rank: Some(1),
        }
    }

    #[test]
    fn watchlist_external_id_accepts_positive_decimal_up_to_i64_max_and_rejects_invalid() {
        assert_eq!(parse_watchlist_external_id("1").unwrap(), 1);
        let max_str = i64::MAX.to_string();
        assert_eq!(
            parse_watchlist_external_id(&max_str).unwrap(),
            i64::MAX as u64
        );
        for bad in [
            "",
            "0",
            "01",
            "-1",
            "+1",
            " 1",
            "1 ",
            "abc",
            "9223372036854775808",
        ] {
            assert!(
                parse_watchlist_external_id(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn watchlist_submitter_fails_closed_on_ineligible_list_candidate_modules_policy_and_user()
    {
        let dir = TestDir::new();
        let db = monarr_db::Database::open(&dir.0.join("watchlist.db")).expect("open db");
        let (vault, _) = super::super::init_persistent_vault(&dir.0, None, None).expect("vault");
        let events = EventBus::default();
        let cancel = CancellationToken::new();
        let registry = ModuleRegistry::new(events.clone(), cancel.clone());
        let auth_service = AuthService::new(db.clone(), vault);
        let seerr = RequestsEngine::new(Default::default(), db.clone(), events);
        let config = Arc::new(RwLock::new(MonarrConfig::default()));

        let submitter = RuntimeWatchlistSubmitter {
            seerr: seerr.clone(),
            auth_service: auth_service.clone(),
            registry: registry.clone(),
            config: Arc::clone(&config),
        };

        let requester = auth_service
            .create_user(CreateUserInput {
                username: "req_user".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .expect("create requester");
        let disabled_user = auth_service
            .create_user(CreateUserInput {
                username: "disabled_user".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: false,
            })
            .await
            .expect("create disabled user");
        let viewer_user = auth_service
            .create_user(CreateUserInput {
                username: "viewer_user".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: UserRole::Viewer,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .expect("create viewer user");

        let valid_tv = make_candidate(MediaKind::Tv, "tvdb", "12345");
        let valid_movie = make_candidate(MediaKind::Movie, "tmdb", "67890");

        // Disabled list, wrong provider, enable_auto_add=true, invalid/mismatched user_id.
        let mut disabled_list = make_list(&requester.id);
        disabled_list.enabled = false;
        assert!(submitter
            .submit(&disabled_list, &valid_tv, &requester.id)
            .await
            .is_err());

        let mut wrong_provider = make_list(&requester.id);
        wrong_provider.provider = "trakt".to_string();
        assert!(submitter
            .submit(&wrong_provider, &valid_tv, &requester.id)
            .await
            .is_err());

        let mut auto_add = make_list(&requester.id);
        auto_add.enable_auto_add = true;
        assert!(submitter
            .submit(&auto_add, &valid_tv, &requester.id)
            .await
            .is_err());

        let mut bad_user_cfg = make_list(&requester.id);
        bad_user_cfg.config_json = json!({ "request_user_id": "not-a-uuid" });
        assert!(submitter
            .submit(&bad_user_cfg, &valid_tv, "not-a-uuid")
            .await
            .is_err());
        assert!(submitter
            .submit(&make_list(&requester.id), &valid_tv, &disabled_user.id)
            .await
            .is_err());

        // Candidate scheme/kind mismatches.
        assert!(submitter
            .submit(
                &make_list(&requester.id),
                &make_candidate(MediaKind::Tv, "tmdb", "12345"),
                &requester.id
            )
            .await
            .is_err());
        assert!(submitter
            .submit(
                &make_list(&requester.id),
                &make_candidate(MediaKind::Movie, "tvdb", "12345"),
                &requester.id
            )
            .await
            .is_err());
        assert!(submitter
            .submit(
                &make_list(&requester.id),
                &make_candidate(MediaKind::Tv, "imdb", "tt1234567"),
                &requester.id
            )
            .await
            .is_err());

        // Requests module not registered/enabled fails closed.
        let err = submitter
            .submit(&make_list(&requester.id), &valid_tv, &requester.id)
            .await
            .expect_err("requests module unavailable must fail");
        assert!(matches!(
            err,
            MonarrError::ModuleNotCompiled(ModuleId::Requests)
        ));

        // Enable Requests, but TV/Movie modules still disabled.
        registry.register(Arc::new(seerr), true).await;
        let err_tv = submitter
            .submit(&make_list(&requester.id), &valid_tv, &requester.id)
            .await
            .expect_err("media_tv unavailable must fail");
        assert!(matches!(
            err_tv,
            MonarrError::ModuleNotCompiled(ModuleId::MediaTv)
        ));
        let err_movie = submitter
            .submit(&make_list(&requester.id), &valid_movie, &requester.id)
            .await
            .expect_err("media_movies unavailable must fail");
        assert!(matches!(
            err_movie,
            MonarrError::ModuleNotCompiled(ModuleId::MediaMovies)
        ));

        // Register TV & Movie modules enabled, then test locked mutation policy and user checks.
        registry
            .register(Arc::new(StubModule(ModuleId::MediaTv)), true)
            .await;
        registry
            .register(Arc::new(StubModule(ModuleId::MediaMovies)), true)
            .await;

        {
            let mut cfg = config.write().await;
            cfg.general.lock_runtime_mutations = true;
            cfg.general.allow_tv_mutations_in_shadow = false;
            cfg.general.allow_movie_mutations_in_shadow = false;
        }
        assert!(matches!(
            submitter
                .submit(&make_list(&requester.id), &valid_tv, &requester.id)
                .await,
            Err(MonarrError::Policy(_))
        ));

        {
            let mut cfg = config.write().await;
            cfg.general.lock_runtime_mutations = false;
        }

        let unknown_id = uuid::Uuid::new_v4().to_string();
        assert!(matches!(
            submitter
                .submit(&make_list(&unknown_id), &valid_tv, &unknown_id)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        assert!(matches!(
            submitter
                .submit(&make_list(&disabled_user.id), &valid_tv, &disabled_user.id)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            submitter
                .submit(&make_list(&viewer_user.id), &valid_movie, &viewer_user.id)
                .await,
            Err(MonarrError::Policy(_))
        ));
    }

    struct WiredWatchlistStack {
        db: monarr_db::Database,
        auth_service: AuthService,
        seerr: RequestsEngine,
        _registry: ModuleRegistry,
        config: Arc<RwLock<MonarrConfig>>,
        media: super::super::MediaManager,
        submitter: Arc<dyn WatchlistSubmitter>,
    }

    async fn open_wired_watchlist_stack(
        base_dir: &std::path::Path,
        db_path: &std::path::Path,
    ) -> WiredWatchlistStack {
        let db = monarr_db::Database::open(db_path).expect("open db");
        let (vault, _) = super::super::init_persistent_vault(base_dir, None, None).expect("vault");
        let events = EventBus::default();
        let cancel = CancellationToken::new();
        let registry = ModuleRegistry::new(events.clone(), cancel);
        let auth_service = AuthService::new(db.clone(), vault);
        let seerr = RequestsEngine::new(Default::default(), db.clone(), events.clone());
        let mut cfg = MonarrConfig::default();
        cfg.general.lock_runtime_mutations = false;
        let media_policy = cfg.general.mutation_policy();
        let config = Arc::new(RwLock::new(cfg));

        registry.register(Arc::new(seerr.clone()), true).await;
        registry
            .register(Arc::new(StubModule(ModuleId::MediaTv)), true)
            .await;
        registry
            .register(Arc::new(StubModule(ModuleId::MediaMovies)), true)
            .await;

        let indexers = super::super::IndexerHub::from_configs(&[], db.clone(), events.clone())
            .expect("indexer hub");
        let transfers = super::super::TransferRouter::new(Default::default());
        let storage = super::super::StorageEngine::new(db.clone());
        let media = super::super::MediaManager::new(
            monarr_core::config::MediaConfig {
                tv_root: base_dir.join("tv"),
                movie_root: base_dir.join("movies"),
                ..Default::default()
            },
            monarr_core::ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            transfers,
            events,
        );
        media.set_mutation_policy(media_policy);

        let submitter: Arc<dyn WatchlistSubmitter> = Arc::new(RuntimeWatchlistSubmitter {
            seerr: seerr.clone(),
            auth_service: auth_service.clone(),
            registry: registry.clone(),
            config: Arc::clone(&config),
        });
        media.set_watchlist_submitter(Arc::downgrade(&submitter));

        WiredWatchlistStack {
            db,
            auth_service,
            seerr,
            _registry: registry,
            config,
            media,
            submitter,
        }
    }

    async fn assert_no_catalog_writes_or_grabs(db: &monarr_db::Database) {
        assert_eq!(db.count_all_catalog_items().await.unwrap(), 0);
        assert!(db.list_all_transfer_bindings().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn watchlist_adapter_integrated_sync_lifecycle_policy_quota_reopen_and_revoke() {
        let dir = TestDir::new();
        let db_path = dir.0.join("watchlist-integrated.db");
        let stack = open_wired_watchlist_stack(&dir.0, &db_path).await;

        let requester = stack
            .auth_service
            .create_user(CreateUserInput {
                username: "local_wl_requester".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: Some(1),
                movie_quota_days: Some(7),
                tv_quota_limit: Some(1),
                tv_quota_days: Some(7),
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .expect("create local requester");

        let stored_list = stack
            .media
            .upsert_import_list(ImportListUpsertRequest {
                id: Some("plex-wl-1".to_string()),
                name: "Plex Watchlist".to_string(),
                kind: "any".to_string(),
                provider: "plex_watchlist".to_string(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".to_string(),
                quality_profile: "HD-1080p".to_string(),
                root_path: String::new(),
                tags: Vec::new(),
                config_json: json!({ "request_user_id": requester.id }),
                vault_secret_key: None,
                sync_interval_secs: Some(21600),
            })
            .await
            .expect("persist plex_watchlist");
        let list = stack
            .media
            .get_import_list(&stored_list.id)
            .await
            .unwrap()
            .expect("load stored plex_watchlist");

        let tv_cand_1 = make_candidate(MediaKind::Tv, "tvdb", "12345");
        let movie_cand_1 = make_candidate(MediaKind::Movie, "tmdb", "67890");
        let tv_cand_2 = make_candidate(MediaKind::Tv, "tvdb", "54321");
        let movie_cand_2 = make_candidate(MediaKind::Movie, "tmdb", "99999");

        // 1. Dry-run sync persists list items/run but creates no requests, catalog items, or grabs.
        let dry_rep = stack
            .media
            .sync_import_list_with_candidates(
                &list,
                vec![tv_cand_1.clone(), movie_cand_1.clone()],
                Some(true),
            )
            .await
            .expect("dry-run sync");
        assert!(dry_rep.dry_run);
        assert_eq!(dry_rep.fetched_count, 2);
        assert_eq!(dry_rep.stored_count, 2);
        assert_eq!(dry_rep.added_count, 0);
        assert!(stack.seerr.list_requests().await.unwrap().is_empty());
        assert_no_catalog_writes_or_grabs(&stack.db).await;
        let list = stack
            .media
            .get_import_list(&stored_list.id)
            .await
            .unwrap()
            .expect("reload plex_watchlist after dry-run");

        // 2. Locked mutation policy blocks live submissions without catalog writes or grabs.
        {
            let mut cfg = stack.config.write().await;
            cfg.general.lock_runtime_mutations = true;
            cfg.general.allow_tv_mutations_in_shadow = false;
            cfg.general.allow_movie_mutations_in_shadow = false;
            stack
                .media
                .set_mutation_policy(cfg.general.mutation_policy());
        }
        let locked_rep = stack
            .media
            .sync_import_list_with_candidates(
                &list,
                vec![tv_cand_1.clone(), movie_cand_1.clone()],
                Some(false),
            )
            .await
            .expect("locked policy sync");
        assert_eq!(locked_rep.added_count, 0);
        assert!(stack.seerr.list_requests().await.unwrap().is_empty());
        assert_no_catalog_writes_or_grabs(&stack.db).await;

        {
            let mut cfg = stack.config.write().await;
            cfg.general.lock_runtime_mutations = false;
            stack
                .media
                .set_mutation_policy(cfg.general.mutation_policy());
        }
        let list = stack
            .media
            .get_import_list(&stored_list.id)
            .await
            .unwrap()
            .expect("reload plex_watchlist after locked policy sync");

        // 3. Live sync submits TV + Movie requests via wired submitter without catalog writes or grabs.
        let live_rep = stack
            .media
            .sync_import_list_with_candidates(
                &list,
                vec![tv_cand_1.clone(), movie_cand_1.clone()],
                Some(false),
            )
            .await
            .expect("live sync");
        assert!(!live_rep.dry_run);
        assert_eq!(live_rep.added_count, 0);
        assert_no_catalog_writes_or_grabs(&stack.db).await;

        let reqs = stack.seerr.list_requests().await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs.iter().any(|r| r.kind == MediaKind::Tv
            && r.tvdb_id == Some(12345)
            && r.user_id.as_deref() == Some(requester.id.as_str())
            && r.status == "pending"));
        assert!(reqs.iter().any(|r| r.kind == MediaKind::Movie
            && r.tmdb_id == Some(67890)
            && r.user_id.as_deref() == Some(requester.id.as_str())
            && r.status == "pending"));

        let quota_after_live = stack.seerr.get_user_quota_status(&requester).await.unwrap();
        assert_eq!(quota_after_live.tv_used, 1);
        assert_eq!(quota_after_live.tv_limit, Some(1));
        assert_eq!(quota_after_live.tv_remaining, Some(0));
        assert_eq!(quota_after_live.movie_used, 1);
        assert_eq!(quota_after_live.movie_limit, Some(1));
        assert_eq!(quota_after_live.movie_remaining, Some(0));

        let list = stack
            .media
            .get_import_list(&stored_list.id)
            .await
            .unwrap()
            .expect("reload plex_watchlist after live sync");

        // Additional new candidate beyond quota fails closed.
        let quota_err = stack
            .media
            .sync_import_list_with_candidates(&list, vec![tv_cand_2], Some(false))
            .await
            .expect_err("TV quota exhaustion must fail");
        assert!(matches!(quota_err, MonarrError::Policy(_)));
        assert_eq!(stack.seerr.list_requests().await.unwrap().len(), 2);
        assert_no_catalog_writes_or_grabs(&stack.db).await;

        let mut initial_ids: Vec<String> = reqs.iter().map(|r| r.id.clone()).collect();
        initial_ids.sort();

        // 4. Reopen DB + runtime wiring and replay same candidates: durable idempotence holds even at quota.
        drop(stack);
        let stack = open_wired_watchlist_stack(&dir.0, &db_path).await;
        let reopened_list = stack
            .media
            .get_import_list("plex-wl-1")
            .await
            .unwrap()
            .expect("persisted plex_watchlist after reopen");

        let replay_rep = stack
            .media
            .sync_import_list_with_candidates(
                &reopened_list,
                vec![tv_cand_1, movie_cand_1],
                Some(false),
            )
            .await
            .expect("replay after reopen must be idempotent");
        assert_eq!(replay_rep.added_count, 0);
        let reqs_after_replay = stack.seerr.list_requests().await.unwrap();
        let mut replay_ids: Vec<String> = reqs_after_replay.iter().map(|r| r.id.clone()).collect();
        replay_ids.sort();
        assert_eq!(replay_ids, initial_ids);
        assert_no_catalog_writes_or_grabs(&stack.db).await;

        let reopened_list = stack
            .media
            .get_import_list("plex-wl-1")
            .await
            .unwrap()
            .expect("reload plex_watchlist after replay");

        // 5. Revoke user (disable, then downgrade to Viewer) and unlink list.
        stack
            .auth_service
            .update_user(
                &requester.id,
                UpdateUserInput {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("disable requester");
        let disabled_err = stack
            .media
            .sync_import_list_with_candidates(
                &reopened_list,
                vec![movie_cand_2.clone()],
                Some(false),
            )
            .await
            .expect_err("disabled requester must fail");
        assert!(matches!(disabled_err, MonarrError::Policy(_)));
        let reopened_list = stack
            .media
            .get_import_list("plex-wl-1")
            .await
            .unwrap()
            .expect("reload plex_watchlist after disabled check");

        stack
            .auth_service
            .update_user(
                &requester.id,
                UpdateUserInput {
                    enabled: Some(true),
                    role: Some(UserRole::Viewer),
                    ..Default::default()
                },
            )
            .await
            .expect("downgrade requester to viewer");
        let viewer_err = stack
            .media
            .sync_import_list_with_candidates(
                &reopened_list,
                vec![movie_cand_2.clone()],
                Some(false),
            )
            .await
            .expect_err("viewer role must fail");
        assert!(matches!(viewer_err, MonarrError::Policy(_)));

        let unlinked_list = stack
            .media
            .upsert_import_list(ImportListUpsertRequest {
                id: Some(reopened_list.id.clone()),
                name: reopened_list.name.clone(),
                kind: reopened_list.kind.clone(),
                provider: reopened_list.provider.clone(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".to_string(),
                quality_profile: "HD-1080p".to_string(),
                root_path: String::new(),
                tags: Vec::new(),
                config_json: json!({}),
                vault_secret_key: None,
                sync_interval_secs: Some(21600),
            })
            .await
            .expect("unlink request_user_id");
        let unlinked_rep = stack
            .media
            .sync_import_list_with_candidates(
                &unlinked_list,
                vec![movie_cand_2.clone()],
                Some(false),
            )
            .await
            .expect("unlinked list with auto_add=false is a no-op");
        assert_eq!(unlinked_rep.added_count, 0);
        assert_eq!(stack.seerr.list_requests().await.unwrap().len(), 2);
        assert_no_catalog_writes_or_grabs(&stack.db).await;

        // Re-link request_user_id so live sync reaches the submitter weakref check with a current revision.
        stack
            .media
            .upsert_import_list(ImportListUpsertRequest {
                id: Some(reopened_list.id.clone()),
                name: reopened_list.name.clone(),
                kind: reopened_list.kind.clone(),
                provider: reopened_list.provider.clone(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".to_string(),
                quality_profile: "HD-1080p".to_string(),
                root_path: String::new(),
                tags: Vec::new(),
                config_json: json!({ "request_user_id": requester.id }),
                vault_secret_key: None,
                sync_interval_secs: Some(21600),
            })
            .await
            .expect("relink request_user_id");
        let relinked_list = stack
            .media
            .get_import_list("plex-wl-1")
            .await
            .unwrap()
            .expect("reload plex_watchlist after relink");

        // Dropping the concrete adapter Arc expires the weakref and fails closed on live sync.
        drop(stack.submitter);
        let weak_err = stack
            .media
            .sync_import_list_with_candidates(&relinked_list, vec![movie_cand_2], Some(false))
            .await
            .expect_err("expired submitter weakref must fail closed");
        assert!(matches!(weak_err, MonarrError::Policy(_)));
        assert_eq!(stack.seerr.list_requests().await.unwrap().len(), 2);
        assert_no_catalog_writes_or_grabs(&stack.db).await;
    }

    #[tokio::test]
    async fn watchlist_dry_run_advances_revision_and_rejects_stale_live_sync_until_reloaded() {
        let dir = TestDir::new();
        let db_path = dir.0.join("watchlist-stale-rev.db");
        let stack = open_wired_watchlist_stack(&dir.0, &db_path).await;

        let requester = stack
            .auth_service
            .create_user(CreateUserInput {
                username: "stale_rev_requester".to_string(),
                email: None,
                display_name: None,
                password: None,
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: Some(2),
                movie_quota_days: Some(7),
                tv_quota_limit: Some(2),
                tv_quota_days: Some(7),
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .expect("create requester");

        let stored_list = stack
            .media
            .upsert_import_list(ImportListUpsertRequest {
                id: Some("plex-wl-stale-rev".to_string()),
                name: "Plex Watchlist Stale Rev".to_string(),
                kind: "any".to_string(),
                provider: "plex_watchlist".to_string(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".to_string(),
                quality_profile: "HD-1080p".to_string(),
                root_path: String::new(),
                tags: Vec::new(),
                config_json: json!({ "request_user_id": requester.id }),
                vault_secret_key: None,
                sync_interval_secs: Some(21600),
            })
            .await
            .expect("persist plex_watchlist");
        let stale_list = stack
            .media
            .get_import_list(&stored_list.id)
            .await
            .unwrap()
            .expect("load stored plex_watchlist");

        let tv_cand = make_candidate(MediaKind::Tv, "tvdb", "12345");
        let dry_rep = stack
            .media
            .sync_import_list_with_candidates(&stale_list, vec![tv_cand.clone()], Some(true))
            .await
            .expect("dry-run sync");
        assert!(dry_rep.dry_run);
        let after_dry = stack
            .media
            .get_import_list(&stored_list.id)
            .await
            .unwrap()
            .expect("reload plex_watchlist after dry-run");
        assert_eq!(after_dry.updated_at, stale_list.updated_at);
        assert!(stack.seerr.list_requests().await.unwrap().is_empty());
        assert_no_catalog_writes_or_grabs(&stack.db).await;

        // Explicitly advance the persisted import list revision before testing stale live sync.
        stack
            .media
            .upsert_import_list(ImportListUpsertRequest {
                id: Some("plex-wl-stale-rev".to_string()),
                name: "Plex Watchlist Stale Rev v2".to_string(),
                kind: "any".to_string(),
                provider: "plex_watchlist".to_string(),
                enabled: true,
                enable_auto_add: false,
                search_on_add: false,
                monitor_mode: "all".to_string(),
                quality_profile: "HD-1080p".to_string(),
                root_path: String::new(),
                tags: Vec::new(),
                config_json: json!({ "request_user_id": requester.id }),
                vault_secret_key: None,
                sync_interval_secs: Some(21600),
            })
            .await
            .expect("advance plex_watchlist revision");

        let stale_err = stack
            .media
            .sync_import_list_with_candidates(&stale_list, vec![tv_cand.clone()], Some(false))
            .await
            .expect_err("stale list after dry-run must fail closed");
        assert!(matches!(stale_err, MonarrError::Policy(_)));
        assert!(
            stale_err.to_string().contains("revision changed"),
            "unexpected error: {stale_err}"
        );
        assert!(stack.seerr.list_requests().await.unwrap().is_empty());
        assert_no_catalog_writes_or_grabs(&stack.db).await;

        let fresh_list = stack
            .media
            .get_import_list(&stored_list.id)
            .await
            .unwrap()
            .expect("reload plex_watchlist after dry-run");
        let live_rep = stack
            .media
            .sync_import_list_with_candidates(&fresh_list, vec![tv_cand], Some(false))
            .await
            .expect("reloaded list must succeed on live sync");
        assert!(!live_rep.dry_run);
        assert_eq!(stack.seerr.list_requests().await.unwrap().len(), 1);
        assert_no_catalog_writes_or_grabs(&stack.db).await;
    }
}
