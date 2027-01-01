use super::*;
use std::fs;

const TRACKER: &str = "http://127.0.0.1:9999/announce";
const EPISODE: &[u8] = &[0x11u8; 16_384];

async fn fixture(root: &Path, independent_link: bool) -> (NativeBtEngine, String, String) {
    let dl = root.join("dl");
    let season = dl.join("pack/s");
    fs::create_dir_all(&season).unwrap();
    fs::write(season.join("e.bin"), EPISODE).unwrap();
    fs::write(season.join("z.bin"), [0x22u8; 16_384]).unwrap();
    let episode_dir = if independent_link {
        let other = dl.join("other");
        fs::create_dir(&other).unwrap();
        fs::hard_link(season.join("e.bin"), other.join("e.bin")).unwrap();
        other
    } else {
        season
    };
    let db = Database::open_in_memory().unwrap();
    let engine = NativeBtEngine::new(
        BtNativeConfig {
            download_dir: dl.clone(),
            resume_dir: root.join("resume"),
            ..Default::default()
        },
        db.clone(),
        StorageEngine::new(db),
        EventBus::default(),
    )
    .unwrap();
    let pack = build_multi_file_test_torrent(
        TRACKER,
        "pack",
        &[
            ("s/z.bin", vec![0x22u8; 16_384]),
            ("s/e.bin", EPISODE.to_vec()),
        ],
        16_384,
        false,
    );
    let episode = build_test_torrent(TRACKER, "e.bin", EPISODE, false);
    let pack = engine
        .add_transfer(make_req(TransferSource::TorrentBytes(pack), Some(dl), true))
        .await
        .unwrap();
    let episode = engine
        .add_transfer(make_req(
            TransferSource::TorrentBytes(episode),
            Some(episode_dir),
            true,
        ))
        .await
        .unwrap();
    (engine, pack.info_hash, episode.info_hash)
}

async fn read_episode(engine: &NativeBtEngine, hash: &str, piece: u32) {
    let entry = engine.entries.read().await[hash].clone();
    let id = entry.metainfo_arc().info_hash_v1;
    let map = entry.piece_map_arc();
    let paths = map
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    engine.disk.invalidate_torrent(&id, &paths);
    let block = engine
        .disk
        .read_block(id, map, piece, 0, 16_384)
        .await
        .unwrap();
    assert_eq!(block.as_ref(), EPISODE);
}

fn held(result: Result<()>) {
    assert!(
        matches!(&result, Err(MonarrError::Policy(msg)) if msg.contains("another torrent")),
        "{result:?}"
    );
}

