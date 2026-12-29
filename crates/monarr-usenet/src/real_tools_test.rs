use super::*;
use monarr_db::UsenetImport;
use std::process::Command;

fn nzb_file(name: &str, parts: &[(u32, usize, &str)]) -> String {
    let xml = String::from_utf8(make_nzb(name, parts)).unwrap();
    xml[xml.find("<file ").unwrap()..xml.find("</nzb>").unwrap()].to_owned()
}

#[tokio::test]
#[ignore = "requires par2/bsdtar fixture generators, sandbox and MONARR_TEST_WORKER_BIN"]
async fn real_par2_late_parity_recovers_zip_and_commits_exact_outputs() {
    late_parity_zip(false, false).await;
}

#[tokio::test]
#[ignore = "requires par2/bsdtar fixture generators, sandbox and MONARR_TEST_WORKER_BIN"]
async fn real_par2_late_parity_recovers_zip_from_hidden_recovery_volumes() {
    late_parity_zip(false, true).await;
}

#[tokio::test]
#[ignore = "requires real fixture generators, sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_par2_late_parity_recovers_zip_and_commits_exact_outputs() {
    late_parity_zip(true, false).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires real fixture generators, sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_hidden_parity_interrupt_before_recheck_resumes_without_refetch() {
    late_parity_zip(true, true).await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires real fixture generators, sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_par2_interrupt_after_repair_before_extract_resumes_with_saved_articles_and_rejects_damaged_control(
) {
    let dir = tempdir().unwrap();
    let fixture = tempdir().unwrap();
    let first = b"fixture episode one";
    let second = b"fixture episode two";
    let root = fixture.path();
    let archive =
        build_stored_zip_files(&[("series.S01E01.mkv", first), ("series.S01E02.mkv", second)]);
    std::fs::write(root.join("release.zip"), &archive).unwrap();
    write_par2_fixture(root, "release", &[("release.zip", &archive)], 32, true);
    assert!(archive.len() >= 96);

    let mut xml = format!(
        "<nzb>{}",
        nzb_file(
            "Release",
            &[
                (1, 32, "1@test"),
                (2, 32, "2@test"),
                (3, archive.len() - 64, "3@test"),
            ]
        )
    );
    let mut par_articles = ArticleMap::new();
    for entry in std::fs::read_dir(root).unwrap().flatten() {
        let name = entry.file_name().into_string().unwrap();
        if !name.ends_with(".par2") {
            continue;
        }
        let payload = std::fs::read(entry.path()).unwrap();
        let id = format!("par{}@test", par_articles.len());
        par_articles.insert(
            id.clone(),
            make_yenc_part(&name, payload.len(), 1, 1, 1, &payload),
        );
        xml += &nzb_file(&name, &[(1, payload.len(), &id)]);
    }
    xml += "</nzb>";
    let par_count = par_articles.len();
    assert!(par_count >= 2);

    // Phase 1: Serve only the first segment so article progress is persisted
    // before the remaining segments and PAR2 volumes arrive.
    let mut articles1 = ArticleMap::new();
    articles1.insert(
        "1@test".into(),
        make_yenc_part("release.zip", archive.len(), 1, 3, 1, &archive[..32]),
    );
    let (port1, calls1, _, stop1) = spawn_mock_nntp_server(articles1, None).await;
    let mut cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port: port1,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        }],
        download_dir: dir.path().join("raw"),
        ..Default::default()
    };
    cfg.processing.enabled = true;
    cfg.processing.repair = true;
    use_native_helpers(&mut cfg);

    let db_path = dir.path().join("jobs.db");
    let db = Database::open(&db_path).unwrap();
    let bus = EventBus::default();
    let mut events = bus.subscribe();
    let admission = SharedAdmissionController::detect();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone())
        .with_admission(admission.clone())
        .with_events(bus.clone());
    TransferBackend::health_check(&engine).await.unwrap();
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.clone().into_bytes(),
        )))
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    let err_job = wait_for_state(&engine, &job.id, TransferState::Error).await;
    assert_eq!(err_job.downloaded_bytes, 32);
    assert!(calls1.load(Ordering::SeqCst) >= 1);
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert!(events.try_recv().is_err());
    stop.cancel();
    worker.await.unwrap().unwrap();
    drop((engine, db));
    stop1.cancel();

    // Phase 2: Reopen with a server that lacks 1@test and 2@test. Completed
    // article 1@test must not be refetched; interrupt after repair+recheck,
    // immediately before archive extraction.
    let mut articles2 = par_articles.clone();
    articles2.insert(
        "3@test".into(),
        make_yenc_part("release.zip", archive.len(), 3, 3, 65, &archive[64..]),
    );
    let (port2, calls2, _, stop2) = spawn_mock_nntp_server(articles2, None).await;
    cfg.servers[0].port = port2;
    let db = Database::open(&db_path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone())
        .with_admission(admission.clone())
        .with_events(bus.clone());
    let reloaded = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(reloaded.state, TransferState::Error);
    assert_eq!(reloaded.downloaded_bytes, 32);
    let (tx, rx) = tokio::sync::oneshot::channel();
    processing::BEFORE_EXTRACT.set(Some(tx));
    engine
        .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    let scratch = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .expect("repair never reached pre-extraction boundary")
        .unwrap();
    assert!(scratch.starts_with(&job.save_path));
    assert_eq!(std::fs::read(scratch.join("release.zip")).unwrap(), archive);
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert!(events.try_recv().is_err());
    stop.cancel();
    worker.await.unwrap().unwrap();
    drop((engine, db));
    stop2.cancel();
    assert!(!scratch.exists());
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(calls2.load(Ordering::SeqCst), 2 + par_count);

    // Phase 3: Reopen offline and complete extraction + publication.
    cfg.servers.clear();
    let db = Database::open(&db_path).unwrap();
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone())
        .with_admission(admission.clone())
        .with_events(bus);
    let pending = engine.get_transfer(&job.id).await.unwrap().unwrap();
    assert_eq!(pending.state, TransferState::Queued);
    assert_eq!(pending.client_state.as_deref(), Some("verifying"));
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    let done = wait_for_state(&engine, &job.id, TransferState::Completed).await;
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(done.files.len(), 2);
    assert_eq!(std::fs::read(&done.files[0].path).unwrap(), first);
    assert_eq!(std::fs::read(&done.files[1].path).unwrap(), second);
    assert!(
        matches!(events.try_recv().unwrap(), MonarrEvent::TransferCompleted { save_path, .. } if save_path == done.files[0].path)
    );
    assert!(events.try_recv().is_err());
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Ready(_)
    ));
    stop.cancel();
    worker.await.unwrap().unwrap();
    drop(engine);

    let restarted = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    assert_eq!(
        restarted
            .get_transfer(&job.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Completed
    );
    {
        let jobs = restarted.inner.jobs.read().await;
        let promotion = jobs[&job.id].promotion.as_ref().unwrap();
        assert!(promotion.parity_checked);
        assert!(promotion.unpacked);
    }
    std::fs::write(&done.files[0].path, b"changed").unwrap();
    assert!(db.usenet_import(&job.id).await.is_err());

    // Phase 4: Damaged control exceeding PAR2 recovery blocks yields no manifest.
    let dmg_dir = tempdir().unwrap();
    let mut dmg_articles = par_articles;
    let mut corrupt_tail = archive[64..].to_vec();
    corrupt_tail[0] ^= 0xff;
    dmg_articles.insert(
        "3@test".into(),
        make_yenc_part("release.zip", archive.len(), 3, 3, 65, &corrupt_tail),
    );
    let (dmg_port, _, _, dmg_server_stop) = spawn_mock_nntp_server(dmg_articles, None).await;
    let mut dmg_cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port: dmg_port,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        }],
        download_dir: dmg_dir.path().join("raw"),
        ..Default::default()
    };
    dmg_cfg.processing.enabled = true;
    dmg_cfg.processing.repair = true;
    use_native_helpers(&mut dmg_cfg);
    let dmg_db_path = dmg_dir.path().join("jobs.db");
    let dmg_db = Database::open(&dmg_db_path).unwrap();
    let dmg_bus = EventBus::default();
    let mut dmg_events = dmg_bus.subscribe();
    let dmg_engine = UsenetEngine::new_with_db(dmg_cfg.clone(), dmg_db.clone())
        .with_admission(admission)
        .with_events(dmg_bus);
    let dmg_job = dmg_engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.into_bytes(),
        )))
        .await
        .unwrap();
    let dmg_stop = CancellationToken::new();
    let dmg_worker = tokio::spawn({
        let engine = dmg_engine.clone();
        let stop = dmg_stop.clone();
        async move { engine.run(stop).await }
    });
    let dmg_err = wait_for_state(&dmg_engine, &dmg_job.id, TransferState::Error).await;
    assert_eq!(dmg_err.client_state.as_deref(), Some("repair_exhausted"));
    assert!(
        dmg_err
            .tracker_status
            .as_deref()
            .unwrap_or("")
            .contains("insufficient"),
        "{:?}",
        dmg_err.tracker_status
    );
    assert!(matches!(
        dmg_db.usenet_import(&dmg_job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert!(matches!(
        dmg_events.try_recv().unwrap(),
        MonarrEvent::TransferFailed {
            ref info_hash,
            should_blocklist: false,
            auto_retry: false,
            ..
        } if info_hash == &dmg_job.info_hash
    ));
    assert!(dmg_events.try_recv().is_err());
    assert!(!dmg_job.save_path.join("series.S01E01.mkv").exists());
    assert!(!dmg_job.save_path.join("series.S01E02.mkv").exists());
    dmg_stop.cancel();
    dmg_worker.await.unwrap().unwrap();
    drop((dmg_engine, dmg_db));
    dmg_server_stop.cancel();

    let dmg_db = Database::open(&dmg_db_path).unwrap();
    let dmg_reopened = UsenetEngine::new_with_db(dmg_cfg, dmg_db.clone());
    let dmg_reloaded = dmg_reopened
        .get_transfer(&dmg_job.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dmg_reloaded.state, TransferState::Error);
    assert_eq!(
        dmg_reloaded.client_state.as_deref(),
        Some("repair_exhausted")
    );
    assert!(matches!(
        dmg_db.usenet_import(&dmg_job.id).await.unwrap(),
        UsenetImport::Pending
    ));
}

// Legacy configs must use the same Rust workers even when independent
// fixture generators are available on the test host.
fn use_legacy_settings(cfg: &mut UsenetConfig) {
    let mut settings = serde_json::to_value(&cfg.processing).unwrap();
    settings["archive_bin"] = "bsdtar".into();
    settings["par2_bin"] = "par2".into();
    cfg.processing = serde_json::from_value(settings).unwrap();
    assert_eq!(cfg.processing.archive_bin, "monarr-archive");
    assert_eq!(cfg.processing.par2_bin, "monarr-par2");
}

fn use_native_helpers(cfg: &mut UsenetConfig) {
    assert!(
        confined::executable("monarr-par2").is_some(),
        "set MONARR_TEST_WORKER_BIN to the absolute path of a usenet-enabled monarr"
    );
    cfg.processing.par2_bin = "monarr-par2".into();
    cfg.processing.archive_bin = "monarr-archive".into();
}

async fn late_parity_zip(native: bool, hidden: bool) {
    let dir = tempdir().unwrap();
    let fixture = tempdir().unwrap();
    let first = b"fixture episode one";
    let second = b"fixture episode two";
    let root = fixture.path();
    if native {
        let zip_bytes =
            build_stored_zip_files(&[("series.S01E01.mkv", first), ("series.S01E02.mkv", second)]);
        std::fs::write(root.join("release.zip"), &zip_bytes).unwrap();
        write_par2_fixture(root, "release", &[("release.zip", &zip_bytes)], 32, true);
    } else {
        std::fs::write(root.join("series.S01E01.mkv"), first).unwrap();
        std::fs::write(root.join("series.S01E02.mkv"), second).unwrap();
        assert!(Command::new("bsdtar")
            .args([
                "-cf",
                "release.zip",
                "--format",
                "zip",
                "series.S01E01.mkv",
                "series.S01E02.mkv"
            ])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("par2")
            .args(["create", "-q", "-s32", "-c2", "release.par2", "release.zip"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
    }
    let archive = std::fs::read(root.join("release.zip")).unwrap();
    let mut articles = ArticleMap::new();
    // A 32-byte gap exactly aligned to one recovery slice. The recovery files
    // are listed after it and arrive through the same one-connection server.
    articles.insert(
        "1@test".into(),
        make_yenc_part("release.zip", archive.len(), 1, 3, 1, &archive[..32]),
    );
    articles.insert(
        "3@test".into(),
        make_yenc_part("release.zip", archive.len(), 3, 3, 65, &archive[64..]),
    );
    let mut xml = format!(
        "<nzb>{}",
        nzb_file(
            "Release",
            &[
                (1, 32, "1@test"),
                (2, 32, "2@test"),
                (3, archive.len() - 64, "3@test")
            ]
        )
    );
    let mut hidden_volumes = Vec::new();
    for entry in std::fs::read_dir(root).unwrap().flatten() {
        let mut name = entry.file_name().into_string().unwrap();
        if !name.ends_with(".par2") {
            continue;
        }
        let payload = std::fs::read(entry.path()).unwrap();
        if hidden && name != "release.par2" {
            use sha2::{Digest, Sha256};
            name = hex::encode(Sha256::digest(&payload));
            hidden_volumes.push((name.clone(), payload.clone()));
        }
        let id = format!("par{}@test", articles.len());
        articles.insert(
            id.clone(),
            make_yenc_part(&name, payload.len(), 1, 1, 1, &payload),
        );
        xml += &nzb_file(&name, &[(1, payload.len(), &id)]);
    }
    xml += "</nzb>";
    let (port, calls, _, server_stop) = spawn_mock_nntp_server(articles, None).await;
    let mut cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        }],
        download_dir: dir.path().join("raw"),
        ..Default::default()
    };
    cfg.processing.enabled = true;
    cfg.processing.repair = true;
    if native {
        use_native_helpers(&mut cfg);
    } else {
        use_legacy_settings(&mut cfg);
    }
    let db = Database::open(&dir.path().join("jobs.db")).unwrap();
    let bus = EventBus::default();
    let mut events = bus.subscribe();
    let admission = SharedAdmissionController::detect();
    let playback = admission.acquire_ffmpeg().await.unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone())
        .with_admission(admission.clone())
        .with_events(bus.clone());
    TransferBackend::health_check(&engine).await.unwrap();
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.into_bytes(),
        )))
        .await
        .unwrap();
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    // Downloads can progress beside playback. PAR2 and extraction must wait
    // for the common heavy slot, with the job still recoverable in SQLite.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while admission.snapshot().heavy_waiting == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("repair never entered shared admission");
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert!(events.try_recv().is_err());
    let before_repair = calls.load(Ordering::SeqCst);
    let (engine, stop, worker) = if native {
        // The missing article was exhausted before the worker reached
        // admission. Reopen the paused checkpoint and resume verification
        // without making another provider request for that same gap.
        engine
            .control_transfer(&job.id, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        stop.cancel();
        worker.await.unwrap().unwrap();
        drop(engine);
        let reopened = UsenetEngine::new_with_db(cfg.clone(), db.clone())
            .with_admission(admission.clone())
            .with_events(bus.clone());
        assert_eq!(
            reopened.get_transfer(&job.id).await.unwrap().unwrap().state,
            TransferState::Paused
        );
        reopened
            .control_transfer(&job.id, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let stop = CancellationToken::new();
        let worker = tokio::spawn({
            let engine = reopened.clone();
            let stop = stop.clone();
            async move { engine.run(stop).await }
        });
        (reopened, stop, worker)
    } else {
        (engine, stop, worker)
    };
    let interrupted = (native && hidden).then(|| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        processing::REPAIRED.set(Some(tx));
        rx
    });
    drop(playback);
    let (engine, db, stop, worker) = if let Some(rx) = interrupted {
        let scratch = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
            .await
            .expect("hidden parity never reached repair")
            .unwrap();
        assert!(scratch.starts_with(&job.save_path));
        assert_eq!(std::fs::read(scratch.join("release.zip")).unwrap(), archive);
        assert!(matches!(
            db.usenet_import(&job.id).await.unwrap(),
            UsenetImport::Pending
        ));
        assert!(events.try_recv().is_err());
        stop.cancel();
        worker.await.unwrap().unwrap();
        drop((engine, db));
        assert!(!scratch.exists());
        assert_eq!(admission.snapshot().heavy_available, 1);
        assert_eq!(calls.load(Ordering::SeqCst), before_repair);
        let db = Database::open(&dir.path().join("jobs.db")).unwrap();
        assert!(matches!(
            db.usenet_import(&job.id).await.unwrap(),
            UsenetImport::Pending
        ));
        let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone())
            .with_admission(admission.clone())
            .with_events(bus);
        let pending = engine.get_transfer(&job.id).await.unwrap().unwrap();
        assert_eq!(pending.state, TransferState::Queued);
        assert_eq!(pending.client_state.as_deref(), Some("verifying"));
        let stop = CancellationToken::new();
        let worker = tokio::spawn({
            let engine = engine.clone();
            let stop = stop.clone();
            async move { engine.run(stop).await }
        });
        (engine, db, stop, worker)
    } else {
        (engine, db, stop, worker)
    };
    let done = wait_for_state(&engine, &job.id, TransferState::Completed).await;
    assert_eq!(calls.load(Ordering::SeqCst), before_repair);
    assert_eq!(admission.snapshot().heavy_available, 1);
    assert_eq!(done.files.len(), 2);
    assert_eq!(std::fs::read(&done.files[0].path).unwrap(), first);
    assert_eq!(std::fs::read(&done.files[1].path).unwrap(), second);
    assert!(
        matches!(events.try_recv().unwrap(),MonarrEvent::TransferCompleted{save_path,..} if save_path==done.files[0].path)
    );
    assert!(events.try_recv().is_err());
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Ready(_)
    ));
    assert!(!job.save_path.join("release.zip").exists());
    if hidden {
        assert!(job.save_path.join("release.par2").is_file());
        assert!(!hidden_volumes.is_empty());
        for (name, payload) in hidden_volumes {
            assert_eq!(std::fs::read(job.save_path.join(name)).unwrap(), payload);
        }
    }
    let part = part_file_path(&job.save_path, &job.id, 0, "release.zip");
    assert_ne!(std::fs::read(&part).unwrap(), archive);
    stop.cancel();
    worker.await.unwrap().unwrap();
    let requests = calls.load(Ordering::SeqCst);
    let restarted = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    assert_eq!(
        restarted
            .get_transfer(&job.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        TransferState::Completed
    );
    assert_eq!(calls.load(Ordering::SeqCst), requests);
    {
        let jobs = restarted.inner.jobs.read().await;
        let promotion = jobs[&job.id].promotion.as_ref().unwrap();
        assert!(promotion.parity_checked);
        assert!(promotion.unpacked);
    }
    std::fs::write(&done.files[0].path, b"changed").unwrap();
    assert!(db.usenet_import(&job.id).await.is_err());
    server_stop.cancel();

    // Destroy more than both recovery slices can restore. A failed attempt
    // must never rewrite the source or a hard-linked sibling.
    let damaged = vec![0u8; archive.len()];
    std::fs::write(root.join("release.zip"), &damaged).unwrap();
    std::fs::hard_link(root.join("release.zip"), root.join("sibling")).unwrap();
    let states = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().unwrap();
            (name == "release.zip" || name.ends_with(".par2")).then(|| FileState {
                sanitized_name: Some(name),
                expected_size: entry.metadata().unwrap().len(),
                finalized: true,
                ..Default::default()
            })
        })
        .collect::<Vec<_>>();
    let err = processing::prepare(
        &cfg,
        &root.canonicalize().unwrap(),
        "fixture",
        &states,
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, MonarrError::InsufficientPar2Recovery),
        "{err}"
    );
    assert!(err.to_string().contains("insufficient"), "{err}");
    let mut no_repair = cfg.clone();
    no_repair.processing.repair = false;
    let hold_err = processing::prepare(
        &no_repair,
        &root.canonicalize().unwrap(),
        "fixture",
        &states,
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(matches!(hold_err, MonarrError::Policy(_)), "{hold_err}");
    assert!(hold_err.to_string().contains("insufficient"), "{hold_err}");
    assert_eq!(std::fs::read(root.join("sibling")).unwrap(), damaged);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires process isolation and MONARR_TEST_WORKER_BIN"]
async fn native_encrypted_zip_authenticates_before_promotion_and_reuses_raw_inputs() {
    // pyzipper 0.4.0, AES-256 AE-2, Deflate, password with significant spaces.
    // Split inside the salt to exercise the multipart plan and open calls.
    let mut zip = hex::decode(concat!(
        "504b0304140001006300470b8c5d000000002c0000000e00000008000b00636c69702e6d6b76",
        "01990700020041450308006c1c4715d507998fa61541207215aee7bdd9634495da970bc34a2de",
        "735ce52e65877e3261a06b0cbec79dc61504b01021403140001006300470b8c5d000000002c00",
        "00000e00000008000b000000000000000000800100000000636c69702e6d6b76019907000200",
        "4145030800504b05060000000001000100410000005d0000000000"
    ))
    .unwrap();
    const ID: &str = "0123456789abcdef0123456789abcdef01234567";
    struct Password;
    #[async_trait::async_trait]
    impl ArchivePasswords for Password {
        async fn for_native_job(&self, id: &str) -> Result<Option<monarr_core::SecretString>> {
            assert_eq!(id, ID);
            Ok(Some(monarr_core::SecretString::new(" fixture ".to_owned())))
        }
    }

    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut cfg = UsenetConfig::default();
    use_native_helpers(&mut cfg);
    cfg.processing.enabled = true;
    cfg.processing.encrypted_zip = true;
    let cancel = CancellationToken::new();
    let mut states = Vec::new();
    for (name, data) in [("clip.zip.001", &zip[..57]), ("clip.zip.002", &zip[57..])] {
        std::fs::write(root.join(name), data).unwrap();
        states.push(FileState {
            sanitized_name: Some(name.into()),
            expected_size: data.len() as u64,
            finalized: true,
            ..Default::default()
        });
    }
    let err = processing::prepare(&cfg, &root, ID, &states, &cancel)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("requires a password"), "{err}");
    let open =
        || processing::prepare_with_passwords(&cfg, &root, ID, &states, &cancel, Some(&Password));
    let part = root.join("clip.zip.002");
    zip[92] ^= 1; // Last byte of the authentication tag.
    std::fs::write(&part, &zip[57..]).unwrap();
    assert!(open().await.is_err());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
    assert_eq!(std::fs::read(&part).unwrap(), zip[57..]);

    zip[92] ^= 1;
    std::fs::write(&part, &zip[57..]).unwrap();
    let files = open().await.unwrap().finish(&root, &cancel).await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read(&files[0].path).unwrap(), b"verified media");
    assert_eq!(std::fs::read(root.join("clip.zip.001")).unwrap(), zip[..57]);
    assert_eq!(std::fs::read(&part).unwrap(), zip[57..]);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires Info-ZIP, process isolation and MONARR_TEST_WORKER_BIN"]
