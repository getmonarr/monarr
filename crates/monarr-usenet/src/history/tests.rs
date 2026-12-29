#![cfg(unix)]

use super::{Action, Database, Mode, TransferState, UsenetEngine, UsenetImport};
use crate::tests::{make_yenc_part, spawn_mock_nntp_server, wait_for_state};
use monarr_archive::stream;
use monarr_core::{
    config::{NntpServerConfig, UsenetCompatConfig, UsenetConfig, UsenetQueueDriver::Nzbget},
    usenet_job_id, Module, TransferBackend, UsenetDuplicatePolicy, UsenetQueueCommand,
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::atomic::Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};
use tokio_util::sync::CancellationToken;

// Stand in for the isolated decoder. Its first reply has an invalid path,
// causing a terminal parse failure after the entire ZIP has been finalized.
async fn archive_worker(listener: UnixListener, scratch: &Path, zip: &[u8]) {
    for name in ["./clip.mkv", "clip.mkv"] {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(&mut socket)
            .read_line(&mut line)
            .await
            .unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["tool"], "monarr-archive");
        assert_eq!(
            request["args"],
            serde_json::json!([stream::OP, "release.zip"])
        );
        let dir = scratch.join(request["dir"].as_str().unwrap());
        let input = fs::read(dir.join("release.zip")).unwrap();
        assert_eq!(input, zip);
        // Stored member after the 30-byte local header and eight-byte name.
        let payload = &input[38..51];
        let mut frame = stream::MAGIC.to_vec();
        frame.push(stream::FILE);
        frame.extend((name.len() as u16).to_be_bytes());
        frame.extend((payload.len() as u64).to_be_bytes());
        frame.extend(name.as_bytes());
        frame.extend(payload);
        frame.push(stream::END);
        socket.write_u32(frame.len() as u32).await.unwrap();
        socket.write_all(&frame).await.unwrap();
        socket.write_u32(0).await.unwrap();
        socket.write_u8(0).await.unwrap();
    }
}