#[tokio::test]
async fn pack_and_episode_keep_shared_path_until_detached() {
    let tmp = tempdir().unwrap();
    let (engine, pack, episode) = fixture(tmp.path(), false).await;
    let dl = tmp.path().join("dl");
    let pack_entry = engine.entries.read().await[&pack].clone();
    let episode_entry = engine.entries.read().await[&episode].clone();
    let before = || {
        (
            pack_entry.lifecycle_epoch.load(Ordering::Acquire),
            episode_entry.lifecycle_epoch.load(Ordering::Acquire),
        )
    };
    let epoch = before();

    held(engine.set_location(&pack, &dl.join("moved")).await);
    held(engine.rename_folder(&pack, "s", "new").await);
    held(engine.rename_file(&episode, "e.bin", "renamed.bin").await);
    for policy in [DeletePolicy::SafeHardlink, DeletePolicy::ForceDelete] {
        held(
            engine
                .control_transfer(&pack, TransferAction::Remove, policy)
                .await,
        );
    }

    assert_eq!(
        before(),
        epoch,
        "held operations must not restart either job"
    );
    assert!(!dl.join("moved").exists());
    assert!(!dl.join("pack/new").exists());
    assert!(!dl.join("pack/s/renamed.bin").exists());
    assert!(
        dl.join("pack/s/z.bin").is_file(),
        "do not move earlier pack members"
    );
    read_episode(&engine, &pack, 1).await;
    read_episode(&engine, &episode, 0).await;

    engine
        .control_transfer(&episode, TransferAction::Remove, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    engine.rename_folder(&pack, "s", "new").await.unwrap();
    assert!(dl.join("pack/new/e.bin").is_file());
    read_episode(&engine, &pack, 1).await;
}

#[tokio::test]
async fn independent_hard_link_can_move_without_unseeding_pack() {
    let tmp = tempdir().unwrap();
    let (engine, pack, episode) = fixture(tmp.path(), true).await;
    let dl = tmp.path().join("dl");
    engine
        .rename_file(&episode, "e.bin", "renamed.bin")
        .await
        .unwrap();
    engine
        .set_location(&episode, &dl.join("moved"))
        .await
        .unwrap();
    assert!(!dl.join("other/renamed.bin").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let original = fs::metadata(dl.join("pack/s/e.bin")).unwrap();
        let moved = fs::metadata(dl.join("moved/renamed.bin")).unwrap();
        assert_eq!((original.dev(), original.ino()), (moved.dev(), moved.ino()));
        assert_eq!(original.nlink(), 2);
    }
    read_episode(&engine, &pack, 1).await;
    read_episode(&engine, &episode, 0).await;
}

#[tokio::test]
async fn enrollment_holds_renames_and_delete_before_stopping() {
    let tmp = tempdir().unwrap();
    let (engine, pack, _) = fixture(tmp.path(), true).await;
    let dl = tmp.path().join("dl");
    let entry = engine.entries.read().await[&pack].clone();
    // Give the registered seed a cancellation handle without contacting peers.
    let cancel = CancellationToken::new();
    *entry.swarm_cancel.lock().unwrap() = Some(cancel.clone());
    *entry.state.lock().unwrap() = TransferState::Seeding;
    entry.sync_state_atomic(TransferState::Seeding);
    let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
    fs::write(dl.join(".monarr-storage-pool"), b"enrolled").unwrap();
    assert!(engine
        .rename_file(&pack, "s/z.bin", "s/change.bin")
        .await
        .is_err());
    assert!(engine.rename_folder(&pack, "s", "new").await.is_err());
    assert!(engine
        .control_transfer(&pack, TransferAction::Remove, DeletePolicy::ForceDelete)
        .await
        .is_err());
    assert_eq!(entry.lifecycle_epoch.load(Ordering::Acquire), epoch);
    assert!(!cancel.is_cancelled());
    assert!(engine.entries.read().await.contains_key(&pack));
    assert!(dl.join("pack/s/z.bin").is_file());
    assert!(!dl.join("pack/new").exists());
}

#[tokio::test]
async fn paused_pack_keeps_its_missing_destination() {
    let tmp = tempdir().unwrap();
    let (engine, pack, episode) = fixture(tmp.path(), true).await;
    let dl = tmp.path().join("dl");
    let season = dl.join("pack/s");
    fs::rename(season.join("e.bin"), season.join("offline.bin")).unwrap();
    let entry = engine.entries.read().await[&episode].clone();
    let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);

    held(engine.set_location(&episode, &season).await);
    assert_eq!(entry.lifecycle_epoch.load(Ordering::Acquire), epoch);
    assert!(!season.join("e.bin").exists());
    assert!(dl.join("other/e.bin").is_file());
    read_episode(&engine, &episode, 0).await;
    fs::rename(season.join("offline.bin"), season.join("e.bin")).unwrap();
    read_episode(&engine, &pack, 1).await;
}

