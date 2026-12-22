//! Correct the episode pointer before and independently of retirement.
//! Transfer ownership, tracker policy and both files are left intact.
use super::*;
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_secs(6 * 3600);
const BATCH: usize = 32;

impl Video {
    fn preference_pair(&self, target: StorageResolution) -> Option<(&str, &str)> {
        if self.kind != MediaKind::Tv
            || !self.episode_reference
            || self.superseded
            || !self.candidate(target)
            || !self.monitored
            || self.edition.is_some()
            || self.episode.as_deref()?.starts_with("S00")
        {
            return None;
        }
        Some((self.node.as_deref()?, self.replacement.as_deref()?))
    }
}

impl MonarrRuntime {
    pub(in crate::runtime) async fn discovery_tick(self: &Arc<Self>) -> Result<()> {
        let dir = self
            .config
            .read()
            .await
            .general
            .data_dir
            .join("archive-review");
        if !dir.join("discover.json").try_exists()? {
            return Ok(());
        }
        self.ensure_mutations_allowed_for_kind(MediaKind::Tv, "library_storage")
            .await?;
        let worker = Arc::clone(self);
        self.guardian
            .discover_archives(&dir, Arc::new(move || worker.preference_hold()))
            .await
    }

    // Only a local administrator can stage an archive and approve a
    // particular preview. The normal retention playback veto still applies.
    pub(in crate::runtime) async fn archive_tick(self: &Arc<Self>) -> Result<()> {
        let (dir, bin, ffmpeg) = {
            let cfg = self.config.read().await;
            (
                cfg.general.data_dir.join("archive-review"),
                cfg.media.ffprobe_bin.clone(),
                cfg.mediaserver.ffmpeg_bin.clone(),
            )
        };
        if !dir.join("request.json").try_exists()? {
            return Ok(());
        }
        self.ensure_mutations_allowed_for_kind(MediaKind::Tv, "library_storage")
            .await?;
        let worker = Arc::clone(self);
        let stop = Arc::new(move || {
            worker.preference_hold()
                || worker.config.try_read().map_or(true, |cfg| {
                    !cfg.media.tv_automation_enabled
                        || cfg.media.tv_automation_dry_run
                        || !cfg.media.tv_canary_item_ids.is_empty()
                })
        });
        self.guardian
            .review_archive(&dir, (Path::new(&bin), Path::new(&ffmpeg)), stop)
            .await
    }

    fn preference_hold(&self) -> bool {
        if self.core_cancel.is_cancelled()
            || self.gate(ModuleId::MediaTv).is_err()
            || self.gate(ModuleId::Guardian).is_err()
        {
            return true;
        }
        #[cfg(feature = "mediaserver")]
        if self.mediaserver.retention_stream_hold() {
            return true;
        }
        #[cfg(feature = "plex")]
        if self.gate(ModuleId::Plex).is_ok() {
            // The metadata-only pass accepts a continuously observed
            // completed direct play. Retention still requires zero readers.
            return self.plex.retention_stream_hold() && !self.plex.completed_direct_play();
        }
        self.config
            .try_read()
            .map_or(true, |cfg| cfg.effective_plex_config().enabled)
    }

    pub(in crate::runtime) async fn episode_preference_tick(
        self: &Arc<Self>,
        retry: &tokio::sync::Mutex<HashMap<(String, String), Instant>>,
    ) -> Result<()> {
        let policy = StoragePolicy::load(&self.db).await?;
        if !policy.enabled
            || !self.guardian.storage_recycling_allowed(&policy)
            || self.preference_hold()
        {
            return Ok(());
        }
        self.ensure_mutations_allowed_for_kind(MediaKind::Tv, "episode_preferences")
            .await?;
        let target = policy.target_resolution;
        let files = self.video_inventory(Inventory::Full, target).await?;
        // A held pair must not keep triggering probes or starving later
        // candidates. A changed file ID is immediately eligible for review.
        let mut held = retry.lock().await;
        held.retain(|_, until| *until > Instant::now());
        let cfg = self.config.read().await;
        let bin = cfg.media.ffprobe_bin.clone();
        let mut pairs = Vec::new();
        for f in &files {
            let Some((node, new)) = f.preference_pair(target) else {
                continue;
            };
            if f.in_scope(&cfg) && !held.contains_key(&(f.id.clone(), new.to_owned())) {
                pairs.push((
                    f.id.clone(),
                    node.to_owned(),
                    new.to_owned(),
                    f.path.clone(),
                ));
            }
        }
        drop(cfg);
        if pairs.is_empty() {
            return Ok(());
        }
        // File link count is a scheduling hint only. Recheck ownership,
        // byte revisions and the current policy for each individual pair.
        let pairs = tokio::task::spawn_blocking(move || {
            let mut ordered: Vec<_> = pairs
                .into_iter()
                .map(|(id, node, new, path)| {
                    let single = monarr_storage::StorageEngine::inspect_file(Path::new(&path))
                        .is_ok_and(|m| m.nlink == 1);
                    ((!single, id), node, new)
                })
                .collect();
            ordered.sort_unstable();
            ordered
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
        let worker = Arc::clone(self);
        let hold: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || worker.preference_hold());
        let started = Instant::now();
        let mut updated = 0;
        let mut reviewed = 0;
        for (key, node, new) in pairs.into_iter().take(BATCH) {
            if hold()
                || started.elapsed() > Duration::from_secs(240)
                || StoragePolicy::load(&self.db).await? != policy
            {
                break;
            }
            self.ensure_mutations_allowed_for_kind(MediaKind::Tv, "episode_preferences")
                .await?;
            let result = self
                .guardian
                .prefer_episode_replacement(
                    &policy,
                    &node,
                    &key.1,
                    &new,
                    Path::new(&bin),
                    Arc::clone(&hold),
                )
                .await;
            if hold() {
                break;
            }
            if !matches!(result, Ok(true)) {
                // Retry transient errors such as verification queue timeouts
                // promptly, while leaving failed evidence checks on cooldown.
                let delay = if result.is_err() {
                    Duration::from_secs(90)
                } else {
                    RETRY
                };
                held.insert((key.1, new), Instant::now() + delay);
            }
            reviewed += 1;
            match result {
                Ok(true) => updated += 1,
                Ok(false) => (),
                Err(error) => warn!(%error,"episode reference unchanged after verification error"),
            }
        }
        if reviewed > 0 {
            tracing::info!(reviewed, updated, "episode reference review completed");
        }
        Ok(())
    }
}
