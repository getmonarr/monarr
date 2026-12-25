use super::*;

#[cfg(all(feature = "media-tv", feature = "bt-external", feature = "indexers"))]
mod stall_recovery;

#[cfg(feature = "media-tv")]
mod preference;
mod space;
use chrono::Utc;
use monarr_core::{BatchReviewReceipt, ReviewScopeKind};
use monarr_guardian::{
    seeding::{SeedInventory, SeedStatus},
    StoragePolicy, STORAGE_POLICY_KEY,
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    policy: StoragePolicy,
    review_digest: Option<String>,
}

// A repair can commit while the report checks retired paths on disk.
// Use a choice only if its file was already the reference in this inventory.
// Otherwise both rows must reflect the earlier snapshot until the next read.
pub(super) fn snapshot_preferences<'a>(
    files: &'a [Video],
    verified: &HashMap<String, String>,
) -> HashMap<&'a str, &'a str> {
    files
        .iter()
        .filter(|f| f.episode_reference && !f.superseded)
        .filter_map(|f| {
            let node = f.node.as_deref()?;
            (verified.get(node) == Some(&f.id)).then_some((node, f.id.as_str()))
        })
        .collect()
}

impl Video {
    fn in_scope(&self, cfg: &MonarrConfig) -> bool {
        let (enabled, dry_run, canary) = if self.kind == MediaKind::Movie {
            (
                cfg.media.movie_automation_enabled,
                cfg.media.movie_automation_dry_run,
                &cfg.media.movie_canary_item_ids,
            )
        } else {
            (
                cfg.media.tv_automation_enabled,
                cfg.media.tv_automation_dry_run,
                &cfg.media.tv_canary_item_ids,
            )
        };
        enabled
            && !dry_run
            && (canary.iter().all(|id| id.trim().is_empty())
                || canary.iter().any(|id| id.trim() == self.item))
            && cfg
                .general
                .mutation_policy()
                .ensure_allowed(self.kind, "library_storage")
                .is_ok()
    }

    fn owns_seeds(&self, seeds: &[SeedStatus]) -> bool {
        match &self.hash {
            Some(hash) => {
                !seeds.is_empty() && seeds.iter().all(|s| s.info_hash.eq_ignore_ascii_case(hash))
            }
            None => seeds.is_empty(),
        }
    }

    pub(super) fn seeds(&self, inventory: &SeedInventory) -> Vec<SeedStatus> {
        let mut statuses = self
            .hash
            .as_deref()
            .map(|h| inventory.by_hash(h))
            .unwrap_or_default();
        for row in inventory.for_identity(self.inode.0, self.inode.1) {
            if !statuses.contains(&row) {
                statuses.push(row);
            }
        }
        statuses
    }

    fn cleanup_target(&self) -> Option<&str> {
        (self.superseded
            && self.counted
            && self.monitored
            && !self.episode_reference
            && self.standalone
            && self.exact
            && self.edition.is_none()
            && self.hash.is_none())
        .then_some(self.successor.as_deref())
        .flatten()
    }

    fn search_target(&self, target: StorageResolution) -> bool {
        self.candidate(target)
            && self.monitored
            && !self.superseded
            && self.edition.is_none()
            && self.replacement.is_none()
            && !self.duplicate
            && !self
                .episode
                .as_deref()
                .is_some_and(|e| e.starts_with("S00"))
    }