#[tokio::test]
async fn usenet_history_process_retries_finalized_zip_without_refetch() {
    // A single stored clip.mkv containing "fixture movie".
    let zip = hex::decode(concat!(
        "504b030414000000000000002100bdf0c5fe0d0000000d00000008000000",
        "636c69702e6d6b7666697874757265206d6f766965",
        "504b0102140314000000000000002100bdf0c5fe0d0000000d00000008000000",
        "0000000000000000800100000000636c69702e6d6b76",
        "504b0506000000000100010036000000330000000000"
    ))
    .unwrap();
    let article = make_yenc_part("release.zip", zip.len(), 1, 1, 1, &zip);
    let (port, calls, _, server_stop) =
        spawn_mock_nntp_server([("zip@test".into(), article)].into(), None).await;
    let root = tempfile::tempdir().unwrap();
    let scratch = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let listener = UnixListener::bind(scratch.path().join("worker.sock")).unwrap();
    fs::set_permissions(
        scratch.path().join("worker.sock"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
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
        download_dir: root.path().into(),
        ..Default::default()
    };
    cfg.processing.enabled = true;
    cfg.processing.archive_bin = "monarr-archive".into();
    cfg.processing.worker_dir = Some(scratch.path().into());
    let db = Database::open_in_memory().unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        categories: vec!["movies".into()],
        ..Default::default()
    };
    let bytes = format!(
        r#"<nzb><file subject="release.zip" poster="p"><groups><group>alt.test</group></groups>
        <segments><segment number="1" bytes="{}">zip@test</segment></segments></file></nzb>"#,
        zip.len()
    )
    .into_bytes();
    let hash = usenet_job_id("usenet", &bytes);
    let append = UsenetQueueCommand::Append {
        bytes,
        category: "movies".into(),
        paused: false,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            initial_priority: None,
            initial_top: false,
            name: "Release".into(),
            key: "movie".into(),
            score: 1,
            mode: Mode::Score,
        }),
    };
    let row = engine.queue_command(Nzbget, append, &scope).await.unwrap();
    let id = row["result"].as_i64().unwrap() as i32;
    assert!(id > 0);
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    let worker = tokio::spawn({
        let scratch = scratch.path().to_owned();
        let zip = zip.clone();
        async move { archive_worker(listener, &scratch, &zip).await }
    });
    let failed = wait_for_state(&engine, &hash, TransferState::Error).await;
    assert_eq!(failed.client_state.as_deref(), Some("failed"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let raw = failed.save_path.join("release.zip");
    assert_eq!(fs::read(&raw).unwrap(), zip);
    assert!(matches!(
        db.usenet_import(&hash).await.unwrap(),
        UsenetImport::Pending
    ));

    let retry = UsenetQueueCommand::History {
        id,
        action: Action::Process,
    };
    let reply = engine.queue_command(Nzbget, retry, &scope).await.unwrap();
    assert_eq!(reply["result"], true);
    let complete = wait_for_state(&engine, &hash, TransferState::Completed).await;
    worker.await.unwrap();
    assert_eq!(complete.added_at, failed.added_at);
    assert_eq!(complete.save_path, failed.save_path);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read(raw).unwrap(), zip);
    assert_eq!(complete.files.len(), 1);
    assert_eq!(fs::read(&complete.files[0].path).unwrap(), b"fixture movie");
    assert!(matches!(
        db.usenet_import(&hash).await.unwrap(),
        UsenetImport::Ready(_)
    ));
    stop.cancel();
    runner.await.unwrap().unwrap();
    drop(engine);
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let denied = UsenetCompatConfig {
        categories: vec!["tv".into()],
        ..scope.clone()
    };
    let stale = UsenetQueueCommand::History {
        id,
        action: Action::Process,
    };
    assert_eq!(
        engine.queue_command(Nzbget, stale, &denied).await.unwrap()["result"],
        false
    );
    let stale = UsenetQueueCommand::History {
        id,
        action: Action::Process,
    };
    assert_eq!(
        engine.queue_command(Nzbget, stale, &scope).await.unwrap()["result"],
        true
    );
    assert_eq!(engine.status().await.queued_jobs, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let UsenetImport::Ready(info) = db.usenet_import(&hash).await.unwrap() else {
        panic!("unexpected import state after stale retry");
    };
    assert_eq!(info.added_at, complete.added_at);
    assert_eq!(info.save_path, complete.save_path);
    server_stop.cancel();
}

#[tokio::test]
async fn usenet_history_hidden_records_preserve_scope_and_never_restart_work() {
    use super::Mark;
    use monarr_core::{UsenetQueueCommand as Command, UsenetQueueFilters};
    let root = tempfile::tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let cfg = UsenetConfig {
        download_dir: root.path().into(),
        ..Default::default()
    };
    let scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        categories: vec!["movies".into()],
        ..Default::default()
    };
    let append = |score| Command::Append {
        bytes: crate::tests::make_nzb("private-title", &[(1, 4, &format!("part-{score}@test"))]),
        category: "movies".into(),
        paused: true,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            initial_priority: None,
            initial_top: false,
            name: "private-title".into(),
            key: "synthetic".into(),
            score,
            mode: Mode::Score,
        }),
    };
    let history = |include_hidden| Command::List {
        history: true,
        start: 0,
        limit: 10,
        filters: UsenetQueueFilters {
            include_hidden,
            ..Default::default()
        },
    };
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let mut ids = Vec::new();
    for score in [90, 10, 20] {
        let reply = engine
            .queue_command(Nzbget, append(score), &scope)
            .await
            .unwrap();
        ids.push(reply["result"].as_i64().filter(|i| *i > 0).unwrap() as i32);
    }
    // The paused winner remains active. Marking one backup hides the other.
    let mark = Command::History {
        id: ids[2],
        action: Action::Mark(Mark::Good),
    };
    assert_eq!(
        engine.queue_command(Nzbget, mark, &scope).await.unwrap()["result"],
        true
    );
    drop(engine);
    let engine = UsenetEngine::new_with_db(cfg, db);
    let visible = engine
        .queue_command(Nzbget, history(false), &scope)
        .await
        .unwrap();
    assert_eq!(visible["result"].as_array().unwrap().len(), 1);
    let denied = UsenetCompatConfig {
        categories: vec!["tv".into()],
        ..scope.clone()
    };
    let rows = engine
        .queue_command(Nzbget, history(true), &denied)
        .await
        .unwrap();
    assert!(rows["result"].as_array().unwrap().is_empty());
    let edit = |action| Command::History { id: ids[1], action };
    for action in [Action::Mark(Mark::Good), Action::Process] {
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(action), &denied)
                .await
                .unwrap()["result"],
            false
        );
    }
    assert_eq!(
        engine
            .queue_command(Nzbget, edit(Action::Process), &scope)
            .await
            .unwrap()["result"],
        true
    );
    assert_eq!(engine.status().await.queued_jobs, 0);
    let before_mark = engine
        .queue_command(Nzbget, history(true), &scope)
        .await
        .unwrap();
    let stub = before_mark["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ID"] == ids[1])
        .unwrap();
    assert_eq!(stub["Kind"], "DUP");
    assert_eq!(stub["Status"], "DELETED/DUPE");
    assert_eq!(stub["DupStatus"], "DUPE");
    for action in [Action::Mark(Mark::Success), Action::Redownload] {
        assert_eq!(
            engine
                .queue_command(Nzbget, edit(action), &scope)
                .await
                .unwrap()["result"],
            true
        );
    }
    assert_eq!(
        engine
            .queue_command(Nzbget, append(10), &scope)
            .await
            .unwrap()["result"],
        0
    );
    let full = engine
        .queue_command(Nzbget, history(true), &scope)
        .await
        .unwrap();
    let stub = full["result"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["ID"] == ids[1])
        .unwrap();
    assert_eq!(stub["Kind"], "DUP");
    assert_eq!(stub["Status"], "SUCCESS/HIDDEN");
    assert_eq!(stub["DupStatus"], "SUCCESS");
    assert!(stub.get("Category").is_none() && stub.get("MarkStatus").is_none());
    assert!(!full.to_string().contains("private-title"));
    assert_eq!(engine.status().await.queued_jobs, 0);
}