async fn native_zip_volumes_preserve_disk_order_and_raw_inputs() {
    let source = tempdir().unwrap();
    let payload: Vec<_> = (0..163_150).map(|i| (i % 251) as u8).collect();
    std::fs::write(source.path().join("clip.mkv"), &payload).unwrap();
    for args in [&["-s", "64k", "release.zip"][..], &["flat.zip"]] {
        assert!(Command::new("zip")
            .current_dir(source.path())
            .args(["-q", "-0", "-X"])
            .args(args)
            .arg("clip.mkv")
            .status()
            .unwrap()
            .success());
    }
    let read = |name: &str| std::fs::read(source.path().join(name)).unwrap();
    let flat = read("flat.zip");
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    use_native_helpers(&mut cfg);
    let cancel = CancellationToken::new();
    for parts in [
        vec![
            ("Release.ZIP", read("release.zip")),
            ("release.z02", read("release.z02")),
            ("Release.Z01", read("release.z01")),
        ],
        vec![
            ("Show.ZIP.003", flat[131_072..].to_vec()),
            ("show.zip.002", flat[65_536..131_072].to_vec()),
            ("Show.zip.001", flat[..65_536].to_vec()),
        ],
    ] {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut states = Vec::new();
        for (name, data) in &parts {
            std::fs::write(root.join(name), data).unwrap();
            states.push(FileState {
                sanitized_name: Some((*name).into()),
                expected_size: data.len() as u64,
                finalized: true,
                ..Default::default()
            });
        }
        let prepared = processing::prepare(&cfg, &root, "test", &states, &cancel)
            .await
            .unwrap();
        let files = prepared.finish(&root, &cancel).await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(&files[0].path).unwrap(), payload);
        for (name, data) in &parts {
            assert_eq!(&std::fs::read(root.join(name)).unwrap(), data);
        }
        let count = || std::fs::read_dir(&root).unwrap().count();
        let before = count();
        let mut small = cfg.clone();
        small.processing.max_output_bytes = states.iter().map(|s| s.expected_size).sum::<u64>() - 1;
        let budget = processing::prepare(&small, &root, "test", &states, &cancel)
            .await
            .unwrap_err();
        assert!(budget.to_string().contains("byte limit"), "{budget}");
        // A modified middle piece must fail the decoded member's CRC.
        let (name, data) = &parts[1];
        let path = root.join(name);
        let mut damaged = data.clone();
        damaged[42] ^= 1;
        std::fs::write(&path, &damaged).unwrap();
        assert!(processing::prepare(&cfg, &root, "test", &states, &cancel)
            .await
            .is_err());
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
        assert_eq!(count(), before);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(source.path().join("release.z02"), &path).unwrap();
        let linked = processing::prepare(&cfg, &root, "test", &states, &cancel)
            .await
            .unwrap_err();
        assert!(linked.to_string().contains("redirected"), "{linked}");
        assert_eq!(count(), before);
        assert_eq!(std::fs::read(&files[0].path).unwrap(), payload);
    }
}

