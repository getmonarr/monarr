use super::*;
use monarr_core::{
    config::ExternalClientsConfig, DeletePolicy, TransferAction, TransferBackendKind,
};
use serde_json::json;
use std::fs;
use std::io::Write;

const INSTANCE: &str = "fixture-nzb";

/// A configured client whose completed job has aged out of queue and history.
struct EmptyQueue;

#[async_trait]
impl TransferBackend for EmptyQueue {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Usenet
    }
    fn name(&self) -> &str {
        INSTANCE
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(Vec::new())
    }
    async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
        Ok(None)
    }
    async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
        panic!("recovery must not resubmit the NZB")
    }
    async fn control_transfer(&self, _: &str, _: TransferAction, _: DeletePolicy) -> Result<()> {
        panic!("recovery must not modify the remote queue")
    }
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

async fn open_manager(root: &Path, mode: ImportMode) -> Result<MediaManager> {
    let db = Database::open(&root.join("library.db"))?;
    open_manager_with_db(root, mode, db).await
}

async fn open_manager_with_db(root: &Path, mode: ImportMode, db: Database) -> Result<MediaManager> {
    let events = EventBus::default();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router.register_backend(Arc::new(EmptyQueue)).await;
    Ok(MediaManager::new(
        MediaConfig {
            tv_root: root.join("tv"),
            ..Default::default()
        },
        mode,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db, events.clone())?,
        router,
        events,
    ))
}

#[tokio::test]
async fn interrupted_usenet_pack_retries_only_the_missing_episode_after_restart() -> Result<()> {
    for mode in [ImportMode::Hardlink, ImportMode::Copy] {
        exercise_pack_recovery(mode, false).await?;
    }
    Ok(())
}

#[tokio::test]
async fn verified_usenet_pack_rechecks_bytes_after_lost_completion_and_restart() -> Result<()> {
    for mode in [ImportMode::Hardlink, ImportMode::Copy] {
        exercise_pack_recovery(mode, true).await?;
    }
    Ok(())
}

async fn assert_receipt(
    db: &Database,
    binding: &TransferBinding,
    expected: TransferBindingState,
) -> Result<()> {
    let bindings = db
        .find_transfer_bindings_by_hash(&binding.info_hash)
        .await?;
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].id, binding.id);
    assert_eq!(bindings[0].node_ids, binding.node_ids);
    assert_eq!(bindings[0].state, expected);
    let history = db
        .list_grab_history_for_item(&binding.catalog_item_id)
        .await?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, format!("usenet:{}", binding.id));
    assert_eq!(history[0].info_hash.as_ref(), Some(&binding.info_hash));
    assert_eq!(history[0].outcome, "snatched");
    Ok(())
}

fn overwrite_preserving_stamps(path: &Path, bytes: &[u8]) -> Result<()> {
    let before = StorageEngine::inspect_file(path)?;
    assert_eq!(before.size_bytes, bytes.len() as u64);
    let mut handle = fs::File::options().write(true).open(path)?;
    let modified = handle.metadata()?.modified()?;
    handle.write_all(bytes)?;
    handle.set_modified(modified)?;
    drop(handle);
    assert_eq!(StorageEngine::inspect_file(path)?, before);
    assert_eq!(fs::read(path)?, bytes);
    Ok(())
}

struct SeededPack {
    manager: MediaManager,
    info: TransferInfo,
    item: CatalogItem,
    episodes: Vec<CatalogNode>,
    binding: TransferBinding,
}

async fn seed_pack(root: &Path, mode: ImportMode, verified_handoff: bool) -> Result<SeededPack> {
    let native_hash = monarr_core::usenet_job_id("usenet", b"<nzb/>");
    let mut downloads = root.join("downloads");
    if verified_handoff {
        downloads.push(format!(".monarr-nzb-{native_hash}-0000000000000001"));
    }
    fs::create_dir_all(&downloads)?;
    let movie = downloads.join("Unrelated.Movie.2025.mkv");
    fs::write(&movie, b"unrelated")?;
    let manager = open_manager(root, mode).await?;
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
    let hash = monarr_core::usenet_job_id(INSTANCE, b"<nzb/>");
    let mut files = Vec::new();
    let mut episodes = Vec::new();
    for episode in 1..=2 {
        let node = CatalogNode {
            id: format!("episode-{episode}"),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(episode),
            title: format!("Episode {episode}"),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Downloading,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        manager.db.upsert_catalog_node(&node).await?;
        episodes.push(node);
        let path = downloads.join(format!("Night.Ferry.S01E{episode:02}.1080p.WEB-DL.mkv"));
        fs::write(&path, format!("payload {episode}"))?;
        // Use a whole-second timestamp reproducible on filesystems with coarse mtimes.
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))?;
        let size_bytes = path.metadata()?.len();
        files.push(TransferFile {
            index: files.len(),
            size_bytes,
            verified_bytes: size_bytes,
            path,
            progress: 1.0,
            ..Default::default()
        });
    }
    let binding = TransferBinding {
        id: format!("nzb-{hash}"),
        info_hash: hash.clone(),
        catalog_item_id: item.id.clone(),
        node_ids: episodes.iter().map(|n| n.id.clone()).collect(),
        indexer_id: Some("fixture".into()),
        release_title: "Night.Ferry.S01.1080p.WEB-DL".into(),
        grab_score: None,
        grab_cf_score: 0,
        grab_explanation: json!({}),
        state: TransferBindingState::Snatched,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    };
    manager.db.bind_usenet_intent(INSTANCE, &binding).await?;
    let total_bytes = files.iter().map(|f| f.size_bytes).sum();
    let info = TransferInfo {
        id: hash.clone(),
        info_hash: hash.clone(),
        instance_id: INSTANCE.into(),
        backend: TransferBackendKind::Usenet,
        name: binding.release_title.clone(),
        category: Some("tv".into()),
        client_state: Some("Completed".into()),
        total_bytes,
        downloaded_bytes: total_bytes,
        save_path: downloads.clone(),
        files,
        progress: 1.0,
        state: TransferState::Completed,
        added_at: now,
        completed_at: Some(now),
        ..Default::default()
    };
    if verified_handoff {
        let observed = info
            .files
            .iter()
            .map(|file| fs::File::open(&file.path)?.metadata())
            .collect::<std::io::Result<Vec<_>>>()?;
        let checkpoint = json!({
            "info": info,
            "driver": "sabnzbd",
            "marker": "monarr_0123456789abcdef0123456789abcdef",
            "remote_id": "SABnzbd_nzo_17",
            "native_hash": native_hash,
            "fingerprint": monarr_clients::verified_output_fingerprint(&info)?,
        });
        // A peer handoff with an incomplete checkpoint must never be
        // treated as an ordinary directory observation.
        let mut pending = checkpoint.clone();
        pending["remote_id"] = json!(null);
        let mut submitting = info.clone();
        submitting.state = TransferState::Checking;
        submitting.client_state = Some("submission_sending".into());
        pending["info"] = json!(submitting);
        assert!(
            manager
                .db
                .reserve_usenet_submission(&submitting, &pending, Some(binding.id.clone()))
                .await?
        );
        let mut incomplete = checkpoint.clone();
        incomplete["fingerprint"] = serde_json::Value::Null;
        manager
            .db
            .save_usenet_observation(&info, &incomplete, Some(observed.clone()))
            .await?;
        assert!(matches!(
            manager.process_completed_transfer(&hash, &downloads).await,
            Err(MonarrError::Storage(_))
        ));
        assert!(manager.db.list_media_files(None).await?.is_empty());
        assert!(manager
            .db
            .list_transfer_file_bindings_by_hash(&hash)
            .await?
            .is_empty());
        manager
            .db
            .save_usenet_observation(&info, &checkpoint, Some(observed))
            .await?;
    } else {
        let mut submitting = info.clone();
        submitting.state = TransferState::Checking;
        submitting.client_state = Some("submission_sending".into());
        assert!(
            manager
                .db
                .reserve_usenet_submission(
                    &submitting,
                    &json!({"info":submitting}),
                    Some(binding.id.clone())
                )
                .await?
        );
        manager
            .db
            .save_usenet_job(&info, &json!({"info": info}))
            .await?;
    }

    Ok(SeededPack {
        manager,
        info,
        item,
        episodes,
        binding,
    })
}

