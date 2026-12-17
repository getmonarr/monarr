#![cfg(all(feature = "live-tv", feature = "mediaserver", feature = "web"))]

use super::{test_monarr_config, TempDirGuard};
use crate::runtime::*;
use chrono::Utc;
use monarr_core::config::HwAccelMode;
use monarr_core::SecretString;
use monarr_db::livetv::{
    encrypt_livetv_stream_url, LiveTvChannelRow, LiveTvChannelStreamRow, LiveTvSourceRow,
    LiveTvStreamProfileRow, LiveTvStreamRow,
};
use monarr_web::{WebAppState, WebServerModule};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn tool_runs_ok(bin: &str, args: &[&str]) -> bool {
    std::process::Command::new(bin)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

async fn spawn_loopback_ts_file_server(
    ts_bytes: Arc<Vec<u8>>,
    cancel: CancellationToken,
    upstream_conns: Arc<AtomicUsize>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback TS listener");
    let port = listener.local_addr().unwrap().port();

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
                    let payload = Arc::clone(&ts_bytes);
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
                        for chunk in payload.chunks(16 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                return;
                            }
                            if sock.flush().await.is_err() {
                                return;
                            }
                            tokio::select! {
                                _ = conn_cancel.cancelled() => return,
                                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                            }
                        }
                        conn_cancel.cancelled().await;
                    });
                }
            }
        }
    });

    (port, handle)
}

async fn start_loopback_web(
    rt: &Arc<MonarrRuntime>,
    mut web_cfg: monarr_core::config::WebConfig,
) -> (
    String,
    reqwest::Client,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let free_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free loopback port");
        probe.local_addr().unwrap().port()
    };
    web_cfg.bind_addr = format!("127.0.0.1:{free_port}");

    let web_mod = WebServerModule::with_live_config(
        WebAppState {
            cfg: web_cfg,
            control: rt.clone(),
            mcp: None,
            events: rt.events.clone(),
        },
        Some(rt.mediaserver.clone().router()),
        Arc::clone(&rt.live_web_cfg),
    );
    let cancel = CancellationToken::new();
    let cancel_srv = cancel.clone();
    let srv = tokio::spawn(async move {
        let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build loopback reqwest client");
    let base = format!("http://127.0.0.1:{free_port}");

    let mut ready = false;
    for _ in 0..40 {
        if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
            if r.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "test web server did not become ready on {base}");

    (base, client, cancel, srv)
}

async fn cleanup_hls_and_shutdown(
    rt: &Arc<MonarrRuntime>,
    base: &str,
    client: &reqwest::Client,
    auth: &str,
    web_cancel: CancellationToken,
    web_srv: tokio::task::JoinHandle<()>,
    ts_server: Option<(CancellationToken, tokio::task::JoinHandle<()>)>,
    active_rec_id: Option<&Arc<tokio::sync::Mutex<Option<String>>>>,
) {
    if let Some(rec_lock) = active_rec_id {
        if let Some(rec_id) = rec_lock.lock().await.take() {
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                rt.livetv.livetv_dvr_stop_recording(&rec_id),
            )
            .await;
        }
    }

    // Best-effort stop of any active HLS sessions before draining and tearing down web/runtime.
    if let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_secs(2),
        client
            .get(format!("{base}/media/hls/sessions"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send(),
    )
    .await
    {
        if resp.status().is_success() {
            if let Ok(json) = resp.json::<Value>().await {
                if let Some(sessions) = json["sessions"].as_array() {
                    for sess in sessions {
                        if let Some(sid) =
                            sess["session_id"].as_str().or_else(|| sess["id"].as_str())
                        {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(3),
                                client
                                    .post(format!("{base}/media/hls/sessions/{sid}/stop"))
                                    .header(reqwest::header::AUTHORIZATION, auth)
                                    .send(),
                            )
                            .await;
                        }
                    }
                }
            }
        }
    }

    // Drain active HLS sessions briefly before shutting down web and runtime.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let empty = match client
                .get(format!("{base}/media/hls/sessions"))
                .header(reqwest::header::AUTHORIZATION, auth)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => resp
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|j| j["sessions"].as_array().map(Vec::is_empty))
                    .unwrap_or(true),
                _ => true,
            };
            if empty {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    web_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), web_srv).await;
    if let Some((ts_cancel, ts_handle)) = ts_server {
        ts_cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), ts_handle).await;
    }
    rt.shutdown(Duration::from_secs(3)).await;
}