#[tokio::test]
#[ignore = "requires bsdtar fixture generator, sandbox and MONARR_TEST_WORKER_BIN"]
async fn pending_split_7z_resumes_after_enable_without_refetch() {
    pending_split_7z(false).await;
}

#[tokio::test]
#[ignore = "requires bsdtar fixture generator, sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_split_7z_resumes_after_enable_without_refetch() {
    pending_split_7z(true).await;
}

async fn pending_split_7z(native: bool) {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let data = if native {
        stored_7z_copy("clip.mkv", b"known media content")
    } else {
        std::fs::write(root.join("clip.mkv"), b"known media content").unwrap();
        assert!(Command::new("bsdtar")
            .env("COPYFILE_DISABLE", "1")
            .args(["--format", "7zip", "-cf", "release.7z", "clip.mkv"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
        std::fs::read(root.join("release.7z")).unwrap()
    };
    let mut articles = ArticleMap::new();
    let mut xml = "<nzb>".to_owned();
    let parts: Vec<_> = data
        .chunks(data.len().div_ceil(2))
        .enumerate()
        .map(|(idx, bytes)| (format!("release.7z.{:03}", idx + 1), bytes))
        .collect();
    for (idx, (name, bytes)) in parts.iter().enumerate() {
        let msg = format!("part{idx}@test");
        articles.insert(
            msg.clone(),
            make_yenc_part(name, bytes.len(), 1, 1, 1, bytes),
        );
        xml += &nzb_file(name, &[(1, bytes.len(), &msg)]);
    }
    xml += "</nzb>";
    let (port, calls, _, server_stop) = spawn_mock_nntp_server(articles, None).await;
    let mut cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        }],
        download_dir: root.join("raw"),
        ..Default::default()
    };
    let db = Database::open(&root.join("db.sqlite")).unwrap();
    let bus = EventBus::default();
    let mut events = bus.subscribe();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone()).with_events(bus.clone());
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.into_bytes(),
        )))
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let e = engine.clone();
        let c = stop.clone();
        async move { e.run(c).await }
    });
    let pending = wait_for_state(&engine, &job.id, TransferState::Checking).await;
    assert_eq!(pending.client_state.as_deref(), Some("pending_unpack"));
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert!(events.try_recv().is_err());
    stop.cancel();
    worker.await.unwrap().unwrap();
    server_stop.cancel();
    cfg.processing.enabled = true;
    if native {
        use_native_helpers(&mut cfg);
    } else {
        use_legacy_settings(&mut cfg);
    }
    cfg.servers.clear();
    #[cfg(unix)]
    if native {
        use std::os::unix::fs::PermissionsExt;
        let missing_worker = tempdir().unwrap();
        let worker_dir = missing_worker.path().canonicalize().unwrap();
        std::fs::set_permissions(&worker_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        cfg.processing.worker_dir = Some(worker_dir);
        let missing = UsenetEngine::new_with_db(cfg.clone(), db.clone()).with_events(bus.clone());
        let stop = CancellationToken::new();
        let worker = tokio::spawn({
            let e = missing.clone();
            let c = stop.clone();
            async move { e.run(c).await }
        });
        let held = wait_for_state(&missing, &job.id, TransferState::Checking).await;
        assert_eq!(held.client_state.as_deref(), Some("pending_unpack"));
        assert_eq!(
            held.tracker_status.as_deref(),
            Some("archive helper or its sandbox is unavailable, inputs retained")
        );
        assert_eq!(held.files.len(), parts.len());
        for (idx, (name, bytes)) in parts.iter().enumerate() {
            assert_eq!(held.files[idx].index, idx);
            assert_eq!(held.files[idx].path, pending.save_path.join(name));
            assert_eq!(held.files[idx].size_bytes, bytes.len() as u64);
        }
        assert!(!missing.status().await.archive_extract);
        assert!(matches!(
            db.usenet_import(&job.id).await.unwrap(),
            UsenetImport::Pending
        ));
        assert!(events.try_recv().is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(!pending.save_path.join("clip.mkv").exists());
        assert_eq!(
            std::fs::read_dir(&pending.save_path).unwrap().count(),
            parts.len()
        );
        for (name, bytes) in &parts {
            assert_eq!(std::fs::read(pending.save_path.join(name)).unwrap(), *bytes);
        }
        stop.cancel();
        worker.await.unwrap().unwrap();
        cfg.processing.worker_dir = None;
    }
    let resumed = UsenetEngine::new_with_db(cfg, db.clone()).with_events(bus);
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let e = resumed.clone();
        let c = stop.clone();
        async move { e.run(c).await }
    });
    let complete = wait_for_state(&resumed, &job.id, TransferState::Completed).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(complete.files.len(), 1);
    assert_eq!(
        std::fs::read(&complete.files[0].path).unwrap(),
        b"known media content"
    );
    assert!(matches!(
        events.try_recv().unwrap(),
        MonarrEvent::TransferCompleted { .. }
    ));
    assert!(events.try_recv().is_err());
    stop.cancel();
    worker.await.unwrap().unwrap();
}