#[tokio::test]
async fn usenet_recreated_import_rejects_a_stale_publisher_before_covering_episodes() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let SeededPack {
        manager,
        info,
        item,
        binding,
        ..
    } = seed_pack(temp.path(), ImportMode::Copy, false).await?;
    let db = &manager.db;
    let binding = db
        .find_transfer_bindings_by_hash(&binding.info_hash)
        .await?
        .remove(0);
    let old = db
        .claim_transfer_work(db.transfer_work(false).await?.remove(0))
        .await?
        .unwrap();
    assert_eq!(old.id, binding.id);
    let stale = MediaManager {
        db: db.for_recovery(&old),
        ..manager.clone()
    };
    // Build the operation before revocation, but poll it after the new claim.
    let queued = stale.db.with_conn(|conn| {
        conn.execute("UPDATE transfer_bindings SET state='imported'", [])
            .map_err(|e| MonarrError::Database(e.to_string()))
    });
    db.update_transfer_import_state(&binding, TransferBindingState::Held)
        .await?;
    let held = db
        .find_transfer_bindings_by_hash(&binding.info_hash)
        .await?
        .remove(0);
    db.update_transfer_import_state(&held, binding.state)
        .await?;
    let new = db
        .claim_transfer_work(db.transfer_work(false).await?.remove(0))
        .await?
        .unwrap();
    assert_eq!(old.id, new.id);
    assert!(matches!(queued.await, Err(MonarrError::Policy(_))));
    let result = stale
        .process_completed_transfer(&info.info_hash, &info.save_path)
        .await;
    assert!(matches!(result, Err(MonarrError::Policy(_))));
    assert!(db.list_media_files(None).await?.is_empty());
    assert!(db.due_import_effects().await?.is_empty());
    let unchanged = db.list_catalog_nodes(&item.id).await?;
    assert_eq!(unchanged.len(), 2);
    assert!(unchanged
        .iter()
        .all(|n| n.status == NodeStatus::Downloading));
    assert_receipt(db, &binding, binding.state).await?;
    // Run the ordinary recovery pass on the same restored work.
    assert!(
        db.defer_transfer_work(&new, monarr_db::RecoveryOutcome::InProgress)
            .await?
    );
    assert_eq!(manager.reconcile_pending_imports(None).await?, 2);
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_eq!(db.list_media_files(None).await?.len(), 2);
    let completed = db.list_catalog_nodes(&item.id).await?;
    assert_eq!(completed.len(), 2);
    assert!(completed
        .iter()
        .all(|n| n.status == NodeStatus::Available && binding.node_ids.contains(&n.id)));
    let slots = db
        .list_transfer_file_bindings_by_hash(&binding.info_hash)
        .await?;
    assert_eq!(slots.len(), 2);
    for slot in slots {
        assert_eq!(
            slot.catalog_node_id.as_ref(),
            binding.node_ids.get(slot.file_index)
        );
        assert!(slot.media_file_id.is_some());
    }
    assert_eq!(db.due_import_effects().await?.len(), 2);
    assert_receipt(db, &binding, TransferBindingState::Imported).await?;
    Ok(())
}

/// Feed the production completion subscriber exactly these deliveries. The
/// closed channel ends the loop only after it handled each one, so an absent
/// import is an observed outcome and not an elapsed wait.
async fn deliver_completions(
    manager: &MediaManager,
    info: &TransferInfo,
    copies: usize,
) -> Vec<String> {
    use tokio::sync::broadcast::{self, error::TryRecvError};
    let mut witness = manager.events.subscribe();
    let (tx, rx) = broadcast::channel(copies);
    for _ in 0..copies {
        assert!(tx
            .send(MonarrEvent::TransferCompleted {
                info_hash: info.info_hash.clone(),
                name: info.name.clone(),
                backend: TransferBackendKind::Usenet,
                save_path: info.save_path.clone(),
                at: Utc::now(),
            })
            .is_ok());
    }
    drop(tx);
    let guard = SharedLoopGuard::new(Arc::clone(&manager.active_shared_loops));
    // A hang guard only. The loop returning on a closed channel is the proof.
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        manager.run_shared_event_loop(CancellationToken::new(), rx, guard, false),
    )
    .await
    .expect("completion subscriber did not drain its deliveries");
    assert_eq!(manager.active_shared_loop_count(), 0);
    let mut imported = Vec::new();
    loop {
        match witness.try_recv() {
            Ok(MonarrEvent::FileImported { media_file_id, .. }) => {
                imported.push(media_file_id.expect("a published import names its file"));
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => return imported,
            Err(error) => panic!("import witness lost events: {error:?}"),
        }
    }
}