    async fn disposition(
        &self,
        policy: &StoragePolicy,
        guardian: &GuardianEngine,
        seeds: &[SeedStatus],
        recycling_available: bool,
    ) -> (&'static str, String) {
        let target = policy.target_resolution;
        let status = |key, message: &str| (key, message.to_string());
        if !self.exact {
            return status(
                "review",
                "Check episode coverage or edition. No automatic removal.",
            );
        }
        if self.superseded && self.episode_reference && self.replacement.is_some() {
            return status("review", "The episode still points to this original. Keep it until the replacement is linked and verified.");
        }
        if self.superseded {
            if self.hash.is_some() && seeds.is_empty() {
                return status(
                    "review",
                    "Original torrent unavailable. Other seeders cannot be verified.",
                );
            }
            if seeds.is_empty() {
                if !self.standalone {
                    return status(
                        "review",
                        "Shared file or changed file identity. Keep the original.",
                    );
                }
                let Some(new) = self.cleanup_target() else {
                    return status("review", "No unique active replacement for this original.");
                };
                if !policy.cleanup_replaced {
                    return status(
                        "review",
                        "Cleanup of previously replaced local files is off.",
                    );
                }
                if !recycling_available {
                    return status(
                        "review",
                        "Cleanup blocked by Guardian, client access or automation settings.",
                    );
                }
                if !guardian
                    .replaced_local_eligible(&self.id, new)
                    .await
                    .unwrap_or(false)
                {
                    return status(
                        "review",
                        "Local import history or replacement safety could not be verified.",
                    );
                }
                return status("cleanup_ready","Replaced local file. Recheck both files and all clients before permanent deletion.");
            }
        }
        if self.px == 0 {
            return status("review", "Resolution unknown");
        }
        if self.px == target.px() && !self.superseded {
            return ("keep", format!("Preferred {}p copy", target.px()));
        }
        if !self.candidate(target) || !self.monitored {
            return status("keep", "Outside automatic replacement scope");
        }
        if self.replacement.is_none() && !self.search_target(target) {
            return (
                "review",
                format!("No unique matching {}p copy", target.px()),
            );
        }
        if let Some(reason) = seeds
            .iter()
            .find_map(|s| s.storage_hold(policy.permanent_delete))
        {
            return status("waiting", reason);
        }
        if self.replacement.is_some() && policy.cleanup_replaced && seeds.iter().any(|s| s.seeding)
        {
            return status(
                "waiting",
                "The original is still seeding. Local cleanup never stops an active seed.",
            );
        }
        if self.episode_reference && self.replacement.is_some() {
            return status("review", "The episode still points to this original. Keep it until the replacement is linked and verified.");
        }
        if !recycling_available {
            return status("review", "Automation unavailable. Check client access, Guardian and media automation settings.");
        }
        if !self.owns_seeds(seeds) {
            return status("review", "Missing or shared transfer ownership");
        }
        let Some(replacement) = &self.replacement else {
            return (
                "awaiting",
                format!("Keep until a matching {}p release is verified", target.px()),
            );
        };
        let Some(hash) = &self.hash else {
            if guardian
                .local_pair_eligible(&self.id, replacement)
                .await
                .unwrap_or(false)
            {
                return status(
                    "ready",
                    "Standalone copy. All clients and both files must pass final checks.",
                );
            }
            return status(
                "review",
                "Local import history or ownership is unverified. Keep the original.",
            );
        };
        if !guardian
            .storage_pair_eligible(hash, &self.id, replacement, target)
            .await
            .unwrap_or(false)
        {
            return status(
                "review",
                "Check ownership, file identity, language, profile or sidecars",
            );
        }
        status("ready","Seed goals met. Live client, streams and file integrity will be checked before removal.")
    }
}