#[tokio::test]
async fn usenet_history_incomplete_multipart_reacquires_across_reopen_and_protects_secrets() {
    use monarr_core::{SecretString, UsenetQueueCommand as Command};
    use std::time::Duration;

    let data = b"FIRST_HALF_SECOND_HALF";
    let split = 11usize;
    let p1 = make_yenc_part("clip.mkv", data.len(), 1, 2, 1, &data[..split]);
    let p2 = make_yenc_part("clip.mkv", data.len(), 2, 2, split + 1, &data[split..]);
    let (port1, calls1, _, server_stop1) =
        spawn_mock_nntp_server([("p1@test".into(), p1.clone())].into(), None).await;

    let root = tempfile::tempdir().unwrap();
    let db_path = root.path().join("test.sqlite");
    let db = Database::open(&db_path).unwrap();
    let server = |port| NntpServerConfig {
        name: "local".into(),
        host: "127.0.0.1".into(),
        port,
        use_tls: false,
        username: Some("synthetic-user".into()),
        password: Some(SecretString::new("synthetic-nntp-secret")),
        connections: 1,
        priority: 0,
    };
    let cfg = |port| UsenetConfig {
        servers: vec![server(port)],
        download_dir: root.path().join("downloads"),
        verify_par2: false,
        ..Default::default()
    };
    let scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        api_key: Some("synthetic-queue-key".into()),
        categories: vec!["movies".into()],
        ..Default::default()
    };
    let denied = UsenetCompatConfig {
        categories: vec!["tv".into()],
        ..scope.clone()
    };
    let bytes = crate::tests::make_nzb(
        "https://user:synthetic-provider-token@nzb.invalid/Clip.S01E01.mkv",
        &[(1, split, "p1@test"), (2, data.len() - split, "p2@test")],
    );
    let hash = usenet_job_id("usenet", &bytes);
    let append = Command::Append {
        bytes,
        category: "movies".into(),
        paused: false,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            initial_priority: None,
            initial_top: false,
            name: "Clip.S01E01".into(),
            key: "clip-multipart".into(),
            score: 1,
            mode: Mode::Score,
        }),
    };

    let engine = UsenetEngine::new_with_db(cfg(port1), db);
    let id = engine.queue_command(Nzbget, append, &scope).await.unwrap()["result"]
        .as_i64()
        .unwrap() as i32;
    assert!(id > 0);
    let stop1 = CancellationToken::new();
    let runner1 = tokio::spawn({
        let engine = engine.clone();
        let stop = stop1.clone();
        async move { engine.run(stop).await }
    });
    let failed = wait_for_state(&engine, &hash, TransferState::Error).await;
    assert_eq!(failed.client_state.as_deref(), Some("failed"));
    assert_eq!(failed.downloaded_bytes, split as u64);
    assert_eq!(calls1.load(Ordering::SeqCst), 2);
    stop1.cancel();
    runner1.await.unwrap().unwrap();
    server_stop1.cancel();
    drop(engine);

    // Reopen and verify incomplete multipart work cannot be reprocessed or
    // leaked, while retained history scope gates reacquisition.
    let db = Database::open(&db_path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg(port1), db);
    let history = Command::List {
        history: true,
        start: 0,
        limit: 10,
        filters: Default::default(),
    };
    let hist = engine.queue_command(Nzbget, history, &scope).await.unwrap();
    let row = &hist["result"][0];
    assert_eq!(row["NZBID"], id);
    assert_eq!(row["Status"], "FAILURE/INTERNAL");
    assert_eq!(row["ScriptStatus"], "NONE");
    assert_eq!(row["MarkStatus"], "NONE");
    assert_eq!(row["DeleteStatus"], "NONE");
    assert_eq!(row["RemainingFileCount"], 0);
    let serialized = hist.to_string();
    for secret in [
        "synthetic-provider-token",
        "synthetic-nntp-secret",
        "synthetic-user",
        "synthetic-queue-key",
        root.path().to_str().unwrap(),
    ] {
        assert!(!serialized.contains(secret));
    }

    for ack in [Action::Process, Action::Return] {
        let cmd = Command::History { id, action: ack };
        assert_eq!(
            engine.queue_command(Nzbget, cmd, &scope).await.unwrap()["result"],
            true
        );
        assert_eq!(engine.status().await.queued_jobs, 0);
        assert_eq!(
            engine.get_transfer(&hash).await.unwrap().unwrap().state,
            TransferState::Error
        );
    }
    for action in [Action::Process, Action::Redownload] {
        let cmd = Command::History { id, action };
        assert_eq!(
            engine.queue_command(Nzbget, cmd, &denied).await.unwrap()["result"],
            false
        );
    }
    assert_eq!(
        engine
            .queue_command(
                Nzbget,
                Command::History {
                    id,
                    action: Action::Redownload,
                },
                &scope,
            )
            .await
            .unwrap()["result"],
        true
    );
    assert_eq!(engine.status().await.queued_jobs, 1);
    let requeued = engine.get_transfer(&hash).await.unwrap().unwrap();
    assert_eq!(requeued.state, TransferState::Queued);
    assert_ne!(requeued.save_path, failed.save_path);
    assert_ne!(requeued.added_at, failed.added_at);
    drop(engine);

    // Exercise a timeout during reacquisition, then stop/reopen on a healthy server.
    let (slow_port, _, _, slow_stop) = spawn_mock_nntp_server(
        [
            ("p1@test".into(), p1.clone()),
            ("p2@test".into(), p2.clone()),
        ]
        .into(),
        Some(Duration::from_millis(300)),
    )
    .await;
    let db = Database::open(&db_path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg(slow_port), db);
    let stop_slow = CancellationToken::new();
    let runner_slow = tokio::spawn({
        let engine = engine.clone();
        let stop = stop_slow.clone();
        async move { engine.run(stop).await }
    });
    assert!(tokio::time::timeout(
        Duration::from_millis(30),
        wait_for_state(&engine, &hash, TransferState::Completed),
    )
    .await
    .is_err());
    stop_slow.cancel();
    runner_slow.await.unwrap().unwrap();
    slow_stop.cancel();
    drop(engine);

    let (port2, calls2, _, server_stop2) = spawn_mock_nntp_server(
        [("p1@test".into(), p1), ("p2@test".into(), p2)].into(),
        None,
    )
    .await;
    let db = Database::open(&db_path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg(port2), db);
    let stop2 = CancellationToken::new();
    let runner2 = tokio::spawn({
        let engine = engine.clone();
        let stop = stop2.clone();
        async move { engine.run(stop).await }
    });
    let complete = wait_for_state(&engine, &hash, TransferState::Completed).await;
    assert_eq!(calls2.load(Ordering::SeqCst), 2);
    assert_ne!(complete.save_path, failed.save_path);
    assert_eq!(fs::read(&complete.files[0].path).unwrap(), data);
    let hist = engine
        .queue_command(
            Nzbget,
            Command::List {
                history: true,
                start: 0,
                limit: 10,
                filters: Default::default(),
            },
            &scope,
        )
        .await
        .unwrap();
    assert_eq!(hist["result"][0]["Status"], "SUCCESS/ALL");
    assert_eq!(hist["result"][0]["ScriptStatus"], "NONE");
    assert!(!hist.to_string().contains("synthetic-provider-token"));
    assert!(!hist.to_string().contains("synthetic-nntp-secret"));
    stop2.cancel();
    runner2.await.unwrap().unwrap();
    server_stop2.cancel();
}

