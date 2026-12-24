use super::*;
use monarr_core::{
    config::ExternalClientsConfig, DeletePolicy, TransferAction, TransferBackendKind,
};
use std::{fs, sync::Mutex};
use tokio::sync::{broadcast::error::TryRecvError, Barrier, Notify};

const HASH: &str = "cafe1234deadbeefcafe1234deadbeefcafe1234";
const TITLE: &str = "Arrival.2016.2160p.UHD.BluRay.REMUX-GRP";
/// No client holds this hash. Its lookup marks the end of an event batch.
const SENTINEL: &str = "feedfacefeedfacefeedfacefeedfacefeedface";

struct CountedClient {
    instance: &'static str,
    file: PathBuf,
    row: Mutex<Option<TransferInfo>>,
    adds: AtomicUsize,
    dispatch: Barrier,
    reject: std::sync::atomic::AtomicBool,
    offline: std::sync::atomic::AtomicBool,
    pause_after_accept: std::sync::atomic::AtomicBool,
    sentinel_reads: Notify,
    /// Holds the next owner lookup of `HASH` until the test resumes it.
    hold_inspection: std::sync::atomic::AtomicBool,
    inspecting: Notify,
    resume_inspection: Notify,
    /// Holds the next inventory listing until the test resumes it.
    hold_listing: std::sync::atomic::AtomicBool,
    listing: Notify,
    resume_listing: Notify,
}

impl CountedClient {
    fn new(root: &Path, instance: &'static str, bytes: &[u8]) -> Result<Arc<Self>> {
        let directory = root.join(instance);
        fs::create_dir(&directory)?;
        let file = directory.join(format!("{TITLE}.mkv"));
        fs::write(&file, bytes)?;
        Ok(Arc::new(Self {
            instance,
            file,
            row: Mutex::new(None),
            adds: AtomicUsize::new(0),
            dispatch: Barrier::new(2),
            reject: false.into(),
            offline: false.into(),
            pause_after_accept: false.into(),
            sentinel_reads: Notify::new(),
            hold_inspection: false.into(),
            inspecting: Notify::new(),
            resume_inspection: Notify::new(),
            hold_listing: false.into(),
            listing: Notify::new(),
            resume_listing: Notify::new(),
        }))
    }

    fn show(&self, tags: Vec<String>) -> Result<TransferInfo> {
        let size = self.file.metadata()?.len();
        let info = TransferInfo {
            id: HASH.into(),
            info_hash: HASH.into(),
            name: TITLE.into(),
            backend: self.kind(),
            instance_id: self.instance.into(),
            state: TransferState::Seeding,
            is_private: true,
            category: Some("movies".into()),
            tags,
            save_path: self.file.parent().unwrap().to_owned(),
            content_path: Some(self.file.clone()),
            total_bytes: size,
            downloaded_bytes: size,
            progress: 1.0,
            files: vec![TransferFile {
                path: self.file.clone(),
                size_bytes: size,
                verified_bytes: size,
                progress: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        *self.row.lock().unwrap() = Some(info.clone());
        Ok(info)
    }

    fn hide(&self) {
        *self.row.lock().unwrap() = None;
    }
}

#[async_trait]
impl TransferBackend for CountedClient {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }
    fn name(&self) -> &str {
        self.instance
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        if self.hold_listing.swap(false, Ordering::SeqCst) {
            self.listing.notify_one();
            self.resume_listing.notified().await;
        }
        Ok(self.row.lock().unwrap().iter().cloned().collect())
    }
    async fn removal_inventory(&self, _: bool) -> Result<Vec<TransferInfo>> {
        if self.offline.load(Ordering::SeqCst) {
            return Err(MonarrError::Network("fresh read unavailable".into()));
        }
        self.list_transfers().await
    }
    async fn get_transfer(&self, hash: &str) -> Result<Option<TransferInfo>> {
        if hash.eq_ignore_ascii_case(SENTINEL) {
            self.sentinel_reads.notify_one();
        }
        // One shot. Later lookups, including the sweep's own, pass through.
        if hash.eq_ignore_ascii_case(HASH) && self.hold_inspection.swap(false, Ordering::SeqCst) {
            self.inspecting.notify_one();
            self.resume_inspection.notified().await;
        }
        Ok(self
            .row
            .lock()
            .unwrap()
            .as_ref()
            .filter(|row| row.info_hash.eq_ignore_ascii_case(hash))
            .cloned())
    }
    async fn add_bound_transfer(
        &self,
        req: AddTransferRequest,
    ) -> std::result::Result<TransferInfo, monarr_core::traits::TransferSubmissionError> {
        use monarr_core::traits::TransferSubmissionError;
        if self.reject.swap(false, Ordering::SeqCst) {
            return Err(TransferSubmissionError::Rejected(MonarrError::Policy(
                "refused test request".into(),
            )));
        }
        self.add_transfer(req)
            .await
            .map_err(TransferSubmissionError::Unknown)
    }
    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        assert_eq!(
            self.adds.fetch_add(1, Ordering::SeqCst),
            0,
            "duplicate dispatch"
        );
        assert_eq!(req.category.as_deref(), Some("movies"));
        // Both preflight reads see an empty queue. Only the durable reservation
        // can stop the second grab while the first request is still in flight.
        self.dispatch.wait().await;
        self.dispatch.wait().await;
        self.show(req.tags)?;
        if self.pause_after_accept.load(Ordering::SeqCst) {
            self.dispatch.wait().await;
            std::future::pending::<()>().await;
        }
        Err(MonarrError::Network("reply lost after acceptance".into()))
    }
    async fn control_transfer(&self, _: &str, _: TransferAction, _: DeletePolicy) -> Result<()> {
        panic!("receipt recovery must leave both clients untouched")
    }
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

async fn open_manager(root: &Path, clients: [&Arc<CountedClient>; 2]) -> Result<MediaManager> {
    let db = Database::open(&root.join("library.db"))?;
    let events = EventBus::new(64);
    let router = TransferRouter::new(ExternalClientsConfig::default());
    for client in clients {
        router.register_backend(client.clone()).await;
    }
    let manager = MediaManager::new(
        MediaConfig {
            movie_root: root.join("movies"),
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
    manager.set_plex_handled_externally(true);
    Ok(manager)
}

async fn import_after_lag(manager: &MediaManager, source: &Path) -> String {
    let rx = manager.events.subscribe();
    let mut witness = manager.events.subscribe();
    manager.events.publish(MonarrEvent::TransferCompleted {
        info_hash: HASH.into(),
        name: TITLE.into(),
        backend: TransferBackendKind::Qbittorrent,
        save_path: source.to_owned(),
        at: Utc::now(),
    });
    for _ in 0..64 {
        manager.events.publish(MonarrEvent::IndexerRssPolled {
            indexer_id: "fixture".into(),
            new_items: 0,
        });
    }
    assert!(matches!(witness.try_recv(), Err(TryRecvError::Lagged(1))));
    // Pass the equally lagged receiver to the real subscriber. No second
    // completion is published. Recovery must come from its reconciliation tick.
    let mut imported = manager.events.subscribe();
    let cancel = CancellationToken::new();
    let guard = SharedLoopGuard::new(Arc::clone(&manager.active_shared_loops));
    let subscriber = manager.run_shared_event_loop(cancel.clone(), rx, guard, false);
    let watch = async {
        loop {
            if let MonarrEvent::FileImported {
                source_path,
                media_file_id,
                ..
            } = imported.recv().await.unwrap()
            {
                assert_eq!(source_path, source);
                cancel.cancel();
                return media_file_id.unwrap();
            }
        }
    };
    let ((), id) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(subscriber, watch)
    })
    .await
    .expect("lost completion was not reconciled");
    assert_eq!(manager.active_shared_loop_count(), 0);
    id
}

/// Deliver a batch through the real shared subscriber and return the media
/// file IDs it published. The subscriber handles events in order. A trailing
/// completion for an unknown hash reaches the client lookup only after every
/// earlier event has finished, so no sleep or scheduler timing is involved.
async fn deliver(
    manager: &MediaManager,
    owner: &CountedClient,
    batch: &[MonarrEvent],
) -> Vec<String> {
    let mut published = manager.events.subscribe();
    let rx = manager.events.subscribe();
    for event in batch {
        manager.events.publish(event.clone());
    }
    manager.events.publish(MonarrEvent::TransferCompleted {
        info_hash: SENTINEL.into(),
        name: "sentinel".into(),
        backend: TransferBackendKind::Qbittorrent,
        save_path: PathBuf::new(),
        at: Utc::now(),
    });
    let cancel = CancellationToken::new();
    let guard = SharedLoopGuard::new(Arc::clone(&manager.active_shared_loops));
    let subscriber = manager.run_shared_event_loop(cancel.clone(), rx, guard, false);
    let ((), ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(subscriber, async {
            owner.sentinel_reads.notified().await;
            cancel.cancel();
        })
    })
    .await
    .expect("subscriber did not reach the end of the batch");
    assert_eq!(manager.active_shared_loop_count(), 0);
    let mut imported = Vec::new();
    loop {
        match published.try_recv() {
            Ok(MonarrEvent::FileImported {
                source_path,
                media_file_id,
                ..
            }) => {
                assert_eq!(source_path, owner.file);
                imported.push(media_file_id.expect("publication without a catalog file"));
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => return imported,
            Err(error) => panic!("publication witness missed events: {error:?}"),
        }
    }
}

/// Catalog files, mapped slots, grab history, due effects and payload links.
async fn publication_counts(
    db: &Database,
    item: &str,
    owner: &CountedClient,
) -> Result<[usize; 5]> {
    Ok([
        db.list_media_files_including_superseded(None).await?.len(),
        db.list_transfer_file_bindings_by_hash(HASH)
            .await?
            .iter()
            .filter(|slot| slot.media_file_id.is_some())
            .count(),
        db.list_grab_history_for_item(item).await?.len(),
        db.due_import_effects().await?.len(),
        StorageEngine::inspect_file(&owner.file)?.nlink as usize,
    ])
}

fn movie_release(owner: &CountedClient) -> Result<ReleaseCandidate> {
    let release = ReleaseCandidate {
        id: "release".into(),
        indexer_id: "fixture".into(),
        indexer_name: "Fixture".into(),
        title: TITLE.into(),
        download_url: format!("magnet:?xt=urn:btih:{HASH}"),
        info_hash: Some(HASH.into()),
        size_bytes: owner.file.metadata()?.len(),
        seeders: Some(10),
        leechers: Some(1),
        is_freeleech: false,
        download_volume_factor: 1.0,
        upload_volume_factor: 1.0,
        published_at: None,
        categories: vec![2045],
        imdb_id: Some("tt2543164".into()),
        tmdb_id: None,
        tvdb_id: None,
        protocol: "torrent".into(),
        extra: BTreeMap::new(),
    };
    Ok(release)
}

#[tokio::test]
async fn concurrent_grabs_recover_one_owner_after_lost_reply_and_broadcast_lag() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let grab = || {
        manager.grab_candidate_for_item(
            &item.id,
            Vec::new(),
            &release,
            &eval,
            Some("movies".into()),
        )
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(grab(), async {
            owner.dispatch.wait().await;
            let result = grab().await;
            owner.dispatch.wait().await;
            result
        })
    })
    .await
    .expect("concurrent grab stalled");
    assert!(matches!(first, Err(MonarrError::Network(_))));
    assert!(matches!(second, Err(MonarrError::Policy(_))));
    let attempt = manager.db.torrent_attempt(HASH).await?.unwrap();
    assert_eq!(attempt.instance_id, owner.instance);
    assert!(attempt.remote_id.is_none());
    let accepted = owner.get_transfer(HASH).await?.unwrap();
    assert!(accepted.tags.contains(&attempt.marker()));
    drop(manager);

