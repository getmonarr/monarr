use super::is_dvr_job_active;
use super::tests::test_engine;
use crate::proxy::{ClientConnectMeta, SubscribeOutcome};
use chrono::Utc;
use monarr_core::LiveTvModuleConfig;
use monarr_db::livetv::{
    encrypt_livetv_stream_url, LiveTvChannelRow, LiveTvChannelStreamRow, LiveTvSourceRow,
    LiveTvStreamProfileRow, LiveTvStreamRow,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn valid_ts_chunk(packets: usize) -> Vec<u8> {
    let mut buf = vec![0u8; packets * 188];
    for i in 0..packets {
        let base = i * 188;
        buf[base] = 0x47;
        buf[base + 1] = 0x1F;
        buf[base + 2] = 0xFF;
        buf[base + 3] = 0x10;
    }
    buf
}

fn viewer_meta(name: &str) -> ClientConnectMeta {
    ClientConnectMeta {
        client_name: name.to_string(),
        client_ip: "127.0.0.1".into(),
        protocol: "hdhr".into(),
        max_concurrent_streams: 4,
        priority: 0,
        ..Default::default()
    }
}

async fn spawn_loopback_ts_server(
    cancel: CancellationToken,
    upstream_conns: Arc<AtomicUsize>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let chunk = Arc::new(valid_ts_chunk(16));

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((mut sock, _)) = accepted else {
                        break;
                    };
                    upstream_conns.fetch_add(1, Ordering::SeqCst);
                    let conn_cancel = cancel.child_token();
                    let chunk_c = Arc::clone(&chunk);
                    tokio::spawn(async move {
                        let mut req_buf = [0u8; 2048];
                        let mut read_total = 0usize;
                        while read_total < req_buf.len() {
                            let Ok(Ok(n)) = tokio::time::timeout(
                                Duration::from_secs(2),
                                sock.read(&mut req_buf[read_total..]),
                            )
                            .await
                            else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            read_total += n;
                            if req_buf[..read_total].windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        if sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n",
                            )
                            .await
                            .is_err()
                        {
                            return;
                        }
                        loop {
                            if sock.write_all(&chunk_c).await.is_err() {
                                break;
                            }
                            if sock.flush().await.is_err() {
                                break;
                            }
                            tokio::select! {
                                _ = conn_cancel.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                            }
                        }
                    });
                }
            }
        }
    });

    (port, handle)
}