#[tokio::test]
async fn usenet_history_pending_unpack_archive_across_reopen_blocks_process_and_protects_secrets() {
    use monarr_core::{SecretString, UsenetQueueCommand as Command};

    let zip = hex::decode(concat!(
        "504b030414000000000000002100bdf0c5fe0d0000000d00000008000000",
        "636c69702e6d6b7666697874757265206d6f766965",
        "504b0102140314000000000000002100bdf0c5fe0d0000000d00000008000000",
        "0000000000000000800100000000636c69702e6d6b76",
        "504b0506000000000100010036000000330000000000"
    ))
    .unwrap();
    let article = make_yenc_part("release.zip", zip.len(), 1, 1, 1, &zip);
    let (port, calls, _, server_stop) =
        spawn_mock_nntp_server([("zip@test".into(), article)].into(), None).await;

    let root = tempfile::tempdir().unwrap();
    let db_path = root.path().join("test.sqlite");
    let db = Database::open(&db_path).unwrap();
    let mut cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: Some("synthetic-user".into()),
            password: Some(SecretString::new("synthetic-nntp-secret")),
            connections: 1,
            priority: 0,
        }],
        download_dir: root.path().join("downloads"),
        verify_par2: false,
        ..Default::default()
    };
    cfg.processing.enabled = false;
    let scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        api_key: Some("synthetic-queue-key".into()),
        categories: vec!["movies".into()],
        ..Default::default()
    };
    let denied = UsenetCompatConfig {
        categories: vec!["tv".into()],
        ..scope.clone()
    };
    let bytes = format!(
        r#"<nzb><file subject="https://user:synthetic-provider-token@nzb.invalid/release.zip" poster="p"><groups><group>alt.test</group></groups>
        <segments><segment number="1" bytes="{}">zip@test</segment></segments></file></nzb>"#,
        zip.len()
    )
    .into_bytes();
    let hash = usenet_job_id("usenet", &bytes);
    let append = Command::Append {
        bytes,
        category: "movies".into(),
        paused: false,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            initial_priority: None,
            initial_top: false,
            name: "Release".into(),
            key: "pending-unpack-zip".into(),
            score: 1,
            mode: Mode::Score,
        }),
    };

    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let id = engine.queue_command(Nzbget, append, &scope).await.unwrap()["result"]
        .as_i64()
        .unwrap() as i32;
    assert!(id > 0);
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    let held = wait_for_state(&engine, &hash, TransferState::Checking).await;
    assert_eq!(held.client_state.as_deref(), Some("pending_unpack"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(fs::read(held.save_path.join("release.zip")).unwrap(), zip);
    assert!(!held.save_path.join("clip.mkv").exists());
    assert!(matches!(
        db.usenet_import(&hash).await.unwrap(),
        UsenetImport::Pending
    ));
    stop.cancel();
    runner.await.unwrap().unwrap();
    server_stop.cancel();
    drop(engine);
    drop(db);

    // Reopen and verify the archive remains held without publication, history
    // Process cannot authorize unsupported processing, and owner/secrets hold.
    let db = Database::open(&db_path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let reopened = engine.get_transfer(&hash).await.unwrap().unwrap();
    assert_eq!(reopened.state, TransferState::Checking);
    assert_eq!(reopened.client_state.as_deref(), Some("pending_unpack"));
    assert_eq!(reopened.save_path, held.save_path);
    assert_eq!(reopened.added_at, held.added_at);
    assert!(!held.save_path.join("clip.mkv").exists());
    assert!(matches!(
        db.usenet_import(&hash).await.unwrap(),
        UsenetImport::Pending
    ));

    let hist = engine
        .queue_command(
            Nzbget,
            Command::List {
                history: true,
                start: 0,
                limit: 10,
                filters: Default::default(),
            },
            &scope,
        )
        .await
        .unwrap();
    assert!(hist["result"].as_array().unwrap().is_empty());

    let denied_queue = engine
        .queue_command(
            Nzbget,
            Command::List {
                history: false,
                start: 0,
                limit: 10,
                filters: Default::default(),
            },
            &denied,
        )
        .await
        .unwrap();
    assert!(denied_queue["result"].as_array().unwrap().is_empty());

    let queue = engine
        .queue_command(
            Nzbget,
            Command::List {
                history: false,
                start: 0,
                limit: 10,
                filters: Default::default(),
            },
            &scope,
        )
        .await
        .unwrap();
    let rows = queue["result"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["NZBID"], id);
    assert_eq!(rows[0]["Status"], "PP_QUEUED");
    let serialized = queue.to_string();
    for secret in [
        "synthetic-provider-token",
        "synthetic-nntp-secret",
        "synthetic-user",
        "synthetic-queue-key",
        root.path().to_str().unwrap(),
    ] {
        assert!(!serialized.contains(secret));
    }

    for compat in [&denied, &scope] {
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    Command::History {
                        id,
                        action: Action::Process,
                    },
                    compat,
                )
                .await
                .unwrap()["result"],
            false
        );
    }
    assert_eq!(engine.status().await.queued_jobs, 0);
    let after = engine.get_transfer(&hash).await.unwrap().unwrap();
    assert_eq!(after.state, TransferState::Checking);
    assert_eq!(after.client_state.as_deref(), Some("pending_unpack"));
    assert!(matches!(
        db.usenet_import(&hash).await.unwrap(),
        UsenetImport::Pending
    ));
}