    // Reverse registration order on restart. Even a copied marker on a
    // same-hash sibling is insufficient to recover an unconfirmed receipt.
    let manager = open_manager(dir.path(), [&sibling, &owner]).await?;
    let db = &manager.db;
    owner.hide();
    let other = sibling.show(accepted.tags.clone())?;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    owner.show(accepted.tags.clone())?;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    sibling.hide();
    owner.show(vec!["monarr-stale-attempt".into()])?;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(db.find_transfer_bindings_by_hash(HASH).await?.is_empty());
    assert!(db.list_grab_history_for_item(&item.id).await?.is_empty());
    assert!(db.list_media_files(None).await?.is_empty());
    assert_eq!(db.pending_torrent_attempts().await?.len(), 1);

    owner.show(accepted.tags.clone())?;
    // A dashboard hit must not be trusted if fresh confirmation failed.
    for backend in [&owner, &sibling] {
        backend.offline.store(true, Ordering::SeqCst);
        assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
        assert!(db.list_grab_history_for_item(&item.id).await?.is_empty());
        backend.offline.store(false, Ordering::SeqCst);
    }
    let media_id = import_after_lag(&manager, &owner.file).await;
    assert!(db.pending_torrent_attempts().await?.is_empty());
    assert_eq!(
        db.torrent_attempt(HASH)
            .await?
            .unwrap()
            .remote_id
            .as_deref(),
        Some(HASH)
    );
    sibling.show(other.tags.clone())?;
    assert!(db.accept_torrent(&attempt.job_id, &other).await.is_err());
    db.accept_torrent(&attempt.job_id, &accepted).await?;
    assert!(manager
        .process_completed_transfer(HASH, &sibling.file)
        .await?
        .is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    let bindings = db.find_transfer_bindings_by_hash(HASH).await?;
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].id, attempt.job_id);
    assert_eq!(bindings[0].state, TransferBindingState::Seeding);
    assert!(bindings[0].hnr_protected);
    let history = db.list_grab_history_for_item(&item.id).await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, attempt.job_id);
    let files = db.list_media_files_including_superseded(None).await?;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].id, media_id);
    assert_eq!(fs::read(&files[0].path)?, b"owner video");
    let slots = db.list_transfer_file_bindings_by_hash(HASH).await?;
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].media_file_id.as_ref(), Some(&media_id));
    assert_eq!(StorageEngine::inspect_file(&owner.file)?.nlink, 2);
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn scoped_grabs_recover_two_independent_owners_and_ignore_stale_readd() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let a = CountedClient::new(dir.path(), "alpha", b"alpha movie")?;
    let b = CountedClient::new(dir.path(), "beta", b"beta movie!")?;
    let manager = open_manager(dir.path(), [&a, &b]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&a)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let mut saved_a = None;
    for client in [&a, &b] {
        let op = manager.grab_candidate_on_instance(
            &item.id,
            vec![],
            &release,
            &eval,
            Some("movies".into()),
            Some(client.instance),
        );
        let (res, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(op, async {
                client.dispatch.wait().await;
                client.dispatch.wait().await;
            })
        })
        .await
        .expect("scoped dispatch stalled");
        assert!(matches!(res, Err(MonarrError::Network(_))), "{res:?}");
        // Hide client `a` from live cross-client dedup while client `b` grabs
        // (CLI-04 forbids duplicate live hashes across active BT clients), then
        // restore it before restart recovery so both owners reconcile.
        if client.instance == a.instance {
            saved_a = a.row.lock().unwrap().take();
        }
    }
    *a.row.lock().unwrap() = saved_a;
    assert_eq!(manager.db.pending_torrent_attempts().await?.len(), 2);
    drop(manager);
    let manager = open_manager(dir.path(), [&b, &a]).await?;
    let db = &manager.db;
    assert!(manager
        .process_completed_transfer(HASH, &a.file)
        .await
        .is_err());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 2);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    let owners = db.torrent_attempts_for_hash(HASH).await?;
    assert_eq!(owners.len(), 2);
    for (owner, client) in owners.iter().zip([&a, &b]) {
        assert_eq!(owner.instance_id, client.instance);
        assert_eq!(client.adds.load(Ordering::SeqCst), 1);
        let slots = db.target_slots(HASH, Some(&owner.job_id)).await?;
        assert_eq!(slots.len(), 1);
        let path = client.file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(slots[0].ino, Some(path.ino()));
            assert_eq!(path.nlink(), 2);
        }
        assert!(slots[0].media_file_id.is_some());
    }
    let old = owners[0].reference()?;
    db.confirm_torrent_removal(&old).await?;
    a.hide();
    let mut replacement = db
        .bindings_for_attempt(HASH, Some(&owners[1].job_id))
        .await?
        .remove(0);
    replacement.id = Uuid::new_v4().to_string();
    let next = db
        .reserve_torrent_target(a.kind(), a.instance, None, &replacement, true)
        .await?;
    fs::remove_file(&a.file)?;
    fs::write(&a.file, b"replacement")?;
    let updated = a.show(vec![next.marker()])?;
    db.accept_torrent(&next.job_id, &updated).await?;
    b.show(vec!["monarr-foreign".into()])?;
    assert!(manager
        .complete_transfer_attempt(&owners[1].reference()?)
        .await
        .is_err());
    b.show(vec![owners[1].marker()])?;
    assert_eq!(next.generation, 2);
    assert!(manager.complete_transfer_attempt(&old).await.is_err());
    assert!(db.target_slots(HASH, Some(&next.job_id)).await?.is_empty());
    assert_eq!(
        manager
            .complete_transfer_attempt(&next.reference()?)
            .await?
            .len(),
        1
    );
    drop(manager);
    let manager = open_manager(dir.path(), [&a, &b]).await?;
    let db = &manager.db;
    assert!(manager
        .complete_transfer_attempt(&next.reference()?)
        .await?
        .is_empty());
    let new_slot = db.target_slots(HASH, Some(&next.job_id)).await?.remove(0);
    assert!(new_slot.media_file_id.is_some());
    assert_ne!(
        new_slot.ino,
        db.target_slots(HASH, Some(&owners[1].job_id)).await?[0].ino
    );
    assert_eq!(StorageEngine::inspect_file(&a.file)?.nlink, 2);
    assert_eq!(db.list_grab_history_for_item(&item.id).await?.len(), 3);
    assert_eq!(b.adds.load(Ordering::SeqCst), 1);

    let effects_before = db.due_import_effects().await?;
    let files_before = db.list_media_files_including_superseded(None).await?.len();
    let old_slots_before = db.target_slots(HASH, Some(&owners[0].job_id)).await?.len();
    let sibling_slot_before = db
        .target_slots(HASH, Some(&owners[1].job_id))
        .await?
        .remove(0);

    // Replaying the first ended attempt after second-generation publication
    // and reopen must fail under the active-attempt contract with zero side effects.
    let stale = manager.complete_transfer_attempt(&old).await;
    assert!(
        matches!(stale, Err(MonarrError::Policy(_))),
        "ended first attempt must not replay: {stale:?}"
    );
    assert_eq!(db.due_import_effects().await?, effects_before);
    assert_eq!(
        db.list_media_files_including_superseded(None).await?.len(),
        files_before
    );
    assert_eq!(db.list_grab_history_for_item(&item.id).await?.len(), 3);
    assert_eq!(
        db.target_slots(HASH, Some(&owners[0].job_id)).await?.len(),
        old_slots_before
    );
    let next_slots = db.target_slots(HASH, Some(&next.job_id)).await?;
    assert_eq!(next_slots.len(), 1);
    assert_eq!(next_slots[0].media_file_id, new_slot.media_file_id);
    assert_eq!(next_slots[0].ino, new_slot.ino);
    let sibling_slots = db.target_slots(HASH, Some(&owners[1].job_id)).await?;
    assert_eq!(sibling_slots.len(), 1);
    assert_eq!(
        sibling_slots[0].media_file_id,
        sibling_slot_before.media_file_id
    );
    assert_eq!(sibling_slots[0].ino, sibling_slot_before.ino);
    let active_owners = db.torrent_attempts_for_hash(HASH).await?;
    assert_eq!(active_owners.len(), 2);
    assert_eq!(active_owners[0].job_id, next.job_id);
    assert_eq!(active_owners[0].instance_id, a.instance);
    assert_eq!(active_owners[0].generation, 2);
    assert_eq!(active_owners[1].job_id, owners[1].job_id);
    assert_eq!(active_owners[1].instance_id, b.instance);
    assert_eq!(active_owners[1].generation, 1);
    assert_eq!(StorageEngine::inspect_file(&a.file)?.nlink, 2);
    assert_eq!(StorageEngine::inspect_file(&b.file)?.nlink, 2);
    assert_eq!(fs::read(&a.file)?, b"replacement");
    assert_eq!(fs::read(&b.file)?, b"beta movie!");
    let next_media = db
        .verified_media_file(new_slot.media_file_id.as_deref().unwrap())
        .await?
        .unwrap();
    assert_eq!(fs::read(&next_media.path)?, b"replacement");
    let sibling_media = db
        .verified_media_file(sibling_slot_before.media_file_id.as_deref().unwrap())
        .await?
        .unwrap();
    assert_eq!(fs::read(&sibling_media.path)?, b"beta movie!");

    // Re-add again without replacing the payload. The surviving seed link
    // proves shared bytes but cannot complete a new publication target.
    let prior_id = new_slot.media_file_id.unwrap();
    let prior = db.verified_media_file(&prior_id).await?.unwrap();
    db.confirm_torrent_removal(&next.reference()?).await?;
    a.hide();
    replacement.id = Uuid::new_v4().to_string();
    let same = db
        .reserve_torrent_target(a.kind(), a.instance, None, &replacement, true)
        .await?;
    assert_eq!(same.generation, 3);
    db.accept_torrent(&same.job_id, &a.show(vec![same.marker()])?)
        .await?;
    assert!(manager
        .complete_transfer_attempt(&same.reference()?)
        .await?
        .is_empty());
    let slot = db.target_slots(HASH, Some(&same.job_id)).await?.remove(0);
    assert_eq!(slot.ino, Some(prior.ino));
    assert!(slot.media_file_id.is_none() && slot.imported_at.is_none());
    assert_eq!(
        db.bindings_for_attempt(HASH, Some(&same.job_id)).await?[0].state,
        TransferBindingState::ReadyToImport
    );
    assert_eq!(fs::read(&prior.path)?, b"replacement");
    assert_eq!(StorageEngine::inspect_file(&a.file)?.nlink, 2);

    // A same-length edit through the surviving link must invalidate the
    // previous owner's mapping, without lending it to the pending generation.
    fs::write(&a.file, b"substituted")?;
    assert!(manager
        .complete_transfer_attempt(&same.reference()?)
        .await?
        .is_empty());
    assert!(db.get_media_file(&prior_id).await?.is_none());
    assert!(db.target_slots(HASH, Some(&same.job_id)).await?[0]
        .media_file_id
        .is_none());
    assert_eq!(
        db.bindings_for_attempt(HASH, Some(&same.job_id)).await?[0].state,
        TransferBindingState::ReadyToImport
    );
    assert_eq!(fs::read(&b.file)?, b"beta movie!");
    Ok(())
}

