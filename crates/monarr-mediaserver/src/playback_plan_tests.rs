use super::*;
use axum::http::Request;
use monarr_core::{CatalogItem, MediaKind};
use monarr_db::MediaFileEntry;
use std::io::Write;
use std::process::Command;
use tempfile::tempdir;
use tower::ServiceExt;

async fn seed_playback_plan_media_item(
    db: &Database,
    cat_id: &str,
    title: &str,
    mf_id: &str,
    path: std::path::PathBuf,
) {
    db.upsert_catalog_item(&CatalogItem {
        id: cat_id.into(),
        kind: MediaKind::Movie,
        title: title.into(),
        year: Some(2025),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: path.parent().unwrap().to_path_buf(),
        status: "available".into(),
        metadata_json: serde_json::json!({}),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    })
    .await
    .unwrap();

    let meta = std::fs::metadata(&path).unwrap();
    let entry = MediaFileEntry::discovered(cat_id, path, &meta);
    db.insert_media_file(&MediaFileEntry {
        id: mf_id.into(),
        catalog_item_id: cat_id.into(),
        path: entry.path.clone(),
        size_bytes: entry.size_bytes,
        dev: entry.dev,
        ino: entry.ino,
        quality_label: "360p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();
}

fn generate_matroska_fixture(path: &Path, audio_codec: &str, audio_bitrate: &str) {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "12",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "veryfast",
            "-g",
            "48",
            "-c:a",
            audio_codec,
            "-ac",
            "2",
            "-b:a",
            audio_bitrate,
        ])
        .arg(path)
        .output()
        .expect("ffmpeg must be runnable on PATH");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.trim().is_empty(),
        "ffmpeg fixture generation failed for {audio_codec}: status={}, stderr={stderr}",
        output.status
    );
}

#[derive(Debug, Clone)]
struct FrameTimestamps {
    video: Vec<f64>,
    audio: Vec<f64>,
}

fn parse_ffprobe_frames(stdout: &[u8]) -> FrameTimestamps {
    let report: serde_json::Value = serde_json::from_slice(stdout)
        .unwrap_or_else(|e| panic!("invalid ffprobe frame JSON: {e}"));
    let frames = report["frames"]
        .as_array()
        .expect("expected frames array in ffprobe output");
    let mut video = Vec::new();
    let mut audio = Vec::new();
    for (idx, frame) in frames.iter().enumerate() {
        let media_type = frame["media_type"]
            .as_str()
            .unwrap_or_else(|| panic!("missing media_type at frame {idx}: {frame}"));
        let ts_str = frame["best_effort_timestamp_time"]
            .as_str()
            .unwrap_or_else(|| {
                panic!("missing best_effort_timestamp_time at frame {idx}: {frame}")
            });
        let ts: f64 = ts_str.parse().unwrap_or_else(|e| {
            panic!("invalid best_effort_timestamp_time '{ts_str}' at frame {idx}: {e}")
        });
        match media_type {
            "video" => video.push(ts),
            "audio" => audio.push(ts),
            other => panic!("unexpected media_type '{other}' at frame {idx}"),
        }
    }
    FrameTimestamps { video, audio }
}

fn probe_frame_timestamps(path: &Path) -> FrameTimestamps {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "frame=best_effort_timestamp_time,media_type",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("ffprobe must be runnable on PATH");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.trim().is_empty(),
        "ffprobe frame probe failed for {}: status={}, stderr={stderr}",
        path.display(),
        output.status
    );
    parse_ffprobe_frames(&output.stdout)
}

fn assert_strictly_increasing(timestamps: &[f64], label: &str) {
    for (idx, pair) in timestamps.windows(2).enumerate() {
        assert!(
            pair[0].is_finite() && pair[1].is_finite() && pair[1] > pair[0],
            "non-monotonic {label} timestamp at frame {idx} -> {}: {} -> {}",
            idx + 1,
            pair[0],
            pair[1]
        );
    }
}