async fn verify_decoded_segment(
    seg_path: &std::path::Path,
    seek_position_secs: f64,
    source_duration_secs: f64,
) {
    let mut decode_cmd = tokio::process::Command::new("ffmpeg");
    decode_cmd
        .args(["-v", "error", "-i"])
        .arg(seg_path)
        .args(["-f", "null", "-"])
        .kill_on_drop(true);
    let decode_out = tokio::time::timeout(Duration::from_secs(10), decode_cmd.output())
        .await
        .expect("ffmpeg decode of sought segment timed out")
        .expect("run ffmpeg decode of sought segment");
    assert!(
        decode_out.status.success(),
        "ffmpeg decode of sought segment failed (status={}): {}",
        decode_out.status,
        String::from_utf8_lossy(&decode_out.stderr)
    );

    let mut probe_cmd = tokio::process::Command::new("ffprobe");
    probe_cmd
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=start_time,duration:stream=codec_type,codec_name,start_time,duration:packet=codec_type,pts_time,dts_time",
            "-read_intervals",
            "%+#12",
            "-of",
            "json",
        ])
        .arg(seg_path)
        .kill_on_drop(true);
    let probe_out = tokio::time::timeout(Duration::from_secs(10), probe_cmd.output())
        .await
        .expect("ffprobe of sought segment timed out")
        .expect("run ffprobe on sought segment");
    assert!(
        probe_out.status.success(),
        "ffprobe of sought segment failed (status={}): {}",
        probe_out.status,
        String::from_utf8_lossy(&probe_out.stderr)
    );

    let probe_json: Value =
        serde_json::from_slice(&probe_out.stdout).expect("parse ffprobe JSON for sought segment");
    let streams = probe_json["streams"]
        .as_array()
        .expect("ffprobe streams array");
    assert!(
        streams.iter().any(|s| s["codec_type"] == "video"),
        "sought segment must contain a decoded video stream: {probe_json}"
    );
    let packets = probe_json["packets"]
        .as_array()
        .expect("ffprobe packets array");
    assert!(
        !packets.is_empty(),
        "sought segment must contain decodable packets: {probe_json}"
    );

    let parse_f64 = |v: &Value| -> Option<f64> {
        v.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| v.as_f64())
            .filter(|n| n.is_finite())
    };
    let seg_duration = parse_f64(&probe_json["format"]["duration"])
        .or_else(|| streams.iter().find_map(|s| parse_f64(&s["duration"])))
        .expect("sought segment must report finite duration");
    assert!(
        seg_duration > 0.0 && seg_duration <= source_duration_secs + 0.5,
        "sought segment duration {seg_duration} out of bounds (source={source_duration_secs})"
    );
    let first_packet_pts = packets
        .iter()
        .find_map(|p| parse_f64(&p["pts_time"]).or_else(|| parse_f64(&p["dts_time"])))
        .expect("sought segment packets must have finite pts_time/dts_time");
    let start_time = parse_f64(&probe_json["format"]["start_time"]).unwrap_or(first_packet_pts);
    assert!(
        start_time >= 0.0,
        "sought segment start_time must be non-negative, got {start_time}"
    );
    // Depending on whether the HLS muxer preserves source PTS (-copyts) or resets
    // segment timestamps at the seek point, start_time is either aligned near
    // seek_position_secs (within GOP/muxer tolerance) or near 0..2.5s (e.g. MPEG-TS
    // default 1.4s preload) with remaining duration bounded by the source.
    if start_time >= 2.5 {
        assert!(
            (start_time - seek_position_secs).abs() <= 2.5,
            "sought segment start_time {start_time} not aligned to seek {seek_position_secs}"
        );
    } else {
        assert!(
            start_time + seg_duration <= source_duration_secs + 0.5,
            "sought segment start_time ({start_time}) + duration ({seg_duration}) exceeds source ({source_duration_secs})"
        );
    }
}