#[tokio::test]
async fn recovery_renewal_keeps_a_committed_import_reply_queued_on_the_same_tick() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let (add, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_for_item(
                &item.id,
                vec![],
                &release,
                &eval,
                Some("movies".into())
            ),
            async {
                owner.dispatch.wait().await;
                owner.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("dispatch stalled");
    assert!(matches!(add, Err(MonarrError::Network(_))));
    let db = &manager.db;
    let job = db.pending_torrent_attempts().await?.remove(0);
    let accepted = owner.get_transfer(HASH).await?.unwrap();
    db.accept_torrent(&job.job_id, &accepted).await?;
    let reference = db.torrent_attempt(HASH).await?.unwrap().reference()?;
    let lease = db
        .claim_transfer_work(db.transfer_work(false).await?.remove(0))
        .await?
        .unwrap();
    let worker = MediaManager {
        db: db.for_recovery(&lease),
        ..manager.clone()
    };

    // Commit through the real actor. Queue the result in the poll that
    // selects renewal, so renewal sees the consumed claim before the
    // observer can collect the reply. No sleeps or scheduler luck needed.
    let (send, receive) = tokio::sync::oneshot::channel();
    let mut tick = std::pin::pin!(async {
        let result = worker.complete_transfer_attempt(&reference).await;
        assert!(send.send(result).is_ok());
    });
    let imported = tokio::time::timeout(
        Duration::from_secs(10),
        recovery::observe_lease(db, &lease, receive, |cx| {
            std::future::Future::poll(tick.as_mut(), cx)
        }),
    )
    .await
    .expect("import stalled")?
    .expect("committed import was discarded")
    .unwrap()?;
    assert_eq!(imported.len(), 1);
    assert!(!db.renew_transfer_work(&lease).await?);
    let id = imported[0].media_file_id.clone();
    assert_eq!(db.due_import_effects().await?, std::slice::from_ref(&id));
    assert!(db.load_import_event(&id).await?.is_some());
    // A genuinely unfinished observer must stop on the same lost lease.
    assert!(
        recovery::observe_lease(db, &lease, std::future::pending::<()>(), |_| {
            std::task::Poll::Ready(())
        })
        .await?
        .is_none()
    );
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_eq!(db.due_import_effects().await?, [id]);
    assert_eq!(db.list_media_files(None).await?.len(), 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn cancelled_admission_and_cancelled_receipt_recover_only_observed_effects() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let admission = SharedAdmissionController::new(
        &monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(256 * monarr_kernel::MIB)),
    );
    admission.set_simulated_rss_bytes(Some(16 * monarr_kernel::MIB));
    manager.set_admission(admission.clone());
    let occupied = admission.acquire_medium().await?;
    let grab = || {
        manager.grab_candidate_for_item(&item.id, vec![], &release, &eval, Some("movies".into()))
    };
    tokio::time::timeout(Duration::from_secs(5),async {
        tokio::select! {
            result = grab()=>panic!("queued submission dispatched: {result:?}"),
            _ = async {while admission.snapshot().medium_waiting==0 { tokio::task::yield_now().await; }}=>{}
        }
    }).await.unwrap();
    assert_eq!(admission.snapshot().medium_waiting, 0);
    drop(occupied);
    assert!(manager.db.pending_torrent_attempts().await?.is_empty());
    assert_eq!(owner.adds.load(Ordering::SeqCst), 0);
    drop(manager);
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    manager.set_admission(admission.clone());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    let grab = || {
        manager.grab_candidate_for_item(&item.id, vec![], &release, &eval, Some("movies".into()))
    };
    owner.reject.store(true, Ordering::SeqCst);
    assert!(matches!(grab().await, Err(MonarrError::Policy(_))));
    assert!(manager.db.transfer_work(true).await?.is_empty());
    let history = manager.db.list_grab_history_for_item(&item.id).await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].outcome, "failed");
    owner.pause_after_accept.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = grab()=>panic!("expected cancellation before receipt: {result:?}"),
            _ = async {for _ in 0..3 {owner.dispatch.wait().await;}}=>{}
        }
    })
    .await
    .unwrap();
    assert_eq!(admission.snapshot().medium_available, 1);
    let attempt = manager.db.pending_torrent_attempts().await?.remove(0);
    assert_eq!(attempt.generation, 2);
    drop(manager);
    let manager = open_manager(dir.path(), [&sibling, &owner]).await?;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 1);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(!manager.db.reject_torrent(&attempt.reference()?).await?);
    assert_eq!(
        manager.db.list_grab_history_for_item(&item.id).await?.len(),
        2
    );
    assert_eq!(manager.db.list_media_files(None).await?.len(), 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn foreign_import_claim_holds_both_completion_events_until_release_after_reopen() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let (add, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_for_item(
                &item.id,
                vec![],
                &release,
                &eval,
                Some("movies".into())
            ),
            async {
                owner.dispatch.wait().await;
                owner.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("dispatch stalled");
    assert!(matches!(add, Err(MonarrError::Network(_))));
    let job = manager.db.pending_torrent_attempts().await?.remove(0);
    let accepted = owner.get_transfer(HASH).await?.unwrap();
    manager.db.accept_torrent(&job.job_id, &accepted).await?;
    // Another worker claims the ready import, then this process restarts.
    let lease = manager
        .db
        .claim_transfer_work(manager.db.transfer_work(false).await?.remove(0))
        .await?
        .unwrap();
    assert!(!lease.receipt);
    assert_eq!(lease.attempt_id.as_deref(), Some(job.job_id.as_str()));
    drop(manager);

    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let db = &manager.db;
    assert!(db.transfer_work(true).await?.is_empty());
    let reference = db.torrent_attempt(HASH).await?.unwrap().reference()?;
    assert_eq!(reference.job_id, job.job_id);
    let ready = MonarrEvent::TransferAttemptReady {
        attempt: reference,
        at: Utc::now(),
    };
    let completed = MonarrEvent::TransferCompleted {
        info_hash: HASH.into(),
        name: TITLE.into(),
        backend: TransferBackendKind::Qbittorrent,
        save_path: owner.file.clone(),
        at: Utc::now(),
    };
    let before = publication_counts(db, &item.id, &owner).await?;
    assert_eq!((before[0], before[1], before[3], before[4]), (0, 0, 0, 1));
    let state = db
        .find_transfer_bindings_by_hash(HASH)
        .await?
        .remove(0)
        .state;

    // Both completion types reach an ordinary handle while the foreign claim
    // is live. Neither may install, map, record or notify anything.
    let held = deliver(&manager, &owner, &[ready.clone(), completed.clone()]).await;
    assert!(
        held.is_empty(),
        "published during a foreign claim: {held:?}"
    );
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_eq!(publication_counts(db, &item.id, &owner).await?, before);
    assert_eq!(
        db.find_transfer_bindings_by_hash(HASH)
            .await?
            .remove(0)
            .state,
        state
    );
    assert!(
        db.renew_transfer_work(&lease).await?,
        "foreign claim was taken"
    );

    // Release through the sweep's own path, then replay both types twice.
    assert!(
        db.defer_transfer_work(&lease, monarr_db::RecoveryOutcome::InProgress)
            .await?
    );
    let published = deliver(
        &manager,
        &owner,
        &[ready.clone(), completed.clone(), ready, completed],
    )
    .await;
    let [id] = published.as_slice() else {
        panic!("expected one publication after release: {published:?}");
    };
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(db.transfer_work(true).await?.is_empty());
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [1, 1, 1, 1, 2]
    );
    let files = db.list_media_files_including_superseded(None).await?;
    assert_eq!(&files[0].id, id);
    assert_eq!(fs::read(&files[0].path)?, b"owner video");
    let slots = db.list_transfer_file_bindings_by_hash(HASH).await?;
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].media_file_id.as_ref(), Some(id));
    assert_eq!(db.due_import_effects().await?, std::slice::from_ref(id));
    assert!(db.load_import_event(id).await?.is_some());
    assert_eq!(
        db.list_grab_history_for_item(&item.id).await?[0].id,
        job.job_id
    );
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

