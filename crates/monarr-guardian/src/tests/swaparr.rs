use super::*;
use monarr_core::{
    BindingMatchSource, CatalogItem, ImportMode, TransferBinding, TransferBindingState,
    TransferFileBinding,
};
use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
use monarr_storage::PreparedFile;
use serde_json::json;
use std::fs;

fn runner(db: &Database, router: &TransferRouter, events: &EventBus) -> CleanuperrRunner {
    let guardian = GuardianEngine::new(
        Default::default(),
        Vec::new(),
        db.clone(),
        router.clone(),
        events.clone(),
    );
    CleanuperrRunner::new(
        guardian,
        db.clone(),
        router.clone(),
        events.clone(),
        monarr_core::config::CleanuperrConfig {
            enabled: true,
            dry_run: false,
            ..Default::default()
        },
        MutationPolicy::default(),
    )
}

#[tokio::test]
async fn swaparr_review_keeps_stalled_writer_and_validates_imported_alternate() -> Result<()> {
    let dir = tempdir()?;
    let base = dir.path().canonicalize()?;
    let sqlite = base.join("swap.sqlite");
    let db = Database::open(&sqlite)?;
    let movie = CatalogItem {
        id: "movie".into(),
        kind: MediaKind::Movie,
        title: "Example".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: base.join("library"),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    fs::create_dir(&movie.root_path)?;
    db.upsert_catalog_item(&movie).await?;
    let downloads = base.join("downloads");
    fs::create_dir(&downloads)?;
    let backend = Arc::new(RecordingBackend::default());
    let router = TransferRouter::new(Default::default());
    router.register_backend(backend.clone()).await;
    let events = EventBus::default();
    let mut rx = events.subscribe();
    let source = "a".repeat(40);
    let alternate = "b".repeat(40);
    let quality = "WEBDL-1080p";
    for (hash, job, bytes, progress) in [
        (&source, "source", &b"part"[..], 0.5),
        (&alternate, "alternate", &b"complete"[..], 1.0),
    ] {
        let mut t = sample_transfer(0, 0., None);
        t.info_hash = hash.clone();
        t.id = hash.clone();
        t.instance_id = backend.instance_id().into();
        t.is_private = false;
        t.tracker_domain = None;
        t.added_at = Utc::now() - chrono::Duration::hours(3);
        t.save_path = downloads.clone();
        t.progress = progress;
        t.total_bytes = 8;
        t.downloaded_bytes = bytes.len() as u64;
        if hash == &source {
            t.state = TransferState::Downloading;
            t.client_state = Some("stalledDL".into());
            t.completed_at = None;
        }
        let path = downloads.join(format!("{job}.mkv"));
        fs::write(&path, bytes)?;
        t.files = vec![TransferFile {
            index: 0,
            path,
            size_bytes: t.total_bytes,
            verified_bytes: t.downloaded_bytes,
            progress,
            ..Default::default()
        }];
        let b = TransferBinding {
            id: job.into(),
            info_hash: hash.clone(),
            catalog_item_id: movie.id.clone(),
            node_ids: vec![],
            indexer_id: Some("indexer".into()),
            release_title: format!("Example.2024.WEB-DL.1080p-{job}"),
            grab_score: Some(10),
            grab_cf_score: 10,
            grab_explanation: json!({
                "accepted":true,"profile":"HD-1080p","total_score":10,"custom_format_score":10,
                "parsed":{"quality_label":quality,"edition":null}
            }),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: t.added_at,
            updated_at: t.added_at,
        };
        let a = if hash == &source {
            db.reserve_torrent(t.backend, &t.instance_id, t.category.clone(), &b)
                .await?
        } else {
            let err_plain = db
                .reserve_torrent(t.backend, &t.instance_id, t.category.clone(), &b)
                .await
                .unwrap_err();
            assert!(
                err_plain
                    .to_string()
                    .contains("conflicting active or pending video reservation"),
                "{err_plain}"
            );
            let err_explicit = db
                .reserve_torrent_target(t.backend, &t.instance_id, t.category.clone(), &b, true)
                .await
                .unwrap_err();
            assert!(
                err_explicit
                    .to_string()
                    .contains("conflicting active or pending video reservation"),
                "{err_explicit}"
            );
            let rep = db
                .reserve_replacement_torrent(
                    t.backend,
                    &t.instance_id,
                    t.category.clone(),
                    &source,
                    &b,
                )
                .await?;
            let mut b3 = b.clone();
            b3.id = "third".into();
            b3.info_hash = "c".repeat(40);
            b3.release_title = "Example.2024.WEB-DL.1080p-third".into();
            let err_third = db
                .reserve_replacement_torrent(
                    t.backend,
                    &t.instance_id,
                    t.category.clone(),
                    &source,
                    &b3,
                )
                .await
                .unwrap_err();
            assert!(matches!(err_third, MonarrError::Policy(_)), "{err_third}");
            rep
        };
        t.tags.push(a.marker());
        db.accept_torrent(&a.job_id, &t).await?;
        db.upsert_transfer(&t).await?;
        backend.transfers.write().unwrap().push(t);
    }
    let cleanup = runner(&db, &router, &events);
    assert_eq!(
        cleanup.review_replacement(&source, &alternate).await?["reason"],
        "missing_strikes"
    );
    for _ in 0..2 {
        assert_eq!(cleanup.run_once(None).await?.flagged, 0);
    }
    assert_eq!(
        cleanup.review_replacement(&source, &alternate).await?["reason"],
        "source_not_stalled"
    );
    let held = cleanup.run_once(None).await?;
    assert_eq!(held.outcomes[0].action_taken, "held_for_replacement");
    assert_eq!(
        cleanup.review_replacement(&source, &alternate).await?["verified"],
        false
    );
    let original = downloads.join("alternate.mkv");
    let dest = movie.root_path.join("Example.mkv");
    let roots = std::slice::from_ref(&downloads);
    let library = std::slice::from_ref(&movie.root_path);
    let video = PreparedFile::prepare(
        &original,
        &dest,
        &StorageEngine::inspect_file(&original)?,
        ImportMode::Hardlink,
        roots,
        library,
    )?;
    video.publish(roots, library)?;
    let id = video.installed()?;
    let file = MediaFileEntry {
        id: "file".into(),
        catalog_item_id: movie.id.clone(),
        path: dest.clone(),
        size_bytes: id.size_bytes,
        dev: id.dev,
        ino: id.ino,
        quality_label: quality.into(),
        score: 10,
        source_info_hash: Some(alternate.clone()),
        imported_at: Utc::now(),
    };
    db.insert_media_file(&file).await?;
    db.upsert_media_file_details(&MediaFileDetailsRow {
        media_file_id: file.id.clone(),
        node_ids: vec![],
        quality_json: json!({"quality":"webdl1080p","revision":{"version":1}}),
        custom_formats_json: json!([]),
        release_group: None,
        scene_name: None,
        edition: None,
        languages_json: json!(["English"]),
        original_file_path: Some(original.to_string_lossy().into_owned()),
        updated_at: Utc::now(),
    })
    .await?;
    db.record_import_event(&MonarrEvent::FileImported {
        catalog_item_id: movie.id.clone(),
        kind: movie.kind,
        source_path: original.clone(),
        dest_path: dest.clone(),
        hardlinked: true,
        media_file_id: Some(file.id.clone()),
        is_upgrade: false,
        quality_label: Some(quality.into()),
        release_group: None,
        custom_format_score: Some(10),
        season: None,
        episode: None,
        at: Utc::now(),
    })
    .await?;
    db.upsert_target_slots(
        Some("alternate"),
        &[TransferFileBinding {
            info_hash: alternate.clone(),
            file_index: 0,
            relative_path: "alternate.mkv".into(),
            size_bytes: id.size_bytes,
            catalog_item_id: movie.id.clone(),
            catalog_node_id: None,
            media_file_id: Some(file.id.clone()),
            dev: Some(id.dev),
            ino: Some(id.ino),
            match_source: BindingMatchSource::MetainfoSlot,
            confidence: 0.95,
            imported_at: Some(file.imported_at),
            updated_at: Utc::now(),
        }],
    )
    .await?;
    let alt = db
        .bindings_for_attempt(&alternate, Some("alternate"))
        .await?
        .remove(0);
    db.update_transfer_import_state(&alt, TransferBindingState::Seeding)
        .await?;
    let receipt_key = format!(
        "publication.import.v1.{}",
        json!([movie.id, "alternate", alternate, original])
    );
    let mut receipt = json!({"committed":true,"rename":false,"retire":false,"file":file,
        "kind":"movie","mode":ImportMode::Hardlink,"root":movie.root_path,"video":video,
        "companions":[],"binding":"another-writer"});
    db.set_kv(&receipt_key, &receipt).await?;
    assert_eq!(
        cleanup.review_replacement(&source, &alternate).await?["verified"],
        false
    );
    receipt["binding"] = json!("alternate");
    db.set_kv(&receipt_key, &receipt).await?;
    drop(cleanup);
    drop(db);
    let db = Database::open(&sqlite)?;
    let cleanup = runner(&db, &router, &events);
    let strikes = GuardianStore::new(db.clone())
        .load_cleanuperr_strikes()
        .await?;
    let proof = cleanup.review_replacement(&source, &alternate).await?;
    assert_eq!(proof["verified"], true, "{proof}");
    assert_eq!(proof["can_switch"], false);
    assert_eq!(proof["files"][0]["sha256"], video.sha256);
    assert_eq!(proof["source"]["attempt"]["job_id"], "source");
    assert_eq!(proof["alternate"]["attempt"]["job_id"], "alternate");
    assert!(!proof.to_string().contains(base.to_str().unwrap()));
    backend.transfers.write().unwrap()[0].is_private = true;
    assert_eq!(
        cleanup.review_replacement(&source, &alternate).await?["verified"],
        false
    );
    backend.transfers.write().unwrap()[0].is_private = false;
    backend.transfers.write().unwrap()[1].files[0].verified_bytes -= 1;
    assert_eq!(
        cleanup.review_replacement(&source, &alternate).await?["reason"],
        "alternate_incomplete"
    );
    backend.transfers.write().unwrap()[1].files[0].verified_bytes += 1;
    assert_eq!(
        GuardianStore::new(db.clone())
            .load_cleanuperr_strikes()
            .await?,
        strikes
    );
    assert_eq!(
        cleanup.run_once(None).await?.outcomes[0].action_taken,
        "held_for_replacement"
    );
    let tamper = fs::OpenOptions::new().write(true).open(&dest)?;
    fs::write(&dest, b"modified")?;
    tamper.set_modified(video.staged.modified_at.into())?;
    assert_eq!(
        cleanup.review_replacement(&source, &alternate).await?["reason"],
        "published_bytes_changed"
    );
    assert_eq!(fs::read(downloads.join("source.mkv"))?, b"part");
    assert_eq!(fs::read(&dest)?, b"modified");
    assert_eq!(
        db.bindings_for_attempt(&source, Some("source")).await?[0].state,
        TransferBindingState::Snatched
    );
    assert_eq!(
        db.bindings_for_attempt(&alternate, Some("alternate"))
            .await?[0]
            .state,
        TransferBindingState::Seeding
    );
    assert!(db.list_all_blocklist_entries().await?.is_empty());
    assert!(backend.removed.read().unwrap().is_empty());
    assert!(backend.tuned.read().unwrap().is_empty());
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(
            event,
            MonarrEvent::TransferFailed { .. } | MonarrEvent::ReleaseBlocklisted { .. }
        ));
    }
    Ok(())
}