/// Minimal RAR 4.x stored-file fixture. Header checksums and split flags are
/// generated locally, so tests never need proprietary writers or posted data.
fn stored_rar(payload: &[u8], part: &[u8], before: bool, after: bool) -> Vec<u8> {
    fn block(output: &mut Vec<u8>, kind: u8, flags: u16, body: &[u8]) {
        let mut header = vec![kind];
        header.extend(flags.to_le_bytes());
        header.extend(((body.len() + 7) as u16).to_le_bytes());
        header.extend(body);
        output.extend((crc32(&header) as u16).to_le_bytes());
        output.extend(header);
    }
    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    let volume = if after && !before {
        0x101
    } else {
        u16::from(before)
    };
    block(&mut out, 0x73, volume, &[0; 6]);
    let name = b"series.S01E01.mkv";
    let mut header = Vec::new();
    header.extend((part.len() as u32).to_le_bytes());
    header.extend((payload.len() as u32).to_le_bytes());
    header.push(3); // Unix
    header.extend(crc32(if after { part } else { payload }).to_le_bytes());
    header.extend([0; 4]); // timestamp
    header.extend([20, 0x30]); // v2.0 reader, stored data
    header.extend((name.len() as u16).to_le_bytes());
    header.extend(0o100644u32.to_le_bytes());
    header.extend(name);
    let flags = 0x8000 | u16::from(before) | (u16::from(after) << 1);
    block(&mut out, 0x74, flags, &header);
    out.extend(part);
    block(&mut out, 0x7b, u16::from(after), &[]);
    out
}

#[tokio::test]
#[ignore = "requires sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_stored_rar4_verifies_payload_before_promotion() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let payload = b"test data for media";
    let mut archive = stored_rar(payload, payload, false, false);
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    use_native_helpers(&mut cfg);
    let cancel = CancellationToken::new();
    let states = [FileState {
        sanitized_name: Some("full.rar".into()),
        expected_size: archive.len() as u64,
        finalized: true,
        ..Default::default()
    }];
    let input = root.join("full.rar");
    std::fs::write(&input, &archive).unwrap();
    let prepared = processing::prepare(&cfg, &root, "test", &states, &cancel)
        .await
        .unwrap();
    let outputs = prepared.finish(&root, &cancel).await.unwrap();
    assert_eq!(outputs.len(), 1);
    assert_eq!(std::fs::read(&outputs[0].path).unwrap(), payload);
    let offset = archive
        .windows(payload.len())
        .position(|w| w == payload)
        .unwrap();
    archive[offset] ^= 1;
    std::fs::write(&input, &archive).unwrap();
    assert!(processing::prepare(&cfg, &root, "test", &states, &cancel)
        .await
        .is_err());
    assert_eq!(std::fs::read(&outputs[0].path).unwrap(), payload);
}

#[tokio::test]
#[ignore = "requires sandbox and MONARR_TEST_WORKER_BIN"]
async fn real_stored_rar_requires_all_volumes_in_order() {
    stored_rar_volumes(false).await;
}

#[tokio::test]
#[ignore = "requires sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_stored_rar_requires_all_volumes_in_order() {
    stored_rar_volumes(true).await;
}

async fn stored_rar_volumes(native: bool) {
    let payload = b"test data for media";
    let full = stored_rar(payload, payload, false, false);
    let first = stored_rar(payload, &payload[..10], false, true);
    let last = stored_rar(payload, &payload[10..], true, false);
    let mut damaged = last.clone();
    let index = damaged
        .windows(payload.len() - 10)
        .position(|p| p == &payload[10..])
        .unwrap();
    damaged[index] ^= 1;
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    if native {
        use_native_helpers(&mut cfg);
    } else {
        use_legacy_settings(&mut cfg);
    }
    let cancel = CancellationToken::new();
    for (names, valid) in [
        (vec![("full.rar", &full)], true),
        (
            vec![("series.part02.rar", &last), ("series.part01.rar", &first)],
            true,
        ),
        (vec![("series.rar", &first), ("series.r00", &last)], true),
        (vec![("Series.RAR", &first), ("Series.R00", &last)], true),
        (vec![("series.part01.rar", &first)], false),
        (vec![("series.part02.rar", &last)], false),
        (
            vec![("series.part01.rar", &first), ("series.part03.rar", &last)],
            false,
        ),
    ] {
        // Keep the original volume spelling on case-insensitive filesystems.
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut states = Vec::new();
        for (name, bytes) in names {
            std::fs::write(root.join(name), bytes).unwrap();
            states.push(FileState {
                sanitized_name: Some(name.to_owned()),
                expected_size: bytes.len() as u64,
                finalized: true,
                ..Default::default()
            });
        }
        let result = processing::prepare(&cfg, &root, "test", &states, &cancel).await;
        if valid {
            let outputs = result.unwrap().finish(&root, &cancel).await.unwrap();
            assert_eq!(outputs.len(), 1);
            assert_eq!(std::fs::read(&outputs[0].path).unwrap(), payload);
        } else {
            assert!(result.is_err(), "incomplete RAR was promoted");
        }
        for state in &states {
            assert!(root.join(state.sanitized_name.as_ref().unwrap()).is_file());
        }
    }
    if native {
        // A complete first volume must never cause an unconsumed tail to be ignored.
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for (a, b) in [
            (&full, &last),
            (&last, &first),
            (&first, &damaged),
            (&first, &first),
        ] {
            let mut states = Vec::new();
            for (name, bytes) in [("bad.rar", a), ("bad.r00", b)] {
                std::fs::write(root.join(name), bytes).unwrap();
                states.push(FileState {
                    sanitized_name: Some(name.into()),
                    expected_size: bytes.len() as u64,
                    finalized: true,
                    ..Default::default()
                });
            }
            assert!(processing::prepare(&cfg, &root, "test", &states, &cancel)
                .await
                .is_err());
            assert_eq!(&std::fs::read(root.join("bad.rar")).unwrap(), a);
            assert_eq!(&std::fs::read(root.join("bad.r00")).unwrap(), b);
        }
    }
}

#[tokio::test]
#[ignore = "requires bsdtar, platform isolation and MONARR_TEST_WORKER_BIN"]
async fn native_stream_round_trips_multi_file_archives_and_rejects_a_bad_trailer() {
    let temp = tempdir().unwrap();
    let source = tempdir().unwrap();
    let source = source.path().canonicalize().unwrap();
    let raw = temp.path().canonicalize().unwrap();
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    use_native_helpers(&mut cfg);
    let season = source.join("season");
    std::fs::create_dir(&season).unwrap();
    let payload: Vec<_> = (0..300_001).map(|i| (i % 251) as u8).collect();
    let member = format!("season/{}.mkv", "series.".repeat(18));
    std::fs::write(source.join(&member), &payload).unwrap();
    std::fs::write(season.join("one.srt"), b"hello").unwrap();
    std::fs::write(season.join("sample.mkv"), b"skip").unwrap();
    let cancel = CancellationToken::new();
    for (name, format, mode) in [
        ("show.zip", "zip", "-cf"),
        ("show.7z", "7zip", "-cf"),
        ("show.tar", "pax", "-cf"),
        ("show.tgz", "pax", "-czf"),
        ("show.tar.xz", "pax", "-cJf"),
        ("show.tar.bz2", "pax", "-cjf"),
    ] {
        let archive = raw.join(name);
        assert!(Command::new("bsdtar")
            .env("COPYFILE_DISABLE", "1")
            .current_dir(&source)
            .args(["--format", format, mode])
            .arg(&archive)
            .arg("season")
            .status()
            .unwrap()
            .success());
        let mut bytes = std::fs::read(&archive).unwrap();
        let states = [FileState {
            sanitized_name: Some(name.into()),
            expected_size: bytes.len() as u64,
            finalized: true,
            ..Default::default()
        }];
        let stage = processing::prepare(&cfg, &raw, "test", &states, &cancel)
            .await
            .unwrap();
        let files = stage.finish(&raw, &cancel).await.unwrap();
        assert_eq!(files.len(), 2);
        let video = files.iter().find(|f| f.path.ends_with(&member)).unwrap();
        assert_eq!(std::fs::read(&video.path).unwrap(), payload);
        assert_eq!(
            std::fs::read(video.path.with_file_name("one.srt")).unwrap(),
            b"hello"
        );
        assert!(!video.path.with_file_name("sample.mkv").exists());
        assert_eq!(std::fs::read(&archive).unwrap(), bytes);
        if matches!(name, "show.tgz" | "show.tar.xz" | "show.tar.bz2") {
            // Neither an early trailer rejection nor a late decoder error
            // after streaming media may leak a stage or overwrite a prior import.
            let trailer = bytes.len() - 8;
            bytes[trailer] ^= 1;
            std::fs::write(&archive, &bytes).unwrap();
            let before = std::fs::read_dir(&raw).unwrap().count();
            assert!(processing::prepare(&cfg, &raw, "test", &states, &cancel)
                .await
                .is_err());
            assert_eq!(std::fs::read_dir(&raw).unwrap().count(), before);
            assert_eq!(std::fs::read(&archive).unwrap(), bytes);
            assert_eq!(std::fs::read(&video.path).unwrap(), payload);
        }
    }
}

#[tokio::test]
#[ignore = "requires par2cmdline, sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_par2_reorders_slices_without_parity_rows_in_private_scratch() {
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let input = root.join("clip.mkv");
    let original = (0..129).map(|i| (i * 17) as u8).collect::<Vec<_>>();
    std::fs::write(&input, &original).unwrap();
    write_par2_fixture(&root, "clip", &[("clip.mkv", &original)], 32, true);
    // Only the index and the displaced data participate. No recovery volume
    // can be opened by this worker and verification must never change bytes.
    let mut displaced = original.clone();
    displaced[..128].rotate_left(32);
    std::fs::write(&input, &displaced).unwrap();
    let states = ["clip.par2", "clip.mkv"].map(|name| FileState {
        sanitized_name: Some(name.into()),
        expected_size: root.join(name).metadata().unwrap().len(),
        finalized: true,
        ..Default::default()
    });
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    cfg.processing.repair = false;
    use_native_helpers(&mut cfg);
    let token = CancellationToken::new();
    let err = processing::prepare(&cfg, &root, "reorder", &states, &token)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("repair disabled"), "{err}");
    cfg.processing.repair = true;
    let prepared = processing::prepare(&cfg, &root, "reorder", &states, &token)
        .await
        .unwrap();
    let outputs = prepared.finish(&root, &token).await.unwrap();
    assert_eq!(outputs.len(), 1);
    assert_eq!(std::fs::read(&outputs[0].path).unwrap(), original);
    assert_eq!(std::fs::read(&input).unwrap(), displaced);
}