/// How long the controller watches for a sweep claim while an ordinary
/// completion is paused mid-inspection. Serialized acquisition never claims
/// inside this window, so the bound only ends the observation.
const CLAIM_WINDOW: Duration = Duration::from_secs(2);

/// Race an ordinary completion against the recovery sweep after reopen. The
/// ordinary handle takes the publication lock first and pauses inside the
/// owner lookup. The sweep then selects the same import while the test
/// watches the durable queue for its claim. Either acquisition waits for the
/// completion, or the claim wins and the ordinary handle publishes nothing.
/// Both orders end with one file, mapping, history row and effect.
async fn ordinary_completion_races_sweep(by_reference: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let (add, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_for_item(
                &item.id,
                vec![],
                &release,
                &eval,
                Some("movies".into())
            ),
            async {
                owner.dispatch.wait().await;
                owner.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("dispatch stalled");
    assert!(matches!(add, Err(MonarrError::Network(_))));
    let job = manager.db.pending_torrent_attempts().await?.remove(0);
    let accepted = owner.get_transfer(HASH).await?.unwrap();
    manager.db.accept_torrent(&job.job_id, &accepted).await?;
    drop(manager);

    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let db = &manager.db;
    assert_eq!(db.transfer_work(true).await?.len(), 1);
    let reference = db.torrent_attempt(HASH).await?.unwrap().reference()?;
    let before = publication_counts(db, &item.id, &owner).await?;
    assert_eq!((before[0], before[1], before[3], before[4]), (0, 0, 0, 1));

    owner.hold_inspection.store(true, Ordering::SeqCst);
    let sweep_may_start = Notify::new();
    let ordinary = Box::pin(async {
        if by_reference {
            manager.complete_transfer_attempt(&reference).await
        } else {
            manager.process_completed_transfer(HASH, &owner.file).await
        }
    });
    let sweep = Box::pin(async {
        sweep_may_start.notified().await;
        manager.reconcile_pending_imports(None).await
    });
    let control = async {
        owner.inspecting.notified().await;
        sweep_may_start.notify_one();
        let claim = tokio::time::timeout(CLAIM_WINDOW, async {
            while !db.transfer_work(true).await?.is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Ok::<_, MonarrError>(())
        })
        .await;
        owner.resume_inspection.notify_one();
        claim.ok().transpose().map(|value| value.is_some())
    };
    let (ordinary, swept, claimed) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(ordinary, sweep, control)
    })
    .await
    .expect("ordinary completion and recovery sweep deadlocked");
    if claimed? {
        // The sweep claimed mid-inspection. Only the claimant may publish.
        assert!(
            !ordinary.as_ref().is_ok_and(|files| !files.is_empty()),
            "ordinary handle published under the sweep's live claim: {:?}",
            ordinary.as_ref().map(Vec::len)
        );
        assert_eq!(swept?, 1);
    } else {
        // Acquisition waited for the in-flight completion to finish.
        assert_eq!(ordinary?.len(), 1);
        assert_eq!(swept?, 0);
    }
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(db.transfer_work(true).await?.is_empty());
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [1, 1, 1, 1, 2]
    );
    let files = db.list_media_files_including_superseded(None).await?;
    assert_eq!(fs::read(&files[0].path)?, b"owner video");
    assert_eq!(db.due_import_effects().await?, [files[0].id.clone()]);
    assert!(db.load_import_event(&files[0].id).await?.is_some());
    assert_eq!(
        db.list_grab_history_for_item(&item.id).await?[0].id,
        job.job_id
    );
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn attempt_completion_racing_the_sweep_publishes_once() -> Result<()> {
    ordinary_completion_races_sweep(true).await
}