impl MonarrRuntime {
    pub(in crate::runtime) async fn video_storage_report(
        &self,
        principal: &str,
        request: Option<Value>,
    ) -> Result<Value> {
        let saved = StoragePolicy::load(&self.db).await?;
        let change = request
            .map(|mut request| {
                // Older clients can still edit tracker rules without resetting
                // a previously configured resolution.
                if let Some(policy) = request.get_mut("policy").and_then(Value::as_object_mut) {
                    // Omitted bonus consent is always false. An older client
                    // must not silently lower an existing seeder minimum.
                    policy.entry("minimum_other_seeders").or_insert_with(|| json!(saved.minimum_other_seeders));
                    policy.entry("cleanup_replaced").or_insert_with(|| json!(saved.cleanup_replaced));
                    policy.entry("target_resolution").or_insert_with(|| json!(saved.target_resolution));
                }
                serde_json::from_value::<Change>(request)
            })
            .transpose()
            .map_err(|_| {
                MonarrError::Parse("Expected a storage policy with a target resolution of 720, 1080 or 2160 and an optional preview receipt".into())
            })?;
        let mut policy = change
            .as_ref()
            .map(|c| c.policy.clone())
            .unwrap_or_else(|| saved.clone());
        policy.validate()?;
        let mut warnings = vec![];
        let live = self.registry.is_enabled_sync(ModuleId::Guardian)
            && self.registry.is_enabled_sync(ModuleId::BtExternal);
        let mut bt_clients = 0;
        let mut qbit_clients = 0;
        let inventory = if live {
            match self.guardian.storage_seed_inventory(&policy).await {
                Ok(inv) => {
                    bt_clients = self.transfers.bt_backends().await.len();
                    qbit_clients = self.transfers.qbit_backends().await.len();
                    if bt_clients == 0 {
                        warnings.push("Connect a BitTorrent client to verify file ownership.");
                    } else if qbit_clients != 1 || bt_clients != 1 {
                        warnings.push("Automatic removal of seeding torrents requires a single qBittorrent client.");
                    }
                    inv
                }
                Err(_) => {
                    warnings.push(
                        "Transfer inventory unavailable. Seeding clearance cannot be verified.",
                    );
                    SeedInventory::default()
                }
            }
        } else {
            warnings.push("Guardian and an external torrent client must be enabled to check seeds and remove files.");
            SeedInventory::default()
        };
        let guardian_ready = self.guardian.storage_recycling_allowed(&policy);
        let local_ready = self.guardian.replaced_local_cleanup_allowed(&policy);
        if policy.cleanup_replaced && !local_ready {
            warnings.push("Guardian paused local cleanup. Check automation, dry run, withdrawal safeguards and hit-and-run enforcement.");
        }
        if policy.enabled && !guardian_ready {
            warnings.push("Guardian paused resolution changes. Check automation, dry run, withdrawal safeguards and hit-and-run enforcement.");
        }
        let cfg = self.config.read().await.clone();
        if cfg.general.lock_runtime_mutations {
            warnings.push("Runtime changes are locked.");
        }
        if !cfg.media.movie_automation_enabled || cfg.media.movie_automation_dry_run {
            warnings.push("Movie automation is disabled or in dry run.");
        }
        if !cfg.media.tv_automation_enabled || cfg.media.tv_automation_dry_run {
            warnings.push("TV automation is disabled or in dry run.");
        }
        let mut trackers = BTreeSet::new();
        for host in inventory
            .all()
            .iter()
            .map(|s| &s.tracker_domain)
            .chain(
                self.guardian
                    .config()
                    .tracker_rules
                    .iter()
                    .map(|r| &r.tracker_domain),
            )
            .chain(
                self.guardian
                    .rule_set()
                    .tracker_rules
                    .iter()
                    .map(|r| &r.tracker_domain),
            )
            .chain(policy.rules.iter().map(|r| &r.tracker_domain))
        {
            if !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            {
                trackers.insert(monarr_guardian::canonical_tracker_group(host));
            }
        }
        let target = policy.target_resolution;
        let videos = self.video_inventory(Inventory::Full, target).await?;
        let preferences =
            snapshot_preferences(&videos, &self.db.verified_episode_preferences(None).await?);
        let mut files = Vec::with_capacity(videos.len());
        let mut library = 0u64;
        let mut potential = 0u64;
        let mut ready = 0u64;
        let mut cleanup_ready = 0u64;
        let mut waiting = 0u64;
        let mut awaiting = 0u64;
        let mut off_target_count = 0;
        let mut review = ring::digest::Context::new(&ring::digest::SHA256);
        review.update(
            json!([STORAGE_POLICY_KEY, saved, policy])
                .to_string()
                .as_bytes(),
        );
        // Bind both sides of each proposed removal to the review, including
        // changes to a retained file that keeps its original catalog ID.
        let replacements: HashSet<_> = videos
            .iter()
            .flat_map(|f| {
                f.replacement
                    .as_deref()
                    .filter(|_| policy.enabled)
                    .into_iter()
                    .chain(f.successor.as_deref().filter(|_| policy.cleanup_replaced))
            })
            .collect();
        for f in &videos {
            let seeds = f.seeds(&inventory);
            let permitted = if f.superseded && f.hash.is_none() {
                local_ready
            } else {
                guardian_ready
            };
            let available = permitted
                && bt_clients > 0
                && (f.hash.is_none() || (qbit_clients == 1 && bt_clients == 1))
                && f.in_scope(&cfg);
            let (status, reason) = f
                .disposition(&policy, &self.guardian, &seeds, available)
                .await;
            let off_target = target.is_mismatch(f.px);
            if f.counted {
                library = library.saturating_add(f.bytes);
                if off_target {
                    off_target_count += 1;
                }
            }
            if f.replacement.is_some() {
                potential = potential.saturating_add(f.bytes);
            }
            match status {
                "cleanup_ready" => cleanup_ready = cleanup_ready.saturating_add(f.bytes),
                "ready" => ready = ready.saturating_add(f.bytes),
                "waiting" => waiting = waiting.saturating_add(f.bytes),
                "awaiting" => awaiting = awaiting.saturating_add(f.bytes),
                _ => {}
            }
            if change.is_some()
                && ((policy.enabled && f.candidate(target))
                    || (policy.cleanup_replaced && f.superseded)
                    || replacements.contains(f.id.as_str()))
            {
                review.update(
                    json!([
                        f.id,
                        f.path,
                        f.monitored,
                        f.item,
                        f.node,
                        f.edition,
                        f.px,
                        f.inode,
                        f.bytes,
                        f.hash,
                        f.replacement,
                        f.successor,
                        f.standalone,
                        f.episode_reference,
                        status
                    ])
                    .to_string()
                    .as_bytes(),
                );
            }
            let preferred = f.node.as_deref().and_then(|n| preferences.get(n));
            files.push(json!({"id":f.id,"episode_reference":f.episode_reference,"preferred_episode_file_id":preferred,"item_id":f.item,"title":f.title,"path":f.path,
                "episode":f.episode,"edition":f.edition,"resolution":resolution(f.px),"bytes":f.bytes,"off_target":off_target,
                "potential_bytes":if f.replacement.is_some() { f.bytes } else { 0 },
                "counted":f.counted,"monitored":f.monitored,"replacement_id":f.replacement,"superseded":f.superseded,"successor_id":f.successor,
                "age_days":f.age_days,"duplicate":f.duplicate,"status":status,"reason":reason,"seed":seeds}));
        }
        let mut report = json!({"library_bytes":library,"potential_bytes":potential,
            "ready_bytes":ready,"cleanup_ready_bytes":cleanup_ready,"waiting_bytes":waiting,"awaiting_bytes":awaiting,
            "local_cleanup_allowed":local_ready && bt_clients > 0 && !cfg.general.lock_runtime_mutations,
            "policy":policy,"off_target_count":off_target_count,"trackers":trackers,"seeds":inventory.all(),"warnings":warnings});
        report["files"] = Value::Array(files);
        report["replacement_space"] = self.replacement_space(&videos).await;
        if let Some(search) = self.guardian.tracker_discovery_report().await? {
            report["tracker_discovery"] = search;
        }
        if let Some(review) = self.guardian.archive_cleanup_report().await? {
            report["archive_review"] = review;
        }
        if let Some(change) = change {
            let digest = hex::encode(review.finish().as_ref());
            let now = Utc::now();
            let store = &self.transfers.review_store;
            let scope = ReviewScopeKind::LibraryStorage;
            if let Some(receipt) = change.review_digest {
                let _guard = self.config_patch_lock.lock().await;
                let _transition =
                    self.try_acquire_transition_read_gate("library_storage_policy")?;
                self.ensure_mutations_allowed("library_storage_policy")
                    .await?;
                let _commit = self.guardian.lock_storage_policy().await;
                if StoragePolicy::load(&self.db).await? != saved {
                    return Err(MonarrError::Policy(
                        "Storage policy changed. Preview again.".into(),
                    ));
                }
                store.validate_and_consume(
                    scope,
                    principal,
                    &receipt,
                    &digest,
                    &[],
                    &digest,
                    Utc::now(),
                )?;
                self.db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
                report["confirmed"] = json!(true);
            } else {
                let receipt = BatchReviewReceipt::from_decisions_for_principal(
                    &digest,
                    principal,
                    &[],
                    now,
                    300,
                );
                let receipt = store.issue(scope, principal, receipt, now);
                report["review_digest"] = json!(receipt.review_digest);
                report["confirmed"] = json!(false);
            }
        }
        Ok(report)
    }