#[cfg(unix)]
#[tokio::test]
async fn aliased_root_cannot_take_a_paused_packs_missing_destination() {
    let tmp = tempdir().unwrap();
    let (engine, _, episode) = fixture(tmp.path(), true).await;
    let dl = tmp.path().join("dl");
    let season = dl.join("pack/s");
    fs::rename(season.join("e.bin"), season.join("offline.bin")).unwrap();
    let alias = dl.join("alias");
    std::os::unix::fs::symlink(&season, &alias).unwrap();
    held(engine.set_location(&episode, &alias).await);
    assert!(!season.join("e.bin").exists());
    read_episode(&engine, &episode, 0).await;
}

async fn admission_blocked(engine: &NativeBtEngine, path: &Path, torrent: Vec<u8>, paused: bool) {
    let meta = TorrentMetainfo::from_bytes(&torrent).unwrap();
    let mut request = make_req(
        TransferSource::TorrentBytes(torrent),
        Some(path.to_owned()),
        paused,
    );
    request.skip_hash_check = true;
    let result = engine.add_transfer(request).await;
    assert!(
        matches!(&result, Err(MonarrError::Policy(msg)) if msg.contains("shared payload")),
        "{result:?}"
    );
    assert!(!engine
        .entries
        .read()
        .await
        .contains_key(&meta.info_hash_v1_hex));
    assert!(!torrent_file_path(&engine.cfg.resume_dir, &meta.info_hash_v1_hex).exists());
}

#[tokio::test]
async fn admission_checks_name_and_hard_link_before_skip_hash_or_preallocation() {
    let tmp = tempdir().unwrap();
    let (engine, pack, episode) = fixture(tmp.path(), false).await;
    let dl = tmp.path().join("dl");
    let season = dl.join("pack/s");
    let bad = vec![0x33u8; 16_384];
    let entry = engine.entries.read().await[&pack].clone();
    let epoch = entry.lifecycle_epoch.load(Ordering::Acquire);

    admission_blocked(
        &engine,
        &season,
        build_test_torrent(TRACKER, "e.bin", &bad, false),
        true,
    )
    .await;
    // A conflicting final member must hold the whole pack before even the
    // first member can leave a placeholder.
    let conflict = build_multi_file_test_torrent(
        TRACKER,
        "pack",
        &[("new.bin", EPISODE.to_vec()), ("s/e.bin", bad.clone())],
        16_384,
        false,
    );
    admission_blocked(&engine, &dl, conflict, false).await;
    assert!(!dl.join("pack/new.bin").exists());

    fs::hard_link(season.join("e.bin"), dl.join("alias.bin")).unwrap();
    admission_blocked(
        &engine,
        &dl,
        build_test_torrent(TRACKER, "alias.bin", &bad, false),
        true,
    )
    .await;
    let alias = build_test_torrent(TRACKER, "alias.bin", EPISODE, false);
    let valid = engine
        .add_transfer(make_req(
            TransferSource::TorrentBytes(alias),
            Some(dl),
            true,
        ))
        .await
        .unwrap();
    read_episode(&engine, &valid.info_hash, 0).await;
    assert_eq!(entry.lifecycle_epoch.load(Ordering::Acquire), epoch);
    read_episode(&engine, &pack, 1).await;
    read_episode(&engine, &episode, 0).await;
}

#[tokio::test]
async fn shared_verified_episode_allows_an_incomplete_independent_pack_member() {
    let tmp = tempdir().unwrap();
    let (engine, pack, _) = fixture(tmp.path(), false).await;
    let dl = tmp.path().join("dl");
    let raw = build_multi_file_test_torrent(
        TRACKER,
        "pack",
        &[
            ("s/e.bin", EPISODE.to_vec()),
            ("new.bin", vec![0x33u8; 16_384]),
        ],
        16_384,
        false,
    );
    let added = engine
        .add_transfer(make_req(
            TransferSource::TorrentBytes(raw),
            Some(dl.clone()),
            true,
        ))
        .await
        .unwrap();
    let entry = engine.entries.read().await[&added.info_hash].clone();
    assert!(entry.picker.lock().unwrap().have().has(0));
    assert!(!entry.picker.lock().unwrap().have().has(1));
    assert!(!dl.join("pack/new.bin").exists());
    read_episode(&engine, &added.info_hash, 0).await;
    read_episode(&engine, &pack, 1).await;
}