#[tokio::test]
#[ignore = "requires par2cmdline, sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_par2_resolves_only_unique_intact_payload_names_in_scratch() {
    use sha2::{Digest, Sha256};
    use std::fs;

    const OPAQUE: &str = "5cf2aba3679eb84cf17a7b271b5fdd98";
    const OTHER: &str = "59db4604db1c3ab43cbf870ef51aa972";
    let temp = tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let video: Vec<_> = (0..16_641).map(|n| (n % 251) as u8).collect();
    let subtitle = b"1\n00:00:01,000 --> 00:00:02,000\nFixture\n";
    fs::write(root.join("episode.mkv"), &video).unwrap();
    fs::write(root.join("episode.srt"), subtitle).unwrap();
    write_par2_fixture(
        &root,
        "set",
        &[("episode.mkv", &video), ("episode.srt", subtitle)],
        4096,
        true,
    );
    fs::rename(root.join("episode.mkv"), root.join(OPAQUE)).unwrap();
    let volume = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name.starts_with("set.vol") && name.ends_with(".par2"))
        .unwrap();
    let state = |name: &str| {
        let bytes = fs::read(root.join(name)).unwrap();
        FileState {
            sanitized_name: Some(name.into()),
            expected_size: bytes.len() as u64,
            expected_crc: Some(crc32(&bytes)),
            digest: Some(hex::encode(Sha256::digest(&bytes))),
            finalized: true,
            ..Default::default()
        }
    };
    let mut cfg = UsenetConfig::default();
    cfg.processing.enabled = true;
    cfg.processing.repair = true;
    use_native_helpers(&mut cfg);
    let cancel = CancellationToken::new();
    let mut states = vec![state(OPAQUE), state("episode.srt"), state("set.par2")];

    // Only the index is staged. The original yEnc CRC follows the renamed
    // scratch copy, and the raw input keeps its original name and bytes.
    let check = |outputs: &[TransferFile]| {
        assert_eq!(outputs.len(), 2);
        for (name, bytes) in [
            ("episode.mkv", video.as_slice()),
            ("episode.srt", &subtitle[..]),
        ] {
            let file = outputs.iter().find(|f| f.path.ends_with(name)).unwrap();
            assert_eq!(fs::read(&file.path).unwrap(), bytes);
            assert!(!file.path.with_file_name(OPAQUE).exists());
        }
        assert!(!root.join("episode.mkv").exists());
        assert_eq!(fs::read(root.join(OPAQUE)).unwrap(), video);
    };
    let stage = processing::prepare(&cfg, &root, "alias", &states, &cancel)
        .await
        .unwrap();
    check(&stage.finish(&root, &cancel).await.unwrap());
    let before = fs::read_dir(&root).unwrap().count();
    states[0].expected_crc = Some(crc32(&video) ^ 1);
    let err = processing::prepare(&cfg, &root, "alias", &states, &cancel)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("CRC"), "{err}");
    assert_eq!(fs::read_dir(&root).unwrap().count(), before);

    // This last slice is repairable. A matching size and first 16 KiB must
    // still be insufficient to identify the file, even with recovery data.
    states.push(state(&volume));
    let mut wrong = video.clone();
    wrong[16_384] ^= 1;
    fs::write(root.join(OPAQUE), &wrong).unwrap();
    states[0] = state(OPAQUE);
    states[0].expected_crc = None;
    assert!(processing::prepare(&cfg, &root, "alias", &states, &cancel)
        .await
        .is_err());
    assert_eq!(fs::read(root.join(OPAQUE)).unwrap(), wrong);
    assert_eq!(fs::read_dir(&root).unwrap().count(), before);

    fs::write(root.join(OPAQUE), &video).unwrap();
    states[0] = state(OPAQUE);
    fs::write(root.join(OTHER), &video).unwrap();
    states.push(state(OTHER));
    assert!(processing::prepare(&cfg, &root, "alias", &states, &cancel)
        .await
        .is_err());
    assert_eq!(fs::read(root.join(OTHER)).unwrap(), video);
    assert_eq!(fs::read_dir(&root).unwrap().count(), before + 1);
    states.pop();
    fs::remove_file(root.join(OTHER)).unwrap();

    // Resolving the intact video must leave the partial subtitle eligible
    // for ordinary recovery, without filling or publishing its raw part.
    let part = part_file_path(&root, "alias", 1, "episode.srt");
    fs::remove_file(root.join("episode.srt")).unwrap();
    fs::write(&part, &subtitle[..10]).unwrap();
    states[1].finalized = false;
    states[1].digest = None;
    let stage = processing::prepare(&cfg, &root, "alias", &states, &cancel)
        .await
        .unwrap();
    check(&stage.finish(&root, &cancel).await.unwrap());
    assert!(!root.join("episode.srt").exists());
    assert_eq!(fs::read(part).unwrap(), &subtitle[..10]);
}

#[tokio::test]
#[ignore = "requires par2cmdline, sandbox and MONARR_TEST_WORKER_BIN"]
async fn native_par2_insufficient_recovery_persists_queue_error() {
    const REASON: &str = "insufficient independent PAR2 recovery blocks";

    let assert_no_stage_or_verified = |save_path: &std::path::Path| {
        assert!(
            std::fs::read_dir(save_path)
                .unwrap()
                .flatten()
                .all(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    !name.starts_with("verified-") && !name.starts_with(".stage-")
                }),
            "unexpected verified-* or .stage-* entry in {}",
            save_path.display()
        );
    };

    let dir = tempdir().unwrap();
    let fixture = tempdir().unwrap();
    let root = fixture.path();
    let original = (0..128).map(|i| (i * 17) as u8).collect::<Vec<_>>();
    std::fs::write(root.join("clip.mkv"), &original).unwrap();
    write_par2_fixture(root, "clip", &[("clip.mkv", &original)], 32, true);
    let mut damaged = original.clone();
    for offset in [0, 32, 64, 96] {
        damaged[offset] ^= 0xff;
    }

    let mut par_files = Vec::new();
    let mut par_volumes = 0usize;
    for entry in std::fs::read_dir(root).unwrap().flatten() {
        let name = entry.file_name().into_string().unwrap();
        if !name.ends_with(".par2") {
            continue;
        }
        if name.contains(".vol") {
            par_volumes += 1;
        }
        let payload = std::fs::read(entry.path()).unwrap();
        par_files.push((name, payload));
    }
    par_files.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(par_volumes, 1);

    // Subcase A: valid yEnc envelope over 4 damaged slices (progress == 1.0).
    let mut articles = ArticleMap::new();
    articles.insert(
        "mkv@test".into(),
        make_yenc_part("clip.mkv", damaged.len(), 1, 1, 1, &damaged),
    );
    let mut xml = format!(
        "<nzb>{}",
        nzb_file("clip.mkv", &[(1, damaged.len(), "mkv@test")])
    );
    for (idx, (name, payload)) in par_files.iter().enumerate() {
        let id = format!("par{idx}@test");
        articles.insert(
            id.clone(),
            make_yenc_part(name, payload.len(), 1, 1, 1, payload),
        );
        xml += &nzb_file(name, &[(1, payload.len(), &id)]);
    }
    xml += "</nzb>";
    let expected_calls = articles.len();

    let (port, calls, _, server_stop) = spawn_mock_nntp_server(articles, None).await;
    let mut cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        }],
        download_dir: dir.path().join("raw"),
        ..Default::default()
    };
    cfg.processing.enabled = true;
    cfg.processing.repair = true;
    use_native_helpers(&mut cfg);

    let db_path = dir.path().join("jobs.db");
    let db = Database::open(&db_path).unwrap();
    let bus = EventBus::default();
    let mut events = bus.subscribe();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone()).with_events(bus.clone());
    TransferBackend::health_check(&engine)
        .await
        .expect("usenet engine health_check failed");
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.into_bytes(),
        )))
        .await
        .expect("add_transfer failed");

    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    let err_job = wait_for_state(&engine, &job.id, TransferState::Error).await;
    assert!((err_job.progress - 1.0).abs() < f64::EPSILON);
    assert_eq!(err_job.client_state.as_deref(), Some("repair_exhausted"));
    assert_eq!(
        err_job.tracker_status.as_deref(),
        Some(REASON),
        "unexpected tracker_status: {:?}",
        err_job.tracker_status
    );
    assert!(
        err_job.files.is_empty(),
        "expected no published outputs, got {:?}",
        err_job.files
    );
    assert_eq!(
        std::fs::read(job.save_path.join("clip.mkv")).unwrap(),
        damaged
    );
    assert_no_stage_or_verified(&job.save_path);
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert!(matches!(
        events.try_recv().unwrap(),
        MonarrEvent::TransferFailed {
            ref info_hash,
            should_blocklist: false,
            auto_retry: false,
            ref reason,
            ..
        } if info_hash == &job.info_hash
            && reason == "Usenet PAR2 repair exhausted available recovery blocks"
    ));
    assert!(events.try_recv().is_err());

    let requests = calls.load(Ordering::SeqCst);
    assert_eq!(requests, expected_calls);
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), worker)
        .await
        .expect("timed out waiting for usenet worker cancellation")
        .expect("usenet worker panicked")
        .expect("usenet worker exited with unexpected error");
    drop((engine, db));

    let db = Database::open(&db_path).unwrap();
    let reopened = UsenetEngine::new_with_db(cfg, db.clone()).with_events(bus);
    let reloaded = reopened
        .get_transfer(&job.id)
        .await
        .unwrap()
        .expect("persisted job missing after DB restart");
    assert_eq!(reloaded.state, TransferState::Error);
    assert_eq!(reloaded.client_state.as_deref(), Some("repair_exhausted"));
    assert_eq!(reloaded.tracker_status.as_deref(), Some(REASON));
    assert!(reloaded.files.is_empty());
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));

    let reopen_stop = CancellationToken::new();
    let reopen_worker = tokio::spawn({
        let engine = reopened.clone();
        let stop = reopen_stop.clone();
        async move { engine.run(stop).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    reopen_stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), reopen_worker)
        .await
        .expect("timed out waiting for reopened usenet worker cancellation")
        .expect("reopened usenet worker panicked")
        .expect("reopened usenet worker exited with unexpected error");
    assert_eq!(calls.load(Ordering::SeqCst), requests);
    server_stop.cancel();

    // Subcase B: missing segments (4 x 32-byte segments, 2 missing via 430 with -c1, progress < 1.0).
    let dir2 = tempdir().unwrap();
    let mut articles2 = ArticleMap::new();
    articles2.insert(
        "seg1@test".into(),
        make_yenc_part("clip.mkv", original.len(), 1, 4, 1, &original[..32]),
    );
    articles2.insert(
        "seg3@test".into(),
        make_yenc_part("clip.mkv", original.len(), 3, 4, 65, &original[64..96]),
    );
    let mut xml2 = format!(
        "<nzb>{}",
        nzb_file(
            "clip.mkv",
            &[
                (1, 32, "seg1@test"),
                (2, 32, "seg2@test"),
                (3, 32, "seg3@test"),
                (4, 32, "seg4@test"),
            ]
        )
    );
    for (idx, (name, payload)) in par_files.iter().enumerate() {
        let id = format!("par2-{idx}@test");
        articles2.insert(
            id.clone(),
            make_yenc_part(name, payload.len(), 1, 1, 1, payload),
        );
        xml2 += &nzb_file(name, &[(1, payload.len(), &id)]);
    }
    xml2 += "</nzb>";
    let expected_calls2 = 4 + par_files.len();

    let (port2, calls2, _, server_stop2) = spawn_mock_nntp_server(articles2, None).await;
    let mut cfg2 = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port: port2,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        }],
        download_dir: dir2.path().join("raw"),
        ..Default::default()
    };
    cfg2.processing.enabled = true;
    cfg2.processing.repair = true;
    use_native_helpers(&mut cfg2);

    let db2 = Database::open(&dir2.path().join("jobs2.db")).unwrap();
    let bus2 = EventBus::default();
    let mut events2 = bus2.subscribe();
    let engine2 = UsenetEngine::new_with_db(cfg2, db2.clone()).with_events(bus2);
    TransferBackend::health_check(&engine2)
        .await
        .expect("usenet engine2 health_check failed");
    let job2 = engine2
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml2.into_bytes(),
        )))
        .await
        .expect("add_transfer2 failed");

    let stop2 = CancellationToken::new();
    let worker2 = tokio::spawn({
        let engine = engine2.clone();
        let stop = stop2.clone();
        async move { engine.run(stop).await }
    });
    let err_job2 = wait_for_state(&engine2, &job2.id, TransferState::Error).await;
    assert!(
        err_job2.progress < 1.0,
        "expected progress < 1.0, got {}",
        err_job2.progress
    );
    assert_eq!(err_job2.client_state.as_deref(), Some("repair_exhausted"));
    assert_eq!(
        err_job2.tracker_status.as_deref(),
        Some(REASON),
        "unexpected tracker_status: {:?}",
        err_job2.tracker_status
    );
    assert!(
        err_job2.files.is_empty(),
        "expected no published outputs, got {:?}",
        err_job2.files
    );
    assert!(!job2.save_path.join("clip.mkv").exists());
    assert!(part_file_path(&job2.save_path, &job2.id, 0, "clip.mkv").is_file());
    assert_no_stage_or_verified(&job2.save_path);
    assert!(matches!(
        db2.usenet_import(&job2.id).await.unwrap(),
        UsenetImport::Pending
    ));
    assert!(matches!(
        events2.try_recv().unwrap(),
        MonarrEvent::TransferFailed {
            ref info_hash,
            should_blocklist: false,
            auto_retry: false,
            ref reason,
            ..
        } if info_hash == &job2.info_hash
            && reason == "Usenet PAR2 repair exhausted available recovery blocks"
    ));
    assert!(events2.try_recv().is_err());
    assert_eq!(calls2.load(Ordering::SeqCst), expected_calls2);

    stop2.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(5), worker2)
        .await
        .expect("timed out waiting for usenet worker2 cancellation")
        .expect("usenet worker2 panicked")
        .expect("usenet worker2 exited with unexpected error");
    server_stop2.cancel();
}

