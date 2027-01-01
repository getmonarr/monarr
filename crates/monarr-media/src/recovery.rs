//! Bound the number of observations per wake. A retry is always a read of
//! current state, never another request to add the same download.
use super::*;
use futures::{stream::FuturesUnordered, StreamExt};
use monarr_db::{RecoveryLane, RecoveryOutcome, RecoveryWork, RECOVERY_BATCH};
use std::future::{poll_fn, Future};
use std::task::{Context, Poll};

/// A successful final write removes its own claim. The actor can queue that
/// reply while renewal is in flight. Give the observation one final poll
/// before discarding unfinished work on a lost lease.
pub(super) async fn observe_lease<T>(
    db: &Database,
    lease: &RecoveryWork,
    observe: impl Future<Output = T>,
    mut tick: impl FnMut(&mut Context<'_>) -> Poll<()>,
) -> Result<Option<T>> {
    tokio::pin!(observe);
    let mut lost = false;
    loop {
        tokio::select! {
            biased;
            done = &mut observe => return Ok(Some(done)),
            _ = std::future::ready(()), if lost => return Ok(None),
            _ = poll_fn(&mut tick) => lost = !db.renew_transfer_work(lease).await?,
        }
    }
}

impl MediaManager {
    pub async fn reconcile_pending_imports(
        &self,
        allowed: Option<&HashSet<MediaKind>>,
    ) -> Result<usize> {
        self.recover_transfer_work(allowed, true).await
    }

    pub(super) async fn recover_transfer_work(
        &self,
        allowed: Option<&HashSet<MediaKind>>,
        retry_now: bool,
    ) -> Result<usize> {
        self.recover_until_shutdown(allowed, retry_now, &CancellationToken::new())
            .await
    }

    pub(super) async fn recover_until_shutdown(
        &self,
        allowed: Option<&HashSet<MediaKind>>,
        retry_now: bool,
        shutdown: &CancellationToken,
    ) -> Result<usize> {
        if shutdown.is_cancelled() || allowed.is_some_and(HashSet::is_empty) {
            return Ok(0);
        }
        let cutoff = chrono::Utc::now().timestamp_millis();
        let (scoped, inventory) = tokio::join!(
            self.recover_lane(RecoveryLane::Scoped, allowed, retry_now, cutoff, shutdown),
            self.recover_lane(
                RecoveryLane::Inventory,
                allowed,
                retry_now,
                cutoff,
                shutdown
            ),
        );
        Ok(scoped? + inventory?)
    }

    async fn recover_lane(
        &self,
        lane: RecoveryLane,
        allowed: Option<&HashSet<MediaKind>>,
        mut retry_now: bool,
        cutoff: i64,
        shutdown: &CancellationToken,
    ) -> Result<usize> {
        let mut imported = 0;
        let mut page = 0;
        let mut offline = false;
        while !shutdown.is_cancelled() {
            // Only the first page can bypass backoff. A frozen due cutoff
            // prevents this sweep from following its own retries forever.
            let through = if std::mem::take(&mut retry_now) {
                i64::MAX
            } else {
                cutoff
            };
            let (work, age_ms) = self.db.transfer_work_page(Some(lane), through).await?;
            let depth = work.len();
            if depth == 0 {
                break;
            }
            page += 1;
            let mut inventory = HashMap::<String, Vec<TransferInfo>>::new();
            if lane == RecoveryLane::Inventory && !offline {
                match self.transfers.recovery_inventory().await {
                    Ok(rows) => {
                        for row in rows {
                            inventory
                                .entry(row.info_hash.to_ascii_lowercase())
                                .or_default()
                                .push(row);
                        }
                    }
                    Err(_) => {
                        // One failed snapshot is enough for this sweep. No
                        // partial inventory may authorize an import.
                        offline = true;
                        warn!("Transfer recovery is waiting for all download clients");
                    }
                }
            }
            let mut claimed = 0;
            let mut active = FuturesUnordered::new();
            let mut candidates = work.into_iter();
            loop {
                while active.len() < 4 && !shutdown.is_cancelled() {
                    let Some(candidate) = candidates.next() else {
                        break;
                    };
                    let rows = inventory
                        .get(&candidate.info_hash)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    active.push(Box::pin(
                        self.recover_candidate(candidate, rows, offline, allowed, shutdown),
                    ));
                }
                let Some(result) = active.next().await else {
                    break;
                };
                if let Some(count) = result? {
                    imported += count;
                    claimed += 1;
                }
            }
            tracing::debug!(
                ?lane,
                page,
                depth,
                claimed,
                oldest_due_ms = age_ms,
                offline,
                "transfer recovery page"
            );
            if depth < RECOVERY_BATCH || claimed == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(imported)
    }

    async fn recover_candidate(
        &self,
        candidate: RecoveryWork,
        rows: &[TransferInfo],
        offline: bool,
        allowed: Option<&HashSet<MediaKind>>,
        shutdown: &CancellationToken,
    ) -> Result<Option<usize>> {
        let mut imported = 0;
        // An ordinary completion holds this lock from its claim check
        // through its final commit. Never issue a claim inside that span.
        // Release before observation, renewal or retry bookkeeping.
        let claimed = {
            let waiting = Instant::now();
            let _completion = self.completion_lock.lock().await;
            if shutdown.is_cancelled() {
                return Ok(None);
            }
            tracing::trace!(
                wait_ms = waiting.elapsed().as_millis(),
                "transfer claim lock acquired"
            );
            self.db.claim_transfer_work(candidate).await?
        };
        let Some(mut lease) = claimed else {
            return Ok(None);
        };
        let started = std::time::Instant::now();
        if offline {
            self.db
                .defer_transfer_work(&lease, RecoveryOutcome::ClientUnavailable)
                .await?;
            return Ok(Some(0));
        }
        if lease.receipt {
            let worker = self.recovery_worker(&lease);
            match worker.recover_receipt(&lease, rows).await {
                Ok(true) => {
                    let claimed = {
                        let _completion = self.completion_lock.lock().await;
                        self.db.claim_receipted_import(&lease).await?
                    };
                    let Some(import) = claimed else {
                        return Ok(Some(0));
                    };
                    lease = import;
                }
                result => {
                    let outcome = if result.is_err() {
                        RecoveryOutcome::Failed
                    } else {
                        RecoveryOutcome::Unconfirmed
                    };
                    self.db.defer_transfer_work(&lease, outcome).await?;
                    tracing::debug!(
                        ?outcome,
                        elapsed_ms = started.elapsed().as_millis(),
                        "submission awaiting reconciliation"
                    );
                    return Ok(Some(0));
                }
            }
        }
        let worker = self.recovery_worker(&lease);
        // The catalog import future is large. Keep one copy outside the
        // renewal loop's stack frame, including in debug builds.
        let observe = Box::pin(worker.recover_target(&lease, rows, allowed));
        let mut refresh = tokio::time::interval(Duration::from_secs(25));
        refresh.tick().await;
        let result = observe_lease(&self.db, &lease, observe, |cx| {
            refresh.poll_tick(cx).map(|_| ())
        })
        .await?
        .unwrap_or_else(|| Err(MonarrError::Policy("transfer lease ended".into())));
        let outcome = match result {
            Ok((count, mut status)) => {
                imported += count;
                // Run the read-only hold fallback on the unscoped `self.db`: a terminal
                // `Seeding`/`Imported` transition deletes its own `transfer_recovery` row,
                // consuming `worker.db`'s scoped claim before control returns here.
                if matches!(status, RecoveryOutcome::InProgress)
                    && self.db.get_transfer_hold(&lease.id).await?.is_some()
                {
                    status = RecoveryOutcome::Blocked;
                }
                status
            }
            Err(e) => {
                tracing::debug!("transfer recovery held");
                match e {
                    MonarrError::Storage(_) | MonarrError::Io(_) => RecoveryOutcome::Blocked,
                    MonarrError::Network(_) | MonarrError::NotFound(_) => {
                        RecoveryOutcome::ClientUnavailable
                    }
                    _ => RecoveryOutcome::Failed,
                }
            }
        };
        tracing::debug!(?outcome,elapsed_ms=started.elapsed().as_millis(),pending_since=%lease.created_at,"transfer observation");
        self.db.defer_transfer_work(&lease, outcome).await?;
        Ok(Some(imported))
    }

    fn recovery_worker(&self, work: &RecoveryWork) -> Self {
        Self {
            db: self.db.for_recovery(work),
            ..self.clone()
        }
    }

    async fn recover_receipt(&self, work: &RecoveryWork, rows: &[TransferInfo]) -> Result<bool> {
        let attempts = self.db.torrent_attempts_for_hash(&work.info_hash).await?;
        let Some(owner) = attempts.iter().find(|a| a.job_id == work.id) else {
            return Ok(false);
        };
        // Two copies of one marker are conflicting evidence. Deliberate
        // independent owners each have their own marker.
        let marker = owner.marker();
        let mut matches = rows.iter().filter(|row| row.tags.contains(&marker));
        let Some(info) = matches.next() else {
            return Ok(false);
        };
        if matches.next().is_some()
            || !owner.matches(info)
            || (!owner.explicit_owner && rows.len() > 1 && attempts.len() == 1)
        {
            return Ok(false);
        }
        self.db.accept_torrent(&owner.job_id, info).await?;
        Ok(true)
    }

    async fn recover_target(
        &self,
        work: &RecoveryWork,
        rows: &[TransferInfo],
        allowed: Option<&HashSet<MediaKind>>,
    ) -> Result<(usize, RecoveryOutcome)> {
        let hash = &work.info_hash;
        let mut path = PathBuf::new();
        let reference = if let Some(id) = &work.attempt_id {
            let attempts = self.db.torrent_attempts_for_hash(hash).await?;
            let Some(owner) = attempts.iter().find(|a| a.job_id == *id) else {
                return Ok((0, RecoveryOutcome::Failed));
            };
            Some(owner.reference()?)
        } else {
            if self.db.usenet_job_instance(hash).await?.is_some() {
                if rows.len() > 1 {
                    return Ok((0, RecoveryOutcome::Failed));
                }
            } else {
                let [info] = rows else {
                    return Ok((0, RecoveryOutcome::ClientUnavailable));
                };
                if info.progress != 1.0
                    || !matches!(
                        info.state,
                        TransferState::Seeding | TransferState::Completed | TransferState::Paused
                    )
                {
                    return Ok((0, RecoveryOutcome::InProgress));
                }
                let Some(verified) = monarr_clients::completion_path_for_transfer(info) else {
                    return Ok((0, RecoveryOutcome::Blocked));
                };
                path = verified;
            }
            None
        };
        let outcome = self
            .process_target(hash, &path, allowed, reference.as_ref(), Some(&work.id))
            .await?;
        let recovery_outcome = if !outcome.imported.is_empty() || outcome.incomplete {
            RecoveryOutcome::Blocked
        } else {
            if !work.receipt && work.attempt_id.is_none() {
                let hash_owned = hash.clone();
                let is_unsubmitted_native = self
                    .db
                    .with_conn(move |conn| {
                        conn.query_row(
                            "SELECT EXISTS(
                                 SELECT 1 FROM usenet_jobs
                                 WHERE info_hash = ?1
                                   AND instance_id = 'usenet'
                                   AND checkpoint IS NULL
                                   AND manifest IS NULL
                             )",
                            [&hash_owned],
                            |r| r.get::<_, bool>(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))
                    })
                    .await?;
                if is_unsubmitted_native {
                    self.db.fail_unsubmitted_usenet_binding(&work.id).await?;
                    return Ok((0, RecoveryOutcome::Failed));
                }
            }
            RecoveryOutcome::InProgress
        };
        Ok((outcome.imported.len(), recovery_outcome))
    }

    /// Serialize with imports and operator changes. Take completion first so
    /// a writer queued behind a long file verification cannot stall vetoes.
    pub async fn lock_transfer_publication(&self) -> TransferPublicationGuard {
        let completion = self.completion_lock.clone().lock_owned().await;
        TransferPublicationGuard {
            epoch: Arc::clone(&self.publication_epoch),
            _visibility: self.transfer_visibility.clone().write_owned().await,
            _completion: Some(completion),
            _removing: None,
        }
    }

    /// Exclude `process_target` and visibility checks for `hashes` without
    /// waiting on an unrelated long-running completion holding `completion_lock`.
    /// Falls back to full `lock_transfer_publication()` whenever `completion_lock`
    /// is held for an unknown/non-hash operation or matches any target hash.
    pub async fn lock_transfer_removal_for_hashes(
        &self,
        hashes: &[String],
    ) -> TransferPublicationGuard {
        if let Ok(completion) = self.completion_lock.clone().try_lock_owned() {
            return TransferPublicationGuard {
                epoch: Arc::clone(&self.publication_epoch),
                _visibility: self.transfer_visibility.clone().write_owned().await,
                _completion: Some(completion),
                _removing: None,
            };
        }
        let mut norm_hashes: Vec<String> = hashes
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty())
            .collect();
        norm_hashes.sort();
        norm_hashes.dedup();
        if !norm_hashes.is_empty() {
            let unrelated_now = {
                let active = self
                    .active_completion_hash
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                matches!(active.as_deref(), Some(h) if !norm_hashes.iter().any(|t| t == h))
            };
            if unrelated_now {
                let visibility = self.transfer_visibility.clone().write_owned().await;
                let rem_guard = {
                    let mut map = self
                        .removing_hashes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    for h in &norm_hashes {
                        *map.entry(h.clone()).or_insert(0) += 1;
                    }
                    ActiveRemovalHashesGuard {
                        map: Arc::clone(&self.removing_hashes),
                        hashes: norm_hashes.clone(),
                    }
                };
                let still_unrelated = {
                    let active = self
                        .active_completion_hash
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    matches!(active.as_deref(), Some(h) if !norm_hashes.iter().any(|t| t == h))
                };
                if still_unrelated {
                    return TransferPublicationGuard {
                        epoch: Arc::clone(&self.publication_epoch),
                        _visibility: visibility,
                        _completion: None,
                        _removing: Some(rem_guard),
                    };
                }
                drop(rem_guard);
                drop(visibility);
            }
        }
        self.lock_transfer_publication().await
    }

    /// For read-only vetoes only. Imports can still update bindings, so
    /// recheck visibility before disclosure. Drop before taking publication.
    pub async fn lock_transfer_visibility(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        let guard = self.transfer_visibility.clone().read_owned().await;
        if self.completion_lock.try_lock().is_err() {
            tracing::info!("checking removal protection during media completion");
        }
        guard
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::ExternalClientsConfig;
    use monarr_core::{DeletePolicy, TransferAction, TransferBackendKind};
    use monarr_db::rusqlite::OptionalExtension;
    use std::sync::Mutex;
    use tempfile::tempdir;

    #[tokio::test]
    async fn removal_veto_can_read_during_import_but_excludes_publication() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::new(16);
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db, events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let importing = mgr.completion_lock.lock().await;
        let mut writer = Box::pin(mgr.lock_transfer_publication());
        let mut veto = Box::pin(mgr.lock_transfer_visibility());
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(writer.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(reader) = veto.as_mut().poll(&mut cx) else {
            panic!("a queued writer must not stall a read-only veto during import");
        };
        drop(importing);
        assert!(writer.as_mut().poll(&mut cx).is_pending());
        drop(reader);
        let publication = writer.await;
        let mut next = Box::pin(mgr.lock_transfer_visibility());
        assert!(next.as_mut().poll(&mut cx).is_pending());
        drop(publication);
        drop(next.await);
        Ok(())
    }

    #[tokio::test]
    async fn lock_transfer_removal_for_hashes_bypasses_unrelated_completion_only() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::new(16);
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db, events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let hash_a = vec!["hash_a".to_string()];
        let hash_b = vec!["hash_b".to_string()];

        // 1. Active completion on hash_a allows removing hash_b immediately while
        //    blocking concurrent visibility readers and marking hash_b active.
        let comp = mgr.completion_lock.lock().await;
        let active_a = ActiveCompletionHashGuard::enter(
            Arc::clone(&mgr.active_completion_hash),
            "hash_a".into(),
        );
        let rem_b = tokio::time::timeout(
            Duration::from_millis(200),
            mgr.lock_transfer_removal_for_hashes(&hash_b),
        )
        .await
        .expect("removing unrelated hash_b must not wait for hash_a completion");
        assert!(mgr.removing_hashes.lock().unwrap().contains_key("hash_b"));
        let mut vis = Box::pin(mgr.lock_transfer_visibility());
        assert!(vis.as_mut().poll(&mut cx).is_pending());

        // 2. Removing the same hash_a must block until completion finishes.
        let mut rem_a = Box::pin(mgr.lock_transfer_removal_for_hashes(&hash_a));
        assert!(rem_a.as_mut().poll(&mut cx).is_pending());
        drop(rem_b);
        assert!(!mgr.removing_hashes.lock().unwrap().contains_key("hash_b"));
        drop(
            tokio::time::timeout(Duration::from_secs(2), vis)
                .await
                .expect("vis must acquire after rem_b drops"),
        );
        drop(active_a);

        // 3. Unknown active_completion_hash (None, e.g. video_rescan) must block hash_b.
        let mut rem_b_blocked = Box::pin(mgr.lock_transfer_removal_for_hashes(&hash_b));
        assert!(rem_b_blocked.as_mut().poll(&mut cx).is_pending());
        drop(comp);
        drop(
            tokio::time::timeout(Duration::from_secs(2), rem_a)
                .await
                .expect("rem_a must acquire after comp drops"),
        );
        drop(
            tokio::time::timeout(Duration::from_secs(2), rem_b_blocked)
                .await
                .expect("rem_b_blocked must acquire after rem_a drops"),
        );
        Ok(())
    }

    struct RecoveryMockBackend {
        instance: &'static str,
        rows: Mutex<HashMap<String, TransferInfo>>,
        stall_inventory: AtomicBool,
        stall_detail: AtomicBool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl RecoveryMockBackend {
        fn new(instance: &'static str) -> Arc<Self> {
            Arc::new(Self {
                instance,
                rows: Mutex::new(HashMap::new()),
                stall_inventory: AtomicBool::new(false),
                stall_detail: AtomicBool::new(false),
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            })
        }

        fn set_transfer(&self, info: TransferInfo) {
            self.rows
                .lock()
                .unwrap()
                .insert(info.info_hash.to_ascii_lowercase(), info);
        }
    }

    #[async_trait]
    impl TransferBackend for RecoveryMockBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            self.instance
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            if self.stall_inventory.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(self.rows.lock().unwrap().values().cloned().collect())
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            if self.stall_detail.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(self
                .rows
                .lock()
                .unwrap()
                .get(&info_hash.to_ascii_lowercase())
                .cloned())
        }
        async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!("test accepts transfers via db")
        }
        async fn control_transfer(
            &self,
            _: &str,
            _: TransferAction,
            _: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn read_import_recovery_state(
        db: &Database,
        job_id: &str,
    ) -> Result<Option<(Option<String>, i64, i64)>> {
        let id = job_id.to_owned();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT last_outcome, failures, due_ms FROM transfer_recovery WHERE kind='import' AND id=?1",
                [id],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn residual_incomplete_transfer_preserves_backoff_across_repeated_missing_retries(
    ) -> Result<()> {
        let dir = tempdir()?;
        let backend = RecoveryMockBackend::new("mock-bt");
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::new(16);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                movie_root: dir.path().join("movies"),
                auto_import_on_complete: true,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );
        mgr.set_plex_handled_externally(true);

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Residual Show".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;

        let now = Utc::now();
        let mut ep_ids = Vec::new();
        for ep in 1..=2 {
            let node = CatalogNode {
                id: format!("residual-ep-{ep}"),
                catalog_item_id: item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep),
                title: format!("Episode {ep}"),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Downloading,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            };
            ep_ids.push(mgr.add_node(node).await?.id);
        }

        let download_root = dir.path().join("downloads");
        let save_dir = download_root.join("Residual.Show.S01");
        std::fs::create_dir_all(&save_dir)?;
        let e01 = save_dir.join("Residual.Show.S01E01.1080p.WEB-DL.mkv");
        let e02 = save_dir.join("Residual.Show.S01E02.1080p.WEB-DL.mkv");
        let e01_bytes = b"ep1 payload";
        let e02_bytes = b"ep2 payload";
        std::fs::write(&e01, e01_bytes)?;

        let hash = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
        let binding = TransferBinding {
            id: "residual-job-1".into(),
            info_hash: hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: ep_ids,
            indexer_id: Some("fixture".into()),
            release_title: "Residual.Show.S01.1080p.WEB-DL".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "mock-bt",
                Some("tv".into()),
                &binding,
                true,
            )
            .await?;

        let make_info = |e02_priority: TransferFilePriority| TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            name: "Residual.Show.S01.1080p.WEB-DL".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-bt".into(),
            state: TransferState::Seeding,
            is_private: true,
            category: Some("tv".into()),
            tags: vec![attempt.marker()],
            save_path: download_root.clone(),
            content_path: Some(save_dir.clone()),
            total_bytes: (e01_bytes.len() + e02_bytes.len()) as u64,
            downloaded_bytes: (e01_bytes.len() + e02_bytes.len()) as u64,
            progress: 1.0,
            files: vec![
                TransferFile {
                    index: 0,
                    path: e01.clone(),
                    size_bytes: e01_bytes.len() as u64,
                    verified_bytes: e01_bytes.len() as u64,
                    progress: 1.0,
                    ..Default::default()
                },
                TransferFile {
                    index: 1,
                    path: e02.clone(),
                    size_bytes: e02_bytes.len() as u64,
                    verified_bytes: e02_bytes.len() as u64,
                    progress: 1.0,
                    priority: e02_priority,
                },
            ],
            ..Default::default()
        };

        // Partial import: E01 imports, E02 is not yet downloaded/present.
        let initial_info = make_info(TransferFilePriority::DoNotDownload);
        backend.set_transfer(initial_info.clone());
        db.accept_torrent(&attempt.job_id, &initial_info).await?;

        // A second client never replies until explicitly released. A
        // receipt needs the full fleet but the first import has an owner.
        let slow = RecoveryMockBackend::new("offline");
        slow.stall_inventory.store(true, Ordering::SeqCst);
        mgr.transfers.register_backend(slow.clone()).await;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO transfer_recovery(kind,id,info_hash,attempt_id,created_at)
             VALUES('receipt','unknown','not-the-same-hash','unknown','now')",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
        let observer = mgr.clone();
        let sweep = tokio::spawn(async move { observer.reconcile_pending_imports(None).await });
        tokio::time::timeout(Duration::from_secs(4), async {
            slow.entered.notified().await;
            while db
                .list_media_files(Some(item.id.clone()))
                .await
                .unwrap()
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("scoped import must precede the stalled inventory reply");
        assert!(!sweep.is_finished());
        slow.release.notify_one();
        assert_eq!(sweep.await.unwrap()?, 1);
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);
        assert_eq!(
            db.bindings_for_attempt(hash, Some(&attempt.job_id)).await?[0].state,
            TransferBindingState::ReadyToImport
        );
        let (outcome1, failures1, due1) = read_import_recovery_state(&db, &attempt.job_id)
            .await?
            .expect("incomplete binding must remain queued");
        assert_eq!(outcome1.as_deref(), Some("check_files"));
        assert_eq!(failures1, 1);
        assert!(db.transfer_work(false).await?.is_empty());

        // Repeated retries while E02 is missing on disk return 0 imports,
        // keep ReadyToImport, and advance backoff instead of resetting it.
        backend.set_transfer(make_info(TransferFilePriority::Normal));
        assert_eq!(mgr.reconcile_pending_imports(None).await?, 0);
        let (outcome2, failures2, due2) = read_import_recovery_state(&db, &attempt.job_id)
            .await?
            .expect("missing residual file must remain queued");
        assert_eq!(outcome2.as_deref(), Some("check_files"));
        assert_eq!(failures2, 2);
        assert!(due2 > due1);
        assert!(db.transfer_work(false).await?.is_empty());

        assert_eq!(mgr.reconcile_pending_imports(None).await?, 0);
        let (outcome3, failures3, due3) = read_import_recovery_state(&db, &attempt.job_id)
            .await?
            .expect("missing residual file must remain queued");
        assert_eq!(outcome3.as_deref(), Some("check_files"));
        assert_eq!(failures3, 3);
        assert!(due3 > due2);
        assert!(db.transfer_work(false).await?.is_empty());
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);

        // Once E02 appears on disk, recovery imports only E02 and finalizes the row.
        std::fs::write(&e02, e02_bytes)?;
        assert_eq!(mgr.reconcile_pending_imports(None).await?, 1);
        assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);
        assert_eq!(
            db.bindings_for_attempt(hash, Some(&attempt.job_id)).await?[0].state,
            TransferBindingState::Seeding
        );
        assert!(read_import_recovery_state(&db, &attempt.job_id)
            .await?
            .is_none());

        // Finalized Seeding row stays finalized and is not requeued.
        assert_eq!(mgr.reconcile_pending_imports(None).await?, 0);
        assert!(read_import_recovery_state(&db, &attempt.job_id)
            .await?
            .is_none());
        let remaining = db.transfer_work(true).await?;
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].receipt);
        assert_eq!(
            remaining[0].id, "unknown",
            "unconfirmed receipt remains held"
        );
        Ok(())
    }

    #[tokio::test]
    async fn in_progress_transfer_preserves_waiting_outcome_without_backoff() -> Result<()> {
        let dir = tempdir()?;
        let backend = RecoveryMockBackend::new("mock-bt");
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::new(16);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                auto_import_on_complete: true,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );
        mgr.set_plex_handled_externally(true);

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Downloading Movie".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;

        let now = Utc::now();
        let hash = "bbbb1111cccc2222dddd3333eeee4444ffff5555";
        let binding = TransferBinding {
            id: "downloading-job-1".into(),
            info_hash: hash.into(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![],
            indexer_id: Some("fixture".into()),
            release_title: "Downloading.Movie.2024.1080p".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: true,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "mock-bt",
                Some("movies".into()),
                &binding,
                true,
            )
            .await?;

        let save_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&save_dir)?;
        let info = TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            name: "Downloading.Movie.2024.1080p".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-bt".into(),
            state: TransferState::Downloading,
            is_private: true,
            category: Some("movies".into()),
            tags: vec![attempt.marker()],
            save_path: save_dir,
            total_bytes: 1000,
            downloaded_bytes: 500,
            progress: 0.5,
            ..Default::default()
        };
        backend.set_transfer(info.clone());
        db.accept_torrent(&attempt.job_id, &info).await?;

        backend.stall_detail.store(true, Ordering::SeqCst);
        let observer = mgr.clone();
        let sweep = tokio::spawn(async move { observer.reconcile_pending_imports(None).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            backend.entered.notified().await;
            drop(mgr.lock_transfer_publication().await);
        })
        .await
        .expect("slow inspection does not own the publication lock");
        backend.release.notify_one();
        assert_eq!(sweep.await.unwrap()?, 0);
        let (outcome1, failures1, _) = read_import_recovery_state(&db, &attempt.job_id)
            .await?
            .expect("downloading transfer must remain queued");
        assert_eq!(outcome1.as_deref(), Some("waiting"));
        assert_eq!(failures1, 0);

        assert_eq!(mgr.reconcile_pending_imports(None).await?, 0);
        let (outcome2, failures2, _) = read_import_recovery_state(&db, &attempt.job_id)
            .await?
            .expect("downloading transfer must remain queued");
        assert_eq!(outcome2.as_deref(), Some("waiting"));
        assert_eq!(failures2, 0);
        Ok(())
    }

    #[tokio::test]
    async fn recovery_drains_1024_due_rows_once_without_timer_wakes() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::new(16);
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            TransferRouter::new(ExternalClientsConfig::default()),
            events,
        );
        db.with_conn(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE jobs(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM jobs WHERE i<1024)
             INSERT INTO transfer_recovery(kind,id,info_hash,created_at)
             SELECT 'import',printf('%05d',i),printf('%040x',i),'now' FROM jobs",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
        let started = Instant::now();
        assert_eq!(mgr.recover_transfer_work(None, false).await?, 0);
        eprintln!(
            "1024 recovery claims and deferrals in {:?}",
            started.elapsed()
        );
        let observed = db.with_conn(|conn| conn.query_row(
            "SELECT count(*) FROM transfer_recovery WHERE revision>0 AND failures=1 AND last_outcome='offline' AND lease_until_ms=0",
            [], |row| row.get::<_, i64>(0),
        ).map_err(|e| MonarrError::Database(e.to_string()))).await?;
        assert_eq!(observed, 1024);
        Ok(())
    }

    #[tokio::test]
    async fn unsubmitted_native_usenet_crash_stub_is_failed_without_spinning() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("library.db"))?;
        let events = EventBus::new(16);
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                auto_import_on_complete: true,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );
        mgr.set_plex_handled_externally(true);

        let item = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Unsubmitted Stub Movie".into(),
                year: Some(2024),
                external_id: None,
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;

        let now = Utc::now();
        let hash = "cc".repeat(20);
        let binding = TransferBinding {
            id: "nzb-stub-1".into(),
            info_hash: hash.clone(),
            catalog_item_id: item.id.clone(),
            node_ids: vec![],
            indexer_id: Some("nzb-idx".into()),
            release_title: "Unsubmitted.Stub.Movie.2024.1080p".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        // Crash between bind_usenet_intent and reserve_usenet_submission leaves
        // usenet_jobs with checkpoint IS NULL, manifest IS NULL, and an 'import' recovery row.
        db.bind_usenet_intent("usenet", &binding).await?;
        assert!(read_import_recovery_state(&db, &binding.id)
            .await?
            .is_some());

        // A slow but live producer is indistinguishable from a crash until expiry.
        assert!(db.transfer_work(true).await?.is_empty());
        assert_eq!(mgr.reconcile_pending_imports(None).await?, 0);
        assert_eq!(
            db.list_transfer_bindings_for_item(&item.id).await?[0].state,
            TransferBindingState::Snatched
        );
        db.with_conn(|conn| {
            conn.execute_batch(
                "UPDATE transfer_recovery SET lease_until_ms=0,due_ms=0 WHERE id='nzb-stub-1'",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

        assert_eq!(mgr.reconcile_pending_imports(None).await?, 0);
        assert!(read_import_recovery_state(&db, &binding.id)
            .await?
            .is_none());
        let bindings = db.list_transfer_bindings_for_item(&item.id).await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].state, TransferBindingState::Failed);
        assert!(db.transfer_work(true).await?.is_empty());
        Ok(())
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn hostile_torrent_archive_persists_blocked_hold_skips_reextract_and_clears_on_fingerprint_change(
    ) -> Result<()> {
        struct CountingHostileArchiveProcessor {
            archive_root: PathBuf,
            reject: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl TorrentArchiveProcessor for CountingHostileArchiveProcessor {
            async fn extract(
                &self,
                binding_id: &str,
                _attempt: &monarr_core::TransferAttemptRef,
                _info: &TransferInfo,
            ) -> Result<Vec<TransferFile>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.reject.load(Ordering::SeqCst) {
                    return Err(MonarrError::Policy(
                        "archive entry path traversal blocked: /tmp/secret/escape.mkv?passkey=leak123"
                            .into(),
                    ));
                }
                let out_dir = self.archive_root.join(binding_id);
                std::fs::create_dir_all(&out_dir)?;
                let mkv_path = out_dir.join("Hostile.Show.S01E01.1080p.WEB-DL-GRP.mkv");
                let payload = b"clean-replacement-episode-payload";
                std::fs::write(&mkv_path, payload)?;
                Ok(vec![TransferFile {
                    index: 0,
                    path: mkv_path,
                    size_bytes: payload.len() as u64,
                    verified_bytes: payload.len() as u64,
                    progress: 1.0,
                    priority: TransferFilePriority::Normal,
                }])
            }
        }

        let dir = tempdir()?;
        let base = dir.path().canonicalize()?;
        let db_path = base.join("hostile_archive.db");
        let dl_root = base.join("downloads");
        let save_dir = dl_root.join("hostile_torrent");
        let archive_root = dl_root.join("archive_out");
        let tv_root = base.join("tv");
        std::fs::create_dir_all(&save_dir)?;
        std::fs::create_dir_all(&archive_root)?;
        std::fs::create_dir_all(&tv_root)?;

        let zip_path = save_dir.join("Hostile.Show.S01E01.1080p.zip");
        let seed_v1 = b"PK\x03\x04hostile-traversal-zip-bytes-v1";
        std::fs::write(&zip_path, seed_v1)?;

        let reject = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let processor = Arc::new(CountingHostileArchiveProcessor {
            archive_root: archive_root.clone(),
            reject: Arc::clone(&reject),
            calls: Arc::clone(&calls),
        });

        let hash = "dd".repeat(20);
        let backend = RecoveryMockBackend::new("mock-bt");
        let build_mgr = |db: Database| -> Result<MediaManager> {
            let events = EventBus::new(16);
            let router = TransferRouter::new(ExternalClientsConfig::default());
            let mgr = MediaManager::new(
                MediaConfig {
                    tv_root: tv_root.clone(),
                    movie_root: dir.path().join("movies"),
                    torrent_archive_root: Some(archive_root.clone()),
                    auto_import_on_complete: true,
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[], db, events.clone())?,
                router,
                events,
            );
            mgr.set_plex_handled_externally(true);
            mgr.set_storage_download_roots(vec![dl_root.clone()]);
            mgr.set_storage_media_roots(vec![tv_root.clone()]);
            mgr.set_torrent_archive_processor(processor.clone());
            Ok(mgr)
        };

        let db = Database::open(&db_path)?;
        let mgr = build_mgr(db.clone())?;
        mgr.transfers.register_backend(backend.clone()).await;

        let show = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Hostile Show".into(),
                year: Some(2025),
                external_id: Some("tvdb:555111".into()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;
        let now = Utc::now();
        let ep1 = CatalogNode {
            id: "hostile-show-s01e01".into(),
            catalog_item_id: show.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_nodes_batch(std::slice::from_ref(&ep1))
            .await?;

        let binding = TransferBinding {
            id: "hostile-archive-job".into(),
            info_hash: hash.clone(),
            catalog_item_id: show.id.clone(),
            node_ids: vec![ep1.id.clone()],
            indexer_id: Some("mock-idx".into()),
            release_title: "Hostile.Show.S01E01.1080p.WEB-DL-GRP".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let attempt = db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "mock-bt",
                None,
                &binding,
                true,
            )
            .await?;

        let info = TransferInfo {
            id: hash.clone(),
            info_hash: hash.clone(),
            name: "Hostile.Show.S01E01.1080p.WEB-DL-GRP".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "mock-bt".into(),
            state: TransferState::Seeding,
            is_private: false,
            category: Some("tv".into()),
            tags: vec![attempt.marker()],
            save_path: save_dir.clone(),
            total_bytes: seed_v1.len() as u64,
            downloaded_bytes: seed_v1.len() as u64,
            progress: 1.0,
            has_metadata: Some(true),
            amount_left: Some(0),
            files: vec![TransferFile {
                index: 0,
                path: zip_path.clone(),
                size_bytes: seed_v1.len() as u64,
                verified_bytes: seed_v1.len() as u64,
                progress: 1.0,
                priority: TransferFilePriority::Normal,
            }],
            ..Default::default()
        };
        backend.set_transfer(info.clone());
        db.accept_torrent(&attempt.job_id, &info).await?;

        // Pass 1: definitive rejection transitions to Blocked ("check_files", failures == 1),
        // persists durable hold, leaves seed untouched, and creates zero library output.
        assert_eq!(mgr.reconcile_pending_imports(None).await?, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (outcome1, failures1, due1) = read_import_recovery_state(&db, &binding.id)
            .await?
            .expect("hostile archive must remain tracked in transfer_recovery");
        assert_eq!(outcome1.as_deref(), Some("check_files"));
        assert_eq!(failures1, 1);
        assert!(due1 > 0);

        let hold1 = db
            .get_transfer_hold(&binding.id)
            .await?
            .expect("durable hold must be persisted in kv_settings");
        assert_eq!(hold1["code"], "archive_hostile_traversal");
        let reason1 = hold1["reason"].as_str().unwrap().to_owned();
        assert!(!reason1.is_empty());
        assert!(!reason1.contains("/tmp/secret"));
        assert!(!reason1.contains("passkey="));
        assert!(!reason1.contains("leak123"));
        assert_eq!(std::fs::read(&zip_path)?, seed_v1.as_slice());
        assert!(db.list_media_files(Some(show.id.clone())).await?.is_empty());

        // Sonarr compat queue and transfer provenance must surface the hold visibly.
        let queue1 = mgr.sonarr_compat_queue().await?;
        let qrec1 = queue1["records"]
            .as_array()
            .and_then(|arr| arr.first())
            .expect("held archive must appear in sonarr compat queue");
        assert_eq!(qrec1["trackedDownloadStatus"], "warning");
        assert_eq!(qrec1["trackedDownloadState"], "importBlocked");
        assert_eq!(qrec1["errorMessage"], reason1);
        assert_eq!(
            qrec1["statusMessages"][0]["title"],
            "archive_hostile_traversal"
        );
        assert_eq!(qrec1["statusMessages"][0]["messages"][0], reason1);

        let prov1 = mgr
            .provenance_for_transfer(
                &hash,
                &TransferDetailView {
                    info: info.clone(),
                    ..Default::default()
                },
            )
            .await?;
        assert_eq!(prov1["trackedDownloadStatus"], "warning");
        assert_eq!(prov1["trackedDownloadState"], "importBlocked");
        assert_eq!(prov1["errorMessage"], reason1);
        assert_eq!(prov1["holds"][0]["code"], "archive_hostile_traversal");

        // Simulate daemon restart by dropping manager + SQLite handle and reopening.
        drop(mgr);
        drop(db);

        let db2 = Database::open(&db_path)?;
        let mgr2 = build_mgr(db2.clone())?;
        mgr2.transfers.register_backend(backend.clone()).await;

        // Pass 2 after restart: identical source_fingerprint skips redundant processor.extract(),
        // preserves durable hold, increments blocked failures, and NEVER reverts to "waiting".
        assert_eq!(mgr2.reconcile_pending_imports(None).await?, 0);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "unchanged held source must skip redundant re-extraction across restart"
        );
        let (outcome2, failures2, _) = read_import_recovery_state(&db2, &binding.id)
            .await?
            .expect("hostile archive must stay blocked after restart");
        assert_eq!(outcome2.as_deref(), Some("check_files"));
        assert_eq!(failures2, 2);
        let hold2 = db2
            .get_transfer_hold(&binding.id)
            .await?
            .expect("durable hold must survive restart");
        assert_eq!(hold2["code"], "archive_hostile_traversal");
        assert_eq!(hold2["reason"], reason1);
        let queue2 = mgr2.sonarr_compat_queue().await?;
        assert_eq!(
            queue2["records"][0]["trackedDownloadState"],
            "importBlocked"
        );
        assert_eq!(queue2["records"][0]["errorMessage"], reason1);

        // Pass 3: source archive changes on disk -> source_fingerprint changes -> hold clears
        // automatically and fresh extraction + import succeeds.
        let seed_v2 = b"PK\x03\x04clean-replacement-zip-bytes-v2-longer";
        std::fs::write(&zip_path, seed_v2)?;
        reject.store(false, Ordering::SeqCst);
        let mut info_v2 = info.clone();
        info_v2.total_bytes = seed_v2.len() as u64;
        info_v2.downloaded_bytes = seed_v2.len() as u64;
        info_v2.files[0].size_bytes = seed_v2.len() as u64;
        info_v2.files[0].verified_bytes = seed_v2.len() as u64;
        backend.set_transfer(info_v2);

        assert_eq!(mgr2.reconcile_pending_imports(None).await?, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(db2.get_transfer_hold(&binding.id).await?.is_none());
        assert_eq!(db2.list_media_files(Some(show.id.clone())).await?.len(), 1);
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn radarr_compat_queue_surfaces_durable_hold_and_held_binding_state() -> Result<()> {
        let dir = tempdir()?;
        let backend = RecoveryMockBackend::new("mock-bt");
        let db = Database::open(&dir.path().join("radarr_hold.db"))?;
        let events = EventBus::new(16);
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let mgr = MediaManager::new(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                auto_import_on_complete: true,
                ..Default::default()
            },
            ImportMode::Hardlink,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[], db.clone(), events.clone())?,
            router,
            events,
        );
        mgr.set_plex_handled_externally(true);

        let movie1 = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Blocked Archive Movie".into(),
                year: Some(2025),
                external_id: Some("tmdb:70001".into()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;
        let movie2 = mgr
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Held Binding Movie".into(),
                year: Some(2025),
                external_id: Some("tmdb:70002".into()),
                quality_profile: None,
                monitored: true,
                root_path: None,
            })
            .await?;

        let now = Utc::now();
        let hash1 = "e1".repeat(20);
        let hash2 = "e2".repeat(20);
        let b1 = TransferBinding {
            id: "radarr-durable-hold".into(),
            info_hash: hash1.clone(),
            catalog_item_id: movie1.id.clone(),
            node_ids: vec![],
            indexer_id: Some("idx".into()),
            release_title: "Blocked.Archive.Movie.2025.1080p".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::ReadyToImport,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let b2 = TransferBinding {
            id: "radarr-explicit-held".into(),
            info_hash: hash2.clone(),
            catalog_item_id: movie2.id.clone(),
            node_ids: vec![],
            indexer_id: Some("idx".into()),
            release_title: "Held.Binding.Movie.2025.1080p".into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Held,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        db.upsert_transfer_binding(&b1).await?;
        db.upsert_transfer_binding(&b2).await?;
        db.record_transfer_hold(
            &b1.id,
            "archive_nested_forbidden",
            "Archive rejected: nested archive is not permitted.",
            &"1".repeat(64),
        )
        .await?;

        for (h, name) in [
            (&hash1, "Blocked.Archive.Movie.2025.1080p"),
            (&hash2, "Held.Binding.Movie.2025.1080p"),
        ] {
            backend.set_transfer(TransferInfo {
                id: h.clone(),
                info_hash: h.clone(),
                name: name.into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "mock-bt".into(),
                state: TransferState::Seeding,
                category: Some("movies".into()),
                total_bytes: 1024,
                downloaded_bytes: 1024,
                progress: 1.0,
                ..Default::default()
            });
        }

        let queue = mgr.radarr_compat_queue().await?;
        let records = queue["records"].as_array().expect("radarr queue records");
        assert_eq!(records.len(), 2);

        let r1 = records
            .iter()
            .find(|r| r["downloadId"] == hash1.to_ascii_uppercase())
            .expect("durable hold movie record");
        assert_eq!(r1["trackedDownloadStatus"], "warning");
        assert_eq!(r1["trackedDownloadState"], "importBlocked");
        assert_eq!(
            r1["errorMessage"],
            "Archive rejected: nested archive is not permitted."
        );
        assert_eq!(r1["statusMessages"][0]["title"], "archive_nested_forbidden");

        let r2 = records
            .iter()
            .find(|r| r["downloadId"] == hash2.to_ascii_uppercase())
            .expect("explicit held movie record");
        assert_eq!(r2["trackedDownloadStatus"], "warning");
        assert_eq!(r2["trackedDownloadState"], "importBlocked");
        assert_eq!(r2["errorMessage"], "Import held pending operator review.");
        assert_eq!(r2["statusMessages"][0]["title"], "import_held");
        Ok(())
    }
}