#[tokio::test]
async fn usenet_history_refuses_unsupported_scripts_handoff_and_non_owners() {
    use super::Mark;
    use monarr_core::{
        config::{NzbgetExportConfig, WebConfig},
        SecretString, UsenetQueueCommand as Command,
    };
    use std::sync::Arc;
    use tokio::sync::RwLock;

    let zip = hex::decode(concat!(
        "504b030414000000000000002100bdf0c5fe0d0000000d00000008000000",
        "636c69702e6d6b7666697874757265206d6f766965",
        "504b0102140314000000000000002100bdf0c5fe0d0000000d00000008000000",
        "0000000000000000800100000000636c69702e6d6b76",
        "504b0506000000000100010036000000330000000000"
    ))
    .unwrap();
    let article = make_yenc_part("release.zip", zip.len(), 1, 1, 1, &zip);
    let (port, _, _, server_stop) =
        spawn_mock_nntp_server([("zip@test".into(), article)].into(), None).await;
    let root = tempfile::tempdir().unwrap();
    let scratch = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let listener = UnixListener::bind(scratch.path().join("worker.sock")).unwrap();
    fs::set_permissions(
        scratch.path().join("worker.sock"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let worker = tokio::spawn({
        let scratch = scratch.path().to_owned();
        let zip = zip.clone();
        async move { archive_worker(listener, &scratch, &zip).await }
    });
    let db_path = root.path().join("test.sqlite");
    let db = Database::open(&db_path).unwrap();
    let mut cfg = UsenetConfig {
        servers: vec![NntpServerConfig {
            name: "local".into(),
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            username: Some("synthetic-user".into()),
            password: Some(SecretString::new("synthetic-nntp-secret")),
            connections: 1,
            priority: 0,
        }],
        download_dir: root.path().join("downloads"),
        verify_par2: false,
        ..Default::default()
    };
    cfg.processing.enabled = true;
    cfg.processing.archive_bin = "monarr-archive".into();
    cfg.processing.worker_dir = Some(scratch.path().into());
    let scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        api_key: Some("synthetic-queue-key".into()),
        categories: vec!["movies".into()],
        ..Default::default()
    };

    let engine = UsenetEngine::new_with_db(cfg.clone(), db);
    let bytes = format!(
        r#"<nzb><file subject="https://user:synthetic-provider-token@nzb.invalid/release.zip" poster="p"><groups><group>alt.test</group></groups>
        <segments><segment number="1" bytes="{}">zip@test</segment></segments></file></nzb>"#,
        zip.len()
    )
    .into_bytes();
    let hash = usenet_job_id("usenet", &bytes);
    let append = Command::Append {
        bytes,
        category: "movies".into(),
        paused: false,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            initial_priority: None,
            initial_top: false,
            name: "Release".into(),
            key: "refusal-zip".into(),
            score: 1,
            mode: Mode::Score,
        }),
    };
    let id = engine.queue_command(Nzbget, append, &scope).await.unwrap()["result"]
        .as_i64()
        .unwrap() as i32;
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    wait_for_state(&engine, &hash, TransferState::Error).await;
    stop.cancel();
    runner.await.unwrap().unwrap();
    drop(engine);

    // 1. Refusal when post-processing/optional scripts are disabled.
    cfg.processing.enabled = false;
    let db = Database::open(&db_path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    assert_eq!(
        engine
            .queue_command(
                Nzbget,
                Command::History {
                    id,
                    action: Action::Process,
                },
                &scope,
            )
            .await
            .unwrap()["result"],
        false
    );
    assert_eq!(engine.status().await.queued_jobs, 0);

    // 2. Refusal once a local catalog binding claims the job.
    let hash_for_db = hash.clone();
    db.with_conn(move |conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('movie','movie','Fixture','/movies','now','now');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
             VALUES('local',?1,'movie','Fixture','now','now')",
            [hash_for_db],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    for action in [Action::Process, Action::Redownload, Action::Mark(Mark::Bad)] {
        assert_eq!(
            engine
                .queue_command(Nzbget, Command::History { id, action }, &scope)
                .await
                .unwrap()["result"],
            false
        );
    }

    // 3. Refusal for verified_handoff submissions.
    let handoff_scope = UsenetCompatConfig {
        verified_handoff: true,
        ..scope.clone()
    };
    let handoff_bytes = crate::tests::make_nzb(
        "https://user:synthetic-provider-token@nzb.invalid/handoff.mkv",
        &[(1, 10, "missing-handoff@test")],
    );
    let handoff_hash = usenet_job_id("usenet", &handoff_bytes);
    let handoff_id = engine
        .queue_command(
            Nzbget,
            Command::Append {
                bytes: handoff_bytes,
                category: "movies".into(),
                paused: false,
                marker: Some("a".repeat(32)),
                verified_handoff: true,
                duplicate: None,
            },
            &handoff_scope,
        )
        .await
        .unwrap()["result"]
        .as_i64()
        .unwrap() as i32;
    assert!(handoff_id > 0);
    let stop_handoff = CancellationToken::new();
    let runner_handoff = tokio::spawn({
        let engine = engine.clone();
        let stop = stop_handoff.clone();
        async move { engine.run(stop).await }
    });
    wait_for_state(&engine, &handoff_hash, TransferState::Error).await;
    stop_handoff.cancel();
    runner_handoff.await.unwrap().unwrap();
    for action in [
        Action::Process,
        Action::Redownload,
        Action::Mark(Mark::Good),
        Action::Return,
    ] {
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    Command::History {
                        id: handoff_id,
                        action,
                    },
                    &handoff_scope,
                )
                .await
                .unwrap()["result"],
            false
        );
    }
    let handoff_hist = engine
        .queue_command(
            Nzbget,
            Command::List {
                history: true,
                start: 0,
                limit: 10,
                filters: Default::default(),
            },
            &handoff_scope,
        )
        .await
        .unwrap();
    assert!(!handoff_hist.to_string().contains("SUCCESS"));
    assert!(!handoff_hist
        .to_string()
        .contains("synthetic-provider-token"));
    assert!(!handoff_hist.to_string().contains("synthetic-nntp-secret"));
    drop(engine);
    drop(db);

    // 4. Refusal for consumer-owned NZBGet export jobs and clean projection.
    let export_dir = root.path().canonicalize().unwrap().join("export");
    fs::create_dir(&export_dir).unwrap();
    fs::set_permissions(&export_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let consumer_scope = UsenetCompatConfig {
        enabled: true,
        writable: true,
        api_key: Some("synthetic-consumer-key".into()),
        categories: vec!["movies".into()],
        verified_handoff: false,
        nzbget_export: Some(NzbgetExportConfig {
            directory: export_dir,
            client_root: "/imports".into(),
        }),
        sabnzbd_export: None,
    };
    let web = Arc::new(RwLock::new(WebConfig {
        usenet_compat: consumer_scope.clone(),
        ..Default::default()
    }));
    let db = Database::open(&db_path).unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db).with_consumer_scope(Arc::downgrade(&web));
    let consumer_bytes = crate::tests::make_nzb(
        "https://user:synthetic-provider-token@nzb.invalid/consumer.mkv",
        &[(1, 10, "missing-consumer@test")],
    );
    let consumer_hash = usenet_job_id("usenet", &consumer_bytes);
    let consumer_id = engine
        .queue_command(
            Nzbget,
            Command::AppendNzbget {
                bytes: consumer_bytes,
                category: "movies".into(),
                priority: 0,
                paused: false,
                title: "Synthetic.Show.S01E01".into(),
                drone: "b".repeat(32),
            },
            &consumer_scope,
        )
        .await
        .unwrap()["result"]
        .as_i64()
        .unwrap() as i32;
    assert!(consumer_id > 0);
    let stop_consumer = CancellationToken::new();
    let runner_consumer = tokio::spawn({
        let engine = engine.clone();
        let stop = stop_consumer.clone();
        async move { engine.run(stop).await }
    });
    wait_for_state(&engine, &consumer_hash, TransferState::Error).await;
    stop_consumer.cancel();
    runner_consumer.await.unwrap().unwrap();
    for action in [
        Action::Process,
        Action::Redownload,
        Action::Mark(Mark::Good),
        Action::Return,
    ] {
        assert_eq!(
            engine
                .queue_command(
                    Nzbget,
                    Command::History {
                        id: consumer_id,
                        action,
                    },
                    &consumer_scope,
                )
                .await
                .unwrap()["result"],
            false
        );
    }
    let consumer_hist = engine
        .queue_command(
            Nzbget,
            Command::List {
                history: true,
                start: 0,
                limit: 10,
                filters: Default::default(),
            },
            &consumer_scope,
        )
        .await
        .unwrap();
    let row = &consumer_hist["result"][0];
    assert_eq!(row["NZBID"], consumer_id);
    assert_eq!(row["Status"], "FAILURE/INTERNAL");
    assert_eq!(row["ScriptStatus"], "NONE");
    assert_eq!(row["UnpackStatus"], "NONE");
    assert_eq!(row["MoveStatus"], "NONE");
    assert!(row.get("DestDir").is_none());
    let serialized = consumer_hist.to_string();
    for secret in [
        "synthetic-provider-token",
        "synthetic-nntp-secret",
        "synthetic-consumer-key",
        "synthetic-user",
        root.path().to_str().unwrap(),
    ] {
        assert!(!serialized.contains(secret));
    }

    worker.abort();
    server_stop.cancel();
}