fn test_md5(input: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (slot, word) in m.iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_le_bytes(*word);
        }
        let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(SHIFTS[i]));
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (slot, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        slot.copy_from_slice(&word.to_le_bytes());
    }
    out
}

fn build_par2_set(
    base: &str,
    files: &[(&str, &[u8])],
    slice_size: usize,
    include_recovery: bool,
) -> Vec<(String, Vec<u8>)> {
    assert!(slice_size >= 4 && slice_size.is_multiple_of(4));
    assert!(!files.is_empty());

    let mut xor_row = vec![0u8; slice_size];
    let mut file_entries = Vec::with_capacity(files.len());
    for &(name, data) in files {
        let hash_full = test_md5(data);
        let hash_16k = test_md5(&data[..data.len().min(16_384)]);
        let mut id_input = hash_16k.to_vec();
        id_input.extend_from_slice(&(data.len() as u64).to_le_bytes());
        id_input.extend_from_slice(name.as_bytes());
        let file_id = test_md5(&id_input);

        let mut desc = file_id.to_vec();
        desc.extend_from_slice(&hash_full);
        desc.extend_from_slice(&hash_16k);
        desc.extend_from_slice(&(data.len() as u64).to_le_bytes());
        desc.extend_from_slice(name.as_bytes());

        let mut ifsc = file_id.to_vec();
        for chunk in data.chunks(slice_size) {
            let mut block = vec![0u8; slice_size];
            block[..chunk.len()].copy_from_slice(chunk);
            ifsc.extend_from_slice(&test_md5(&block));
            ifsc.extend_from_slice(&crc32(&block).to_le_bytes());
            for (dst, src) in xor_row.iter_mut().zip(&block) {
                *dst ^= *src;
            }
        }
        file_entries.push((file_id, desc, ifsc));
    }
    file_entries.sort_by_key(|entry| entry.0);

    let mut main = (slice_size as u64).to_le_bytes().to_vec();
    main.extend_from_slice(&(file_entries.len() as u32).to_le_bytes());
    for (file_id, _, _) in &file_entries {
        main.extend_from_slice(file_id);
    }
    let set_id = test_md5(&main);

    let packet = |kind: &[u8; 16], mut body: Vec<u8>| {
        while !body.len().is_multiple_of(4) {
            body.push(0);
        }
        let mut signed = set_id.to_vec();
        signed.extend_from_slice(kind);
        signed.extend_from_slice(&body);
        let mut pkt = b"PAR2\0PKT".to_vec();
        pkt.extend_from_slice(&(32 + signed.len() as u64).to_le_bytes());
        pkt.extend_from_slice(&test_md5(&signed));
        pkt.extend_from_slice(&signed);
        pkt
    };

    let mut index = Vec::new();
    index.extend_from_slice(&packet(b"PAR 2.0\0Main\0\0\0\0", main.clone()));
    for (_, desc, ifsc) in &file_entries {
        index.extend_from_slice(&packet(b"PAR 2.0\0FileDesc", desc.clone()));
        index.extend_from_slice(&packet(b"PAR 2.0\0IFSC\0\0\0\0", ifsc.clone()));
    }
    index.extend_from_slice(&packet(b"PAR 2.0\0Creator\0", b"monarr-test\0".to_vec()));

    let mut out = vec![(format!("{base}.par2"), index)];
    if include_recovery {
        let mut recovery = 0u32.to_le_bytes().to_vec();
        recovery.extend_from_slice(&xor_row);
        let mut vol = Vec::new();
        vol.extend_from_slice(&packet(b"PAR 2.0\0Main\0\0\0\0", main));
        for (_, desc, ifsc) in &file_entries {
            vol.extend_from_slice(&packet(b"PAR 2.0\0FileDesc", desc.clone()));
            vol.extend_from_slice(&packet(b"PAR 2.0\0IFSC\0\0\0\0", ifsc.clone()));
        }
        vol.extend_from_slice(&packet(b"PAR 2.0\0RecvSlic", recovery));
        out.push((format!("{base}.vol0+1.par2"), vol));
    }
    out
}