#[tokio::test]
async fn concurrent_waiting_jobs_cannot_both_claim_a_missing_file() {
    let tmp = tempdir().unwrap();
    let (engine, _, _) = fixture(tmp.path(), false).await;
    let dl = tmp.path().join("dl");
    let req = |byte: u8| {
        make_req(
            TransferSource::TorrentBytes(build_test_torrent(
                TRACKER,
                "waiting.bin",
                &[byte; 16_384],
                false,
            )),
            Some(dl.clone()),
            true,
        )
    };
    let (a, b) = tokio::join!(engine.add_transfer(req(1)), engine.add_transfer(req(2)));
    assert!(matches!(
        (a, b),
        (Ok(_), Err(MonarrError::Policy(_))) | (Err(MonarrError::Policy(_)), Ok(_))
    ));
    assert_eq!(engine.entries.read().await.len(), 3);
}

#[cfg(feature = "bt-public-discovery")]
#[tokio::test]
async fn magnet_must_prove_shared_pieces_before_publishing_metadata() {
    let tmp = tempdir().unwrap();
    let (engine, pack, _) = fixture(tmp.path(), false).await;
    let season = tmp.path().join("dl/pack/s");
    for (byte, valid) in [(0x44u8, false), (0x22u8, true)] {
        let torrent = build_test_torrent(TRACKER, "z.bin", &[byte; 16_384], false);
        let meta = TorrentMetainfo::from_bytes(&torrent).unwrap();
        let raw_info = bencode::decode_with_raw_info(&torrent)
            .unwrap()
            .1
            .unwrap()
            .to_vec();
        let source = TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{}&dn=z.bin",
            meta.info_hash_v1_hex
        ));
        let added = engine
            .add_transfer(make_req(source, Some(season.clone()), true))
            .await
            .unwrap();
        let entry = engine.entries.read().await[&added.info_hash].clone();
        engine
            .coordinator
            .handle_ut_metadata_data(
                &entry,
                1,
                "127.0.0.1:6881".parse().unwrap(),
                0,
                raw_info.len(),
                raw_info,
            )
            .await;
        assert_eq!(entry.has_torrent_file.load(Ordering::Acquire), valid);
        if valid {
            assert_eq!(entry.current_state(), TransferState::Paused);
            assert!(entry.picker.lock().unwrap().have().has(0));
            assert_eq!(entry.downloaded_bytes.load(Ordering::Acquire), 16_384);
        } else {
            assert_eq!(entry.current_state(), TransferState::Error);
            assert!(entry.piece_map_arc().files.is_empty());
            assert!(entry
                .tracker_status
                .lock()
                .unwrap()
                .as_deref()
                .unwrap()
                .contains("shared payload"));
        }
    }
    assert_eq!(
        fs::read(season.join("z.bin")).unwrap(),
        vec![0x22u8; 16_384]
    );
    read_episode(&engine, &pack, 1).await;
}

#[cfg(feature = "bt-public-discovery")]
#[tokio::test]
async fn unresolved_magnet_display_name_is_never_moved_or_deleted() {
    let tmp = tempdir().unwrap();
    let (engine, _, _) = fixture(tmp.path(), false).await;
    let dl = tmp.path().join("dl");
    let other = tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::write(dl.join("hint.bin"), b"original").unwrap();
    let source = TransferSource::Magnet(
        "magnet:?xt=urn:btih:0101010101010101010101010101010101010101&dn=hint.bin".into(),
    );
    let added = engine
        .add_transfer(make_req(source, Some(dl.clone()), true))
        .await
        .unwrap();
    assert!(added.files.is_empty());
    engine.set_location(&added.info_hash, &other).await.unwrap();
    assert_eq!(fs::read(dl.join("hint.bin")).unwrap(), b"original");
    assert!(!other.join("hint.bin").exists());
    fs::write(other.join("hint.bin"), b"unrelated").unwrap();
    engine
        .control_transfer(
            &added.info_hash,
            TransferAction::Remove,
            DeletePolicy::ForceDelete,
        )
        .await
        .unwrap();
    let _cleanup_finished = engine.coordinator.path_changes.read().await;
    assert_eq!(fs::read(other.join("hint.bin")).unwrap(), b"unrelated");
}