/// Stands in for ffmpeg: copies the file after `-i` to the last argument.
#[cfg(unix)]
fn copying_remux_tool(dir: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let tool = dir.join("remux.sh");
    std::fs::write(
        &tool,
        "#!/bin/sh\nin=\"\"\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-i\" ]; then in=\"$a\"; fi\n  prev=\"$a\"\n  out=\"$a\"\ndone\ncp \"$in\" \"$out\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    tool
}

/// A one-tuner source served from `port` with two channels on it, all named after `tag`.
async fn seed_loopback_channels(
    engine: &crate::LiveTvEngine,
    port: u16,
    tag: &str,
) -> (LiveTvStreamProfileRow, Vec<LiveTvChannelRow>) {
    let now_str = Utc::now().to_rfc3339();
    let profile = LiveTvStreamProfileRow {
        id: format!("prof-{tag}"),
        name: "P15D Direct TS".into(),
        kind: "direct_ts".into(),
        output_format: "mpegts".into(),
        audio_codec: "copy".into(),
        hw_accel_override: None,
        ffmpeg_args_json: "[]".into(),
        user_agent_override: None,
        startup_timeout_secs: 5,
        read_timeout_secs: 5,
        allow_redirect_expose: false,
        is_default: true,
        created_at: now_str.clone(),
        updated_at: now_str.clone(),
    };
    engine
        .db()
        .upsert_livetv_stream_profile(&profile)
        .await
        .unwrap();

    engine
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: format!("src-{tag}"),
            name: "P15D Loopback Source".into(),
            kind: "custom".into(),
            enabled: true,
            priority: 1,
            host_hint: Some("127.0.0.1".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 1,
            allow_private_ip: true,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 100,
            account_status: Some("active".into()),
            account_expires_at: None,
            upstream_max_conns: Some(1),
            last_sync_at: Some(now_str.clone()),
            last_sync_streams: 2,
            last_error: None,
            sync_vod: false,
            sync_series: false,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now_str.clone(),
            updated_at: now_str.clone(),
        })
        .await
        .unwrap();

    let mut channels = Vec::new();
    for (idx, name) in ["Shared One", "Capped Two"].into_iter().enumerate() {
        let cid = format!("ch-{tag}-{}", idx + 1);
        let ch = LiveTvChannelRow {
            id: cid.clone(),
            xc_stream_id: None,
            channel_number: Some((idx + 1) as f64),
            name: name.into(),
            slug: cid.clone(),
            group_id: None,
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "none".into(),
            dummy_epg_block_mins: 60,
            timeshift_mins: 0,
            stream_profile_id: Some(profile.id.clone()),
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now_str.clone(),
            updated_at: now_str.clone(),
        };
        engine.db().upsert_livetv_channel(&ch).await.unwrap();

        let stream_id = format!("stream-{tag}-{}", idx + 1);
        let url = format!("http://127.0.0.1:{port}/ch{}.ts", idx + 1);
        let (ct, nonce, hint) =
            encrypt_livetv_stream_url(engine.vault(), &stream_id, &url).unwrap();
        engine
            .db()
            .upsert_livetv_stream(&LiveTvStreamRow {
                id: stream_id.clone(),
                source_id: format!("src-{tag}"),
                external_id: stream_id.clone(),
                stream_kind: "live".into(),
                name: name.into(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo_hint: None,
                group_title: None,
                tvg_chno: Some((idx + 1) as f64),
                container_ext: Some("ts".into()),
                url_ciphertext: Some(ct),
                url_nonce: Some(nonce),
                url_display_hint: Some(hint),
                codec_hint_json: None,
                catchup_meta_json: None,
                last_seen_at: now_str.clone(),
                stale: false,
                consecutive_failures: 0,
                cooldown_until: None,
                last_error: None,
            })
            .await
            .unwrap();
        engine
            .db()
            .set_livetv_channel_streams(
                &cid,
                &[LiveTvChannelStreamRow {
                    channel_id: cid.clone(),
                    stream_id,
                    priority: 0,
                    enabled: true,
                    profile_override_id: None,
                }],
            )
            .await
            .unwrap();
        channels.push(ch);
    }
    (profile, channels)
}

#[cfg(unix)]
#[tokio::test]
async fn dvr_shares_active_channel_session_with_concurrent_viewers_and_releases_tuner_permits_on_stop(
) {
    let dir = tempdir().unwrap();
    let remux_tool = copying_remux_tool(dir.path());

    let cfg = LiveTvModuleConfig {
        ffmpeg_bin: remux_tool.to_string_lossy().to_string(),
        max_total_clients: 8,
        max_active_channels: 8,
        drain_grace_secs: 1,
        dvr_preempt_live_viewers: true,
        ..Default::default()
    };
    let engine = test_engine(cfg, dir.path()).with_media_roots(
        dir.path().join("movies"),
        dir.path().join("tv"),
        dir.path().join("staging"),
    );

    let server_cancel = CancellationToken::new();
    let upstream_conns = Arc::new(AtomicUsize::new(0));
    let (port, server_task) =
        spawn_loopback_ts_server(server_cancel.child_token(), Arc::clone(&upstream_conns)).await;

    let now = Utc::now().timestamp();

    let (profile, channels) = seed_loopback_channels(&engine, port, "p15d").await;
    let ch1 = &channels[0];
    let ch2 = &channels[1];

    // 1. Two real concurrent StreamHub viewers on the same matching channel/profile share 1 tuner.
    let (res_v1, res_v2) = tokio::join!(
        engine
            .hub()
            .subscribe_channel(ch1, &profile, viewer_meta("viewer-1")),
        engine
            .hub()
            .subscribe_channel(ch1, &profile, viewer_meta("viewer-2")),
    );
    let mut h_v1 = match res_v1.unwrap() {
        SubscribeOutcome::Stream(h) => *h,
        SubscribeOutcome::Redirect(_) => panic!("unexpected redirect for viewer-1"),
    };
    let mut h_v2 = match res_v2.unwrap() {
        SubscribeOutcome::Stream(h) => *h,
        SubscribeOutcome::Redirect(_) => panic!("unexpected redirect for viewer-2"),
    };

    let c1 = tokio::time::timeout(Duration::from_secs(5), h_v1.next_chunk())
        .await
        .unwrap()
        .expect("viewer-1 should receive TS chunk");
    let c2 = tokio::time::timeout(Duration::from_secs(5), h_v2.next_chunk())
        .await
        .unwrap()
        .expect("viewer-2 should receive TS chunk");
    assert!(!c1.is_empty());
    assert!(!c2.is_empty());
    assert_eq!(upstream_conns.load(Ordering::SeqCst), 1);
    assert!(engine.hub().has_active_session(&ch1.id, &profile.id).await);
    assert!(!engine.hub().has_available_provider_slot("src-p15d", 1));

    // 2. Active scheduled DVR on the same channel/profile reuses the active session without preemption.
    let scheduled = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": ch1.id,
            "title": "P15D Shared Capture",
            "start_utc": now - 30,
            "stop_utc": now + 300,
            "pre_pad_mins": 0,
            "post_pad_mins": 0
        }))
        .await
        .unwrap();
    let rec_id = scheduled["id"].as_str().unwrap().to_string();

    let temp_ts_path = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rec = engine
                .db()
                .get_livetv_dvr_recording(&rec_id)
                .await
                .unwrap()
                .unwrap();
            let snap = engine.hub().telemetry_snapshot().await;
            if rec.status == "recording" && snap.active_clients == 3 {
                if let Some(p) = rec.temp_ts_path.as_deref() {
                    let path = PathBuf::from(p);
                    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
                        return path;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("scheduled DVR should join active session and capture TS bytes");
    assert!(temp_ts_path.exists());
    assert_eq!(upstream_conns.load(Ordering::SeqCst), 1);

    let snap_shared = engine.hub().telemetry_snapshot().await;
    assert_eq!(snap_shared.active_channels, 1);
    assert_eq!(snap_shared.active_clients, 3);
    let slot_shared = snap_shared
        .provider_slots
        .iter()
        .find(|s| s.source_id == "src-p15d")
        .unwrap();
    assert_eq!(slot_shared.in_use, 1);
    assert_eq!(slot_shared.available, 0);

    // Neither live viewer was preempted.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), h_v1.next_chunk())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), h_v2.next_chunk())
            .await
            .unwrap()
            .is_some()
    );

    // 3. Different channel beyond finite tuner cap fails without dialing upstream or disrupting ch1.
    let mut h_ch2 = match engine
        .hub()
        .subscribe_channel(ch2, &profile, viewer_meta("viewer-ch2"))
        .await
        .unwrap()
    {
        SubscribeOutcome::Stream(h) => *h,
        SubscribeOutcome::Redirect(_) => panic!("unexpected redirect for viewer-ch2"),
    };
    let ch2_res = tokio::time::timeout(Duration::from_secs(5), h_ch2.next_chunk())
        .await
        .unwrap();
    assert!(
        ch2_res.is_none(),
        "different channel beyond source tuner cap must fail closed"
    );
    drop(h_ch2);
    assert_eq!(upstream_conns.load(Ordering::SeqCst), 1);

    // 4. Stop DVR and viewers; verify remux completes and tuner permits are released cleanly.
    let stopped = engine.livetv_dvr_stop_recording(&rec_id).await.unwrap();
    assert_eq!(stopped["stopped"], true);

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let rec = engine
                .db()
                .get_livetv_dvr_recording(&rec_id)
                .await
                .unwrap()
                .unwrap();
            if rec.status == "completed" && !is_dvr_job_active(&rec_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("DVR recording should complete remux after stop");

    // Viewers remain active after DVR stops.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), h_v1.next_chunk())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), h_v2.next_chunk())
            .await
            .unwrap()
            .is_some()
    );

    drop(h_v1);
    drop(h_v2);

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snap = engine.hub().telemetry_snapshot().await;
            if engine.hub().has_available_provider_slot("src-p15d", 1)
                && snap.active_channels == 0
                && snap.active_clients == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("tuner permit and session should be released after viewers stop");

    let snap_after = engine.hub().telemetry_snapshot().await;
    let slot_after = snap_after
        .provider_slots
        .iter()
        .find(|s| s.source_id == "src-p15d")
        .unwrap();
    assert_eq!(slot_after.in_use, 0);
    assert_eq!(slot_after.available, 1);

    engine.shutdown_dvr_tasks().await;
    engine.hub().shutdown_all().await;
    server_cancel.cancel();
    let _ = server_task.await;
}

