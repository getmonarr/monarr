#![cfg(any(target_os = "macos", target_os = "linux"))]

use crate::hook_receipt::{config_digest, Receipt};
use crate::tests::{make_yenc_part, spawn_mock_nntp_server, wait_for_state};
use crate::UsenetEngine;
use monarr_core::config::{
    NntpServerConfig, UsenetCompatConfig, UsenetCompletionHookConfig, UsenetConfig,
    UsenetQueueDriver::Nzbget,
};
use monarr_core::{
    usenet_job_id, DeletePolicy, Module, MonarrError, Result, TransferAction, TransferBackend,
    TransferState, UsenetDuplicateMode, UsenetDuplicatePolicy, UsenetHistoryAction,
    UsenetQueueCommand,
};
use monarr_db::Database;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn sha256_file_hex(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("read system binary for sha256");
    hex::encode(Sha256::digest(&bytes))
}

fn first_regular_file(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().find_map(|raw| {
        let path = Path::new(raw);
        let meta = std::fs::symlink_metadata(path).ok()?;
        (meta.file_type().is_file() && !meta.file_type().is_symlink()).then(|| path.to_path_buf())
    })
}

fn require_sandbox_or_skip_linux() -> bool {
    #[cfg(target_os = "macos")]
    {
        assert!(
            Path::new("/usr/bin/sandbox-exec").is_file(),
            "/usr/bin/sandbox-exec must exist on macOS"
        );
        true
    }
    #[cfg(target_os = "linux")]
    {
        if !Path::new("/usr/bin/bwrap").is_file() {
            let required = std::env::var_os("MONARR_TEST_HOOK_ISOLATION").as_deref()
                == Some(std::ffi::OsStr::new("1"));
            assert!(
                !required,
                "/usr/bin/bwrap must exist when MONARR_TEST_HOOK_ISOLATION=1"
            );
            eprintln!("skipping Linux engine hook lifecycle test: /usr/bin/bwrap not installed");
            return false;
        }
        true
    }
}

fn resolve_hook_tool(candidates: &[&str], macos_required_name: &str) -> Option<PathBuf> {
    match first_regular_file(candidates) {
        Some(path) => Some(path),
        None => {
            #[cfg(target_os = "macos")]
            {
                let _ = macos_required_name;
                panic!("{macos_required_name} must be a regular file on macOS");
            }
            #[cfg(target_os = "linux")]
            {
                let _ = macos_required_name;
                eprintln!(
                    "skipping Linux engine hook lifecycle test: no non-symlink binary found among {candidates:?}"
                );
                None
            }
        }
    }
}

fn hook_cfg(path: PathBuf, timeout_ms: u64) -> UsenetCompletionHookConfig {
    UsenetCompletionHookConfig {
        sha256: sha256_file_hex(&path),
        executable: path,
        timeout_ms,
    }
}

fn engine_cfg(port: u16, download_dir: &Path, hook: UsenetCompletionHookConfig) -> UsenetConfig {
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
        download_dir: download_dir.to_path_buf(),
        verify_par2: false,
        ..Default::default()
    };
    cfg.processing.completion_hook = Some(hook);
    cfg
}

fn compat_scope() -> UsenetCompatConfig {
    UsenetCompatConfig {
        enabled: true,
        writable: true,
        categories: vec!["movies".into()],
        ..Default::default()
    }
}

fn sample_nzb(msg_id: &str, len: usize) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="poster@example.com" subject="hook-fixture.bin">
    <groups><group>alt.binaries.test</group></groups>
    <segments><segment bytes="{len}" number="1">{msg_id}</segment></segments>
  </file>
</nzb>"#
    )
    .into_bytes()
}