#[tokio::test]
async fn usenet_completion_subscriber_defers_to_a_foreign_claim_after_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let SeededPack {
        manager,
        info,
        item,
        episodes,
        binding,
    } = seed_pack(root, ImportMode::Copy, false).await?;
    let naming = manager.load_sonarr_naming().await;
    let targets = info
        .files
        .iter()
        .zip(&episodes)
        .map(|(file, episode)| {
            sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
                &item,
                std::slice::from_ref(episode),
                &file.path,
                &naming,
                file.path.file_stem().unwrap().to_str().unwrap(),
                &[],
                None,
            )
        })
        .collect::<Vec<_>>();
    // Another worker claims the import, then this process stops before it finishes.
    let foreign = manager
        .db
        .claim_transfer_work(manager.db.transfer_work(false).await?.remove(0))
        .await?
        .unwrap();
    assert_eq!(foreign.id, binding.id);
    assert!(!foreign.receipt);
    drop(manager);

    let manager = open_manager(root, ImportMode::Copy).await?;
    let db = &manager.db;
    let pending = db
        .find_transfer_bindings_by_hash(&info.info_hash)
        .await?
        .remove(0);
    assert!(matches!(
        pending.state,
        TransferBindingState::Snatched
            | TransferBindingState::Downloading
            | TransferBindingState::ReadyToImport
    ));
    assert!(matches!(
        db.usenet_import(&info.info_hash).await?,
        monarr_db::UsenetImport::Ready(_)
    ));
    // The lease survived the reopen. Even an explicit retry cannot take it.
    assert!(db.transfer_work(true).await?.is_empty());
    let baseline = db
        .list_transfer_file_bindings_by_hash(&info.info_hash)
        .await?;
    assert!(baseline.iter().all(|slot| slot.media_file_id.is_none()));

    // Repeated ordinary completions on a regular handle while the claim is live.
    let held = deliver_completions(&manager, &info, 2).await;
    assert!(
        held.is_empty(),
        "subscriber published {held:?} during a foreign claim"
    );
    assert!(db
        .list_media_files_including_superseded(None)
        .await?
        .is_empty());
    let slots = db
        .list_transfer_file_bindings_by_hash(&info.info_hash)
        .await?;
    assert_eq!(slots.len(), baseline.len());
    assert!(slots.iter().all(|slot| slot.media_file_id.is_none()));
    assert!(db.reserved_import_events(&item.id).await?.is_empty());
    assert!(db.due_import_effects().await?.is_empty());
    assert!(db.discovery_publication_paths().await?.is_empty());
    assert!(targets.iter().all(|target| !target.exists()));
    assert!(db
        .list_catalog_nodes(&item.id)
        .await?
        .iter()
        .all(|n| n.status == NodeStatus::Downloading));
    assert_receipt(db, &pending, pending.state).await?;
    // The foreign worker still holds the exact claim and now yields it.
    assert!(db.transfer_work(true).await?.is_empty());
    assert!(
        db.defer_transfer_work(&foreign, monarr_db::RecoveryOutcome::InProgress)
            .await?
    );

    let imported = deliver_completions(&manager, &info, 2).await;
    assert_eq!(imported.len(), 2, "one publication per episode file");
    let mut ids = imported.clone();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 2);
    let mut effects = db.due_import_effects().await?;
    effects.sort();
    assert_eq!(effects, ids);
    let files = db.list_media_files_including_superseded(None).await?;
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|file| ids.contains(&file.id)));
    let slots = db
        .list_transfer_file_bindings_by_hash(&info.info_hash)
        .await?;
    assert_eq!(slots.len(), 2);
    for slot in slots {
        let id = slot.media_file_id.unwrap();
        assert!(ids.contains(&id));
        assert_eq!(
            slot.catalog_node_id.as_ref(),
            Some(&episodes[slot.file_index].id)
        );
        assert!(matches!(
            db.load_import_event(&id).await?,
            Some(MonarrEvent::FileImported { .. })
        ));
        assert_eq!(
            fs::read(&targets[slot.file_index])?,
            fs::read(&info.files[slot.file_index].path)?
        );
    }
    assert!(db.discovery_publication_paths().await?.is_empty());
    assert!(db
        .list_catalog_nodes(&item.id)
        .await?
        .iter()
        .all(|n| n.status == NodeStatus::Available));
    assert_receipt(db, &pending, TransferBindingState::Imported).await?;
    drop(manager);

    // Repeat delivery and the sweep after another reopen add nothing.
    let manager = open_manager(root, ImportMode::Copy).await?;
    assert!(deliver_completions(&manager, &info, 2).await.is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    let db = &manager.db;
    let mut effects = db.due_import_effects().await?;
    effects.sort();
    assert_eq!(effects, ids);
    assert_eq!(
        db.list_media_files_including_superseded(None).await?.len(),
        2
    );
    assert_receipt(db, &pending, TransferBindingState::Imported).await?;
    Ok(())
}

/// A native Usenet backend whose completed manual jobs are not bound to any
/// catalog target.
struct NativeUsenetQueue;

#[async_trait]
impl TransferBackend for NativeUsenetQueue {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Usenet
    }
    fn name(&self) -> &str {
        "usenet"
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(Vec::new())
    }
    async fn get_transfer(&self, _: &str) -> Result<Option<TransferInfo>> {
        Ok(None)
    }
    async fn add_transfer(&self, _: AddTransferRequest) -> Result<TransferInfo> {
        panic!("completion must not resubmit the NZB")
    }
    async fn control_transfer(&self, _: &str, _: TransferAction, _: DeletePolicy) -> Result<()> {
        panic!("completion must not modify the native queue")
    }
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

async fn assert_no_unsolicited_import_state(
    db: &Database,
    item_id: &str,
    info_hash: &str,
    targets: &[PathBuf],
) -> Result<()> {
    assert!(db
        .list_media_files_including_superseded(None)
        .await?
        .is_empty());
    assert!(db.reserved_import_events(item_id).await?.is_empty());
    assert!(db.due_import_effects().await?.is_empty());
    assert!(db.discovery_publication_paths().await?.is_empty());
    assert!(db
        .find_transfer_bindings_by_hash(info_hash)
        .await?
        .is_empty());
    assert!(targets.iter().all(|target| !target.exists()));
    assert!(db
        .list_catalog_nodes(item_id)
        .await?
        .iter()
        .all(|n| n.status == NodeStatus::Downloading));
    Ok(())
}