    /// Poll published replacements independently from resolution searches.
    /// Held rows must not consume a whole pass. Bound both cheap reviews and
    /// the expensive full-file checks, resuming at the next candidate.
    pub(in crate::runtime) async fn video_local_cleanup_tick(&self) -> Result<()> {
        let policy = StoragePolicy::load(&self.db).await?;
        if !self.guardian.replaced_local_cleanup_allowed(&policy)
            || self.core_cancel.is_cancelled()
            || self.guardian.playback_hold().is_none_or(|check| check())
        {
            return Ok(());
        }
        self.gate(ModuleId::Guardian)?;
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("library_storage").await?;
        if self.transfers.bt_backends().await.is_empty() {
            return Ok(());
        }
        let videos = self
            .video_inventory(Inventory::Replaced, policy.target_resolution)
            .await?;
        let cfg = self.config.read().await;
        let cleanup: Vec<_> = videos
            .iter()
            .filter(|f| f.in_scope(&cfg))
            .filter_map(|f| f.cleanup_target().map(|new| (f, new)))
            .collect();
        drop(cfg);
        if cleanup.is_empty() {
            return Ok(());
        }
        let key = "library.storage.cleanup.cursor";
        let start = self.storage_offset(key, cleanup.len()).await?;
        let mut inventory = None;
        let mut attempts = 0;
        for (n, &(f, new)) in cleanup
            .iter()
            .cycle()
            .skip(start)
            .take(cleanup.len().min(32))
            .enumerate()
        {
            if self.core_cancel.is_cancelled()
                || self.guardian.playback_hold().is_none_or(|check| check())
            {
                break;
            }
            let next = (start + n + 1) % cleanup.len();
            if !self.guardian.replaced_local_eligible(&f.id, new).await? {
                if n + 1 == 32 && cleanup.len() > 32 {
                    self.db.set_kv(key, &json!(next)).await?;
                }
                continue;
            }
            let seeds = match &inventory {
                Some(s) => s,
                None => inventory.insert(self.guardian.storage_seed_inventory(&policy).await?),
            };
            self.db.set_kv(key, &json!(next)).await?;
            if !f.seeds(seeds).is_empty() {
                continue;
            }
            self.ensure_mutations_allowed_for_kind(f.kind, "library_storage_cleanup")
                .await?;
            let bin = self.config.read().await.media.ffprobe_bin.clone();
            attempts += 1;
            if self
                .guardian
                .reclaim_replaced_local(&policy, &f.id, new, Path::new(&bin))
                .await?
                || attempts == 2
            {
                break;
            }
        }
        Ok(())
    }