#[cfg(unix)]
#[tokio::test]
async fn dvr_gives_up_post_padding_but_not_core_time_for_the_next_recording() {
    let dir = tempdir().unwrap();
    let remux_tool = copying_remux_tool(dir.path());
    // A long drain grace and no preemption: only the early release can free the tuner in time.
    let cfg = LiveTvModuleConfig {
        ffmpeg_bin: remux_tool.to_string_lossy().to_string(),
        drain_grace_secs: 60,
        dvr_preempt_live_viewers: false,
        ..Default::default()
    };
    let engine = test_engine(cfg, dir.path()).with_media_roots(
        dir.path().join("movies"),
        dir.path().join("tv"),
        dir.path().join("staging"),
    );
    let server_cancel = CancellationToken::new();
    let upstream_conns = Arc::new(AtomicUsize::new(0));
    let (port, server_task) =
        spawn_loopback_ts_server(server_cancel.child_token(), Arc::clone(&upstream_conns)).await;
    let (_, channels) = seed_loopback_channels(&engine, port, "yield").await;

    let status = |id: String| {
        let db = engine.db().clone();
        async move {
            db.get_livetv_dvr_recording(&id)
                .await
                .unwrap()
                .unwrap()
                .status
        }
    };
    let first_stop = Utc::now().timestamp() + 5;
    let first = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": channels[0].id, "title": "First",
            "start_utc": first_stop - 60, "stop_utc": first_stop,
            "pre_pad_mins": 0, "post_pad_mins": 30
        }))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    tokio::time::timeout(Duration::from_secs(4), async {
        while engine.hub().has_available_provider_slot("src-yield", 1) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the first recording should take the only tuner");

    // Due now through its pre-padding, on another channel of the same one-tuner source.
    let second = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": channels[1].id, "title": "Second",
            "start_utc": first_stop, "stop_utc": first_stop + 600,
            "pre_pad_mins": 5, "post_pad_mins": 0
        }))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(status(second.clone()).await, "scheduled");

    // The capture itself announces that the tuner is free; no DVR tick runs here.
    tokio::time::timeout(Duration::from_secs(20), engine.dvr_tasks().capture_ended())
        .await
        .expect("the first recording should give up its post-padding");
    assert!(
        Utc::now().timestamp() >= first_stop,
        "core time was cut short"
    );
    engine
        .launch_due_dvr_recordings_with_cancel(&CancellationToken::new())
        .await;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let captured = std::fs::metadata(dir.path().join(format!("staging/dvr/{second}.ts")))
                .is_ok_and(|m| m.len() > 0);
            if captured && status(first.clone()).await == "completed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the second recording should capture once the first one is done");
    assert_eq!(status(second).await, "recording");
    assert_eq!(upstream_conns.load(Ordering::SeqCst), 2);

    engine.shutdown_dvr_tasks().await;
    engine.hub().shutdown_all().await;
    server_cancel.cancel();
    let _ = server_task.await;
}