/// Opt-in runtime integration test driving Live TV DVR capture from a synthetic
/// local FFmpeg MPEG-TS source through remux, catalog/media registration,
/// authenticated Range 206 + invalid 416 direct-play, HLS playlist/segment
/// playback, watch progress persistence, seek/resume, and full session/tuner/
/// admission cleanup.
///
/// Guarded by `MONARR_TEST_EXTERNAL_TOOLS=1` (and `MONARR_REQUIRE_FFMPEG=1` to
/// fail rather than skip when `ffmpeg`/`ffprobe` are absent).
#[tokio::test]
async fn dvr_recording_registers_verified_file_and_plays_range_hls_progress_seek_cleanup() {
    if std::env::var_os("MONARR_TEST_EXTERNAL_TOOLS").is_none() {
        return;
    }
    let require_ffmpeg = std::env::var_os("MONARR_REQUIRE_FFMPEG").is_some_and(|v| v == "1");
    let ffmpeg_available =
        tool_runs_ok("ffmpeg", &["-version"]) && tool_runs_ok("ffprobe", &["-version"]);
    if require_ffmpeg {
        assert!(
            ffmpeg_available,
            "MONARR_REQUIRE_FFMPEG=1 requires ffmpeg and ffprobe on PATH"
        );
    } else if !ffmpeg_available {
        return;
    }

    let tmp = TempDirGuard::new("monarr-dvr-player-e2e");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let movie_root = root.join("movies");
    let tv_root = root.join("tv");
    let staging_dir = root.join("staging");
    std::fs::create_dir_all(&movie_root).expect("create movie root");
    std::fs::create_dir_all(&tv_root).expect("create tv root");
    std::fs::create_dir_all(&staging_dir).expect("create staging dir");

    // 1. Generate synthetic local MPEG-TS media with real H.264/AAC frames.
    let synthetic_ts = root.join("synthetic-broadcast.ts");
    let gen_out = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=12:size=128x128:rate=24",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=stereo",
            "-t",
            "12",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "24",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-f",
            "mpegts",
        ])
        .arg(&synthetic_ts)
        .output()
        .expect("run ffmpeg synthetic TS generator");
    assert!(
        gen_out.status.success(),
        "ffmpeg failed to generate synthetic TS: status={}",
        gen_out.status
    );
    let ts_bytes = Arc::new(std::fs::read(&synthetic_ts).expect("read synthetic TS"));
    let expected_ts_len = ts_bytes.len() as u64;
    assert!(expected_ts_len > 0, "synthetic TS must be non-empty");

    let ts_cancel = CancellationToken::new();
    let upstream_conns = Arc::new(AtomicUsize::new(0));
    let (ts_port, ts_server) = spawn_loopback_ts_file_server(
        Arc::clone(&ts_bytes),
        ts_cancel.child_token(),
        Arc::clone(&upstream_conns),
    )
    .await;

    // 2. Build runtime with live-tv, mediaserver, and web enabled (loopback only).
    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.web.auth_token = Some(SecretString::new("dvr-player-secret"));
    cfg.media.movie_root = movie_root.clone();
    cfg.media.tv_root = tv_root.clone();
    cfg.media.ffprobe_bin = "ffprobe".to_string();
    cfg.storage.staging_dir = staging_dir.clone();
    cfg.storage.media_roots = vec![movie_root.clone(), tv_root.clone()];
    cfg.arr.live_tv.ffmpeg_bin = "ffmpeg".to_string();
    cfg.arr.live_tv.dvr_remux_format = "mp4".to_string();
    cfg.arr.live_tv.drain_grace_secs = 1;
    cfg.mediaserver.hw_accel = HwAccelMode::None;
    cfg.mediaserver.ffmpeg_bin = "ffmpeg".to_string();
    cfg.mediaserver.enable_web_player = true;
    cfg.mediaserver.enable_jellyfin_compat = true;
    cfg.modules.live_tv = true;
    cfg.modules.mediaserver = true;
    cfg.modules.web = true;

    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime for DVR player e2e");
    rt.registry.start_enabled().await;

    // 3. Seed loopback Live TV profile, source, channel, and encrypted stream.
    let now_str = Utc::now().to_rfc3339();
    let profile = LiveTvStreamProfileRow {
        id: "prof-dvr-player".into(),
        name: "DVR Player Direct TS".into(),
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
    rt.livetv
        .db()
        .upsert_livetv_stream_profile(&profile)
        .await
        .expect("upsert stream profile");

    rt.livetv
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "src-dvr-player".into(),
            name: "Loopback DVR Source".into(),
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
            last_sync_streams: 1,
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
        .expect("upsert livetv source");

    rt.livetv
        .db()
        .upsert_livetv_channel(&LiveTvChannelRow {
            id: "ch-dvr-player".into(),
            xc_stream_id: None,
            channel_number: Some(1.0),
            name: "Loopback Broadcast".into(),
            slug: "ch-dvr-player".into(),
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
        })
        .await
        .expect("upsert livetv channel");

    let stream_url = format!("http://127.0.0.1:{ts_port}/live.ts");
    let (ct, nonce, hint) =
        encrypt_livetv_stream_url(rt.livetv.vault(), "stream-dvr-player", &stream_url)
            .expect("encrypt stream URL");
    rt.livetv
        .db()
        .upsert_livetv_stream(&LiveTvStreamRow {
            id: "stream-dvr-player".into(),
            source_id: "src-dvr-player".into(),
            external_id: "stream-dvr-player".into(),
            stream_kind: "live".into(),
            name: "Loopback Broadcast".into(),
            tvg_id: None,
            tvg_name: None,
            tvg_logo_hint: None,
            group_title: None,
            tvg_chno: Some(1.0),
            container_ext: Some("ts".into()),
            url_ciphertext: Some(ct),
            url_nonce: Some(nonce),
            url_display_hint: Some(hint),
            codec_hint_json: None,
            catchup_meta_json: None,
            last_seen_at: now_str,
            stale: false,
            consecutive_failures: 0,
            cooldown_until: None,
            last_error: None,
        })
        .await
        .expect("upsert livetv stream");

    rt.livetv
        .db()
        .set_livetv_channel_streams(
            "ch-dvr-player",
            &[LiveTvChannelStreamRow {
                channel_id: "ch-dvr-player".into(),
                stream_id: "stream-dvr-player".into(),
                priority: 0,
                enabled: true,
                profile_override_id: None,
            }],
        )
        .await
        .expect("bind stream to channel");

    // 4. Start loopback web server and run DVR capture + playback assertions inside a
    // supervised task so any timeout or assertion panic still drains HLS sessions and
    // shuts down the web server, TS server, and runtime before unwinding.
    let (base, client, web_cancel, web_srv) = start_loopback_web(&rt, cfg.web.clone()).await;
    let auth = "Bearer dvr-player-secret";
    let active_rec_id = Arc::new(tokio::sync::Mutex::new(None::<String>));

    let rt_task = Arc::clone(&rt);
    let base_task = base.clone();
    let client_task = client.clone();
    let upstream_conns_task = Arc::clone(&upstream_conns);
    let active_rec_task = Arc::clone(&active_rec_id);
    let root_task = root.clone();

    let supervised_handle = tokio::spawn(async move {
        let rt = rt_task;
        let base = base_task;
        let client = client_task;
        let upstream_conns = upstream_conns_task;
        let active_rec_id = active_rec_task;
        let root = root_task;

        // Trigger actual DVR recording, wait for full TS capture, stop, and await remux.
        let scheduled = rt
            .livetv
            .livetv_dvr_schedule_recording(json!({
                "channel_id": "ch-dvr-player",
                "title": "DVR Player Show",
                "record_now": true,
                "duration_mins": 5,
                "target_kind": "tv"
            }))
            .await
            .expect("schedule record_now DVR");
        let rec_id = scheduled["id"].as_str().expect("recording id").to_string();
        *active_rec_id.lock().await = Some(rec_id.clone());

        let deadline = Duration::from_secs(30);
        tokio::time::timeout(deadline, async {
            loop {
                let rec = rt
                    .db
                    .get_livetv_dvr_recording(&rec_id)
                    .await
                    .unwrap()
                    .unwrap();
                if rec.status == "recording" {
                    if let Some(p) = rec.temp_ts_path.as_deref() {
                        if std::fs::metadata(p).is_ok_and(|m| m.len() >= expected_ts_len) {
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("DVR capture received synthetic TS bytes");
        assert_eq!(upstream_conns.load(Ordering::SeqCst), 1);

        let stopped = rt
            .livetv
            .livetv_dvr_stop_recording(&rec_id)
            .await
            .expect("stop active DVR recording");
        assert_eq!(stopped["stopped"], true);
        *active_rec_id.lock().await = None;

        let completed_rec = tokio::time::timeout(deadline, async {
            loop {
                let rec = rt
                    .db
                    .get_livetv_dvr_recording(&rec_id)
                    .await
                    .unwrap()
                    .unwrap();
                if rec.status == "completed" {
                    return rec;
                }
                assert_ne!(
                    rec.status, "failed",
                    "DVR recording failed: {:?}",
                    rec.error_msg
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("DVR recording completed remux");
        assert!(completed_rec.temp_ts_path.is_none());
        let output_path = PathBuf::from(
            completed_rec
                .output_path
                .as_deref()
                .expect("completed DVR output_path"),
        );
        assert!(output_path.is_file(), "remuxed DVR output must exist");

        // Verify product registration in catalog_items and media_files before playback.
        let owner_id = format!("livetv:{rec_id}");
        let catalog_item = rt
            .db
            .get_catalog_item(&owner_id)
            .await
            .expect("query registered catalog_item")
            .expect("DVR recording must register catalog_item");
        assert_eq!(catalog_item.metadata_json["source_app"], "livetv");
        assert_eq!(catalog_item.metadata_json["job_id"], rec_id);
        assert!(
            !rt.db
                .catalog_item_has_identity_hold(&owner_id)
                .await
                .expect("check identity hold"),
            "registered DVR item must not have identity hold"
        );

        let media_files = rt
            .db
            .list_media_files(Some(owner_id))
            .await
            .expect("list registered media_files");
        assert_eq!(media_files.len(), 1, "expected 1 registered media file");
        let registered_file = &media_files[0];
        let mf_id = registered_file.id.clone();
        assert_eq!(registered_file.path, output_path);
        let disk_bytes = std::fs::read(&output_path).expect("read registered DVR output");
        let total_len = disk_bytes.len() as u64;
        assert_eq!(total_len, registered_file.size_bytes);
        assert!(total_len > 1024, "remuxed output should exceed 1024 bytes");

        // Verify tuner session and provider slot were released after recording stopped.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = rt.livetv.hub().telemetry_snapshot().await;
                if rt
                    .livetv
                    .hub()
                    .has_available_provider_slot("src-dvr-player", 1)
                    && snap.active_channels == 0
                    && snap.active_clients == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("tuner slot released after DVR completion");

        // 5. Exercise authenticated Range 206 + invalid 416.
        let unauth_resp = client
            .get(format!("{base}/media/Videos/{mf_id}/stream"))
            .send()
            .await
            .expect("unauthenticated stream request");
        assert_eq!(unauth_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let range_resp = client
            .get(format!("{base}/media/Videos/{mf_id}/stream"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .header(reqwest::header::RANGE, "bytes=0-1023")
            .send()
            .await
            .expect("authenticated 206 range request");
        assert_eq!(range_resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range_resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()),
            Some(format!("bytes 0-1023/{total_len}").as_str())
        );
        let range_bytes = range_resp.bytes().await.expect("read 206 range body");
        assert_eq!(range_bytes.as_ref(), &disk_bytes[..1024]);

        let invalid_range_resp = client
            .get(format!("{base}/media/Videos/{mf_id}/stream"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .header(
                reqwest::header::RANGE,
                format!("bytes={}-", total_len + 100),
            )
            .send()
            .await
            .expect("authenticated invalid 416 range request");
        assert_eq!(
            invalid_range_resp.status(),
            reqwest::StatusCode::RANGE_NOT_SATISFIABLE
        );

        // 6. Start HLS playback, verify playlist + segment, and check admission capacity.
        let hls_start_resp = client
            .post(format!("{base}/media/Videos/{mf_id}/hls/start"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .expect("start HLS playback");
        assert_eq!(hls_start_resp.status(), reqwest::StatusCode::OK);
        let hls_start_json: Value = hls_start_resp.json().await.expect("parse HLS start JSON");
        let session_id = hls_start_json["session_id"]
            .as_str()
            .expect("HLS session_id")
            .to_string();
        assert_eq!(rt.admission.snapshot().ffmpeg_available, 0);
        assert_eq!(rt.admission.snapshot().heavy_available, 0);

        let seg_name = tokio::time::timeout(deadline, async {
            loop {
                let master_resp = client
                    .get(format!("{base}/media/Videos/{mf_id}/hls/master.m3u8"))
                    .header(reqwest::header::AUTHORIZATION, auth)
                    .send()
                    .await
                    .expect("fetch HLS master.m3u8");
                if master_resp.status() == reqwest::StatusCode::OK {
                    let playlist = master_resp.text().await.expect("read playlist text");
                    assert!(playlist.contains("#EXTM3U"));
                    if let Some(seg) = playlist
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && !l.starts_with('#'))
                    {
                        return seg.to_string();
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("HLS master.m3u8 emitted segment");

        let seg_resp = client
            .get(format!("{base}/media/Videos/{mf_id}/hls/{seg_name}"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .expect("fetch HLS segment");
        assert_eq!(seg_resp.status(), reqwest::StatusCode::OK);
        let seg_bytes = seg_resp.bytes().await.expect("read HLS segment bytes");
        assert!(!seg_bytes.is_empty(), "HLS segment must be non-empty");

        // 7. Persist watch progress, verify resume item, and seek active HLS session.
        let prog_post = client
            .post(format!("{base}/media/progress/{mf_id}"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "position_secs": 4.5,
                "duration_secs": 12.0
            }))
            .send()
            .await
            .expect("persist watch progress");
        assert_eq!(prog_post.status(), reqwest::StatusCode::OK);

        let prog_get = client
            .get(format!("{base}/media/progress/{mf_id}"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .expect("fetch watch progress");
        assert_eq!(prog_get.status(), reqwest::StatusCode::OK);
        let prog_json: Value = prog_get.json().await.expect("parse progress JSON");
        assert_eq!(prog_json["position_secs"], 4.5);
        assert_eq!(prog_json["duration_secs"], 12.0);
        assert_eq!(prog_json["completed"], false);

        let resume_resp = client
            .get(format!("{base}/media/Items/Resume"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .expect("fetch resume items");
        assert_eq!(resume_resp.status(), reqwest::StatusCode::OK);
        let resume_json: Value = resume_resp.json().await.expect("parse resume JSON");
        let resume_items = resume_json["Items"].as_array().expect("Resume Items array");
        let resume_entry = resume_items
            .iter()
            .find(|item| item["Id"] == mf_id)
            .expect("registered DVR recording present in Items/Resume");
        assert_eq!(resume_entry["PositionSecs"], 4.5);
        assert_eq!(
            resume_entry["UserData"]["PlaybackPositionTicks"],
            45_000_000
        );

        let seek_resp = client
            .post(format!("{base}/media/hls/sessions/{session_id}/seek"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({ "position_secs": 4.5 }))
            .send()
            .await
            .expect("seek HLS session");
        assert_eq!(seek_resp.status(), reqwest::StatusCode::OK);
        let seek_json: Value = seek_resp.json().await.expect("parse seek JSON");
        let sought_sid = seek_json["session_id"]
            .as_str()
            .expect("sought session_id")
            .to_string();
        assert_ne!(sought_sid, session_id);

        let sought_seg_name = tokio::time::timeout(deadline, async {
            loop {
                let master_resp = client
                    .get(format!("{base}/media/Videos/{mf_id}/hls/master.m3u8"))
                    .header(reqwest::header::AUTHORIZATION, auth)
                    .send()
                    .await
                    .expect("fetch sought HLS master.m3u8");
                if master_resp.status() == reqwest::StatusCode::OK {
                    let playlist = master_resp.text().await.expect("read sought playlist");
                    assert!(playlist.contains("#EXTM3U"));
                    if let Some(seg) = playlist
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty() && !l.starts_with('#'))
                    {
                        return seg.to_string();
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("sought HLS master.m3u8 emitted segment");

        let sought_seg_resp = client
            .get(format!("{base}/media/Videos/{mf_id}/hls/{sought_seg_name}"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .expect("fetch sought HLS segment");
        assert_eq!(sought_seg_resp.status(), reqwest::StatusCode::OK);
        let sought_seg_bytes = sought_seg_resp.bytes().await.expect("read sought segment");
        assert!(!sought_seg_bytes.is_empty());

        let seg_file_name = std::path::Path::new(&sought_seg_name)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("sought_segment.ts");
        let sought_seg_path = root.join(format!("decoded-{seg_file_name}"));
        std::fs::write(&sought_seg_path, &sought_seg_bytes)
            .expect("write sought HLS segment for decode");
        verify_decoded_segment(&sought_seg_path, 4.5, 12.0).await;

        // 8. Stop HLS session and verify child/session/capacity cleanup.
        let stop_resp = client
            .post(format!("{base}/media/hls/sessions/{sought_sid}/stop"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .expect("stop HLS session");
        assert_eq!(stop_resp.status(), reqwest::StatusCode::OK);
        let stop_json: Value = stop_resp.json().await.expect("parse stop JSON");
        assert_eq!(stop_json["ok"], true);
        assert_eq!(stop_json["terminated"], sought_sid);

        let sessions_resp = client
            .get(format!("{base}/media/hls/sessions"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await
            .expect("list remaining HLS sessions");
        assert_eq!(sessions_resp.status(), reqwest::StatusCode::OK);
        let sessions_json: Value = sessions_resp.json().await.expect("parse sessions JSON");
        assert_eq!(
            sessions_json["sessions"].as_array().map(Vec::len),
            Some(0),
            "all HLS sessions must be cleaned up after stop"
        );

        assert!(!rt.mediaserver.retention_stream_hold());
        let final_snap = rt.admission.snapshot();
        assert_eq!(final_snap.ffmpeg_available, 1);
        assert_eq!(final_snap.heavy_available, 1);
        assert_eq!(final_snap.heavy_waiting, 0);
    });

    let task_res = supervised_handle.await;
    cleanup_hls_and_shutdown(
        &rt,
        &base,
        &client,
        auth,
        web_cancel,
        web_srv,
        Some((ts_cancel, ts_server)),
        Some(&active_rec_id),
    )
    .await;
    if let Err(join_err) = task_res {
        if join_err.is_panic() {
            std::panic::resume_unwind(join_err.into_panic());
        }
        panic!("supervised DVR playback task failed: {join_err}");
    }
}

/// Focused regression: an unregistered or failed DVR capture must not be playable
/// through `/media/*` routes and must leave admission capacity and retention
/// stream holds untouched.
#[tokio::test]
async fn unregistered_dvr_capture_fails_closed_on_media_routes_without_leaking_capacity() {
    let tmp = TempDirGuard::new("monarr-dvr-unregistered");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let movie_root = root.join("movies");
    let tv_root = root.join("tv");
    let staging_dir = root.join("staging");
    std::fs::create_dir_all(&movie_root).expect("create movie root");
    std::fs::create_dir_all(&tv_root).expect("create tv root");
    std::fs::create_dir_all(&staging_dir).expect("create staging dir");

    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.web.auth_token = Some(SecretString::new("dvr-reg-secret"));
    cfg.media.movie_root = movie_root.clone();
    cfg.media.tv_root = tv_root.clone();
    cfg.storage.staging_dir = staging_dir.clone();
    cfg.storage.media_roots = vec![movie_root, tv_root];
    cfg.modules.live_tv = true;
    cfg.modules.mediaserver = true;
    cfg.modules.web = true;

    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime for unregistered DVR regression");
    rt.registry.start_enabled().await;

    let orphan_ts = staging_dir.join("dvr").join("dvr-unregistered.ts");
    std::fs::create_dir_all(orphan_ts.parent().unwrap()).expect("create staging dvr dir");
    std::fs::write(&orphan_ts, b"UNREGISTERED_TS_BYTES").expect("write orphan ts");

    let now_str = Utc::now().to_rfc3339();
    rt.livetv
        .db()
        .upsert_livetv_source(&LiveTvSourceRow {
            id: "src-dvr-unregistered".into(),
            name: "Unregistered DVR Source".into(),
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
            last_sync_streams: 0,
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
        .expect("upsert livetv source for unregistered DVR");

    rt.livetv
        .db()
        .upsert_livetv_channel(&LiveTvChannelRow {
            id: "ch-dvr-unregistered".into(),
            xc_stream_id: None,
            channel_number: Some(2.0),
            name: "Unregistered DVR Channel".into(),
            slug: "ch-dvr-unregistered".into(),
            group_id: None,
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "none".into(),
            dummy_epg_block_mins: 60,
            timeshift_mins: 0,
            stream_profile_id: None,
            is_hd: false,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now_str.clone(),
            updated_at: now_str.clone(),
        })
        .await
        .expect("upsert livetv channel for unregistered DVR");

    rt.db
        .upsert_livetv_dvr_recording(&monarr_db::livetv::LiveTvDvrRecordingRow {
            id: "dvr-unregistered".into(),
            channel_id: "ch-dvr-unregistered".into(),
            channel_name: "Unregistered DVR Channel".into(),
            epg_programme_id: None,
            rule_id: None,
            title: "Unregistered Capture".into(),
            subtitle: None,
            category: None,
            kind: "manual".into(),
            target_kind: "tv".into(),
            start_utc: 1_700_000_000,
            stop_utc: 1_700_003_600,
            pre_pad_mins: 0,
            post_pad_mins: 0,
            status: "failed".into(),
            temp_ts_path: Some(orphan_ts.to_string_lossy().into_owned()),
            output_path: None,
            bytes_written: 21,
            error_msg: Some("remux failed".into()),
            created_at: now_str.clone(),
            updated_at: now_str,
        })
        .await
        .expect("insert failed DVR row");

    let (base, client, web_cancel, web_srv) = start_loopback_web(&rt, cfg.web.clone()).await;
    let auth = "Bearer dvr-reg-secret";

    for (method, path) in [
        ("GET", "/media/Videos/dvr-unregistered/stream"),
        ("POST", "/media/Videos/dvr-unregistered/hls/start"),
        ("GET", "/media/progress/dvr-unregistered"),
    ] {
        let resp = match method {
            "POST" => client.post(format!("{base}{path}")),
            _ => client.get(format!("{base}{path}")),
        }
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
        .expect("send media request for unregistered DVR");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::NOT_FOUND,
            "expected 404 for {method} {path}"
        );
    }

    assert!(!rt.mediaserver.retention_stream_hold());
    let snap = rt.admission.snapshot();
    assert_eq!(snap.ffmpeg_available, 1);
    assert_eq!(snap.heavy_available, 1);
    assert_eq!(snap.heavy_waiting, 0);

    web_cancel.cancel();
    let _ = web_srv.await;
    rt.shutdown(Duration::from_secs(3)).await;
}

/// Focused regression: a panic inside the supervised playback task must drain
/// HLS sessions, stop the web server, and shut down the runtime before
/// unwinding the original panic.
#[tokio::test]
async fn supervised_playback_panic_drains_sessions_and_shuts_down_runtime_before_unwinding() {
    let tmp = TempDirGuard::new("monarr-dvr-supervised-cleanup");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let movie_root = root.join("movies");
    let tv_root = root.join("tv");
    let staging_dir = root.join("staging");
    std::fs::create_dir_all(&movie_root).expect("create movie root");
    std::fs::create_dir_all(&tv_root).expect("create tv root");
    std::fs::create_dir_all(&staging_dir).expect("create staging dir");

    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.web.auth_token = Some(SecretString::new("dvr-cleanup-secret"));
    cfg.media.movie_root = movie_root.clone();
    cfg.media.tv_root = tv_root.clone();
    cfg.storage.staging_dir = staging_dir;
    cfg.storage.media_roots = vec![movie_root, tv_root];
    cfg.modules.live_tv = true;
    cfg.modules.mediaserver = true;
    cfg.modules.web = true;

    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime for supervised cleanup regression");
    rt.registry.start_enabled().await;

    let (base, client, web_cancel, web_srv) = start_loopback_web(&rt, cfg.web.clone()).await;
    let auth = "Bearer dvr-cleanup-secret";

    let rt_check = Arc::clone(&rt);
    let supervised_handle = tokio::spawn(async move {
        panic!("simulated post-seek timeout");
    });

    let task_res = supervised_handle.await;
    cleanup_hls_and_shutdown(&rt, &base, &client, auth, web_cancel, web_srv, None, None).await;

    let join_err = task_res.expect_err("supervised task should report simulated panic");
    assert!(join_err.is_panic(), "expected panic JoinError");
    assert!(!rt_check.mediaserver.retention_stream_hold());
    let snap = rt_check.admission.snapshot();
    assert_eq!(snap.ffmpeg_available, 1);
    assert_eq!(snap.heavy_available, 1);
    assert_eq!(snap.heavy_waiting, 0);

    let msg = join_err
        .into_panic()
        .downcast::<&str>()
        .map(|s| *s)
        .unwrap_or_default();
    assert_eq!(msg, "simulated post-seek timeout");
}