#[tokio::test]
async fn native_unbound_and_stale_manual_completions_import_nothing_after_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let downloads = root.join("downloads");
    fs::create_dir_all(&downloads)?;

    let manager = open_manager(root, ImportMode::Copy).await?;
    manager
        .transfers
        .register_backend(Arc::new(NativeUsenetQueue))
        .await;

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
    let mut files = Vec::new();
    for episode in 1..=2 {
        let node = CatalogNode {
            id: format!("episode-{episode}"),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(episode),
            title: format!("Episode {episode}"),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Downloading,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        };
        manager.db.upsert_catalog_node(&node).await?;
        episodes.push(node);
        let path = downloads.join(format!("Night.Ferry.S01E{episode:02}.1080p.WEB-DL.mkv"));
        fs::write(&path, format!("payload {episode}"))?;
        let size_bytes = path.metadata()?.len();
        files.push(TransferFile {
            index: files.len(),
            size_bytes,
            verified_bytes: size_bytes,
            path,
            progress: 1.0,
            ..Default::default()
        });
    }

    let naming = manager.load_sonarr_naming().await;
    let targets = files
        .iter()
        .zip(&episodes)
        .map(|(file, episode)| {
            sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
                &item,
                std::slice::from_ref(episode),
                &file.path,
                &naming,
                file.path.file_stem().unwrap().to_str().unwrap(),
                &[],
                None,
            )
        })
        .collect::<Vec<_>>();

    let native_hash = monarr_core::usenet_job_id("usenet", b"<manual-nzb/>");
    let total_bytes = files.iter().map(|f| f.size_bytes).sum();
    let info = TransferInfo {
        id: native_hash.clone(),
        info_hash: native_hash.clone(),
        instance_id: "usenet".into(),
        backend: TransferBackendKind::Usenet,
        name: "Night.Ferry.S01.1080p.WEB-DL".into(),
        category: Some("tv".into()),
        client_state: Some("Completed".into()),
        total_bytes,
        downloaded_bytes: total_bytes,
        save_path: downloads.clone(),
        files,
        progress: 1.0,
        state: TransferState::Completed,
        added_at: now,
        completed_at: Some(now),
        ..Default::default()
    };
    let mut submitting = info.clone();
    submitting.state = TransferState::Checking;
    submitting.client_state = Some("submission_sending".into());
    assert!(
        manager
            .db
            .reserve_usenet_job(&submitting, &json!({"info": submitting}))
            .await?
    );
    manager
        .db
        .save_usenet_job(&info, &json!({"info": info}))
        .await?;
    assert!(matches!(
        manager.db.usenet_import(&native_hash).await?,
        monarr_db::UsenetImport::Ready(_)
    ));

    // A matching unbound native job must never auto-import on completion or sweep.
    assert!(deliver_completions(&manager, &info, 2).await.is_empty());
    assert!(manager
        .process_completed_transfer(&native_hash, &downloads)
        .await?
        .is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_no_unsolicited_import_state(&manager.db, &item.id, &native_hash, &targets).await?;
    drop(manager);

    // Restart and deliver both the unbound completion and a stale manual completion.
    let manager = open_manager(root, ImportMode::Copy).await?;
    manager
        .transfers
        .register_backend(Arc::new(NativeUsenetQueue))
        .await;
    assert!(deliver_completions(&manager, &info, 2).await.is_empty());
    assert!(manager
        .process_completed_transfer(&native_hash, &downloads)
        .await?
        .is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_no_unsolicited_import_state(&manager.db, &item.id, &native_hash, &targets).await?;

    manager.db.remove_usenet_job(&native_hash).await?;
    let mut stale = info.clone();
    let stale_hash = monarr_core::usenet_job_id("usenet", b"<stale-manual-nzb/>");
    stale.id = stale_hash.clone();
    stale.info_hash = stale_hash.clone();
    assert!(deliver_completions(&manager, &info, 2).await.is_empty());
    assert!(deliver_completions(&manager, &stale, 2).await.is_empty());
    assert!(manager
        .process_completed_transfer(&native_hash, &downloads)
        .await?
        .is_empty());
    assert!(manager
        .process_completed_transfer(&stale_hash, &downloads)
        .await?
        .is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_no_unsolicited_import_state(&manager.db, &item.id, &native_hash, &targets).await?;
    drop(manager);

    let manager = open_manager(root, ImportMode::Copy).await?;
    manager
        .transfers
        .register_backend(Arc::new(NativeUsenetQueue))
        .await;
    assert!(deliver_completions(&manager, &info, 2).await.is_empty());
    assert!(deliver_completions(&manager, &stale, 2).await.is_empty());
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert_no_unsolicited_import_state(&manager.db, &item.id, &native_hash, &targets).await?;
    Ok(())
}

async fn exercise_pack_recovery(mode: ImportMode, verified_handoff: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let SeededPack {
        manager,
        info,
        item,
        episodes,
        binding,
    } = seed_pack(dir.path(), mode, verified_handoff).await?;
    let downloads = info.save_path.clone();
    let movie = downloads.join("Unrelated.Movie.2025.mkv");
    let hash = info.info_hash.clone();
    let second = &info.files[1].path;
    let blocked = sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
        &item,
        &episodes[1..],
        second,
        &manager.load_sonarr_naming().await,
        second.file_stem().unwrap().to_str().unwrap(),
        &[],
        None,
    );
    fs::create_dir_all(blocked.parent().unwrap())?;
    // Even equal-length content at the intended path is not enough to claim it.
    fs::write(&blocked, b"payload X")?;
    let manager = if verified_handoff {
        // The queue committed the verified observation, then exited before publishing its event.
        drop(manager);
        let reopened = open_manager(dir.path(), mode).await?;
        let budget =
            monarr_kernel::ContainerMemoryBudget::from_cgroup_limit(Some(256 * monarr_kernel::MIB));
        let admission = SharedAdmissionController::new(&budget);
        admission.set_simulated_rss_bytes(Some(16 * monarr_kernel::MIB));
        reopened.set_admission(admission.clone());
        let held = admission
            .acquire(monarr_kernel::AdmissionKind::UsenetProcessing)
            .await?;
        assert_eq!(reopened.reconcile_pending_imports(None).await?, 0);
        assert!(reopened.db.list_media_files(None).await?.is_empty());
        drop(held);
        assert_eq!(reopened.reconcile_pending_imports(None).await?, 1);
        reopened
    } else {
        let imported = manager
            .process_completed_transfer(&hash, &downloads)
            .await?;
        assert_eq!(imported.len(), 1);
        manager
    };
    let initial = manager.db.list_media_files(None).await?;
    assert_eq!(initial.len(), 1);
    let first = &initial[0];
    assert_eq!(fs::read(&first.path)?, b"payload 1");
    assert_eq!(fs::read(&blocked)?, b"payload X");
    assert_receipt(&manager.db, &binding, TransferBindingState::ReadyToImport).await?;
    let nodes = manager.db.list_catalog_nodes(&item.id).await?;
    for (episode, expected) in episodes
        .iter()
        .zip([NodeStatus::Available, NodeStatus::Downloading])
    {
        let node = nodes.iter().find(|n| n.id == episode.id).unwrap();
        assert_eq!(node.status, expected);
    }
    assert_eq!(
        manager.db.get_catalog_item(&item.id).await?.unwrap().status,
        "partial"
    );
    drop(manager);

    // No second event. Reopen SQLite and recover from the persisted local manifest.
    fs::remove_file(&blocked)?;
    let mut manager = open_manager(dir.path(), mode).await?;
    let offline = dir.path().join("offline");
    fs::rename(&downloads, &offline)?;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(!blocked.exists());
    fs::rename(&offline, &downloads)?;
    manager
        .transfers
        .set_backend_enabled_predicate(Arc::new(|_| false));
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(!blocked.exists());
    manager
        .transfers
        .set_backend_enabled_predicate(Arc::new(|_| true));
    let movies_only = HashSet::from([MediaKind::Movie]);
    assert_eq!(
        manager
            .reconcile_pending_imports(Some(&movies_only))
            .await?,
        0
    );
    assert!(!blocked.exists());
    if verified_handoff {
        // Replace E02's bytes in place with E01. All persisted file stamps still match.
        overwrite_preserving_stamps(second, b"payload 1")?;
        assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
        assert!(!blocked.exists());
        let db = &manager.db;
        assert_receipt(db, &binding, TransferBindingState::ReadyToImport).await?;
        let rows = db.list_media_files_including_superseded(None).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, first.id);
        let slots = db.list_transfer_file_bindings_by_hash(&hash).await?;
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0].media_file_id.as_ref(), Some(&first.id));
        assert!(slots[1].media_file_id.is_none());
        let nodes = db.list_catalog_nodes(&item.id).await?;
        let missing = nodes.iter().find(|n| n.id == episodes[1].id).unwrap();
        assert_eq!(missing.status, NodeStatus::Downloading);
        // Repair the download without refreshing the trusted observation or emitting an event.
        overwrite_preserving_stamps(second, b"payload 2")?;
        assert_eq!(manager.reconcile_pending_imports(None).await?, 1);
    } else {
        // Even a byte-identical unowned file or seed link is not an import receipt.
        if mode == ImportMode::Copy {
            fs::copy(second, &blocked)?;
        } else {
            fs::hard_link(second, &blocked)?;
        }
        let stranger = StorageEngine::inspect_file(&blocked)?;
        assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
        assert_eq!(StorageEngine::inspect_file(&blocked)?.ino, stranger.ino);
        assert_eq!(manager.db.list_media_files(None).await?.len(), 1);
        fs::remove_file(&blocked)?;
        // Interrupt registration after the real exclusive publication.
        manager
            .db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER interrupt_import BEFORE INSERT ON media_files
             BEGIN SELECT RAISE(ABORT,'interrupted import'); END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
        assert_eq!(manager.db.list_media_files(None).await?.len(), 1);
        let orphan = StorageEngine::inspect_file(&blocked)?;
        drop(manager);
        manager = open_manager(dir.path(), mode).await?;
        manager
            .db
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER interrupt_import")
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        assert_eq!(manager.reconcile_pending_imports(None).await?, 1);
        assert_eq!(StorageEngine::inspect_file(&blocked)?.ino, orphan.ino);
    }
    assert_eq!(fs::read(&blocked)?, b"payload 2");
    let completed = manager.db.list_media_files(None).await?;
    assert_eq!(completed.len(), 2);
    let second_id = &completed.iter().find(|f| f.path == blocked).unwrap().id;
    assert_ne!(second_id, &first.id);
    drop(manager);
    let manager = open_manager(dir.path(), mode).await?;
    assert_eq!(manager.reconcile_pending_imports(None).await?, 0);
    assert!(manager
        .process_completed_transfer(&hash, &downloads)
        .await?
        .is_empty());
    let db = &manager.db;
    assert_receipt(db, &binding, TransferBindingState::Imported).await?;
    assert_eq!(
        db.get_catalog_item(&item.id).await?.unwrap().status,
        "available"
    );
    assert!(db.pending_transfer_import_hashes().await?.is_empty());
    let slots = db.list_transfer_file_bindings_by_hash(&hash).await?;
    assert_eq!(slots.len(), 2);
    let details = db.list_media_file_details_for_item(&item.id).await?;
    assert_eq!(details.len(), 2);
    for slot in slots {
        let id = slot.media_file_id.unwrap();
        let file = db.get_media_file(&id).await?.unwrap();
        assert_eq!((slot.dev, slot.ino), (Some(file.dev), Some(file.ino)));
        assert_eq!(&id, [&first.id, second_id][slot.file_index]);
        assert_eq!(file.source_info_hash.as_ref(), Some(&hash));
        assert_eq!(
            fs::read(&file.path)?,
            fs::read(&info.files[slot.file_index].path)?
        );
        let detail = details.iter().find(|d| d.media_file_id == id).unwrap();
        let episode = &episodes[slot.file_index];
        assert_eq!(slot.catalog_node_id.as_ref(), Some(&episode.id));
        assert_eq!(detail.node_ids, std::slice::from_ref(&episode.id));
        assert_eq!(
            detail.original_file_path.as_deref().map(Path::new),
            Some(info.files[slot.file_index].path.as_path())
        );
    }
    assert_eq!(db.list_media_files(None).await?.len(), 2);
    assert_eq!(
        db.list_media_files_including_superseded(None).await?.len(),
        2
    );
    assert_eq!(fs::read(&first.path)?, b"payload 1");
    assert_eq!(fs::read(&blocked)?, b"payload 2");
    assert_eq!(StorageEngine::inspect_file(&movie)?.nlink, 1);
    // Removing the queue entry revokes the old generation, even though
    // the original pack still exists on the mount.
    db.remove_usenet_job(&hash).await?;
    assert!(db.usenet_peer_fingerprint(&info).await.is_err());
    assert!(db
        .save_usenet_job(&info, &json!({"info":info}))
        .await
        .is_err());
    assert!(manager
        .process_completed_transfer(&hash, &downloads)
        .await?
        .is_empty());
    assert_receipt(db, &binding, TransferBindingState::Imported).await?;
    assert_eq!(db.list_media_files(None).await?.len(), 2);
    assert_eq!(fs::read(&first.path)?, b"payload 1");
    assert_eq!(fs::read(&blocked)?, b"payload 2");
    Ok(())
}