#[tokio::test]
async fn hash_completion_racing_the_sweep_publishes_once() -> Result<()> {
    ordinary_completion_races_sweep(false).await
}

#[tokio::test]
async fn ended_or_replaced_attempt_cannot_publish_at_commit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let (add, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_for_item(
                &item.id,
                vec![],
                &release,
                &eval,
                Some("movies".into())
            ),
            async {
                owner.dispatch.wait().await;
                owner.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("dispatch stalled");
    assert!(matches!(add, Err(MonarrError::Network(_))));

    let db = &manager.db;
    let first = db.pending_torrent_attempts().await?.remove(0);
    assert_eq!(first.generation, 1);
    let accepted = owner.get_transfer(HASH).await?.unwrap();
    db.accept_torrent(&first.job_id, &accepted).await?;
    let mut replacement = db
        .bindings_for_attempt(HASH, Some(&first.job_id))
        .await?
        .remove(0);

    // End generation 1 and replace it with generation 2 on the same hash.
    db.confirm_torrent_removal(&first.reference()?).await?;
    owner.hide();
    replacement.id = Uuid::new_v4().to_string();
    let second = db
        .reserve_torrent_target(owner.kind(), owner.instance, None, &replacement, true)
        .await?;
    assert_eq!(second.generation, 2);
    let updated = owner.show(vec![second.marker()])?;
    db.accept_torrent(&second.job_id, &updated).await?;

    // Even if the ended binding's row still looks importable, commit policy
    // must reject publication for the ended generation-1 attempt.
    let stale_id = first.job_id.clone();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE transfer_bindings SET state='ready_to_import' WHERE id=?1",
            [stale_id],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await?;

    let expected = StorageEngine::inspect_file(&owner.file)?;
    let dest = item.root_path.join(format!("{TITLE}.mkv"));
    let stale_publish = IMPORT_BINDING
        .scope(
            first.job_id.clone(),
            manager.publish_video_import(
                &item,
                &owner.file,
                expected,
                dest,
                Some(HASH.into()),
                "Remux-2160p".into(),
                100,
            ),
        )
        .await;
    assert!(
        matches!(stale_publish, Err(MonarrError::Policy(_))),
        "ended generation published: {stale_publish:?}"
    );
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [0, 0, 2, 0, 1]
    );

    // The live generation-2 attempt remains able to publish once.
    assert_eq!(
        manager
            .complete_transfer_attempt(&second.reference()?)
            .await?
            .len(),
        1
    );
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [1, 1, 2, 1, 2]
    );
    Ok(())
}