    /// Resolution searches retain their original cadence and opt-in.
    pub(in crate::runtime) async fn video_storage_tick(&self) -> Result<()> {
        let policy = StoragePolicy::load(&self.db).await?;
        if !policy.enabled || self.core_cancel.is_cancelled() {
            return Ok(());
        }
        self.gate(ModuleId::Guardian)?;
        self.gate(ModuleId::BtExternal)?;
        self.ensure_mutations_allowed("library_storage").await?;
        let bt_clients = self.transfers.bt_backends().await.len();
        let qbit_clients = self.transfers.qbit_backends().await.len();
        if !self.guardian.storage_recycling_allowed(&policy) || bt_clients == 0 {
            return Ok(());
        }
        let target = policy.target_resolution;
        let videos = self.video_inventory(Inventory::Full, target).await?;
        let cfg = self.config.read().await;
        let candidates: Vec<_> = videos
            .iter()
            .filter(|f| {
                (!f.superseded || f.hash.is_some())
                    && !(f.episode_reference && f.replacement.is_some())
                    && f.candidate(target)
                    && f.monitored
                    && f.in_scope(&cfg)
                    && (f.hash.is_none() || (qbit_clients == 1 && bt_clients == 1))
                    && (f.replacement.is_some() || f.search_target(target))
            })
            .collect();
        drop(cfg);
        if candidates.is_empty() {
            return Ok(());
        }
        // Avoid acquiring a second copy while the first is protected or owed
        // to a tracker. Repeat the live checks independently before any move.
        let inventory = self.guardian.storage_seed_inventory(&policy).await?;
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|f| {
                let seeds = f.seeds(&inventory);
                f.owns_seeds(&seeds)
                    && !(policy.cleanup_replaced
                        && f.replacement.is_some()
                        && seeds.iter().any(|s| s.seeding))
                    && seeds
                        .iter()
                        .all(|s| s.storage_hold(policy.permanent_delete).is_none())
            })
            .collect();
        let paired: Vec<_> = candidates
            .iter()
            .filter_map(|f| f.replacement.as_deref().map(|new| (*f, new)))
            .collect();
        if !paired.is_empty() {
            let cursor = "library.storage.recycle.cursor";
            let start = self.storage_offset(cursor, paired.len()).await?;
            for (n, &(f, new)) in paired
                .iter()
                .cycle()
                .skip(start)
                .take(paired.len().min(32))
                .enumerate()
            {
                if self.core_cancel.is_cancelled() {
                    return Ok(());
                }
                if f.hash.is_none() && !self.guardian.local_pair_eligible(&f.id, new).await? {
                    if n + 1 == 32 && paired.len() > 32 {
                        self.db.set_kv(cursor, &json!(start + n + 1)).await?;
                    }
                    continue;
                }
                self.ensure_mutations_allowed_for_kind(f.kind, "library_storage_recycle")
                    .await?;
                self.db.set_kv(cursor, &json!(start + n + 1)).await?;
                let bin = self.config.read().await.media.ffprobe_bin.clone();
                let attempt = if let Some(hash) = &f.hash {
                    self.guardian
                        .recycle_for_resolution(&policy, hash, &f.id, new, Path::new(&bin))
                        .await
                } else {
                    self.guardian
                        .recycle_local_resolution(&policy, &f.id, new, Path::new(&bin))
                        .await
                };
                if let Err(e) = attempt {
                    warn!(error=%e, target_resolution=target.px(), "Removal held. Check Guardian before retrying.");
                }
                break;
            }
        }
        let targets: Vec<_> = candidates
            .into_iter()
            .filter(|f| f.search_target(target))
            .collect();
        if !targets.is_empty() {
            self.gate(ModuleId::Indexers)?;
            let cursor = "library.storage.search.cursor";
            let start = self.storage_offset(cursor, targets.len()).await?;
            for (n, file) in targets
                .iter()
                .cycle()
                .skip(start)
                .take(targets.len().min(3))
                .enumerate()
            {
                if self.core_cancel.is_cancelled() || StoragePolicy::load(&self.db).await? != policy
                {
                    break;
                }
                self.ensure_mutations_allowed_for_kind(file.kind, "library_storage_search")
                    .await?;
                self.db.set_kv(cursor, &json!(start + n + 1)).await?;
                if self
                    .media
                    .search_resolution_replacement(&file.item, file.node.as_deref(), target)
                    .await?
                {
                    break;
                }
            }
        }
        Ok(())
    }
    async fn storage_offset(&self, key: &str, len: usize) -> Result<usize> {
        Ok(self
            .db
            .get_kv(key)
            .await?
            .and_then(|v| v.as_u64())
            .unwrap_or_default() as usize
            % len)
    }
}