#[tokio::test]
async fn restored_conflicting_writer_stops_without_touching_the_live_seed() {
    let tmp = tempdir().unwrap();
    let (engine, pack, _) = fixture(tmp.path(), false).await;
    let dl = tmp.path().join("dl");
    let season = dl.join("pack/s");
    let conflict = vec![0x44u8; 16_384];
    let raw = build_test_torrent(TRACKER, "z.bin", &conflict, false);
    let incoming = engine
        .add_transfer(make_req(
            TransferSource::TorrentBytes(raw),
            Some(dl.join("other")),
            true,
        ))
        .await
        .unwrap();
    let cfg = engine.cfg.clone();
    {
        // Model old fastresume files written before admission checked overlaps.
        let entries = engine.entries.read().await;
        let mut stale = entries[&incoming.info_hash].to_compact_state();
        stale.save_path = season.clone();
        stale.state = TransferState::Downloading;
        save_compact_state(&cfg.resume_dir, &stale).unwrap();
        let mut valid = entries[&pack].to_compact_state();
        valid.state = TransferState::Seeding;
        save_compact_state(&cfg.resume_dir, &valid).unwrap();
    }
    drop(engine);
    let db = Database::open_in_memory().unwrap();
    let engine =
        NativeBtEngine::new(cfg, db.clone(), StorageEngine::new(db), EventBus::default()).unwrap();
    let seed = engine.entries.read().await[&pack].clone();
    let writer = engine.entries.read().await[&incoming.info_hash].clone();
    let epoch = seed.lifecycle_epoch.load(Ordering::Acquire);
    assert_eq!(seed.current_state(), TransferState::Seeding);
    assert_eq!(writer.current_state(), TransferState::Downloading);
    let original = season.join("z.bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&original).unwrap().nlink(), 1);
    }
    let result = engine
        .disk
        .write_verified_piece(
            writer.metainfo_arc().info_hash_v1,
            writer.piece_map_arc(),
            0,
            conflict,
        )
        .await;
    assert!(
        matches!(&result, Err(err) if storage_io::is_protected_payload_error(err)),
        "{result:?}"
    );
    engine
        .coordinator
        .finish_piece_write(
            &writer,
            0,
            16_384,
            vec![],
            writer.lifecycle_epoch.load(Ordering::Acquire),
            result,
        )
        .await;
    assert_eq!(writer.current_state(), TransferState::Error);
    assert_eq!(seed.lifecycle_epoch.load(Ordering::Acquire), epoch);
    assert_eq!(seed.current_state(), TransferState::Seeding);
    let hash = seed.metainfo_arc().info_hash_v1;
    engine
        .disk
        .invalidate_torrent(&hash, std::slice::from_ref(&original));
    let bytes = engine
        .disk
        .read_block(hash, seed.piece_map_arc(), 0, 0, 16_384)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), &[0x22u8; 16_384]);

    // Releasing this claim preserves the other overlap on e.bin.
    engine
        .control_transfer(
            &incoming.info_hash,
            TransferAction::Remove,
            DeletePolicy::TorrentOnly,
        )
        .await
        .unwrap();
    let _cleanup_finished = engine.coordinator.path_changes.read().await;
    assert!(!engine.disk.shared_paths.contains(&original));
    assert!(engine.disk.shared_paths.contains(&season.join("e.bin")));
}