#[tokio::test]
async fn event_importer_wins_receipt_race_while_sweep_pauses_at_selection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let (add, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_for_item(
                &item.id,
                vec![],
                &release,
                &eval,
                Some("movies".into())
            ),
            async {
                owner.dispatch.wait().await;
                owner.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("dispatch stalled");
    assert!(matches!(add, Err(MonarrError::Network(_))));
    let accepted = owner.get_transfer(HASH).await?.unwrap();
    drop(manager);

    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let db = &manager.db;
    let attempt = db.torrent_attempt(HASH).await?.unwrap();
    assert!(attempt.remote_id.is_none());
    let reference = attempt.reference()?;

    // Pause the sweep after it has selected the unconfirmed receipt from
    // `transfer_work`, right before `claim_transfer_work` runs.
    owner.hold_listing.store(true, Ordering::SeqCst);
    let (swept, published) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(manager.reconcile_pending_imports(None), async {
            owner.listing.notified().await;
            db.accept_torrent(&attempt.job_id, &accepted).await?;
            let imported = deliver(
                &manager,
                &owner,
                &[
                    MonarrEvent::TransferAttemptReady {
                        attempt: reference.clone(),
                        at: Utc::now(),
                    },
                    MonarrEvent::TransferCompleted {
                        info_hash: HASH.into(),
                        name: TITLE.into(),
                        backend: TransferBackendKind::Qbittorrent,
                        save_path: owner.file.clone(),
                        at: Utc::now(),
                    },
                ],
            )
            .await;
            owner.resume_listing.notify_one();
            Ok::<_, MonarrError>(imported)
        })
    })
    .await
    .expect("selection race stalled");
    assert_eq!(swept?, 0);
    let published = published?;
    let [id] = published.as_slice() else {
        panic!("expected one event publication: {published:?}");
    };
    let attempts = db.torrent_attempts_for_hash(HASH).await?;
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].job_id, attempt.job_id);
    assert_eq!(attempts[0].remote_id.as_deref(), Some(HASH));
    assert!(db.transfer_work(true).await?.is_empty());
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [1, 1, 1, 1, 2]
    );
    let files = db.list_media_files_including_superseded(None).await?;
    assert_eq!(&files[0].id, id);
    assert_eq!(fs::read(&files[0].path)?, b"owner video");
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn sweep_wins_receipted_import_and_rejects_stale_authority_before_event_replay() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&owner)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let (add, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_for_item(
                &item.id,
                vec![],
                &release,
                &eval,
                Some("movies".into())
            ),
            async {
                owner.dispatch.wait().await;
                owner.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("dispatch stalled");
    assert!(matches!(add, Err(MonarrError::Network(_))));
    drop(manager);

    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let db = &manager.db;
    let attempt = db.torrent_attempt(HASH).await?.unwrap();
    assert!(attempt.remote_id.is_none());
    let reference = attempt.reference()?;
    let stale_receipt = db.transfer_work(true).await?.remove(0);
    assert!(stale_receipt.receipt);
    let events = [
        MonarrEvent::TransferAttemptReady {
            attempt: reference.clone(),
            at: Utc::now(),
        },
        MonarrEvent::TransferCompleted {
            info_hash: HASH.into(),
            name: TITLE.into(),
            backend: TransferBackendKind::Qbittorrent,
            save_path: owner.file.clone(),
            at: Utc::now(),
        },
    ];

    // Pause the sweep mid-inspection after it has recovered the receipt and
    // claimed the receipted import lease. A competing subscriber runs on an
    // independent manager clone (same DB actor and clients, separate
    // completion_lock and EventBus) so it races concurrently instead of
    // blocking on the sweep's in-process lock.
    let competing = MediaManager::new(
        manager.cfg.read().unwrap().clone(),
        manager.import_mode(),
        manager.db.clone(),
        manager.storage.clone(),
        manager.indexers.clone(),
        manager.transfers.clone(),
        EventBus::new(64),
    );
    competing.set_plex_handled_externally(true);
    owner.hold_inspection.store(true, Ordering::SeqCst);
    let (swept, checks) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(manager.reconcile_pending_imports(None), async {
            owner.inspecting.notified().await;
            assert_eq!(
                db.torrent_attempt(HASH)
                    .await?
                    .unwrap()
                    .remote_id
                    .as_deref(),
                Some(HASH)
            );
            assert!(db.transfer_work(true).await?.is_empty());
            assert!(db
                .claim_transfer_work(stale_receipt.clone())
                .await?
                .is_none());
            assert!(db.claim_receipted_import(&stale_receipt).await?.is_none());
            assert!(matches!(
                db.check_publication_claim(Some(&attempt.job_id)).await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                db.for_recovery(&stale_receipt).check_recovery_claim().await,
                Err(MonarrError::Policy(_))
            ));
            // `hold_inspection.swap(false)` already cleared the one-shot hold,
            // so both subscriber events run to completion while the sweep is busy.
            let while_busy = deliver(&competing, &owner, &events).await;
            assert!(
                while_busy.is_empty(),
                "subscriber published during held sweep inspection: {while_busy:?}"
            );
            assert_eq!(
                publication_counts(db, &item.id, &owner).await?,
                [0, 0, 1, 0, 1]
            );
            owner.resume_inspection.notify_one();
            Ok::<_, MonarrError>(())
        })
    })
    .await
    .expect("receipted import race stalled");
    checks?;
    assert_eq!(swept?, 1);

    let replayed = deliver(&manager, &owner, &events).await;
    assert!(
        replayed.is_empty(),
        "replayed events published: {replayed:?}"
    );
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(db.transfer_work(true).await?.is_empty());
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [1, 1, 1, 1, 2]
    );
    let files = db.list_media_files_including_superseded(None).await?;
    assert_eq!(fs::read(&files[0].path)?, b"owner video");
    assert_eq!(db.due_import_effects().await?, [files[0].id.clone()]);
    assert!(db.load_import_event(&files[0].id).await?.is_some());
    assert_eq!(
        db.list_grab_history_for_item(&item.id).await?[0].id,
        attempt.job_id
    );
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn manual_unbound_torrent_recovers_receipt_without_catalog_effects_or_readd() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let owner = CountedClient::new(dir.path(), "owner", b"owner video")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"other video")?;
    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;

    let first = manager
        .db
        .reserve_manual_torrent(owner.kind(), owner.instance, Some("movies".into()), HASH)
        .await?;
    let first_ref = first.reference()?;
    let accepted = owner.show(vec![first.marker()])?;
    drop(manager);

    // Reopen with reversed client order and lost receipt.
    let manager = open_manager(dir.path(), [&sibling, &owner]).await?;
    let db = &manager.db;
    assert_eq!(db.pending_torrent_attempts().await?.len(), 1);
    let pending = db.transfer_work(true).await?;
    assert_eq!(pending.len(), 1);
    assert!(pending[0].receipt);

    // A sibling outage must defer receipt recovery without mutating state or adding again.
    sibling.offline.store(true, Ordering::SeqCst);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(db.torrent_attempt(HASH).await?.unwrap().remote_id.is_none());
    sibling.offline.store(false, Ordering::SeqCst);

    // Once all clients are reachable, the sweep recovers the manual receipt with zero catalog effects.
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(db.pending_torrent_attempts().await?.is_empty());
    assert!(db.transfer_work(true).await?.is_empty());
    let recovered = db.torrent_attempt(HASH).await?.unwrap();
    assert_eq!(recovered.job_id, first.job_id);
    assert_eq!(recovered.remote_id.as_deref(), Some(HASH));
    assert!(recovered.owns_live_row(&accepted));

    let published = deliver(
        &manager,
        &owner,
        &[
            MonarrEvent::TransferAttemptReady {
                attempt: first_ref.clone(),
                at: Utc::now(),
            },
            MonarrEvent::TransferCompleted {
                info_hash: HASH.into(),
                name: TITLE.into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: owner.file.clone(),
                at: Utc::now(),
            },
        ],
    )
    .await;
    assert!(
        published.is_empty(),
        "manual unbound torrent published to catalog: {published:?}"
    );
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [0, 0, 0, 0, 1]
    );
    assert!(db.find_transfer_bindings_by_hash(HASH).await?.is_empty());
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 0);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);

    // Confirm removal, reserve a second manual generation, reopen, and replay stale + current events.
    db.confirm_torrent_removal(&first_ref).await?;
    owner.hide();
    let second = db
        .reserve_manual_torrent(owner.kind(), owner.instance, Some("movies".into()), HASH)
        .await?;
    assert_eq!(second.generation, 2);
    assert_ne!(second.marker(), first.marker());
    let second_accepted = owner.show(vec![second.marker()])?;
    drop(manager);

    let manager = open_manager(dir.path(), [&owner, &sibling]).await?;
    let db = &manager.db;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(db.pending_torrent_attempts().await?.is_empty());
    assert!(db.transfer_work(true).await?.is_empty());
    let current = db.torrent_attempt(HASH).await?.unwrap();
    assert_eq!(current.job_id, second.job_id);
    assert_eq!(current.generation, 2);
    assert_eq!(current.remote_id.as_deref(), Some(HASH));
    assert!(current.owns_live_row(&second_accepted));
    assert!(db.accept_torrent(&first.job_id, &accepted).await.is_err());
    assert!(matches!(
        manager.complete_transfer_attempt(&first_ref).await,
        Err(MonarrError::Policy(_))
    ));

    let replayed = deliver(
        &manager,
        &owner,
        &[
            MonarrEvent::TransferAttemptReady {
                attempt: first_ref,
                at: Utc::now(),
            },
            MonarrEvent::TransferAttemptReady {
                attempt: second.reference()?,
                at: Utc::now(),
            },
            MonarrEvent::TransferCompleted {
                info_hash: HASH.into(),
                name: TITLE.into(),
                backend: TransferBackendKind::Qbittorrent,
                save_path: owner.file.clone(),
                at: Utc::now(),
            },
        ],
    )
    .await;
    assert!(
        replayed.is_empty(),
        "manual re-add events published: {replayed:?}"
    );
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_eq!(
        publication_counts(db, &item.id, &owner).await?,
        [0, 0, 0, 0, 1]
    );
    assert!(db.find_transfer_bindings_by_hash(HASH).await?.is_empty());
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    assert_eq!(owner.adds.load(Ordering::SeqCst), 0);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn default_grab_honors_explicit_movie_and_tv_torrent_pins_under_mirrored_hash() -> Result<()>
{
    // 1. Movie default grab with explicit movie_torrent_instance = "pinned".
    {
        let dir = tempfile::tempdir()?;
        let origin = CountedClient::new(dir.path(), "origin", b"origin movie")?;
        let pinned = CountedClient::new(dir.path(), "pinned", b"pinned movie")?;
        let manager = open_manager(dir.path(), [&origin, &pinned]).await?;
        manager.update_media_config(MediaConfig {
            tv_root: dir.path().join("tv"),
            movie_torrent_instance: Some("pinned".into()),
            tv_torrent_instance: Some("origin".into()),
            ..manager.media_cfg()
        });
        let item = manager
            .add_item(AddCatalogRequest {
                kind: MediaKind::Movie,
                title: "Arrival".into(),
                year: Some(2016),
                external_id: Some("tt2543164".into()),
                quality_profile: Some("uhd-remux".into()),
                monitored: true,
                root_path: None,
            })
            .await?;
        let release = movie_release(&pinned)?;
        let (_, eval) =
            evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
        let (grab, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                manager.grab_candidate_for_item(
                    &item.id,
                    Vec::new(),
                    &release,
                    &eval,
                    Some("movies".into()),
                ),
                async {
                    pinned.dispatch.wait().await;
                    pinned.dispatch.wait().await;
                }
            )
        })
        .await
        .expect("pinned movie grab stalled");
        assert!(matches!(grab, Err(MonarrError::Network(_))));
        let attempt = manager.db.torrent_attempt(HASH).await?.unwrap();
        assert_eq!(attempt.instance_id, pinned.instance);
        assert!(attempt.explicit_owner);
        assert!(attempt.remote_id.is_none());
        drop(manager);

        let manager = open_manager(dir.path(), [&origin, &pinned]).await?;
        let mut mirror = origin.show(Vec::new())?;
        mirror.state = TransferState::Paused;
        *origin.row.lock().unwrap() = Some(mirror);
        assert_eq!(manager.reconcile_pending_imports(None).await?, 1);
        let recovered = manager.db.torrent_attempt(HASH).await?.unwrap();
        assert_eq!(recovered.remote_id.as_deref(), Some(HASH));
        assert_eq!(StorageEngine::inspect_file(&pinned.file)?.nlink, 2);
        assert_eq!(StorageEngine::inspect_file(&origin.file)?.nlink, 1);
        assert_eq!(origin.adds.load(Ordering::SeqCst), 0);
        assert_eq!(pinned.adds.load(Ordering::SeqCst), 1);
    }

    // 2. TV default grab with explicit tv_torrent_instance = "tv-qbit" (category must not override).
    {
        let dir = tempfile::tempdir()?;
        let origin = CountedClient::new(dir.path(), "origin", b"origin tv")?;
        let tv_qbit = CountedClient::new(dir.path(), "tv-qbit", b"pinned tv")?;
        let manager = open_manager(dir.path(), [&origin, &tv_qbit]).await?;
        manager.update_media_config(MediaConfig {
            tv_root: dir.path().join("tv"),
            tv_torrent_instance: Some("tv-qbit".into()),
            movie_torrent_instance: Some("origin".into()),
            ..manager.media_cfg()
        });
        let tv_item = manager
            .add_item(AddCatalogRequest {
                kind: MediaKind::Tv,
                title: "Arrival".into(),
                year: Some(2016),
                external_id: None,
                quality_profile: Some("default".into()),
                monitored: true,
                root_path: None,
            })
            .await?;
        let release = movie_release(&tv_qbit)?;
        let (_, eval) =
            evaluate_candidate_canonical(&manager.db, &tv_item, TITLE, release.size_bytes).await?;
        let (grab, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                manager.grab_candidate_for_item(
                    &tv_item.id,
                    Vec::new(),
                    &release,
                    &eval,
                    Some("movies".into()),
                ),
                async {
                    tv_qbit.dispatch.wait().await;
                    tv_qbit.dispatch.wait().await;
                }
            )
        })
        .await
        .expect("pinned tv grab stalled");
        assert!(matches!(grab, Err(MonarrError::Network(_))));
        let attempt = manager.db.torrent_attempt(HASH).await?.unwrap();
        assert_eq!(attempt.instance_id, tv_qbit.instance);
        assert!(attempt.explicit_owner);
        assert!(attempt.remote_id.is_none());
        drop(manager);

        let manager = open_manager(dir.path(), [&origin, &tv_qbit]).await?;
        let mut mirror = origin.show(Vec::new())?;
        mirror.state = TransferState::Paused;
        *origin.row.lock().unwrap() = Some(mirror);
        assert_eq!(manager.reconcile_pending_imports(None).await?, 1);
        let recovered = manager.db.torrent_attempt(HASH).await?.unwrap();
        assert_eq!(recovered.remote_id.as_deref(), Some(HASH));
        assert_eq!(StorageEngine::inspect_file(&tv_qbit.file)?.nlink, 2);
        assert_eq!(StorageEngine::inspect_file(&origin.file)?.nlink, 1);
        assert_eq!(origin.adds.load(Ordering::SeqCst), 0);
        assert_eq!(tv_qbit.adds.load(Ordering::SeqCst), 1);
    }

    Ok(())
}