fn write_par2_fixture(
    dir: &std::path::Path,
    base: &str,
    files: &[(&str, &[u8])],
    slice_size: usize,
    include_recovery: bool,
) {
    for (name, bytes) in build_par2_set(base, files, slice_size, include_recovery) {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
}

fn build_stored_zip_files(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(file_name, payload) in entries {
        let name = file_name.as_bytes();
        let crc = crc32(payload);
        let size = payload.len() as u32;
        let name_len = name.len() as u16;
        let local_offset = out.len() as u32;

        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5421u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(payload);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x5421u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn push_rar5_vint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stored_rar5(
    member_name: &str,
    full_payload: &[u8],
    part: &[u8],
    multi_volume: bool,
    index: u64,
    before: bool,
    after: bool,
    encrypted: bool,
) -> Vec<u8> {
    fn rar5_block(out: &mut Vec<u8>, body: &[u8]) {
        let mut record = Vec::with_capacity(body.len() + 8);
        push_rar5_vint(&mut record, body.len() as u64);
        record.extend_from_slice(body);
        out.extend_from_slice(&crc32(&record).to_le_bytes());
        out.extend_from_slice(&record);
    }

    let mut out = b"Rar!\x1a\x07\x01\x00".to_vec();
    let mut main = vec![1, 0];
    if multi_volume {
        main.push(3);
        push_rar5_vint(&mut main, index);
    } else {
        main.push(0);
    }
    rar5_block(&mut out, &main);

    let name = member_name.as_bytes();
    let flags = 2u64 | (u64::from(before) << 3) | (u64::from(after) << 4) | u64::from(encrypted);
    let mut entry = Vec::new();
    push_rar5_vint(&mut entry, 2);
    push_rar5_vint(&mut entry, flags);
    if encrypted {
        push_rar5_vint(&mut entry, 2);
    }
    push_rar5_vint(&mut entry, part.len() as u64);
    push_rar5_vint(&mut entry, 4);
    push_rar5_vint(&mut entry, full_payload.len() as u64);
    push_rar5_vint(&mut entry, 0);
    entry.extend_from_slice(&crc32(if after { part } else { full_payload }).to_le_bytes());
    push_rar5_vint(&mut entry, 0);
    push_rar5_vint(&mut entry, 1);
    push_rar5_vint(&mut entry, name.len() as u64);
    entry.extend_from_slice(name);
    if encrypted {
        entry.extend_from_slice(&[1, 1]);
    }
    rar5_block(&mut out, &entry);
    out.extend_from_slice(part);
    rar5_block(&mut out, &[5, 4, u8::from(after)]);
    out
}

fn encrypted_rar4(payload: &[u8]) -> Vec<u8> {
    fn block(output: &mut Vec<u8>, kind: u8, flags: u16, body: &[u8]) {
        let mut header = vec![kind];
        header.extend(flags.to_le_bytes());
        header.extend(((body.len() + 7) as u16).to_le_bytes());
        header.extend(body);
        output.extend((crc32(&header) as u16).to_le_bytes());
        output.extend(header);
    }
    let mut out = b"Rar!\x1a\x07\x00".to_vec();
    block(&mut out, 0x73, 0, &[0; 6]);
    let name = b"series.S01E01.mkv";
    let mut header = Vec::new();
    header.extend((payload.len() as u32).to_le_bytes());
    header.extend((payload.len() as u32).to_le_bytes());
    header.push(3);
    header.extend(crc32(payload).to_le_bytes());
    header.extend([0; 4]);
    header.extend([20, 0x30]);
    header.extend((name.len() as u16).to_le_bytes());
    header.extend(0o100644u32.to_le_bytes());
    header.extend(name);
    block(&mut out, 0x74, 0x8000 | 0x0004, &header);
    out.extend(payload);
    block(&mut out, 0x7b, 0, &[]);
    out
}

fn build_7z_with_coder(member_name: &str, data: &[u8], coder: &[u8]) -> Vec<u8> {
    fn push_7z_num(out: &mut Vec<u8>, n: u64) {
        if n < 128 {
            out.push(n as u8);
        } else {
            out.push(0xff);
            out.extend_from_slice(&n.to_le_bytes());
        }
    }

    let mut h = vec![1, 4, 6, 0, 1, 9];
    push_7z_num(&mut h, data.len() as u64);
    h.extend_from_slice(&[10, 1]);
    h.extend_from_slice(&crc32(data).to_le_bytes());
    h.extend_from_slice(&[0, 7, 11, 1, 0, 1]);
    h.extend_from_slice(coder);
    h.push(12);
    push_7z_num(&mut h, data.len() as u64);
    h.extend_from_slice(&[10, 1]);
    h.extend_from_slice(&crc32(data).to_le_bytes());
    h.extend_from_slice(&[0, 0, 5, 1]);
    let mut field = vec![0];
    field.extend(
        member_name
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes),
    );
    h.push(17);
    push_7z_num(&mut h, field.len() as u64);
    h.extend_from_slice(&field);
    h.extend_from_slice(&[0, 0]);

    let mut start = Vec::new();
    start.extend_from_slice(&(data.len() as u64).to_le_bytes());
    start.extend_from_slice(&(h.len() as u64).to_le_bytes());
    start.extend_from_slice(&crc32(&h).to_le_bytes());

    let mut out = b"7z\xbc\xaf\x27\x1c\0\x04".to_vec();
    out.extend_from_slice(&crc32(&start).to_le_bytes());
    out.extend_from_slice(&start);
    out.extend_from_slice(data);
    out.extend_from_slice(&h);
    out
}

fn stored_7z_copy(member_name: &str, data: &[u8]) -> Vec<u8> {
    build_7z_with_coder(member_name, data, &[1, 0])
}

fn encrypted_7z_fixture(member_name: &str, data: &[u8]) -> Vec<u8> {
    build_7z_with_coder(
        member_name,
        data,
        &[0x24, 0x06, 0xf1, 0x07, 0x01, 0x01, 0x00],
    )
}

fn w11_native_isolation_required() -> bool {
    std::env::var_os("MONARR_TEST_HOOK_ISOLATION").as_deref() == Some(std::ffi::OsStr::new("1"))
        || std::env::var_os("MONARR_TEST_NATIVE_ISOLATION").as_deref()
            == Some(std::ffi::OsStr::new("1"))
}

fn w11_prepare_native_or_report_hold() -> Option<confined::IsolationCapabilityReport> {
    let report = confined::isolation_capability_report(None, "monarr-par2", "monarr-archive");
    #[cfg(target_os = "linux")]
    if w11_native_isolation_required() {
        assert!(
            report.direct_sandbox_installed,
            "Linux archive isolation must be available: {report:?}"
        );
    }
    #[cfg(target_os = "macos")]
    if w11_native_isolation_required() {
        assert!(
            report.direct_sandbox_installed && !report.linux_bwrap_supported,
            "macOS /usr/bin/sandbox-exec expected without Linux bwrap: {report:?}"
        );
    }
    if report.worker_bin_installed && report.direct_sandbox_installed {
        Some(report)
    } else {
        if std::env::var_os("MONARR_TEST_NATIVE_ISOLATION").as_deref()
            == Some(std::ffi::OsStr::new("1"))
        {
            panic!(
                "MONARR_TEST_NATIVE_ISOLATION=1 requires MONARR_TEST_WORKER_BIN and OS sandbox: {report:?}"
            );
        }
        eprintln!(
            "W11 held-with-inputs capability report (skipping live child exec without MONARR_TEST_WORKER_BIN/sandbox): {report:?}"
        );
        None
    }
}

#[cfg(unix)]
#[tokio::test]
async fn w11_held_with_inputs_and_platform_isolation_report() {
    use std::os::unix::fs::PermissionsExt;

    assert_eq!(
        hex::encode(test_md5(b"abc")),
        "900150983cd24fb0d6963f7d28e17f72"
    );
    let report = confined::isolation_capability_report(None, "monarr-par2", "monarr-archive");
    assert_eq!(report.platform, std::env::consts::OS);
    #[cfg(target_os = "macos")]
    {
        assert_eq!(report.direct_sandbox, "sandbox-exec");
        assert!(report.direct_sandbox_installed);
        assert!(!report.linux_bwrap_supported);
    }
    #[cfg(target_os = "linux")]
    {
        assert!(matches!(
            report.direct_sandbox,
            "landlock+seccomp" | "bwrap"
        ));
        if w11_native_isolation_required() {
            assert!(
                report.direct_sandbox_installed,
                "Linux archive isolation unavailable"
            );
        }
    }

    let worker_temp = tempfile::tempdir_in("/tmp").unwrap();
    let worker_root = worker_temp.path().canonicalize().unwrap();
    std::fs::set_permissions(&worker_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let worker_report =
        confined::isolation_capability_report(Some(&worker_root), "monarr-par2", "monarr-archive");
    assert!(worker_report.worker_socket_configured);
    assert!(!worker_report.worker_socket_ready);
    assert!(!worker_report.supported_for_native_processing);
    assert!(worker_report
        .held_with_inputs_reason
        .unwrap()
        .contains("inputs retained"));

    let dir = tempdir().unwrap();
    let payload = b"held-with-inputs-media-stream";
    let rar5 = stored_rar5(
        "show.S01E01.mkv",
        payload,
        payload,
        false,
        0,
        false,
        false,
        false,
    );
    let mut articles = ArticleMap::new();
    articles.insert(
        "held@test".into(),
        make_yenc_part("release.rar", rar5.len(), 1, 1, 1, &rar5),
    );
    let xml = format!(
        "<nzb>{}</nzb>",
        nzb_file("release.rar", &[(1, rar5.len(), "held@test")])
    );
    let (port, _calls, _, server_stop) = spawn_mock_nntp_server(articles, None).await;
    let mut cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        }],
        download_dir: dir.path().join("raw"),
        ..Default::default()
    };
    cfg.processing.enabled = true;
    cfg.processing.worker_dir = Some(worker_root);
    cfg.processing.archive_bin = "monarr-archive".into();
    cfg.processing.par2_bin = "monarr-par2".into();

    let db = Database::open(&dir.path().join("held.db")).unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let job = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            xml.into_bytes(),
        )))
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    let held = wait_for_state(&engine, &job.id, TransferState::Checking).await;
    assert_eq!(held.client_state.as_deref(), Some("pending_unpack"));
    assert!(
        held.tracker_status
            .as_deref()
            .is_some_and(|s| s.contains("inputs retained")),
        "unexpected held status: {:?}",
        held.tracker_status
    );
    assert_eq!(
        std::fs::read(job.save_path.join("release.rar")).unwrap(),
        rar5
    );
    assert!(!job.save_path.join("show.S01E01.mkv").exists());
    assert!(matches!(
        db.usenet_import(&job.id).await.unwrap(),
        UsenetImport::Pending
    ));
    stop.cancel();
    runner.await.unwrap().unwrap();
    server_stop.cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn w11_worker_and_direct_sandbox_archive_parity_matrix() {
    use std::os::unix::fs::PermissionsExt;

    let Some(_report) = w11_prepare_native_or_report_hold() else {
        return;
    };

    let worker_temp = tempfile::tempdir_in("/tmp").unwrap();
    let worker_root = worker_temp.path().canonicalize().unwrap();
    std::fs::set_permissions(&worker_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let worker_cancel = CancellationToken::new();
    let worker_task = tokio::spawn({
        let root = worker_root.clone();
        let cancel = worker_cancel.clone();
        async move { worker::serve_worker_in(&root, cancel).await }
    });
    for _ in 0..50 {
        if worker_root.join("worker.sock").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let worker_report =
        confined::isolation_capability_report(Some(&worker_root), "monarr-par2", "monarr-archive");
    assert!(worker_report.worker_socket_ready, "{worker_report:?}");

    let payload = b"0123456789abcdef0123456789abcdef-rar5-media-payload";
    let rar4 = stored_rar(payload, payload, false, false);
    let rar5_single = stored_rar5(
        "show.S01E01.mkv",
        payload,
        payload,
        false,
        0,
        false,
        false,
        false,
    );
    let split_mid = payload.len() / 2;
    let rar5_p1 = stored_rar5(
        "show.S01E01.mkv",
        payload,
        &payload[..split_mid],
        true,
        0,
        false,
        true,
        false,
    );
    let rar5_p2 = stored_rar5(
        "show.S01E01.mkv",
        payload,
        &payload[split_mid..],
        true,
        1,
        true,
        false,
        false,
    );
    let zip_bytes = build_stored_zip_files(&[("show.S01E01.mkv", payload)]);
    let zip_mid = zip_bytes.len() / 2;
    let seven_bytes = stored_7z_copy("show.S01E01.mkv", payload);
    let seven_mid = seven_bytes.len() / 2;
    let par2_files = build_par2_set("repair5", &[("repair5.rar", &rar5_single)], 32, true);
    let mut damaged_rar5 = rar5_single.clone();
    let off = damaged_rar5
        .windows(payload.len())
        .position(|w| w == payload)
        .unwrap();
    damaged_rar5[off] ^= 0xff;

    for (mode_label, worker_dir) in [
        ("worker_uds", Some(worker_root.clone())),
        ("direct_sandbox", None),
    ] {
        let mut cfg = UsenetConfig::default();
        cfg.processing.enabled = true;
        cfg.processing.repair = true;
        cfg.processing.worker_dir = worker_dir.clone();
        use_native_helpers(&mut cfg);
        let cancel = CancellationToken::new();

        type ArchiveCase<'a> = (&'a str, Vec<(String, Vec<u8>)>);
        let mut cases: Vec<ArchiveCase<'_>> = vec![
            ("rar4", vec![("clip.rar".into(), rar4.clone())]),
            (
                "rar5_single",
                vec![("clip5.rar".into(), rar5_single.clone())],
            ),
            (
                "rar5_part_split",
                vec![
                    ("clip5.part02.rar".into(), rar5_p2.clone()),
                    ("clip5.part01.rar".into(), rar5_p1.clone()),
                ],
            ),
            (
                "rar5_r00_split",
                vec![
                    ("clip5.rar".into(), rar5_p1.clone()),
                    ("clip5.r00".into(), rar5_p2.clone()),
                ],
            ),
            (
                "seven_split",
                vec![
                    ("clip7z.7z.001".into(), seven_bytes[..seven_mid].to_vec()),
                    ("clip7z.7z.002".into(), seven_bytes[seven_mid..].to_vec()),
                ],
            ),
            (
                "rar5_par2_repaired",
                vec![("repair5.rar".into(), damaged_rar5.clone())]
                    .into_iter()
                    .chain(par2_files.clone())
                    .collect(),
            ),
        ];
        if worker_dir.is_some() {
            cases.push((
                "zip_split_worker",
                vec![
                    ("pack.zip.001".into(), zip_bytes[..zip_mid].to_vec()),
                    ("pack.zip.002".into(), zip_bytes[zip_mid..].to_vec()),
                ],
            ));
        }

        for (case_name, files) in cases {
            let dir = tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let mut states = Vec::with_capacity(files.len());
            for (name, bytes) in &files {
                std::fs::write(root.join(name), bytes).unwrap();
                states.push(FileState {
                    sanitized_name: Some(name.clone()),
                    expected_size: bytes.len() as u64,
                    finalized: true,
                    ..Default::default()
                });
            }
            let prepared = processing::prepare(&cfg, &root, case_name, &states, &cancel)
                .await
                .unwrap_or_else(|e| panic!("{mode_label}/{case_name} failed: {e}"));
            let outputs = prepared
                .finish(&root, &cancel)
                .await
                .unwrap_or_else(|e| panic!("{mode_label}/{case_name} finish failed: {e}"));
            assert_eq!(outputs.len(), 1, "{mode_label}/{case_name}");
            assert_eq!(
                std::fs::read(&outputs[0].path).unwrap(),
                payload,
                "{mode_label}/{case_name}"
            );
        }

        let mut tampered_p2 = rar5_p2.clone();
        let tail_off = tampered_p2
            .windows(payload.len() - split_mid)
            .position(|w| w == &payload[split_mid..])
            .unwrap();
        tampered_p2[tail_off] ^= 1;
        for (bad_name, bad_files) in [
            ("rar5_missing_p2", vec![("bad.part01.rar", rar5_p1.clone())]),
            ("rar5_missing_p1", vec![("bad.part02.rar", rar5_p2.clone())]),
            (
                "rar5_tampered_tail",
                vec![("bad.rar", rar5_p1.clone()), ("bad.r00", tampered_p2)],
            ),
        ] {
            let dir = tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let mut states = Vec::with_capacity(bad_files.len());
            for (name, bytes) in &bad_files {
                std::fs::write(root.join(name), bytes).unwrap();
                states.push(FileState {
                    sanitized_name: Some((*name).to_owned()),
                    expected_size: bytes.len() as u64,
                    finalized: true,
                    ..Default::default()
                });
            }
            assert!(
                processing::prepare(&cfg, &root, bad_name, &states, &cancel)
                    .await
                    .is_err(),
                "{mode_label}/{bad_name} must fail closed"
            );
            for (name, bytes) in &bad_files {
                assert_eq!(std::fs::read(root.join(name)).unwrap(), *bytes);
            }
        }
    }

    worker_cancel.cancel();
    let _ = worker_task.await;
}