fn verify_frame_timestamps(original: &FrameTimestamps, captured: &FrameTimestamps) {
    const EXPECTED_VIDEO_FRAMES: usize = 288;
    const VIDEO_REL_TOLERANCE_SECS: f64 = 0.0025;
    const AUDIO_SPAN_TOLERANCE_SECS: f64 = 0.150;
    const AUDIO_PRIMING_TOLERANCE_SECS: f64 = 0.100;
    const MAX_AUDIO_FRAME_GAP_SECS: f64 = 0.100;

    assert_eq!(
        original.video.len(),
        EXPECTED_VIDEO_FRAMES,
        "expected {EXPECTED_VIDEO_FRAMES} original video frames, got {}",
        original.video.len()
    );
    assert_eq!(
        captured.video.len(),
        EXPECTED_VIDEO_FRAMES,
        "expected {EXPECTED_VIDEO_FRAMES} captured video frames, got {}",
        captured.video.len()
    );
    assert_strictly_increasing(&original.video, "original video");
    assert_strictly_increasing(&captured.video, "captured video");

    // Compare frame-relative timestamps so MPEG-TS packaging offsets do not affect validation.
    let orig_v0 = original.video[0];
    let cap_v0 = captured.video[0];
    for (idx, (orig_t, cap_t)) in original.video.iter().zip(&captured.video).enumerate() {
        let orig_rel = orig_t - orig_v0;
        let cap_rel = cap_t - cap_v0;
        let diff = (cap_rel - orig_rel).abs();
        assert!(
            diff <= VIDEO_REL_TOLERANCE_SECS,
            "video frame {idx} relative timestamp drift {:.3}ms exceeds {:.1}ms (orig_rel={orig_rel:.6}s, cap_rel={cap_rel:.6}s)",
            diff * 1000.0,
            VIDEO_REL_TOLERANCE_SECS * 1000.0
        );
    }

    assert!(
        !original.audio.is_empty(),
        "expected non-empty original audio frames"
    );
    assert!(
        (555..=575).contains(&captured.audio.len()),
        "expected ~563 captured 48kHz AAC audio frames (with priming/padding), got {}",
        captured.audio.len()
    );
    assert_strictly_increasing(&original.audio, "original audio");
    assert_strictly_increasing(&captured.audio, "captured audio");

    for (idx, pair) in captured.audio.windows(2).enumerate() {
        let delta = pair[1] - pair[0];
        assert!(
            delta <= MAX_AUDIO_FRAME_GAP_SECS,
            "captured audio gap {:.3}ms at frame {idx} -> {} exceeds {:.1}ms",
            delta * 1000.0,
            idx + 1,
            MAX_AUDIO_FRAME_GAP_SECS * 1000.0
        );
    }

    let orig_audio_span = original.audio.last().unwrap() - original.audio[0];
    let cap_audio_span = captured.audio.last().unwrap() - captured.audio[0];
    assert!(
        (cap_audio_span - orig_audio_span).abs() <= AUDIO_SPAN_TOLERANCE_SECS,
        "audio span mismatch beyond codec priming/padding tolerance: orig={orig_audio_span:.6}s, cap={cap_audio_span:.6}s"
    );

    let orig_av_offset = original.audio[0] - orig_v0;
    let cap_av_offset = captured.audio[0] - cap_v0;
    assert!(
        (cap_av_offset - orig_av_offset).abs() <= AUDIO_PRIMING_TOLERANCE_SECS,
        "A/V start offset mismatch beyond codec priming tolerance: orig={orig_av_offset:.6}s, cap={cap_av_offset:.6}s"
    );
}

fn find_media_info_summary(info: &serde_json::Value) -> &serde_json::Value {
    if info.get("direct_mp4").is_some() && info.get("hls").is_some() {
        return info;
    }
    info.as_object()
        .and_then(|map| {
            map.values()
                .find(|v| v.get("direct_mp4").is_some() && v.get("hls").is_some())
        })
        .unwrap_or_else(|| panic!("expected playback plan summary in media-info response: {info}"))
}