#[tokio::test]
async fn preexisting_mirror_blocks_default_pinned_grab_while_explicit_instance_overrides_pin(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let origin = CountedClient::new(dir.path(), "origin", b"origin movie")?;
    let pinned = CountedClient::new(dir.path(), "pinned", b"pinned movie")?;
    let manager = open_manager(dir.path(), [&origin, &pinned]).await?;
    manager.update_media_config(MediaConfig {
        tv_root: dir.path().join("tv"),
        movie_torrent_instance: Some("pinned".into()),
        tv_torrent_instance: Some("pinned".into()),
        ..manager.media_cfg()
    });
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let tv_item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: None,
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&pinned)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;
    let (_, tv_eval) =
        evaluate_candidate_canonical(&manager.db, &tv_item, TITLE, release.size_bytes).await?;

    // A preexisting live mirror on another client must block a default pinned
    // submit (both automation and cp_library_item_grab's None path) with zero
    // reservations or adds.
    let _preexisting = origin.show(Vec::new())?;
    let err_auto = manager
        .grab_candidate_for_item(&item.id, Vec::new(), &release, &eval, Some("movies".into()))
        .await;
    assert!(
        err_auto.is_err(),
        "preexisting mirror must block default pinned grab: {err_auto:?}"
    );
    let err_cp_movie = manager
        .grab_candidate_on_instance(
            &item.id,
            Vec::new(),
            &release,
            &eval,
            Some("movies".into()),
            None,
        )
        .await;
    assert!(
        err_cp_movie.is_err(),
        "preexisting mirror must block grab_candidate_on_instance(None) for movie pin: {err_cp_movie:?}"
    );
    let err_cp_tv = manager
        .grab_candidate_on_instance(
            &tv_item.id,
            Vec::new(),
            &release,
            &tv_eval,
            Some("movies".into()),
            None,
        )
        .await;
    assert!(
        err_cp_tv.is_err(),
        "preexisting mirror must block grab_candidate_on_instance(None) for tv pin: {err_cp_tv:?}"
    );
    assert!(manager.db.pending_torrent_attempts().await?.is_empty());
    assert!(manager.db.torrent_attempt(HASH).await?.is_none());
    assert!(manager
        .db
        .find_transfer_bindings_by_hash(HASH)
        .await?
        .is_empty());
    assert_eq!(origin.adds.load(Ordering::SeqCst), 0);
    assert_eq!(pinned.adds.load(Ordering::SeqCst), 0);

    // Once the preexisting mirror is gone, grab_candidate_on_instance(None)
    // honors the pin and recovers even if a mirror appears after a lost reply.
    origin.hide();
    let (grab, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_on_instance(
                &item.id,
                Vec::new(),
                &release,
                &eval,
                Some("movies".into()),
                None,
            ),
            async {
                pinned.dispatch.wait().await;
                pinned.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("pinned default grab stalled");
    assert!(matches!(grab, Err(MonarrError::Network(_))));
    let attempt = manager.db.torrent_attempt(HASH).await?.unwrap();
    assert_eq!(attempt.instance_id, pinned.instance);
    assert!(attempt.explicit_owner);
    assert!(attempt.remote_id.is_none());
    assert_eq!(pinned.adds.load(Ordering::SeqCst), 1);
    assert_eq!(origin.adds.load(Ordering::SeqCst), 0);

    // CLI-04 forbids grabbing HASH onto a second client while `pinned` still holds it live.
    let dup_err = manager
        .grab_candidate_on_instance(
            &item.id,
            Vec::new(),
            &release,
            &eval,
            Some("movies".into()),
            Some("origin"),
        )
        .await;
    assert!(
        matches!(dup_err, Err(MonarrError::Policy(_))),
        "expected CLI-04 duplicate refusal while pinned holds HASH: {dup_err:?}"
    );
    assert_eq!(origin.adds.load(Ordering::SeqCst), 0);

    // Once `pinned` no longer holds HASH live, explicit manual Some(instance) takes
    // precedence over the pin and dispatches to `origin`.
    pinned.hide();
    let (explicit_grab, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_on_instance(
                &item.id,
                Vec::new(),
                &release,
                &eval,
                Some("movies".into()),
                Some("origin"),
            ),
            async {
                origin.dispatch.wait().await;
                origin.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("explicit grab stalled");
    assert!(matches!(explicit_grab, Err(MonarrError::Network(_))));
    assert_eq!(origin.adds.load(Ordering::SeqCst), 1);
    assert_eq!(pinned.adds.load(Ordering::SeqCst), 1);
    assert_eq!(manager.db.torrent_attempts_for_hash(HASH).await?.len(), 2);

    Ok(())
}

#[tokio::test]
async fn default_grab_rejects_unknown_or_invalid_pin_and_preserves_ambiguous_implicit_denial(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let origin = CountedClient::new(dir.path(), "origin", b"origin movie")?;
    let sibling = CountedClient::new(dir.path(), "sibling", b"sibling movie")?;
    let manager = open_manager(dir.path(), [&origin, &sibling]).await?;
    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            quality_profile: Some("uhd-remux".into()),
            monitored: true,
            root_path: None,
        })
        .await?;
    let release = movie_release(&origin)?;
    let (_, eval) =
        evaluate_candidate_canonical(&manager.db, &item, TITLE, release.size_bytes).await?;

    // Unknown pin fails closed with zero fallback.
    manager.update_media_config(MediaConfig {
        movie_torrent_instance: Some("unknown-qbit".into()),
        ..manager.media_cfg()
    });
    let unknown_err = manager
        .grab_candidate_for_item(&item.id, Vec::new(), &release, &eval, Some("movies".into()))
        .await;
    assert!(matches!(unknown_err, Err(MonarrError::Policy(_))));

    // Invalid/untrimmed pin fails closed on dispatch with zero fallback.
    manager.update_media_config(MediaConfig {
        movie_torrent_instance: Some(" bad/pin ".into()),
        ..manager.media_cfg()
    });
    let invalid_err = manager
        .grab_candidate_for_item(&item.id, Vec::new(), &release, &eval, Some("movies".into()))
        .await;
    assert!(matches!(invalid_err, Err(MonarrError::Parse(_))));
    assert!(manager.db.pending_torrent_attempts().await?.is_empty());
    assert_eq!(origin.adds.load(Ordering::SeqCst), 0);
    assert_eq!(sibling.adds.load(Ordering::SeqCst), 0);

    // Unpinned default grab remains implicit (explicit_owner = false) and still holds on mirror.
    manager.update_media_config(MediaConfig {
        movie_torrent_instance: None,
        tv_torrent_instance: None,
        ..manager.media_cfg()
    });
    let (grab, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            manager.grab_candidate_for_item(
                &item.id,
                Vec::new(),
                &release,
                &eval,
                Some("movies".into()),
            ),
            async {
                origin.dispatch.wait().await;
                origin.dispatch.wait().await;
            }
        )
    })
    .await
    .expect("implicit grab stalled");
    assert!(matches!(grab, Err(MonarrError::Network(_))));
    let attempt = manager.db.torrent_attempt(HASH).await?.unwrap();
    assert_eq!(attempt.instance_id, origin.instance);
    assert!(!attempt.explicit_owner);
    drop(manager);

    let manager = open_manager(dir.path(), [&origin, &sibling]).await?;
    let mut mirror = sibling.show(Vec::new())?;
    mirror.state = TransferState::Paused;
    *sibling.row.lock().unwrap() = Some(mirror);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(manager
        .db
        .torrent_attempt(HASH)
        .await?
        .unwrap()
        .remote_id
        .is_none());
    assert_eq!(StorageEngine::inspect_file(&origin.file)?.nlink, 1);
    assert_eq!(StorageEngine::inspect_file(&sibling.file)?.nlink, 1);
    Ok(())
}