#[cfg(unix)]
#[tokio::test]
async fn w11_encrypted_and_missing_recovery_hold_cleanly_with_inputs_preserved() {
    use std::os::unix::fs::PermissionsExt;

    let Some(_report) = w11_prepare_native_or_report_hold() else {
        return;
    };

    let worker_temp = tempfile::tempdir_in("/tmp").unwrap();
    let worker_root = worker_temp.path().canonicalize().unwrap();
    std::fs::set_permissions(&worker_root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let worker_cancel = CancellationToken::new();
    let worker_task = tokio::spawn({
        let root = worker_root.clone();
        let cancel = worker_cancel.clone();
        async move { worker::serve_worker_in(&root, cancel).await }
    });
    for _ in 0..50 {
        if worker_root.join("worker.sock").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let payload = b"encrypted-and-missing-recovery-payload-012345";
    let enc_rar4 = encrypted_rar4(payload);
    let enc_rar5 = stored_rar5("secret.mkv", payload, payload, false, 0, false, false, true);
    let enc_7z = encrypted_7z_fixture("secret.mkv", payload);
    let mut aes_zip = build_stored_zip_files(&[("secret.mkv", payload)]);
    aes_zip[6] |= 1;
    aes_zip[8] = 99;
    aes_zip[9] = 0;

    let intact_rar5 = stored_rar5("clip.mkv", payload, payload, false, 0, false, false, false);
    let mut damaged_rar5 = intact_rar5.clone();
    let dmg_off = damaged_rar5
        .windows(payload.len())
        .position(|w| w == payload)
        .unwrap();
    damaged_rar5[dmg_off] ^= 0xff;
    let index_only_par2 = build_par2_set("clip", &[("clip.rar", &intact_rar5)], 32, false);
    let mut double_damaged_rar5 = damaged_rar5.clone();
    double_damaged_rar5[dmg_off + 32] ^= 0xff;
    let one_block_par2 = build_par2_set("clip", &[("clip.rar", &intact_rar5)], 32, true);

    type HoldCase<'a> = (
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
        Vec<(String, Vec<u8>)>,
    );
    let cases: Vec<HoldCase<'_>> = vec![
        (
            "encrypted_rar4",
            Some("needs_attention"),
            None,
            vec![("enc4.rar".into(), enc_rar4)],
        ),
        (
            "encrypted_rar5",
            Some("needs_attention"),
            None,
            vec![("enc5.rar".into(), enc_rar5)],
        ),
        (
            "encrypted_7z",
            Some("needs_attention"),
            None,
            vec![("enc7z.7z".into(), enc_7z)],
        ),
        (
            "unkeyed_aes_zip",
            Some("needs_attention"),
            None,
            vec![("aes.zip".into(), aes_zip)],
        ),
        (
            "damaged_rar5_no_par2",
            Some("needs_attention"),
            None,
            vec![("damaged.rar".into(), damaged_rar5.clone())],
        ),
        (
            "damaged_rar5_zero_recovery_blocks",
            Some("needs_attention"),
            Some("insufficient independent PAR2 recovery blocks"),
            vec![
                ("clip.rar".into(), damaged_rar5),
                ("clip.par2".into(), index_only_par2[0].1.clone()),
            ],
        ),
        (
            "damaged_rar5_insufficient_recovery_blocks",
            Some("repair_exhausted"),
            Some("insufficient independent PAR2 recovery blocks"),
            vec![("clip.rar".into(), double_damaged_rar5)]
                .into_iter()
                .chain(one_block_par2)
                .collect(),
        ),
    ];

    for (mode_label, worker_dir) in [
        ("worker_uds", Some(worker_root.clone())),
        ("direct_sandbox", None),
    ] {
        for (case_name, expected_client_state, expected_status_substr, files) in &cases {
            let dir = tempdir().unwrap();
            let mut articles = ArticleMap::new();
            let mut xml = String::from("<nzb>");
            for (idx, (name, bytes)) in files.iter().enumerate() {
                let mid = format!("{case_name}-{idx}@test");
                articles.insert(
                    mid.clone(),
                    make_yenc_part(name, bytes.len(), 1, 1, 1, bytes),
                );
                xml += &nzb_file(name, &[(1, bytes.len(), &mid)]);
            }
            xml += "</nzb>";
            let (port, _calls, _, server_stop) = spawn_mock_nntp_server(articles, None).await;
            let mut cfg = UsenetConfig {
                servers: vec![NntpServerConfig {
                    name: "local".into(),
                    host: "127.0.0.1".into(),
                    port,
                    use_tls: false,
                    username: None,
                    password: None,
                    connections: 1,
                    priority: 0,
                }],
                download_dir: dir.path().join("raw"),
                ..Default::default()
            };
            cfg.processing.enabled = true;
            cfg.processing.repair = true;
            cfg.processing.worker_dir = worker_dir.clone();
            use_native_helpers(&mut cfg);

            let db = Database::open(&dir.path().join("case.db")).unwrap();
            let engine = UsenetEngine::new_with_db(cfg, db.clone());
            let job = engine
                .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                    xml.into_bytes(),
                )))
                .await
                .unwrap();
            let stop = CancellationToken::new();
            let runner = tokio::spawn({
                let engine = engine.clone();
                let stop = stop.clone();
                async move { engine.run(stop).await }
            });
            let err_job = wait_for_state(&engine, &job.id, TransferState::Error).await;
            assert_eq!(
                err_job.client_state.as_deref(),
                *expected_client_state,
                "{mode_label}/{case_name} status={:?}",
                err_job.tracker_status
            );
            if let Some(substr) = expected_status_substr {
                assert!(
                    err_job
                        .tracker_status
                        .as_deref()
                        .is_some_and(|s| s.contains(substr)),
                    "{mode_label}/{case_name} status={:?} expected {substr}",
                    err_job.tracker_status
                );
            }
            assert!(err_job.files.is_empty(), "{mode_label}/{case_name}");
            for (name, bytes) in files {
                assert_eq!(
                    std::fs::read(job.save_path.join(name)).unwrap(),
                    *bytes,
                    "{mode_label}/{case_name} must preserve {name}"
                );
            }
            assert!(!job.save_path.join("secret.mkv").exists());
            assert!(!job.save_path.join("clip.mkv").exists());
            assert!(matches!(
                db.usenet_import(&job.id).await.unwrap(),
                UsenetImport::Pending
            ));
            stop.cancel();
            runner.await.unwrap().unwrap();
            server_stop.cancel();
        }
    }

    worker_cancel.cancel();
    let _ = worker_task.await;
}

#[cfg(unix)]
#[test]
fn medium_sys_1_bwrap_unshare_denial_reports_unsupported_with_worker_guidance() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let denied_bwrap = dir.path().join("bwrap_eperm.sh");
    std::fs::write(
        &denied_bwrap,
        "#!/bin/sh\necho 'bwrap: Creating new namespace failed: Operation not permitted' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&denied_bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !confined::probe_bwrap_unshare_binary(&denied_bwrap),
        "CLONE_NEWUSER EPERM must fail bwrap runtime smoke probe"
    );

    let ok_bwrap = dir.path().join("bwrap_ok.sh");
    std::fs::write(&ok_bwrap, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&ok_bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(confined::probe_bwrap_unshare_binary(&ok_bwrap));

    assert!(confined::BWRAP_NAMESPACE_DENIED_REASON.contains("usenet-worker"));
    assert!(confined::BWRAP_NAMESPACE_DENIED_REASON.contains("worker_dir"));
}