// Only the exact isolated child below arms these test-only checkpoints. Exiting
// skips Tokio and SQLite shutdown, the same cleanup that an abrupt stop misses.
static STOP_AT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub(super) fn publication_checkpoint(point: &str) {
    if STOP_AT.get().is_some_and(|selected| selected == point) {
        std::process::exit(86);
    }
}

#[derive(Clone)]
struct InstalledPause {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl InstalledPause {
    fn new() -> Self {
        Self {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            armed: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }
}

tokio::task_local! {
    static INSTALLED_PAUSE: InstalledPause;
}

pub(super) async fn pause_at_installed() {
    let Ok(pause) = INSTALLED_PAUSE.try_with(Clone::clone) else {
        return;
    };
    if !pause.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let released = pause.release.notified();
    pause.entered.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), released)
        .await
        .expect("installed pause timed out waiting for release");
}

#[tokio::test]
async fn usenet_publication_process_exit_and_startup_timer_replay() -> Result<()> {
    const ROOT: &str = "MONARR_TEST_PUBLICATION_ROOT";
    const STEP: &str = "MONARR_TEST_PUBLICATION_POINT";
    if let Some(root) = std::env::var_os(ROOT) {
        let path = PathBuf::from(root);
        assert!(path.join("library.db").is_file());
        let point = std::env::var(STEP).unwrap();
        assert_eq!(fs::read_to_string(path.join("fixture.scope"))?, point);
        let manager = open_manager(&path, ImportMode::Copy).await?;
        STOP_AT.set(point).unwrap();
        let hash = monarr_core::usenet_job_id(INSTANCE, b"<nzb/>");
        manager
            .process_completed_transfer(&hash, &path.join("downloads"))
            .await?;
        panic!("publication never reached requested checkpoint");
    }

    for step in [
        "prepared",
        "sidecar",
        "installed",
        "transaction",
        "committed",
    ] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("fixture.scope"), step)?;
        let SeededPack {
            manager,
            info,
            item,
            episodes,
            binding,
        } = seed_pack(root, ImportMode::Copy, false).await?;
        let original = &info.files[0].path;
        fs::write(original.with_extension("en.srt"), b"fixture subtitle")?;
        let target = sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
            &item,
            &episodes[..1],
            original,
            &manager.load_sonarr_naming().await,
            original.file_stem().unwrap().to_str().unwrap(),
            &[],
            None,
        );
        let subtitle = target.with_extension("en.srt");
        let seed = StorageEngine::inspect_file(original)?;
        drop(manager);
        let child_test = format!(
            "{}::usenet_publication_process_exit_and_startup_timer_replay",
            module_path!().split_once("::").unwrap().1
        );
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            tokio::process::Command::new(std::env::current_exe()?)
                .args(["--exact", &child_test, "--nocapture"])
                .env(ROOT, root)
                .env(STEP, step)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("publication child timed out")?;
        assert_eq!(output.status.code(), Some(86), "{step}: {output:?}");
        // File-backed managers hold an exclusive SQLite lock. Let a second
        // owner intervene between the interrupted publisher and its restart.
        let revoked = if step == "committed" {
            let other = Database::open(&root.join("library.db"))?;
            let stale = other
                .find_transfer_bindings_by_hash(&info.info_hash)
                .await?
                .remove(0);
            other
                .update_transfer_import_state(&stale, TransferBindingState::Held)
                .await?;
            Some(stale)
        } else {
            None
        };
        let reopened = open_manager(root, ImportMode::Copy).await?;
        assert_eq!(
            target.exists(),
            matches!(step, "installed" | "transaction" | "committed"),
            "{step}"
        );
        assert_eq!(subtitle.exists(), step != "prepared", "{step}");
        let before = target
            .exists()
            .then(|| StorageEngine::inspect_file(&target).unwrap());
        let subtitle_before = subtitle
            .exists()
            .then(|| StorageEngine::inspect_file(&subtitle).unwrap());
        let db = &reopened.db;
        assert_eq!(
            db.list_media_files(None).await?.len(),
            usize::from(step == "committed"),
            "{step}"
        );
        assert_eq!(
            db.reserved_import_events(&item.id).await?.len(),
            usize::from(step == "committed"),
            "{step}"
        );
        assert!(db.due_import_effects().await?.is_empty());
        assert!(db
            .list_catalog_nodes(&item.id)
            .await?
            .iter()
            .all(|n| n.status != NodeStatus::Available));
        if let Some(stale) = revoked {
            let file = db.list_media_files(None).await?.remove(0);
            let replay = IMPORT_BINDING
                .scope(
                    stale.id.clone(),
                    reopened.import_file_with_nodes_and_safety(
                        &item.id,
                        original,
                        original.file_stem().unwrap().to_str().unwrap(),
                        Some(info.info_hash.clone()),
                        std::slice::from_ref(&episodes[0].id),
                    ),
                )
                .await;
            assert!(matches!(replay, Err(MonarrError::Policy(_))));
            assert!(db.get_media_file_details(&file.id).await?.is_none());
            assert!(db
                .list_catalog_nodes(&item.id)
                .await?
                .iter()
                .all(|node| node.status != NodeStatus::Available));

            // Also exercise the last write independently. A worker may have
            // already prepared its event when the other connection intervened.
            let event = MonarrEvent::FileImported {
                catalog_item_id: item.id.clone(),
                kind: item.kind,
                source_path: original.clone(),
                dest_path: target.clone(),
                media_file_id: Some(file.id.clone()),
                hardlinked: false,
                is_upgrade: false,
                quality_label: Some(file.quality_label),
                release_group: None,
                custom_format_score: Some(file.score),
                season: Some(1),
                episode: Some(1),
                at: file.imported_at,
            };
            assert!(matches!(
                db.record_import_event(&event).await,
                Err(MonarrError::Policy(_))
            ));
            assert!(db
                .reserved_import_events(&item.id)
                .await?
                .contains(&file.id));
            assert!(db.due_import_effects().await?.is_empty());
            assert!(db.load_import_event(&file.id).await?.is_none());
            assert!(!db.claim_import_email(&file.id).await?);
            let held = db
                .find_transfer_bindings_by_hash(&info.info_hash)
                .await?
                .remove(0);
            assert_eq!(held.id, stale.id);
            assert_eq!(held.state, TransferBindingState::Held);
            db.update_transfer_import_state(&held, stale.state).await?;
        }
        // A boot scan may see the installed filename before the importer
        // reclaims its receipt. It must not grant playback or steal the slot.
        let sibling = target.with_extension("mkv.extra.mkv");
        let with_sibling = step == "transaction";
        if target.exists() {
            let committed = step == "committed";
            assert_eq!(
                db.discovery_publication_paths().await?.contains(&target),
                !committed
            );
            if !committed {
                // Exercise the final DB guard independently of the scan filter.
                let observed =
                    MediaFileEntry::discovered(&item.id, target.clone(), &fs::metadata(&target)?);
                assert!(matches!(
                    db.register_discovered_media(&[], vec![observed]).await,
                    Err(MonarrError::Policy(_))
                ));
            }
            let offline = root.join("offline");
            if step == "installed" {
                fs::rename(&info.save_path, &offline)?;
            }
            if with_sibling {
                fs::write(&sibling, b"independent edition")?;
            }
            let scan = |path, dry_run| {
                reopened.discover_and_catalog(DiscoverLibraryRequest {
                    roots: Some(vec![path]),
                    sync_arr: Some(false),
                    dry_run: Some(dry_run),
                    ..Default::default()
                })
            };
            let tv = root.join("tv");
            scan(tv.clone(), true).await?;
            assert_eq!(
                db.list_media_files(None).await?.len(),
                usize::from(committed)
            );
            #[cfg(unix)]
            if step == "installed" {
                let alias = root.join("shows");
                std::os::unix::fs::symlink(&tv, &alias)?;
                scan(alias, false).await?;
            }
            scan(tv, false).await?;
            let visible = db.list_media_files(None).await?;
            assert_eq!(
                visible.len(),
                usize::from(committed || with_sibling),
                "{step}"
            );
            if with_sibling {
                assert_eq!(visible[0].path, sibling);
                assert!(db.verified_media_file(&visible[0].id).await?.is_some());
            }
            if step == "installed" {
                assert!(!info.save_path.exists());
                #[cfg(unix)]
                {
                    // Restore the names and original inodes, but under a new
                    // directory. Even the final commit must detect the change.
                    fs::create_dir(&info.save_path)?;
                    let links = [original.clone(), original.with_extension("en.srt")];
                    for path in &links {
                        let actual = offline.join(path.file_name().unwrap());
                        fs::hard_link(&actual, path)?;
                        assert!(StorageEngine::inspect_file(path)?
                            .same_revision(&StorageEngine::inspect_file(&actual)?));
                    }
                    assert!(matches!(
                        reopened
                            .commit_installed_import_for_test(&item, &binding, original)
                            .await,
                        Err(MonarrError::Storage(_))
                    ));
                    assert!(db.list_media_files(None).await?.is_empty());
                    assert!(db.reserved_import_events(&item.id).await?.is_empty());
                    assert!(db.discovery_publication_paths().await?.contains(&target));
                    for path in links {
                        fs::remove_file(path)?;
                    }
                    fs::remove_dir(&info.save_path)?;
                }
                fs::rename(&offline, &info.save_path)?;
            }
        }
        // No new completion event and no explicit retry. Let the real startup tick find the work.
        let cancel = CancellationToken::new();
        let loop_task = reopened.handle_event_loop(cancel.clone());
        let watch = async {
            loop {
                if db
                    .pending_transfer_import_hashes()
                    .await
                    .unwrap()
                    .is_empty()
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            cancel.cancel();
        };
        tokio::time::timeout(std::time::Duration::from_secs(12), async {
            tokio::join!(loop_task, watch);
        })
        .await
        .unwrap_or_else(|_| panic!("startup did not recover {step}"));
        assert_receipt(db, &binding, TransferBindingState::Imported).await?;
        assert_eq!(fs::read(&target)?, b"payload 1");
        assert_eq!(fs::read(&subtitle)?, b"fixture subtitle");
        if let Some(staged) = before {
            assert_eq!(StorageEngine::inspect_file(&target)?.ino, staged.ino);
        }
        if let Some(staged) = subtitle_before {
            assert_eq!(StorageEngine::inspect_file(&subtitle)?.ino, staged.ino);
        }
        assert_eq!(StorageEngine::inspect_file(original)?, seed);
        assert_eq!(fs::read(original)?, b"payload 1");
        assert_eq!(
            fs::read(info.save_path.join("Unrelated.Movie.2025.mkv"))?,
            b"unrelated"
        );
        let ids = db.due_import_effects().await?;
        assert_eq!(ids.len(), 2, "{step}");
        let slots = db
            .list_transfer_file_bindings_by_hash(&info.info_hash)
            .await?;
        assert_eq!(slots.len(), 2);
        for slot in slots {
            let id = slot.media_file_id.unwrap();
            assert!(ids.contains(&id));
            assert_eq!(
                slot.catalog_node_id,
                Some(episodes[slot.file_index].id.clone())
            );
            assert!(matches!(
                db.load_import_event(&id).await?,
                Some(MonarrEvent::FileImported { .. })
            ));
        }
        drop(reopened);
        let again = open_manager(root, ImportMode::Copy).await?;
        assert_eq!(again.reconcile_pending_imports(None).await?, 0);
        assert_eq!(again.db.due_import_effects().await?, ids);
        let files = again.db.list_media_files_including_superseded(None).await?;
        assert_eq!(files.len(), 2 + usize::from(with_sibling));
        assert_eq!(files.iter().filter(|f| ids.contains(&f.id)).count(), 2);
        assert!(again.db.discovery_publication_paths().await?.is_empty());
        if with_sibling {
            assert_eq!(fs::read(&sibling)?, b"independent edition");
            assert!(files.iter().any(|f| f.path == sibling));
        }
    }
    Ok(())
}

