//! A scoped alternate acquisition. The incumbent continues to own its
//! reservation everywhere except this search and the paired DB transaction.
use super::*;
use crate::sonarr_radarr::{verified_file, InteractiveSearchResultItem};
use monarr_core::{
    AddTransferRequest, ImportMode, ReleaseCandidate, TransferBackend, TransferBackendKind,
    TransferBinding, TransferInfo, TransferState,
};
use monarr_scoring::parse_episode_title;
use std::time::Duration;

pub(crate) const MARKER: &str = "cleanuperr_recovery_v1";

/// The runtime rechecks live client ownership, strikes and Guardian policy
/// both before fetching metainfo and after the network round trip.
#[async_trait::async_trait]
pub trait StallRecheck: Send + Sync {
    async fn allows_private_tracker(&self, host: &str) -> Result<bool>;
    async fn still_stalled(&self, source: &TransferInfo) -> Result<bool>;
}

pub(crate) struct Recovery<'a> {
    pub(crate) source: &'a TransferBinding,
    pub(crate) live: &'a TransferInfo,
    originals: &'a HashSet<String>,
    check: &'a dyn StallRecheck,
    storage_resolution: Option<StorageResolution>,
    target: &'a Target,
    claim: &'a (String, String),
}

#[derive(PartialEq, Eq)]
struct Target {
    season: i32,
    episode: Option<i32>,
    ids: Vec<String>,
    max_bytes: u64,
}

impl Target {
    fn request(&self) -> InteractiveSearchRequest {
        let pack = self.ids.len() > 1;
        InteractiveSearchRequest {
            node_id: (!pack).then(|| self.ids[0].clone()),
            season: pack.then_some(self.season),
            user_invoked: Some(false),
            ..Default::default()
        }
    }

    fn matches(&self, row: &InteractiveSearchResultItem) -> bool {
        let c = &row.candidate;
        if !row.approved
            || row.temporarily_rejected
            || !row.title_matched
            || !c.protocol.eq_ignore_ascii_case("torrent")
            || c.seeders.unwrap_or_default() == 0
            || c.size_bytes == 0
            || c.size_bytes >= self.max_bytes
            || row.quality.quality.resolution_px() != 720
            || row.target_node_ids.len() != self.ids.len()
            || !self.ids.iter().all(|id| row.target_node_ids.contains(id))
        {
            return false;
        }
        let parsed = parse_episode_title(&c.title);
        parsed.season_numbers == [self.season]
            && !parsed.is_multi_season
            && !parsed.is_partial_season
            && !parsed.is_split_episode
            && if self.ids.len() > 1 {
                parsed.full_season && parsed.episode_numbers.is_empty()
            } else {
                !parsed.full_season && parsed.episode_numbers.as_slice() == self.episode.as_slice()
            }
    }
}