async fn append_nzb(
    engine: &UsenetEngine,
    nzb: Vec<u8>,
    scope: &UsenetCompatConfig,
) -> Result<(String, i32)> {
    let hash = usenet_job_id("usenet", &nzb);
    let reply = engine
        .queue_command(
            Nzbget,
            UsenetQueueCommand::Append {
                bytes: nzb,
                category: "movies".into(),
                paused: false,
                marker: None,
                verified_handoff: false,
                duplicate: Some(UsenetDuplicatePolicy {
                    initial_priority: None,
                    initial_top: false,
                    name: "Hook Fixture".into(),
                    key: "hook-fixture".into(),
                    score: 1,
                    mode: UsenetDuplicateMode::Score,
                }),
            },
            scope,
        )
        .await?;
    let id = reply["result"].as_i64().unwrap_or_default() as i32;
    assert!(id > 0, "expected positive NZBGet queue id, got {reply}");
    Ok((hash, id))
}

#[tokio::test]
async fn live_engine_hook_timeout_holds_uncertain_claim_across_reopen_without_retry() -> Result<()>
{
    if !require_sandbox_or_skip_linux() {
        return Ok(());
    }
    let Some(yes_bin) = resolve_hook_tool(&["/usr/bin/yes"], "/usr/bin/yes") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("queue.db");
    let download_dir = dir.path().join("downloads");

    let payload = b"usenet-hook-timeout-payload".to_vec();
    let article = make_yenc_part("hook-fixture.bin", payload.len(), 1, 1, 1, &payload);
    let mut articles = HashMap::new();
    articles.insert("hook-timeout@test".into(), article);
    let (port, calls, _conns, server_stop) = spawn_mock_nntp_server(articles, None).await;

    let cfg = engine_cfg(port, &download_dir, hook_cfg(yes_bin, 50));
    let scope = compat_scope();
    let db = Database::open(&db_path)?;
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });

    let (hash, id) = append_nzb(
        &engine,
        sample_nzb("hook-timeout@test", payload.len()),
        &scope,
    )
    .await?;
    let failed = wait_for_state(&engine, &hash, TransferState::Error).await;
    assert_eq!(failed.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let jobs = engine.inner.jobs.read().await;
        let rec = jobs.get(&hash).expect("job record present");
        assert!(
            rec.completion_hook
                .as_ref()
                .is_some_and(Receipt::is_claimed),
            "timed out hook must leave durable claimed receipt"
        );
    }

    stop.cancel();
    runner.await.unwrap()?;
    drop((engine, db));

    let db2 = Database::open(&db_path)?;
    let engine2 = UsenetEngine::new_with_db(cfg, db2.clone());
    let stop2 = CancellationToken::new();
    let runner2 = tokio::spawn({
        let engine = engine2.clone();
        let stop = stop2.clone();
        async move { engine.run(stop).await }
    });

    let held = engine2
        .get_transfer(&hash)
        .await?
        .expect("reloaded job must exist");
    assert_eq!(held.state, TransferState::Error);
    assert_eq!(held.client_state.as_deref(), Some("held"));
    assert!(
        held.tracker_status
            .as_deref()
            .unwrap_or_default()
            .contains("uncertain Usenet completion hook"),
        "unexpected tracker_status: {:?}",
        held.tracker_status
    );
    let status = engine2.status().await;
    assert_eq!(status.total_jobs, 1);
    assert_eq!(status.queued_jobs, 0);
    assert_eq!(status.active_jobs, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let resume_err = engine2
        .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .unwrap_err();
    assert!(matches!(resume_err, MonarrError::Policy(_)));

    let history_reply = engine2
        .queue_command(
            Nzbget,
            UsenetQueueCommand::History {
                id,
                action: UsenetHistoryAction::Process,
            },
            &scope,
        )
        .await?;
    assert_eq!(history_reply["result"], false);

    tokio::time::sleep(Duration::from_millis(50)).await;
    let after = engine2.get_transfer(&hash).await?.unwrap();
    assert_eq!(after.state, TransferState::Error);
    assert_eq!(after.client_state.as_deref(), Some("held"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    stop2.cancel();
    runner2.await.unwrap()?;
    server_stop.cancel();
    Ok(())
}

#[tokio::test]
async fn live_engine_hook_cancellation_holds_uncertain_claim_across_reopen() -> Result<()> {
    if !require_sandbox_or_skip_linux() {
        return Ok(());
    }
    let Some(yes_bin) = resolve_hook_tool(&["/usr/bin/yes"], "/usr/bin/yes") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("queue.db");
    let download_dir = dir.path().join("downloads");

    let payload = b"usenet-hook-cancel-payload".to_vec();
    let article = make_yenc_part("hook-fixture.bin", payload.len(), 1, 1, 1, &payload);
    let mut articles = HashMap::new();
    articles.insert("hook-cancel@test".into(), article);
    let (port, calls, _conns, server_stop) = spawn_mock_nntp_server(articles, None).await;

    let cfg = engine_cfg(port, &download_dir, hook_cfg(yes_bin, 5_000));
    let scope = compat_scope();
    let db = Database::open(&db_path)?;
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });

    let (hash, _id) = append_nzb(
        &engine,
        sample_nzb("hook-cancel@test", payload.len()),
        &scope,
    )
    .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let claimed = {
            let jobs = engine.inner.jobs.read().await;
            jobs.get(&hash)
                .and_then(|r| r.completion_hook.as_ref())
                .is_some_and(Receipt::is_claimed)
        };
        if claimed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for hook claim before cancellation"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(3), runner)
        .await
        .expect("engine cancellation must terminate /usr/bin/yes promptly")
        .unwrap()?;

    let cancelled = engine.get_transfer(&hash).await?.unwrap();
    assert_eq!(cancelled.state, TransferState::Error);
    assert_eq!(cancelled.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop((engine, db));

    let db2 = Database::open(&db_path)?;
    let engine2 = UsenetEngine::new_with_db(cfg, db2.clone());
    let held = engine2.get_transfer(&hash).await?.unwrap();
    assert_eq!(held.state, TransferState::Error);
    assert_eq!(held.client_state.as_deref(), Some("held"));
    assert!(matches!(
        engine2
            .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server_stop.cancel();
    Ok(())
}

#[tokio::test]
async fn live_engine_hook_success_persists_receipt_and_skips_rerun_after_reopen() -> Result<()> {
    if !require_sandbox_or_skip_linux() {
        return Ok(());
    }
    let Some(true_bin) = resolve_hook_tool(&["/usr/bin/true", "/bin/true"], "/usr/bin/true") else {
        return Ok(());
    };
    let Some(false_bin) = resolve_hook_tool(&["/usr/bin/false", "/bin/false"], "/usr/bin/false")
    else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("queue.db");
    let download_dir = dir.path().join("downloads");

    let payload = b"usenet-hook-success-payload".to_vec();
    let article = make_yenc_part("hook-fixture.bin", payload.len(), 1, 1, 1, &payload);
    let mut articles = HashMap::new();
    articles.insert("hook-true@test".into(), article);
    let (port, calls, _conns, server_stop) = spawn_mock_nntp_server(articles, None).await;

    let true_hook = hook_cfg(true_bin, 5_000);
    let true_digest = config_digest(&true_hook);
    let cfg = engine_cfg(port, &download_dir, true_hook);
    let scope = compat_scope();
    let db = Database::open(&db_path)?;
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });

    let (hash, _id) =
        append_nzb(&engine, sample_nzb("hook-true@test", payload.len()), &scope).await?;
    let done = wait_for_state(&engine, &hash, TransferState::Completed).await;
    assert_eq!(done.client_state.as_deref(), Some("verified"));
    assert_eq!(done.tracker_status.as_deref(), Some("completed"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let jobs = engine.inner.jobs.read().await;
        let rec = jobs.get(&hash).expect("completed job record present");
        let receipt = rec
            .completion_hook
            .as_ref()
            .expect("completed hook receipt persisted");
        assert!(
            receipt.matches_completed(rec.generation, &true_digest, 1, payload.len() as u64),
            "unexpected hook receipt: {receipt:?}"
        );
    }

    stop.cancel();
    runner.await.unwrap()?;
    drop((engine, db));

    // Reopen with a failing hook config (/usr/bin/false); completed job must not rerun it.
    let modified_cfg = engine_cfg(port, &download_dir, hook_cfg(false_bin, 5_000));
    let db2 = Database::open(&db_path)?;
    let engine2 = UsenetEngine::new_with_db(modified_cfg, db2.clone());
    let stop2 = CancellationToken::new();
    let runner2 = tokio::spawn({
        let engine = engine2.clone();
        let stop = stop2.clone();
        async move { engine.run(stop).await }
    });

    let transfers = engine2.list_transfers().await?;
    assert_eq!(
        transfers.len(),
        1,
        "reopen must not duplicate completed job"
    );
    let reloaded = engine2.get_transfer(&hash).await?.unwrap();
    assert_eq!(reloaded.state, TransferState::Completed);
    assert_eq!(reloaded.client_state.as_deref(), Some("verified"));
    assert_eq!(reloaded.tracker_status.as_deref(), Some("completed"));

    let status = engine2.status().await;
    assert_eq!(status.total_jobs, 1);
    assert_eq!(status.completed_jobs, 1);
    assert_eq!(status.queued_jobs, 0);
    assert_eq!(status.active_jobs, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    stop2.cancel();
    runner2.await.unwrap()?;
    server_stop.cancel();
    Ok(())
}

#[tokio::test]
async fn live_engine_hook_missing_executable_clears_claim_and_allows_manual_resume() -> Result<()> {
    if !require_sandbox_or_skip_linux() {
        return Ok(());
    }
    let Some(true_bin) = resolve_hook_tool(&["/usr/bin/true", "/bin/true"], "/usr/bin/true") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("queue.db");
    let download_dir = dir.path().join("downloads");
    let missing_bin = dir.path().join("missing-hook-bin");

    let payload = b"usenet-hook-missing-bin-payload".to_vec();
    let article = make_yenc_part("hook-fixture.bin", payload.len(), 1, 1, 1, &payload);
    let mut articles = HashMap::new();
    articles.insert("hook-missing@test".into(), article);
    let (port, calls, _conns, server_stop) = spawn_mock_nntp_server(articles, None).await;

    let bad_hook = UsenetCompletionHookConfig {
        executable: missing_bin,
        sha256: "a".repeat(64),
        timeout_ms: 5_000,
    };
    let cfg = engine_cfg(port, &download_dir, bad_hook);
    let scope = compat_scope();
    let db = Database::open(&db_path)?;
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });

    let (hash, _id) = append_nzb(
        &engine,
        sample_nzb("hook-missing@test", payload.len()),
        &scope,
    )
    .await?;
    let failed = wait_for_state(&engine, &hash, TransferState::Error).await;
    assert_eq!(failed.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(
        failed.tracker_status.as_deref(),
        Some(
            MonarrError::Policy("Usenet completion hook failed to start".into())
                .to_string()
                .as_str()
        )
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let jobs = engine.inner.jobs.read().await;
        let rec = jobs.get(&hash).expect("job record present");
        assert!(
            rec.completion_hook.is_none(),
            "pre-start missing executable must clear claimed receipt"
        );
    }

    stop.cancel();
    runner.await.unwrap()?;
    drop((engine, db));

    let fixed_hook = hook_cfg(true_bin, 5_000);
    let fixed_digest = config_digest(&fixed_hook);
    let fixed_cfg = engine_cfg(port, &download_dir, fixed_hook);
    let db2 = Database::open(&db_path)?;
    let engine2 = UsenetEngine::new_with_db(fixed_cfg, db2.clone());
    let stop2 = CancellationToken::new();
    let runner2 = tokio::spawn({
        let engine = engine2.clone();
        let stop = stop2.clone();
        async move { engine.run(stop).await }
    });

    let reloaded = engine2.get_transfer(&hash).await?.unwrap();
    assert_eq!(reloaded.state, TransferState::Error);
    assert_eq!(reloaded.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(
        reloaded.tracker_status.as_deref(),
        Some(
            MonarrError::Policy("Usenet completion hook failed to start".into())
                .to_string()
                .as_str()
        )
    );
    let status = engine2.status().await;
    assert_eq!(status.total_jobs, 1);
    assert_eq!(status.queued_jobs, 0);
    assert_eq!(status.active_jobs, 0);

    engine2
        .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await?;
    let done = wait_for_state(&engine2, &hash, TransferState::Completed).await;
    assert_eq!(done.client_state.as_deref(), Some("verified"));
    assert_eq!(done.tracker_status.as_deref(), Some("completed"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let jobs = engine2.inner.jobs.read().await;
        let rec = jobs.get(&hash).expect("completed job record present");
        let receipt = rec
            .completion_hook
            .as_ref()
            .expect("completed hook receipt persisted");
        assert!(
            receipt.matches_completed(rec.generation, &fixed_digest, 1, payload.len() as u64),
            "unexpected hook receipt after manual resume: {receipt:?}"
        );
    }

    stop2.cancel();
    runner2.await.unwrap()?;
    server_stop.cancel();
    Ok(())
}

#[tokio::test]
async fn live_engine_hook_digest_mismatch_clears_claim_and_allows_manual_resume() -> Result<()> {
    if !require_sandbox_or_skip_linux() {
        return Ok(());
    }
    let Some(true_bin) = resolve_hook_tool(&["/usr/bin/true", "/bin/true"], "/usr/bin/true") else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("queue.db");
    let download_dir = dir.path().join("downloads");

    let payload = b"usenet-hook-digest-mismatch-payload".to_vec();
    let article = make_yenc_part("hook-fixture.bin", payload.len(), 1, 1, 1, &payload);
    let mut articles = HashMap::new();
    articles.insert("hook-digest@test".into(), article);
    let (port, calls, _conns, server_stop) = spawn_mock_nntp_server(articles, None).await;

    let mut bad_hook = hook_cfg(true_bin.clone(), 5_000);
    bad_hook.sha256 = "0".repeat(64);
    let cfg = engine_cfg(port, &download_dir, bad_hook);
    let scope = compat_scope();
    let db = Database::open(&db_path)?;
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });

    let (hash, _id) = append_nzb(
        &engine,
        sample_nzb("hook-digest@test", payload.len()),
        &scope,
    )
    .await?;
    let failed = wait_for_state(&engine, &hash, TransferState::Error).await;
    assert_eq!(failed.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(
        failed.tracker_status.as_deref(),
        Some(
            MonarrError::Policy("Usenet completion hook failed to start".into())
                .to_string()
                .as_str()
        )
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let jobs = engine.inner.jobs.read().await;
        let rec = jobs.get(&hash).expect("job record present");
        assert!(
            rec.completion_hook.is_none(),
            "pre-start digest mismatch must clear claimed receipt"
        );
    }

    stop.cancel();
    runner.await.unwrap()?;
    drop((engine, db));

    let fixed_hook = hook_cfg(true_bin, 5_000);
    let fixed_digest = config_digest(&fixed_hook);
    let fixed_cfg = engine_cfg(port, &download_dir, fixed_hook);
    let db2 = Database::open(&db_path)?;
    let engine2 = UsenetEngine::new_with_db(fixed_cfg, db2.clone());
    let stop2 = CancellationToken::new();
    let runner2 = tokio::spawn({
        let engine = engine2.clone();
        let stop = stop2.clone();
        async move { engine.run(stop).await }
    });

    let reloaded = engine2.get_transfer(&hash).await?.unwrap();
    assert_eq!(reloaded.state, TransferState::Error);
    assert_eq!(reloaded.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(
        reloaded.tracker_status.as_deref(),
        Some(
            MonarrError::Policy("Usenet completion hook failed to start".into())
                .to_string()
                .as_str()
        )
    );
    let status = engine2.status().await;
    assert_eq!(status.total_jobs, 1);
    assert_eq!(status.queued_jobs, 0);
    assert_eq!(status.active_jobs, 0);

    engine2
        .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await?;
    let done = wait_for_state(&engine2, &hash, TransferState::Completed).await;
    assert_eq!(done.client_state.as_deref(), Some("verified"));
    assert_eq!(done.tracker_status.as_deref(), Some("completed"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let jobs = engine2.inner.jobs.read().await;
        let rec = jobs.get(&hash).expect("completed job record present");
        let receipt = rec
            .completion_hook
            .as_ref()
            .expect("completed hook receipt persisted");
        assert!(
            receipt.matches_completed(rec.generation, &fixed_digest, 1, payload.len() as u64),
            "unexpected hook receipt after manual resume: {receipt:?}"
        );
    }

    stop2.cancel();
    runner2.await.unwrap()?;
    server_stop.cancel();
    Ok(())
}

#[tokio::test]
async fn live_engine_hook_nonzero_exit_holds_uncertain_claim_across_reopen() -> Result<()> {
    if !require_sandbox_or_skip_linux() {
        return Ok(());
    }
    let Some(false_bin) = resolve_hook_tool(&["/usr/bin/false", "/bin/false"], "/usr/bin/false")
    else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("queue.db");
    let download_dir = dir.path().join("downloads");

    let payload = b"usenet-hook-false-payload".to_vec();
    let article = make_yenc_part("hook-fixture.bin", payload.len(), 1, 1, 1, &payload);
    let mut articles = HashMap::new();
    articles.insert("hook-false@test".into(), article);
    let (port, calls, _conns, server_stop) = spawn_mock_nntp_server(articles, None).await;

    let cfg = engine_cfg(port, &download_dir, hook_cfg(false_bin, 5_000));
    let scope = compat_scope();
    let db = Database::open(&db_path)?;
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let stop = CancellationToken::new();
    let runner = tokio::spawn({
        let engine = engine.clone();
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });

    let (hash, _id) = append_nzb(
        &engine,
        sample_nzb("hook-false@test", payload.len()),
        &scope,
    )
    .await?;
    let failed = wait_for_state(&engine, &hash, TransferState::Error).await;
    assert_eq!(failed.client_state.as_deref(), Some("needs_attention"));
    assert_eq!(
        failed.tracker_status.as_deref(),
        Some(
            MonarrError::Policy("Usenet completion hook failed".into())
                .to_string()
                .as_str()
        )
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    {
        let jobs = engine.inner.jobs.read().await;
        let rec = jobs.get(&hash).expect("job record present");
        assert!(
            rec.completion_hook
                .as_ref()
                .is_some_and(Receipt::is_claimed),
            "actual process failure must retain durable claimed receipt"
        );
    }

    stop.cancel();
    runner.await.unwrap()?;
    drop((engine, db));

    let db2 = Database::open(&db_path)?;
    let engine2 = UsenetEngine::new_with_db(cfg, db2.clone());
    let held = engine2.get_transfer(&hash).await?.unwrap();
    assert_eq!(held.state, TransferState::Error);
    assert_eq!(held.client_state.as_deref(), Some("held"));
    assert!(
        held.tracker_status
            .as_deref()
            .unwrap_or_default()
            .contains("uncertain Usenet completion hook"),
        "unexpected tracker_status: {:?}",
        held.tracker_status
    );
    assert!(matches!(
        engine2
            .control_transfer(&hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    server_stop.cancel();
    Ok(())
}