#[tokio::test]
async fn stale_terminal_usenet_completion_replay_after_e01_upgrade() -> Result<()> {
    for mode in [ImportMode::Hardlink, ImportMode::Copy] {
        for verified_handoff in [false, true] {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            let SeededPack {
                manager,
                info,
                mut item,
                episodes,
                binding,
            } = seed_pack(root, mode, verified_handoff).await?;
            item.quality_profile = "hd-bluray-web".into();
            manager.db.upsert_catalog_item(&item).await?;

            let hash = info.info_hash.clone();
            let downloads = info.save_path.clone();
            let movie = downloads.join("Unrelated.Movie.2025.mkv");

            let imported = manager
                .process_completed_transfer(&hash, &downloads)
                .await?;
            assert_eq!(imported.len(), 2);
            assert_receipt(&manager.db, &binding, TransferBindingState::Imported).await?;

            let slots = manager
                .db
                .list_transfer_file_bindings_by_hash(&hash)
                .await?;
            assert_eq!(slots.len(), 2);
            let old_e01_id = slots[0].media_file_id.clone().unwrap();
            let e02_id = slots[1].media_file_id.clone().unwrap();
            let e02_file = manager.db.get_media_file(&e02_id).await?.unwrap();
            let e02_fs = StorageEngine::inspect_file(&e02_file.path)?;
            assert_eq!(fs::read(&e02_file.path)?, b"payload 2");

            // Upgrade only E01 via the real public import path.
            let upgrade_name = "Night.Ferry.S01E01.1080p.BluRay";
            let upgrade_src = root.join(format!("{upgrade_name}.mkv"));
            fs::write(&upgrade_src, b"upgraded payload 1")?;
            let better = manager
                .import_file_for_item(&item.id, &upgrade_src, upgrade_name, None)
                .await?;
            assert_ne!(better.media_file_id, old_e01_id);
            assert_eq!(
                manager
                    .db
                    .get_media_file_details(&better.media_file_id)
                    .await?
                    .unwrap()
                    .node_ids,
                vec![episodes[0].id.clone()]
            );
            // Superseded rows stay readable by ID for history, but cannot
            // be delivered as live media or import events.
            assert!(manager.db.load_import_event(&old_e01_id).await?.is_none());
            assert!(manager
                .db
                .list_media_files(None)
                .await?
                .iter()
                .all(|f| f.id != old_e01_id));

            let upgraded_fs = StorageEngine::inspect_file(&better.dest_path)?;
            assert_eq!(fs::read(&better.dest_path)?, b"upgraded payload 1");
            let seed_e01 = StorageEngine::inspect_file(&info.files[0].path)?;
            let seed_e02 = StorageEngine::inspect_file(&info.files[1].path)?;
            let seed_movie = StorageEngine::inspect_file(&movie)?;
            let upgrade_seed_fs = StorageEngine::inspect_file(&upgrade_src)?;

            let mut expected_active_ids = vec![better.media_file_id.clone(), e02_id.clone()];
            expected_active_ids.sort();
            let mut expected_all_ids = vec![
                old_e01_id.clone(),
                e02_id.clone(),
                better.media_file_id.clone(),
            ];
            expected_all_ids.sort();
            let mut effects_before = manager.db.due_import_effects().await?;
            effects_before.sort();
            assert_eq!(effects_before, expected_all_ids);
            assert!(manager
                .db
                .reserved_import_events(&item.id)
                .await?
                .is_empty());
            drop(manager);

            // Reopen and replay the stale terminal pack completion + recovery sweep.
            let manager = open_manager(root, mode).await?;
            assert!(manager
                .process_completed_transfer(&hash, &downloads)
                .await?
                .is_empty());
            assert_eq!(manager.reconcile_pending_imports(None).await?, 0);

            let db = &manager.db;
            assert!(db.transfer_work(false).await?.is_empty());
            assert!(db.transfer_work(true).await?.is_empty());
            assert!(db.pending_transfer_import_hashes().await?.is_empty());
            assert!(db.discovery_publication_paths().await?.is_empty());

            // Upgraded E01 and original E02 remain unchanged.
            let active = db.list_media_files(None).await?;
            let mut active_ids: Vec<String> = active.iter().map(|f| f.id.clone()).collect();
            active_ids.sort();
            assert_eq!(active_ids, expected_active_ids);
            let all = db.list_media_files_including_superseded(None).await?;
            let mut all_ids: Vec<String> = all.iter().map(|f| f.id.clone()).collect();
            all_ids.sort();
            assert_eq!(all_ids, expected_all_ids);

            let upgraded_after = db
                .verified_media_file(&better.media_file_id)
                .await?
                .unwrap();
            assert_eq!(upgraded_after.path, better.dest_path);
            assert_eq!(StorageEngine::inspect_file(&better.dest_path)?, upgraded_fs);
            assert_eq!(fs::read(&better.dest_path)?, b"upgraded payload 1");
            assert!(db.load_import_event(&old_e01_id).await?.is_none());

            let e02_after = db.verified_media_file(&e02_id).await?.unwrap();
            assert_eq!(e02_after.path, e02_file.path);
            assert_eq!(StorageEngine::inspect_file(&e02_file.path)?, e02_fs);
            assert_eq!(fs::read(&e02_file.path)?, b"payload 2");

            // Committed publish IDs, history, effects, and seed files are unchanged.
            let slots_after = db.list_transfer_file_bindings_by_hash(&hash).await?;
            assert_eq!(slots_after.len(), 2);
            assert_eq!(slots_after[0].media_file_id.as_ref(), Some(&old_e01_id));
            assert_eq!(slots_after[1].media_file_id.as_ref(), Some(&e02_id));
            assert_receipt(db, &binding, TransferBindingState::Imported).await?;
            let mut effects_after = db.due_import_effects().await?;
            effects_after.sort();
            assert_eq!(effects_after, effects_before);
            assert!(db.reserved_import_events(&item.id).await?.is_empty());
            assert!(matches!(
                db.load_import_event(&better.media_file_id).await?,
                Some(MonarrEvent::FileImported { .. })
            ));
            assert!(matches!(
                db.load_import_event(&e02_id).await?,
                Some(MonarrEvent::FileImported { .. })
            ));

            assert_eq!(StorageEngine::inspect_file(&info.files[0].path)?, seed_e01);
            assert_eq!(fs::read(&info.files[0].path)?, b"payload 1");
            assert_eq!(StorageEngine::inspect_file(&info.files[1].path)?, seed_e02);
            assert_eq!(fs::read(&info.files[1].path)?, b"payload 2");
            assert_eq!(StorageEngine::inspect_file(&movie)?, seed_movie);
            assert_eq!(fs::read(&movie)?, b"unrelated");
            assert_eq!(StorageEngine::inspect_file(&upgrade_src)?, upgrade_seed_fs);
            assert_eq!(fs::read(&upgrade_src)?, b"upgraded payload 1");
        }
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_rescan_while_installed_before_commit_grants_no_credit_and_recovers_unique_coverage(
) -> Result<()> {
    for mode in [ImportMode::Hardlink, ImportMode::Copy] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let SeededPack {
            manager,
            info,
            item,
            episodes,
            binding,
        } = seed_pack(root, mode, false).await?;

        let original_e01 = &info.files[0].path;
        let original_sub = original_e01.with_extension("en.srt");
        fs::write(&original_sub, b"fixture subtitle")?;

        let naming = manager.load_sonarr_naming().await;
        let target_e01 = sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
            &item,
            &episodes[..1],
            original_e01,
            &naming,
            original_e01.file_stem().unwrap().to_str().unwrap(),
            &[],
            None,
        );
        let target_sub = target_e01.with_extension("en.srt");
        let target_e02 = sonarr_radarr::plan_sonarr_import_path_with_mediainfo(
            &item,
            &episodes[1..],
            &info.files[1].path,
            &naming,
            info.files[1].path.file_stem().unwrap().to_str().unwrap(),
            &[],
            None,
        );

        let pause = InstalledPause::new();
        let entered = pause.entered.notified();
        let hash = info.info_hash.clone();
        let downloads = info.save_path.clone();
        let publisher = manager.clone();
        let publish_task = tokio::spawn(INSTALLED_PAUSE.scope(pause.clone(), async move {
            publisher
                .process_completed_transfer(&hash, &downloads)
                .await
        }));

        tokio::time::timeout(std::time::Duration::from_secs(10), entered)
            .await
            .expect("publisher timed out reaching installed checkpoint");

        // Use a separate reader manager sharing the same DB actor so manager-level
        // locks held by the paused publisher cannot block concurrent discovery.
        let reader = open_manager_with_db(root, mode, manager.db.clone()).await?;
        assert!(target_e01.exists());
        assert!(target_sub.exists());
        assert!(!target_e02.exists());
        assert!(reader
            .db
            .discovery_publication_paths()
            .await?
            .contains(&target_e01));

        let tv_root = root.join("tv");
        let report = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reader.discover_and_catalog(DiscoverLibraryRequest {
                roots: Some(vec![tv_root.clone()]),
                sync_arr: Some(false),
                dry_run: Some(false),
                ..Default::default()
            }),
        )
        .await
        .expect("concurrent discovery timed out")?;
        assert!(report.errors.is_empty());

        // Before commit_publication, no file credit, effects, or reader admission may exist.
        assert!(reader.db.list_media_files(None).await?.is_empty());
        assert!(reader
            .db
            .list_media_files_including_superseded(None)
            .await?
            .is_empty());
        assert!(reader.db.reserved_import_events(&item.id).await?.is_empty());
        assert!(reader.db.due_import_effects().await?.is_empty());
        assert!(reader
            .db
            .list_catalog_nodes(&item.id)
            .await?
            .iter()
            .all(|n| n.status != NodeStatus::Available));
        assert!(reader
            .db
            .list_transfer_file_bindings_by_hash(&info.info_hash)
            .await?
            .iter()
            .all(|slot| slot.media_file_id.is_none()));

        pause.release.notify_one();
        let imported = tokio::time::timeout(std::time::Duration::from_secs(10), publish_task)
            .await
            .expect("publisher timed out after release")
            .expect("publisher task panicked")?;
        assert_eq!(imported.len(), 2);

        drop(reader);
        drop(manager);

        let reopened = open_manager(root, mode).await?;
        assert_eq!(reopened.reconcile_pending_imports(None).await?, 0);
        assert!(reopened
            .process_completed_transfer(&info.info_hash, &info.save_path)
            .await?
            .is_empty());

        // Repeat non-dry scan after reopen must remain stable.
        for _ in 0..2 {
            let repeat = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                reopened.discover_and_catalog(DiscoverLibraryRequest {
                    roots: Some(vec![tv_root.clone()]),
                    sync_arr: Some(false),
                    dry_run: Some(false),
                    ..Default::default()
                }),
            )
            .await
            .expect("repeat discovery timed out")?;
            assert!(repeat.errors.is_empty());
        }

        let db = &reopened.db;
        assert!(db.discovery_publication_paths().await?.is_empty());
        assert_receipt(db, &binding, TransferBindingState::Imported).await?;
        assert_eq!(
            db.get_catalog_item(&item.id).await?.unwrap().status,
            "available"
        );
        assert_eq!(db.list_media_files(None).await?.len(), 2);
        assert_eq!(
            db.list_media_files_including_superseded(None).await?.len(),
            2
        );

        let details = db.list_media_file_details_for_item(&item.id).await?;
        assert_eq!(details.len(), 2);
        let slots = db
            .list_transfer_file_bindings_by_hash(&info.info_hash)
            .await?;
        assert_eq!(slots.len(), 2);

        let mut seen_ids = HashSet::new();
        let mut seen_paths = HashSet::new();
        for (slot, episode) in slots.iter().zip(episodes.iter()) {
            let id = slot.media_file_id.as_ref().unwrap();
            assert!(seen_ids.insert(id.clone()));
            let file = db.verified_media_file(id).await?.unwrap();
            assert!(seen_paths.insert(file.path.clone()));
            assert_eq!(slot.catalog_node_id.as_ref(), Some(&episode.id));
            let detail = details.iter().find(|d| d.media_file_id == *id).unwrap();
            assert_eq!(detail.node_ids, std::slice::from_ref(&episode.id));
        }
        assert!(seen_paths.contains(&target_e01));
        assert!(seen_paths.contains(&target_e02));

        assert_eq!(fs::read(&target_e01)?, b"payload 1");
        assert_eq!(fs::read(&target_sub)?, b"fixture subtitle");
        assert_eq!(fs::read(&target_e02)?, b"payload 2");
        assert_eq!(fs::read(&info.files[0].path)?, b"payload 1");
        assert_eq!(fs::read(&original_sub)?, b"fixture subtitle");
        assert_eq!(fs::read(&info.files[1].path)?, b"payload 2");
        assert_eq!(
            fs::read(info.save_path.join("Unrelated.Movie.2025.mkv"))?,
            b"unrelated"
        );
    }
    Ok(())
}