fn release_key(title: &str) -> String {
    title
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

// Store no URL, passkey or title. A failed verification must not turn into
// a daily .torrent download of the same private release.
fn fetch_key(source: &TransferBinding, c: &ReleaseCandidate) -> String {
    let mut h = Sha256::new();
    h.update(source.id.as_bytes());
    h.update([0]);
    if let Some(hash) = &c.info_hash {
        h.update(hash.to_ascii_lowercase().as_bytes());
    } else {
        h.update(c.id.as_bytes());
    }
    format!("cleanuperr.fetch.v1.{}", hex::encode(h.finalize()))
}

pub(super) async fn btn_snatched(
    db: &monarr_db::Database,
    hash: Option<&str>,
    id: Option<&str>,
) -> Result<bool> {
    for host in ["broadcasthe.net", "landof.tv", "btn"] {
        if db.has_been_snatched(host, hash, id).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn changed() -> MonarrError {
    MonarrError::Policy("Cleanuperr recovery source, client or eligible episodes changed".into())
}

impl Recovery<'_> {
    pub(crate) async fn release_deferred_fetch(&self, mgr: &MediaManager) {
        mgr.release_wanted_target_cooldown(self.claim).await;
    }

    pub(crate) async fn record_fetch(
        &self,
        mgr: &MediaManager,
        c: &ReleaseCandidate,
    ) -> Result<()> {
        mgr.db
            .set_kv(&fetch_key(self.source, c), &json!(true))
            .await
    }

    pub(crate) async fn validate(
        &self,
        mgr: &MediaManager,
        item: &CatalogItem,
        ids: &[String],
    ) -> Result<()> {
        if self.source.catalog_item_id != item.id
            || self.target.ids.len() != ids.len()
            || !ids.iter().all(|id| self.target.ids.contains(id))
            || mgr.storage_resolution().await? != self.storage_resolution
            || !mgr
                .stall_targets(
                    item,
                    self.source,
                    self.originals,
                    self.storage_resolution.is_some(),
                )
                .await?
                .contains(self.target)
            || !self.check.still_stalled(self.live).await?
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) async fn prepare(
        &self,
        mgr: &MediaManager,
        backend: &dyn TransferBackend,
        binding: &TransferBinding,
        req: &mut AddTransferRequest,
    ) -> Result<()> {
        if backend.kind() != TransferBackendKind::Qbittorrent
            || backend.instance_id() != self.live.instance_id
            || binding.info_hash.eq_ignore_ascii_case(&self.live.info_hash)
        {
            return Err(changed());
        }
        super::recovery_manifest::validate_payload(
            &mgr.db,
            binding,
            req,
            self.target.max_bytes,
            self.check,
        )
        .await?;
        // Separate directory even when two trackers use identical filenames.
        // Never inherit a shared incomplete directory or category auto-move.
        let root = backend.translate_remote_to_local(&self.live.save_path)?;
        if !root.is_absolute()
            || crate::has_parent_dir_component(&root)
            || crate::is_restricted_catalog_path(&root)
            || !mgr.storage_download_roots().iter().any(|allowed| {
                allowed.is_absolute()
                    && root.starts_with(allowed)
                    && root
                        .canonicalize()
                        .ok()
                        .zip(allowed.canonicalize().ok())
                        .is_some_and(|(r, a)| r.starts_with(a))
            })
        {
            return Err(MonarrError::Policy(
                "Unverified recovery download root".into(),
            ));
        }
        let destination = root.join(format!("monarr-recovery-{}", binding.id));
        if !matches!(std::fs::symlink_metadata(&destination),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
        {
            return Err(changed());
        }
        mgr.storage.ensure_public_paths(&[&root]).await?;
        req.save_path = Some(destination);
        req.auto_tmm = Some(false);
        req.use_download_path = Some(false);
        Ok(())
    }
}

impl MediaManager {
    // Do not hold a daily claim during a refill. A restart or cancellation
    // while waiting must leave the scope eligible for the next pass.
    pub(crate) async fn wait_recovery_budget(&self) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        while let Some(wait) = self.indexers.tv_backlog_ready_in().await {
            if wait.is_zero() {
                break;
            }
            if self.is_stream_deferred()
                || wait > deadline.saturating_duration_since(tokio::time::Instant::now())
            {
                return false;
            }
            tracing::info!(
                wait_ms = wait.as_millis() as u64,
                "Cleanuperr waiting for TV search capacity"
            );
            tokio::time::sleep(wait).await;
        }
        !self.is_stream_deferred()
    }

    /// One pack lookup followed by at most one episode lookup. Each scope has
    /// its own persistent daily claim, so misses rotate to the next episode.
    pub async fn recover_stalled_tv(
        &self,
        live: &TransferInfo,
        originals: &HashSet<String>,
        check: &dyn StallRecheck,
    ) -> Result<bool> {
        let guard = self.automation_guard(MediaKind::Tv);
        let Ok(cfg) = self.ensure_live_wanted_domain_allowed(MediaKind::Tv) else {
            return Ok(false);
        };
        if live.backend != TransferBackendKind::Qbittorrent
            || live.state != TransferState::Downloading
            || live.client_state.as_deref() != Some("stalledDL")
            || !(0.0..1.0).contains(&live.progress)
            || live.upload_rate_bps != 0
            || live.download_rate_bps != 0
            || live.category.as_ref() != Some(&cfg.download_category)
            || cfg.download_category.trim().is_empty()
            || self.is_stream_deferred()
            || self
                .media_cfg()
                .tv_torrent_instance
                .as_ref()
                .is_some_and(|id| id != &live.instance_id)
            || !matches!(
                self.import_mode(),
                ImportMode::Hardlink | ImportMode::HardlinkOrCopy
            )
        {
            return Ok(false);
        }
        let bindings = self
            .db
            .find_transfer_bindings_by_hash(&live.info_hash)
            .await?;
        let [source] = bindings.as_slice() else {
            return Ok(false);
        };
        let canary = normalized_canary_ids(&cfg.canary_item_ids);
        if source.grab_explanation.get(MARKER).is_some()
            || source.blocklisted
            || (!canary.is_empty() && !canary.contains(&source.catalog_item_id))
            || parse_episode_title(&source.release_title)
                .quality
                .quality
                .resolution_px()
                != 720
        {
            return Ok(false);
        }
        let Some(item) = self.db.get_catalog_item(&source.catalog_item_id).await? else {
            return Ok(false);
        };
        // Recovery verifies 720p manifests only. Do not start a 720p
        // alternate when storage automation now requires another target.
        let storage_resolution = self.storage_resolution().await?;
        if storage_resolution.is_some_and(|target| target.px() != 720) {
            return Ok(false);
        }
        let targets = self
            .stall_targets(&item, source, originals, storage_resolution.is_some())
            .await?;
        if targets.is_empty() {
            tracing::info!(job_id = %source.id, "Cleanuperr found no eligible episodes under the current profile, library and reservations");
            return Ok(false);
        }
        let turn = if self.indexers.tv_backlog_ready_in().await.is_some() {
            Some(self.tv_hunt_turn.lock().await)
        } else {
            None
        };
        for target in targets {
            let scope = WantedTarget {
                catalog_item_id: format!("cleanuperr.{}", source.id),
                node_id: target.request().node_id,
            };
            if turn.is_some() {
                // Skip cooled scopes without holding the regular backlog
                // through a refill. The atomic claim below is authoritative.
                let key = Self::wanted_cooldown_kv_key(MediaKind::Tv, true, &scope);
                let cutoff = (Utc::now() - ChronoDuration::hours(24)).to_rfc3339();
                let cooling: bool = self
                    .db
                    .with_conn(move |conn| {
                        conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM kv_settings
                         WHERE key=?1 AND updated_at>?2)",
                            params![key, cutoff],
                            |row| row.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))
                    })
                    .await?;
                if cooling {
                    continue;
                }
                if !self.wait_recovery_budget().await || !check.still_stalled(live).await? {
                    tracing::info!(job_id = %source.id, "Cleanuperr deferred TV recovery before search");
                    return Ok(false);
                }
            }
            if self.is_stream_deferred() || guard.cfg_generation != *self.cfg_watch.borrow() {
                return Ok(false);
            }
            let Some(claim) = self
                .begin_wanted_target_cooldown(MediaKind::Tv, true, &scope)
                .await?
            else {
                continue;
            };
            let report = match self
                .search_with_incumbent(
                    &item.id,
                    target.request(),
                    None,
                    IndexerSearchIntent::BacklogHunt,
                    Some(&source.id),
                )
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    self.release_wanted_target_cooldown(&claim).await;
                    return Err(e);
                }
            };
            if crate::sonarr_radarr::catalog_review::search_report_deferred_all(
                &report.queried_indexers,
                &report.errors,
                report.results.is_empty(),
            ) {
                self.release_wanted_target_cooldown(&claim).await;
                tracing::info!(job_id = %source.id, episodes = target.ids.len(), "Cleanuperr deferred search at the indexer gate");
                return Ok(false);
            }
            let mut pick = None;
            for row in report.results.iter().filter(|r| target.matches(r)) {
                if self
                    .distinct_alternate(&row.candidate, source, live)
                    .await?
                {
                    pick = Some(&row.candidate);
                    break;
                }
            }
            let mut packs = 0;
            let mut singles = 0;
            for row in &report.results {
                if row.quality.quality.resolution_px() == 720 {
                    let parsed = parse_episode_title(&row.candidate.title);
                    if parsed.full_season {
                        packs += 1;
                    } else if parsed.episode_numbers.len() == 1 {
                        singles += 1;
                    }
                }
            }
            tracing::info!(job_id = %source.id, episodes = target.ids.len(),
                season = target.season, episode = target.episode, packs_720p = packs, singles_720p = singles,
                results = report.results.len(), selected = pick.is_some(),
                "Cleanuperr searched for a 720p alternate");
            let Some(candidate) = pick else {
                if target.ids.len() > 1 {
                    continue;
                }
                return Ok(false);
            };
            let _lock = self.lock_item_dispatch(&item.id).await;
            let review = self
                .search_with_incumbent(
                    &item.id,
                    target.request(),
                    Some(candidate),
                    IndexerSearchIntent::BacklogHunt,
                    Some(&source.id),
                )
                .await?;
            let Some(row) = review.results.iter().find(|r| target.matches(r)) else {
                return Ok(false);
            };
            let Some(eval) = row.explanation() else {
                return Err(changed());
            };
            let context = Recovery {
                claim: &claim,
                source,
                live,
                originals,
                check,
                storage_resolution,
                target: &target,
            };
            Box::pin(self.grab_candidate_on_instance_guarded(
                &item.id,
                row.target_node_ids.clone(),
                candidate,
                eval,
                Some(cfg.download_category),
                None,
                Some(guard),
                Some(&context),
            ))
            .await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn distinct_alternate(
        &self,
        c: &ReleaseCandidate,
        source: &TransferBinding,
        live: &TransferInfo,
    ) -> Result<bool> {
        let key = release_key(&c.title);
        if key.is_empty()
            || key == release_key(&source.release_title)
            || key == release_key(&live.name)
        {
            return Ok(false);
        }
        let Ok(url) = url::Url::parse(&c.download_url) else {
            return Ok(false);
        };
        let Some(host) = url
            .host_str()
            .filter(|_| matches!(url.scheme(), "https" | "http"))
        else {
            return Ok(false);
        };
        let btn = monarr_core::is_immutable_btn_tracker_domain(host);
        if let Some(hash) = &c.info_hash {
            if hash.len() != 40
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                || hash.eq_ignore_ascii_case(&source.info_hash)
                || !self.db.torrent_attempts_for_hash(hash).await?.is_empty()
                || !self
                    .db
                    .find_transfer_bindings_by_hash(hash)
                    .await?
                    .is_empty()
            {
                return Ok(false);
            }
        } else if !btn || c.id.parse::<u64>().ok().is_none_or(|id| id == 0) {
            return Ok(false);
        }
        if self.db.get_kv(&fetch_key(source, c)).await?.is_some() {
            return Ok(false);
        }
        if btn || c.info_hash.is_some() {
            let id = btn.then_some(c.id.as_str());
            if btn_snatched(&self.db, c.info_hash.as_deref(), id).await? {
                return Ok(false);
            }
        }
        Ok(btn
            || !self
                .db
                .has_been_snatched(host, c.info_hash.as_deref(), Some(&c.id))
                .await?)
    }

    async fn stall_targets(
        &self,
        item: &CatalogItem,
        source: &TransferBinding,
        originals: &HashSet<String>,
        storage_enabled: bool,
    ) -> Result<Vec<Target>> {
        let none = Vec::new();
        if item.kind != MediaKind::Tv
            || !item_is_active_monitored(item)
            || storage::protected(&item.metadata_json)
            || self.is_stream_deferred()
            || !self.failed_search_root_available(item).await
            || (Self::youtube_series(item) && self.media_cfg().youtube_tv_auto_download)
            || self
                .db
                .tv_acquisition_blocked(&item.id, &source.node_ids)
                .await?
        {
            return Ok(none);
        }
        let Some(held) = self.db.stall_recovery_reserved_nodes(source).await? else {
            return Ok(none);
        };
        let profile = self
            .search_quality_profile(MediaKind::Tv, &item.quality_profile)
            .await?;
        let parsed = parse_episode_title(&source.release_title);
        let [season] = parsed.season_numbers.as_slice() else {
            return Ok(none);
        };
        let season = *season;
        if season <= 0
            || parsed.is_partial_season
            || parsed.is_multi_season
            || parsed.is_split_episode
            || item
                .metadata_json
                .get("requested_seasons")
                .is_some_and(|v| {
                    !v.as_array()
                        .is_some_and(|a| a.iter().any(|x| x.as_i64() == Some(i64::from(season))))
                })
        {
            return Ok(none);
        }
        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let season_nodes: Vec<_> = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Season && n.index_number == Some(season))
            .collect();
        if season_nodes.len() > 1
            || season_nodes.iter().any(|n| {
                !n.monitored
                    || n.status == NodeStatus::Unmonitored
                    || storage::protected(&n.domain_meta)
            })
        {
            return Ok(none);
        }
        let mut episodes: Vec<_> = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode && n.index_number == Some(season))
            .collect();
        episodes.sort_by_key(|n| n.secondary_index);
        if episodes
            .windows(2)
            .any(|w| w[0].secondary_index == w[1].secondary_index)
            || !source
                .node_ids
                .iter()
                .all(|id| episodes.iter().any(|e| &e.id == id))
        {
            return Ok(none);
        }
        let mut versions = self.storage_versions(item, &source.node_ids).await?;
        if versions
            .iter()
            .any(|v| v.detail.as_ref().is_some_and(|d| d.node_ids.is_empty()))
        {
            let other = self
                .db
                .recovery_other_season_files(&item.id, season)
                .await?;
            versions.retain(|v| {
                !(v.detail.as_ref().is_some_and(|d| d.node_ids.is_empty())
                    && other.contains(&v.file.id)
                    && verified_file(&v.file))
            });
        }
        let mut singles = Vec::new();
        for ep in &episodes {
            if !source.node_ids.contains(&ep.id)
                || held.contains(&ep.id)
                || !ep.monitored
                || storage::protected(&ep.domain_meta)
                || ep.secondary_index.is_none_or(|e| e <= 0)
                || ep.air_or_release_at.is_none_or(|t| t > Utc::now())
                || ep
                    .parent_node_id
                    .as_ref()
                    .is_some_and(|p| !season_nodes.iter().any(|s| &s.id == p))
            {
                continue;
            }
            let existing: Vec<_> = versions
                .iter()
                .filter(|v| {
                    v.detail
                        .as_ref()
                        .is_none_or(|d| d.node_ids.is_empty() || d.node_ids.contains(&ep.id))
                })
                .collect();
            let max_bytes = match existing.as_slice() {
                [] if matches!(
                    ep.status,
                    NodeStatus::Wanted
                        | NodeStatus::Missing
                        | NodeStatus::Snatched
                        | NodeStatus::Downloading
                ) =>
                {
                    u64::MAX
                }
                [v] if matches!(ep.status, NodeStatus::Available | NodeStatus::Upgradeable)
                    && profile.upgrade_allowed
                    && profile.last_allowed_quality().resolution_px() == 720
                    && v.px > 720
                    && (!storage_enabled || originals.contains(&v.file.id))
                    && v.detail.as_ref().is_some_and(|d| {
                        d.node_ids.as_slice() == std::slice::from_ref(&ep.id) && d.edition.is_none()
                    })
                    && v.file.path.starts_with(&item.root_path)
                    && !crate::is_restricted_catalog_path(&v.file.path)
                    && !crate::has_parent_dir_component(&v.file.path)
                    && verified_file(&v.file) =>
                {
                    v.file.size_bytes
                }
                _ => continue,
            };
            singles.push(Target {
                season,
                episode: ep.secondary_index,
                ids: vec![ep.id.clone()],
                max_bytes,
            });
        }
        if parsed.full_season
            && !season_nodes.is_empty()
            && singles.len() > 1
            && singles.len() == episodes.len()
        {
            let max_bytes = singles
                .iter()
                .fold(0u64, |n, t| n.saturating_add(t.max_bytes));
            let ids = singles.iter().map(|t| t.ids[0].clone()).collect();
            singles.insert(
                0,
                Target {
                    season,
                    episode: None,
                    ids,
                    max_bytes,
                },
            );
        }
        Ok(singles)
    }
}