#[cfg(feature = "tv")]
#[tokio::test]
async fn tv_pack_reconcile_holds_already_installed_episodes_across_gen2_and_mirror_while_importing_remaining(
) -> Result<()> {
    struct PackBackend {
        instance: &'static str,
        save_dir: PathBuf,
        row: Mutex<Option<TransferInfo>>,
    }

    impl PackBackend {
        fn new(root: &Path, instance: &'static str) -> Result<(Arc<Self>, PathBuf, PathBuf)> {
            let save_dir = root.join(instance).join("Night.Ferry.S01");
            fs::create_dir_all(&save_dir)?;
            let e01 = save_dir.join("Night.Ferry.S01E01.1080p.WEB-DL.mkv");
            let e02 = save_dir.join("Night.Ferry.S01E02.1080p.WEB-DL.mkv");
            fs::write(&e01, b"pack payload e01")?;
            fs::write(&e02, b"pack payload e02")?;
            Ok((
                Arc::new(Self {
                    instance,
                    save_dir,
                    row: Mutex::new(None),
                }),
                e01,
                e02,
            ))
        }

        fn show(&self, hash: &str, marker: &str, skip_e02: bool) -> Result<TransferInfo> {
            let e01 = self.save_dir.join("Night.Ferry.S01E01.1080p.WEB-DL.mkv");
            let e02 = self.save_dir.join("Night.Ferry.S01E02.1080p.WEB-DL.mkv");
            let s01 = e01.metadata()?.len();
            let s02 = e02.metadata()?.len();
            let info = TransferInfo {
                id: hash.to_owned(),
                info_hash: hash.to_owned(),
                name: "Night.Ferry.S01.1080p.WEB-DL".into(),
                backend: self.kind(),
                instance_id: self.instance.into(),
                state: TransferState::Seeding,
                is_private: true,
                category: Some("tv".into()),
                tags: vec![marker.to_owned()],
                save_path: self
                    .save_dir
                    .parent()
                    .unwrap_or(&self.save_dir)
                    .to_path_buf(),
                content_path: Some(self.save_dir.clone()),
                total_bytes: s01 + s02,
                downloaded_bytes: s01 + s02,
                progress: 1.0,
                files: vec![
                    TransferFile {
                        index: 0,
                        path: e01,
                        size_bytes: s01,
                        verified_bytes: s01,
                        progress: 1.0,
                        ..Default::default()
                    },
                    TransferFile {
                        index: 1,
                        path: e02,
                        size_bytes: s02,
                        verified_bytes: s02,
                        progress: 1.0,
                        priority: if skip_e02 {
                            TransferFilePriority::DoNotDownload
                        } else {
                            TransferFilePriority::Normal
                        },
                    },
                ],
                ..Default::default()
            };
            *self.row.lock().unwrap() = Some(info.clone());
            Ok(info)
        }
    }

    #[async_trait]
    impl TransferBackend for PackBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            self.instance
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.row.lock().unwrap().iter().cloned().collect())
        }
        async fn get_transfer(&self, hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .row
                .lock()
                .unwrap()
                .as_ref()
                .filter(|r| r.info_hash.eq_ignore_ascii_case(hash))
                .cloned())
        }
        async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!("test accepts via db")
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

    const PACK_HASH: &str = "1111222233334444555566667777888899990000";
    let dir = tempfile::tempdir()?;
    let (primary, _, _) = PackBackend::new(dir.path(), "primary")?;
    let (mirror, _, _) = PackBackend::new(dir.path(), "mirror")?;

    let db = Database::open(&dir.path().join("library.db"))?;
    let events = EventBus::new(64);
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router.register_backend(primary.clone()).await;
    router.register_backend(mirror.clone()).await;
    let manager = MediaManager::new(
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
    manager.set_plex_handled_externally(true);

    let item = manager
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Night Ferry".into(),
            year: Some(2024),
            external_id: None,
            quality_profile: None,
            monitored: true,
            root_path: None,
        })
        .await?;
    let now = Utc::now();
    let mut episodes = Vec::new();
    for ep in 1..=2 {
        let node = CatalogNode {
            id: format!("episode-{ep}"),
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
        episodes.push(manager.add_node(node).await?);
    }

    let make_binding = |id: &str| TransferBinding {
        id: id.to_owned(),
        info_hash: PACK_HASH.into(),
        catalog_item_id: item.id.clone(),
        node_ids: episodes.iter().map(|n| n.id.clone()).collect(),
        indexer_id: Some("fixture".into()),
        release_title: "Night.Ferry.S01.1080p.WEB-DL".into(),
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

    let gen1_binding = make_binding("gen1");
    let gen1 = db
        .reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "primary",
            Some("tv".into()),
            &gen1_binding,
            true,
        )
        .await?;
    let gen1_info = primary.show(PACK_HASH, &gen1.marker(), true)?;
    db.accept_torrent(&gen1.job_id, &gen1_info).await?;

    let mirror_binding = make_binding("mirror");
    let mirror_attempt = db
        .reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "mirror",
            Some("tv".into()),
            &mirror_binding,
            true,
        )
        .await?;
    let mirror_info = mirror.show(PACK_HASH, &mirror_attempt.marker(), false)?;
    db.accept_torrent(&mirror_attempt.job_id, &mirror_info)
        .await?;

    // Gen1 installs only E01 (E02 was skipped).
    let initial = manager
        .complete_transfer_attempt(&gen1.reference()?)
        .await?;
    assert_eq!(initial.len(), 1);
    assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 1);

    // Retire gen1 and accept explicit gen2 with both episodes selected.
    db.confirm_torrent_removal(&gen1.reference()?).await?;
    let gen2_binding = make_binding("gen2");
    let gen2 = db
        .reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "primary",
            Some("tv".into()),
            &gen2_binding,
            true,
        )
        .await?;
    let gen2_info = primary.show(PACK_HASH, &gen2.marker(), false)?;
    db.accept_torrent(&gen2.job_id, &gen2_info).await?;

    // Reconciling gen2 and mirror must hold E01 on both and import E02 exactly once.
    assert_eq!(manager.reconcile_pending_imports(None).await?, 1);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_eq!(db.list_media_files(Some(item.id.clone())).await?.len(), 2);
    assert_eq!(
        db.list_media_files_including_superseded(None).await?.len(),
        2
    );

    for job_id in [&gen2.job_id, &mirror_attempt.job_id] {
        let slots = db.target_slots(PACK_HASH, Some(job_id)).await?;
        assert_eq!(slots.len(), 2);
        assert!(slots[0].media_file_id.is_none());
        assert_eq!(
            db.bindings_for_attempt(PACK_HASH, Some(job_id)).await?[0].state,
            TransferBindingState::ReadyToImport
        );
    }
    Ok(())
}