async fn collect_and_verify_hls_segments(
    app: &Router,
    manager: &HlsSessionManager,
    master_url: &str,
    media_file_id: &str,
    original_path: &Path,
    captured_path: &Path,
) {
    let started = tokio::time::Instant::now();
    let mut file = std::fs::File::create(captured_path).unwrap();
    let mut seen = std::collections::HashSet::new();

    loop {
        assert!(
            started.elapsed() < Duration::from_secs(45),
            "HLS stream did not finish within 45s"
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(master_url)
                    .header("x-emby-token", "alice-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let playlist = std::str::from_utf8(&bytes).unwrap();
        let segments: Vec<_> = playlist
            .lines()
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
            .collect();
        assert!(!segments.is_empty() && segments.len() <= 30);

        for name in segments {
            if !seen.insert(name.to_string()) {
                continue;
            }
            let seg_url = format!("/media/Videos/{media_file_id}/hls/{name}");
            let seg_resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(&seg_url)
                        .header("x-emby-token", "alice-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(seg_resp.status(), StatusCode::OK);
            let seg_bytes = axum::body::to_bytes(seg_resp.into_body(), 8 * 1024 * 1024)
                .await
                .unwrap();
            assert!(!seg_bytes.is_empty(), "segment {name} must be nonzero");
            file.write_all(&seg_bytes).unwrap();
        }
        manager.enforce_disk_quotas().await;
        if playlist.contains("#EXT-X-ENDLIST") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    drop(file);

    assert!(!seen.is_empty(), "expected at least one HLS segment");
    assert!(
        captured_path.metadata().unwrap().len() > 0,
        "captured HLS bytes must be nonzero"
    );

    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height:format=duration",
            "-of",
            "json",
        ])
        .arg(captured_path)
        .output()
        .expect("ffprobe must be runnable on PATH");
    let probe_stderr = String::from_utf8_lossy(&probe.stderr);
    assert!(
        probe.status.success() && probe_stderr.trim().is_empty(),
        "ffprobe failed on captured HLS bytes: status={}, stderr={probe_stderr}",
        probe.status
    );

    let report: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    let streams = report["streams"].as_array().unwrap();
    let video_stream = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .expect("missing video stream in captured HLS");
    let audio_stream = streams
        .iter()
        .find(|s| s["codec_type"] == "audio")
        .expect("missing audio stream in captured HLS");
    assert_eq!(video_stream["codec_name"], "h264");
    assert_eq!(video_stream["width"], 640);
    assert_eq!(audio_stream["codec_name"], "aac");

    let duration: f64 = report["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        duration > 0.0 && (duration - 12.0).abs() < 2.5,
        "expected ~12s duration, got {duration}s"
    );

    let original_frames = probe_frame_timestamps(original_path);
    let captured_frames = probe_frame_timestamps(captured_path);
    verify_frame_timestamps(&original_frames, &captured_frames);

    // Preserve VFR/90kHz MPEG-TS timebase in FFmpeg 4.4 null muxer so monotonic DTS checks do not emit false warnings.
    let decode = Command::new("ffmpeg")
        .args(["-v", "error", "-xerror", "-i"])
        .arg(captured_path)
        .args([
            "-vsync",
            "0",
            "-enc_time_base:v",
            "1:90000",
            "-f",
            "null",
            "-",
        ])
        .output()
        .expect("ffmpeg decode check must run");
    let decode_stderr = String::from_utf8_lossy(&decode.stderr);
    assert!(
        decode.status.success() && decode_stderr.trim().is_empty(),
        "ffmpeg failed to decode captured HLS cleanly: status={}, stderr={decode_stderr}",
        decode.status
    );
}

async fn run_real_ffmpeg_matroska_delivery(
    audio_codec: &str,
    audio_bitrate: &str,
    expected_hls_mode: &str,
) {
    let dir = tempdir().unwrap();
    let base = tempdir().unwrap();
    let video = dir.path().join(format!("fixture_{audio_codec}.mkv"));
    generate_matroska_fixture(&video, audio_codec, audio_bitrate);

    let db = Database::open_in_memory().unwrap();
    let mf_id = format!("mf_{audio_codec}");
    let cat_id = format!("cat_{audio_codec}");
    seed_playback_plan_media_item(&db, &cat_id, "Playback Plan Fixture", &mf_id, video.clone())
        .await;

    let manager = Arc::new(HlsSessionManager::with_base_dir(
        "ffmpeg",
        2,
        Duration::from_secs(120),
        base.path(),
    ));
    let srv = MediaServerEngine::new(
        MediaServerConfig {
            hw_accel: HwAccelMode::None,
            ..Default::default()
        },
        db,
    )
    .with_hls_manager(manager.clone())
    .with_user_token("alice", "alice-token")
    .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
    let app = Router::new().nest("/media", srv.router());

    let task_manager = manager.clone();
    let captured = dir.path().join(format!("captured_{audio_codec}.ts"));
    let expected_hls_mode = expected_hls_mode.to_string();
    let outcome = tokio::spawn(async move {
        let info_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/media/Videos/{mf_id}/media-info"))
                    .header("x-emby-token", "alice-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(info_resp.status(), StatusCode::OK);
        let info: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(info_resp.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        let summary = find_media_info_summary(&info);
        assert_eq!(summary["direct_mp4"], serde_json::json!(false));
        assert_eq!(summary["hls"], serde_json::json!(expected_hls_mode));
        assert_eq!(summary.as_object().unwrap().len(), 2);

        let start_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(info["hls_start_url"].as_str().unwrap())
                    .header("x-emby-token", "alice-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start_resp.status(), StatusCode::OK);
        let start: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(start_resp.into_body(), 65536)
                .await
                .unwrap(),
        )
        .unwrap();
        let sid = start["session_id"].as_str().unwrap();
        let master_url = start["master_url"].as_str().unwrap();

        collect_and_verify_hls_segments(&app, &task_manager, master_url, &mf_id, &video, &captured)
            .await;

        let stop_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/media/hls/sessions/{sid}/stop"))
                    .header("x-emby-token", "alice-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop_resp.status(), StatusCode::OK);
    })
    .await;

    manager.shutdown_all().await;
    if let Err(join_err) = outcome {
        if join_err.is_panic() {
            std::panic::resume_unwind(join_err.into_panic());
        }
        panic!("HLS delivery verification task failed: {join_err}");
    }
    assert_eq!(manager.active_count().await, 0);
    assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
}

#[test]
fn playback_plan_none_header_and_disallowed_copy_fall_back_to_video_transcode() {
    let plan = playback_plan::Plan::from_header(None, 1024, 128 * 1024 * 1024, true);
    assert_eq!(plan.delivery, playback_plan::Delivery::VideoTranscode);
    assert!(!plan.direct_mp4);
    assert_eq!(
        plan.summary(),
        serde_json::json!({
            "direct_mp4": false,
            "hls": "video_transcode"
        })
    );

    let disallowed = playback_plan::Plan::from_header(None, 1024, 128 * 1024 * 1024, false);
    assert_eq!(disallowed.delivery, playback_plan::Delivery::VideoTranscode);
    assert!(!disallowed.direct_mp4);
}

#[test]
fn hls_delivery_args_reflect_remux_audio_transcode_and_video_transcode() {
    let db = Database::open_in_memory().unwrap();
    let srv = MediaServerEngine::new(
        MediaServerConfig {
            hw_accel: HwAccelMode::None,
            ..Default::default()
        },
        db,
    );
    let input = Path::new("/dev/fd/0");
    let output = Path::new("out.m3u8");

    let remux = srv.build_hls_delivery_args(input, output, playback_plan::Delivery::Remux);
    assert!(remux.windows(2).any(|p| p == ["-c:v", "copy"]));
    assert!(remux.windows(2).any(|p| p == ["-c:a", "copy"]));
    assert!(remux.windows(2).any(|p| p == ["-f", "hls"]));

    let audio = srv.build_hls_delivery_args(input, output, playback_plan::Delivery::AudioTranscode);
    assert!(audio.windows(2).any(|p| p == ["-c:v", "copy"]));
    assert!(audio.windows(2).any(|p| p == ["-c:a", "aac"]));
    assert!(audio.windows(2).any(|p| p == ["-f", "hls"]));

    let video = srv.build_hls_delivery_args(input, output, playback_plan::Delivery::VideoTranscode);
    assert!(video.windows(2).any(|p| p == ["-c:v", "libx264"]));
    assert!(video.windows(2).any(|p| p == ["-c:a", "aac"]));
    assert!(video.windows(2).any(|p| p == ["-f", "hls"]));
}

#[test]
fn frame_timestamp_verification_allows_packaging_offset_and_priming_and_rejects_drift() {
    let orig_video: Vec<f64> = (0..288).map(|i| i as f64 / 24.0).collect();
    let orig_audio: Vec<f64> = (0..563).map(|i| i as f64 * (1024.0 / 48000.0)).collect();
    let original = FrameTimestamps {
        video: orig_video.clone(),
        audio: orig_audio.clone(),
    };

    // Simulate 1.4s MPEG-TS packaging offset, 1ms MKV/TS rounding, and ~21.3ms AAC priming.
    let cap_video: Vec<f64> = orig_video.iter().map(|t| t + 1.400 + 0.001).collect();
    let cap_audio: Vec<f64> = orig_audio.iter().map(|t| t + 1.400 - 0.0213).collect();
    let captured = FrameTimestamps {
        video: cap_video.clone(),
        audio: cap_audio.clone(),
    };
    verify_frame_timestamps(&original, &captured);

    let parsed = parse_ffprobe_frames(
        br#"{"frames":[{"media_type":"video","best_effort_timestamp_time":"1.400000"},{"media_type":"audio","best_effort_timestamp_time":"1.378700"}]}"#,
    );
    assert_eq!(parsed.video, vec![1.4]);
    assert_eq!(parsed.audio, vec![1.3787]);

    let mut drifted = captured.clone();
    drifted.video[144] += 0.010;
    let drift_err = std::panic::catch_unwind(|| verify_frame_timestamps(&original, &drifted));
    assert!(drift_err.is_err());

    let mut non_monotonic = captured;
    non_monotonic.video[10] = non_monotonic.video[9];
    let mono_err = std::panic::catch_unwind(|| verify_frame_timestamps(&original, &non_monotonic));
    assert!(mono_err.is_err());
}

#[tokio::test]
#[ignore = "needs FFmpeg with libx264, AAC, AC3 and ffprobe on PATH"]
async fn real_ffmpeg_matroska_h264_aac_remux_hls() {
    run_real_ffmpeg_matroska_delivery("aac", "128k", "remux").await;
}

#[tokio::test]
#[ignore = "needs FFmpeg with libx264, AAC, AC3 and ffprobe on PATH"]
async fn real_ffmpeg_matroska_h264_ac3_audio_transcode_hls() {
    run_real_ffmpeg_matroska_delivery("ac3", "192k", "audio_transcode").await;
}