#[cfg(unix)]
#[tokio::test]
async fn dvr_keeps_a_recording_whose_stream_ended_early() {
    let dir = tempdir().unwrap();
    let cfg = LiveTvModuleConfig {
        ffmpeg_bin: copying_remux_tool(dir.path()).to_string_lossy().to_string(),
        ..Default::default()
    };
    let engine = test_engine(cfg, dir.path()).with_media_roots(
        dir.path().join("movies"),
        dir.path().join("tv"),
        dir.path().join("staging"),
    );
    let server_cancel = CancellationToken::new();
    let (port, server_task) =
        spawn_loopback_ts_server(server_cancel.child_token(), Arc::default()).await;
    let (_, channels) = seed_loopback_channels(&engine, port, "early").await;
    let now = Utc::now().timestamp();
    let id = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": channels[0].id, "title": "Cut Short",
            "start_utc": now - 30, "stop_utc": now + 1800,
            "pre_pad_mins": 0, "post_pad_mins": 0
        }))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let capture = dir.path().join(format!("staging/dvr/{id}.ts"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !std::fs::metadata(&capture).is_ok_and(|m| m.len() > 0) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the capture should start");

    server_cancel.cancel();
    let _ = server_task.await;
    let row = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let row = engine
                .db()
                .get_livetv_dvr_recording(&id)
                .await
                .unwrap()
                .unwrap();
            if !matches!(row.status.as_str(), "recording" | "remuxing") {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a recording without a stream should finish");
    assert_eq!(row.status, "completed");
    assert_eq!(row.error_msg.as_deref(), Some(super::ENDED_EARLY_NOTE));
    assert!(std::path::Path::new(row.output_path.as_deref().unwrap()).is_file());

    engine.shutdown_dvr_tasks().await;
    engine.hub().shutdown_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn single_slot_provider_reconnects_mid_stream_and_dvr_resubscribes_across_hub_drop() {
    let dir = tempdir().unwrap();
    let cfg = LiveTvModuleConfig {
        ffmpeg_bin: copying_remux_tool(dir.path()).to_string_lossy().to_string(),
        ..Default::default()
    };
    let engine = test_engine(cfg, dir.path()).with_media_roots(
        dir.path().join("movies"),
        dir.path().join("tv"),
        dir.path().join("staging"),
    );

    // Flaky 1-stream upstream server: enforces strictly <= 1 active upstream TCP socket at a time,
    // drops connection #1 after 6 chunks (testing max_connections=1 hub same-provider reconnect),
    // and also recovers after an explicit hub session teardown (testing DVR re-subscribe grace window).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upstream_conns = Arc::new(AtomicUsize::new(0));
    let active_sockets = Arc::new(AtomicUsize::new(0));
    let overlap_violations = Arc::new(AtomicUsize::new(0));
    let server_cancel = CancellationToken::new();
    let chunk = Arc::new(valid_ts_chunk(16));

    let conns_c = Arc::clone(&upstream_conns);
    let active_c = Arc::clone(&active_sockets);
    let overlap_c = Arc::clone(&overlap_violations);
    let srv_cancel = server_cancel.child_token();
    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_cancel.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((mut sock, _)) = accepted else { break };
                    let conn_num = conns_c.fetch_add(1, Ordering::SeqCst) + 1;
                    let prev_active = active_c.fetch_add(1, Ordering::SeqCst);
                    if prev_active > 0 {
                        overlap_c.fetch_add(1, Ordering::SeqCst);
                    }
                    let active_done = Arc::clone(&active_c);
                    let chunk_c = Arc::clone(&chunk);
                    let c_tok = srv_cancel.child_token();
                    tokio::spawn(async move {
                        struct Guard(Arc<AtomicUsize>);
                        impl Drop for Guard {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        let _g = Guard(active_done);
                        let mut req_buf = [0u8; 1024];
                        let _ = tokio::time::timeout(Duration::from_secs(1), sock.read(&mut req_buf)).await;
                        if sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n").await.is_err() {
                            return;
                        }
                        let max_chunks = if conn_num == 1 { 6usize } else { 10_000usize };
                        for _ in 0..max_chunks {
                            if sock.write_all(&chunk_c).await.is_err() || sock.flush().await.is_err() {
                                break;
                            }
                            tokio::select! {
                                _ = c_tok.cancelled() => break,
                                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
                            }
                        }
                    });
                }
            }
        }
    });

    let (_, channels) = seed_loopback_channels(&engine, port, "reconn").await;
    let now = Utc::now().timestamp();
    let id = engine
        .livetv_dvr_schedule_recording(json!({
            "channel_id": channels[0].id,
            "title": "Resilient Match",
            "start_utc": now - 10,
            "stop_utc": now + 1800,
            "pre_pad_mins": 0,
            "post_pad_mins": 0
        }))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let capture = dir.path().join(format!("staging/dvr/{id}.ts"));

    // 1. Wait until connection #1 drops mid-stream and hub reconnects on connection #2 without overlap.
    tokio::time::timeout(Duration::from_secs(10), async {
        while upstream_conns.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("1-stream hub should reconnect on same provider after mid-stream drop");
    assert_eq!(
        overlap_violations.load(Ordering::SeqCst),
        0,
        "dead upstream socket must close before reconnecting on max_connections=1 provider"
    );

    let size_before_hub_drop = std::fs::metadata(&capture).unwrap().len();
    assert!(size_before_hub_drop > 0);

    // 2. Force-close the active hub session (`shutdown_all`) to simulate a transient hub teardown,
    //    verifying DVR re-subscribes within the grace window and continues writing TS bytes!
    engine.hub().shutdown_all().await;

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let cur_len = std::fs::metadata(&capture).map(|m| m.len()).unwrap_or(0);
            if upstream_conns.load(Ordering::SeqCst) >= 3 && cur_len > size_before_hub_drop + 3008 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("DVR recording must re-subscribe and continue across transient hub teardown");

    // 3. Stop recording normally -> completes cleanly WITHOUT ENDED_EARLY_NOTE!
    engine.livetv_dvr_stop_recording(&id).await.unwrap();
    let row = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let row = engine
                .db()
                .get_livetv_dvr_recording(&id)
                .await
                .unwrap()
                .unwrap();
            if !matches!(row.status.as_str(), "recording" | "remuxing") {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(row.status, "completed");
    assert_eq!(row.error_msg, None);

    engine.shutdown_dvr_tasks().await;
    engine.hub().shutdown_all().await;
    server_cancel.cancel();
    let _ = server_task.await;
}
