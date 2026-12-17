use super::*;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn require_real_yt_dlp_bin() -> (PathBuf, String) {
    let raw_bin = std::env::var("MONARR_TEST_YTDLP_BIN").unwrap_or_else(|_| {
        panic!("MONARR_TEST_YTDLP_BIN must be set to an absolute yt-dlp binary path")
    });
    let trimmed = raw_bin.trim();
    assert!(
        !trimmed.is_empty(),
        "MONARR_TEST_YTDLP_BIN must not be empty"
    );
    let bin_path = PathBuf::from(trimmed);
    assert!(
        bin_path.is_absolute(),
        "MONARR_TEST_YTDLP_BIN must be an absolute path, got '{}'",
        bin_path.display()
    );
    assert!(
        bin_path.is_file(),
        "MONARR_TEST_YTDLP_BIN '{}' does not exist or is not a file",
        bin_path.display()
    );

    let expected_version = match std::env::var("MONARR_TEST_YTDLP_VERSION") {
        Ok(v) => {
            let t = v.trim().to_string();
            assert!(
                !t.is_empty(),
                "MONARR_TEST_YTDLP_VERSION must not be empty when set"
            );
            t
        }
        Err(_) => "2026.12.12".to_string(),
    };

    (bin_path, expected_version)
}

async fn generate_synthetic_mp4(dest: &Path, clean_home: &Path) {
    let out = Command::new("ffmpeg")
        .env("HOME", clean_home)
        .env("XDG_CONFIG_HOME", clean_home)
        .env("XDG_CACHE_HOME", clean_home)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=160x120:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:duration=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
        ])
        .arg(dest)
        .output()
        .await
        .expect("ffmpeg must be available on PATH");
    assert!(
        out.status.success(),
        "ffmpeg failed generating synthetic MP4: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let meta = std::fs::metadata(dest).expect("synthetic MP4 metadata");
    assert!(meta.len() > 0, "synthetic MP4 must be non-empty");
}

async fn verify_playable_container_via_ffprobe(media_path: &Path, clean_home: &Path) {
    let out = Command::new("ffprobe")
        .env("HOME", clean_home)
        .env("XDG_CONFIG_HOME", clean_home)
        .env("XDG_CACHE_HOME", clean_home)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=format_name,duration",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(media_path)
        .output()
        .await
        .expect("ffprobe must be available on PATH");
    assert!(
        out.status.success(),
        "ffprobe failed on '{}': {}",
        media_path.display(),
        String::from_utf8_lossy(&out.stderr)
    );

    let probe: Value = serde_json::from_slice(&out.stdout).expect("valid ffprobe JSON");
    let fmt_name = probe
        .pointer("/format/format_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        fmt_name.contains("mp4") || fmt_name.contains("matroska"),
        "expected playable mp4 or mkv container, got format_name='{fmt_name}'"
    );
    let duration: f64 = probe
        .pointer("/format/duration")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    assert!(
        duration > 0.0,
        "expected positive duration from ffprobe, got {duration}"
    );
    let streams = probe
        .get("streams")
        .and_then(Value::as_array)
        .expect("ffprobe streams array");
    let has_video = streams
        .iter()
        .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"));
    let has_audio = streams
        .iter()
        .any(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"));
    assert!(
        has_video,
        "expected video stream in '{}'",
        media_path.display()
    );
    assert!(
        has_audio,
        "expected audio stream in '{}'",
        media_path.display()
    );
}

struct ScopedLoopbackServer {
    addr: SocketAddr,
    cancel: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ScopedLoopbackServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

fn parse_byte_range(headers: &str, total_len: usize) -> Option<(usize, usize)> {
    for line in headers.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(spec) = lower.strip_prefix("range: bytes=") {
            let spec = spec.trim();
            let (start_s, end_s) = spec.split_once('-')?;
            let start = start_s.trim().parse::<usize>().ok()?;
            if start >= total_len {
                return None;
            }
            let end = if end_s.trim().is_empty() {
                total_len - 1
            } else {
                end_s
                    .trim()
                    .parse::<usize>()
                    .ok()?
                    .min(total_len.saturating_sub(1))
            };
            if start <= end {
                return Some((start, end));
            }
        }
    }
    None
}

async fn start_loopback_media_server(mp4_bytes: Vec<u8>) -> ScopedLoopbackServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind 127.0.0.1 loopback HTTP server");
    let addr = listener.local_addr().expect("loopback local_addr");
    let cancel = CancellationToken::new();
    let cancel_child = cancel.clone();
    let payload = Arc::new(mp4_bytes);

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_child.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _peer)) = accepted else {
                        break;
                    };
                    let bytes = Arc::clone(&payload);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        let req_text = String::from_utf8_lossy(&buf[..n]);
                        let mut lines = req_text.lines();
                        let req_line = lines.next().unwrap_or("");
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");

                        if (method == "GET" || method == "HEAD") && path == "/watch.html" {
                            let body = b"<!doctype html><html><head><title>Loopback Synthetic Clip</title></head><body><video controls src=\"/media/sample.mp4\"></video></body></html>";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes()).await;
                            if method == "GET" {
                                let _ = stream.write_all(body).await;
                            }
                            return;
                        }

                        if (method == "GET" || method == "HEAD") && path == "/media/sample.mp4" {
                            let total = bytes.len();
                            if let Some((start, end)) = parse_byte_range(&req_text, total) {
                                let slice = &bytes[start..=end];
                                let hdr = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    slice.len()
                                );
                                let _ = stream.write_all(hdr.as_bytes()).await;
                                if method == "GET" {
                                    let _ = stream.write_all(slice).await;
                                }
                            } else {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(hdr.as_bytes()).await;
                                if method == "GET" {
                                    let _ = stream.write_all(&bytes).await;
                                }
                            }
                            return;
                        }

                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    });
                }
            }
        }
    });

    ScopedLoopbackServer {
        addr,
        cancel,
        handle: Some(handle),
    }
}

#[test]
fn authorized_external_fallback_pins_binary_and_non_youtube_urls_hold_without_helper() {
    let cfg = FeedsDomainConfig {
        yt_dlp_bin: "/opt/bin/yt-dlp".into(),
        ..Default::default()
    };
    let present_ytdlp = BinaryStatus {
        available: true,
        version: Some("2026.12.12".into()),
        bin: "/opt/bin/yt-dlp".into(),
        builtin: false,
    };
    let missing_mux = BinaryStatus {
        available: false,
        version: None,
        bin: "ffmpeg".into(),
        builtin: false,
    };
    let engine_status = build_engine_status(&present_ytdlp, &missing_mux);

    let helper = authorized_external_fallback(&cfg, &engine_status, &present_ytdlp)
        .expect("matching non-builtin binary must authorize fallback");
    assert_eq!(helper.bin, "/opt/bin/yt-dlp");
    assert_eq!(helper.version, "2026.12.12");

    // Builtin fallback status or mismatched binary path must never authorize external fallback.
    let builtin_dl = BinaryStatus {
        builtin: true,
        ..present_ytdlp.clone()
    };
    assert!(authorized_external_fallback(&cfg, &engine_status, &builtin_dl).is_none());

    let mismatched_cfg = FeedsDomainConfig {
        yt_dlp_bin: "/other/bin/yt-dlp".into(),
        ..cfg.clone()
    };
    assert!(
        authorized_external_fallback(&mismatched_cfg, &engine_status, &present_ytdlp).is_none()
    );

    let loopback_url = "http://127.0.0.1:18080/watch.html";
    let spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
    assert!(unsupported_native_explicit_policy(loopback_url, &spec).is_some());
    assert!(!should_prefer_native_youtube_download(
        loopback_url,
        &spec,
        true
    ));
    assert!(!should_prefer_native_youtube_download(
        loopback_url,
        &spec,
        false
    ));
}

#[tokio::test]
#[ignore = "opt-in real yt-dlp integration test; requires MONARR_TEST_YTDLP_BIN and PATH ffmpeg/ffprobe"]
async fn real_yt_dlp_external_fallback_loopback_queue_postpublication_and_replay_archive() {
    let (ytdlp_bin, expected_version) = require_real_yt_dlp_bin();
    let ytdlp_bin_str = ytdlp_bin.to_string_lossy().to_string();

    let tmp = tempfile::tempdir().expect("create tempdir");
    let root = tmp.path().join("feeds");
    let clean_home = tmp.path().join("clean-home");
    std::fs::create_dir_all(&root).expect("create feeds root");
    std::fs::create_dir_all(&clean_home).expect("create clean home");

    let fixture_mp4 = tmp.path().join("fixture.mp4");
    generate_synthetic_mp4(&fixture_mp4, &clean_home).await;
    let mp4_bytes = std::fs::read(&fixture_mp4).expect("read synthetic MP4");

    let server = start_loopback_media_server(mp4_bytes).await;
    let page_url = format!("http://{}/watch.html", server.addr);

    let db = Database::open_in_memory().expect("open in-memory db");
    let events = EventBus::default();
    let mut rx = events.subscribe();

    let cfg = FeedsDomainConfig {
        root_path: root.clone(),
        yt_dlp_bin: ytdlp_bin_str.clone(),
        ffmpeg_bin: "ffmpeg".to_string(),
        default_quality: "best".to_string(),
        container_format: "mp4".to_string(),
        embed_subtitles: false,
        embed_thumbnail: false,
        embed_chapters: false,
        sponsorblock_mode: "off".to_string(),
        sponsorblock_categories: Vec::new(),
        write_nfo: true,
        download_artwork_default: false,
        skip_shorts_default: false,
        min_duration_secs_default: None,
        sleep_between_downloads_secs: 0,
        ..Default::default()
    };

    let engine = YouTubeEngine::new(cfg.clone(), db.clone(), events).with_test_allow_loopback(true);
    let (engine_status, yt_dlp_status, _) = engine.probe_engine_and_binaries().await;
    let helper = authorized_external_fallback(&cfg, &engine_status, &yt_dlp_status)
        .expect("explicitly configured real yt-dlp must be authorized for fallback test");
    assert_eq!(helper.bin, ytdlp_bin_str);
    assert_eq!(
        helper.version, expected_version,
        "yt-dlp version must be pinned to MONARR_TEST_YTDLP_VERSION ({expected_version})"
    );

    db.upsert_manual_youtube_channel(
        "UC_FALLBACK_REAL",
        "Loopback Fallback Show",
        None,
        "https://www.youtube.com/channel/UC_FALLBACK_REAL",
        None,
        true,
        None,
    )
    .await
    .expect("upsert channel");

    let (video_id, extractor) = derive_video_id_from_url(&page_url);
    assert_eq!(extractor, "yt-dlp");

    db.upsert_youtube_video_queued(&NewYouTubeVideoInput {
        video_id: video_id.clone(),
        channel_id: Some("UC_FALLBACK_REAL".into()),
        extractor: extractor.clone(),
        title: "Loopback Synthetic Clip".into(),
        webpage_url: page_url.clone(),
        status: "queued".into(),
        ..Default::default()
    })
    .await
    .expect("queue loopback video");

    let batch = engine
        .process_queue_batch(1)
        .await
        .expect("process_queue_batch");
    assert_eq!(batch["processed"], 1);
    assert_eq!(batch["succeeded"], 1);
    assert_eq!(batch["failed"], 0);
    assert_eq!(batch["skipped"], 0);

    let row = db
        .get_youtube_video(&video_id)
        .await
        .expect("get_youtube_video")
        .expect("downloaded video row");
    assert_eq!(row.status, "downloaded");
    let dest = PathBuf::from(row.file_path.as_ref().expect("recorded file_path"));
    assert!(
        dest.exists(),
        "published file '{}' must exist",
        dest.display()
    );
    let ext = dest
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        ext == "mp4" || ext == "mkv",
        "expected mp4 or mkv output, got '{ext}'"
    );
    assert!(
        !root.join(".staging").join(&video_id).exists(),
        "staging directory must be cleaned up after publication"
    );

    // Verify metadata and post-publication sidecars / receipts.
    assert!(
        dest.with_extension("nfo").exists(),
        "episode NFO sidecar must be written"
    );
    assert!(
        root.join("Loopback Fallback Show")
            .join("tvshow.nfo")
            .exists(),
        "tvshow.nfo must be written"
    );

    let mf_id = row.media_file_id.clone().expect("media_file_id");
    let mut saw_imported = false;
    while let Ok(ev) = rx.try_recv() {
        if let MonarrEvent::FileImported {
            kind: MediaKind::ChannelFeed,
            media_file_id: Some(ref ev_mf_id),
            ..
        } = ev
        {
            if ev_mf_id == &mf_id {
                saw_imported = true;
            }
        }
    }
    assert!(saw_imported, "expected FileImported event for {mf_id}");

    verify_playable_container_via_ffprobe(&dest, &clean_home).await;

    // Replay discovery and queue processing: downloaded video must not re-download,
    // leaving exactly one archive receipt.
    let reinserted = db
        .upsert_youtube_video_discovered(&NewYouTubeVideoInput {
            video_id: video_id.clone(),
            channel_id: Some("UC_FALLBACK_REAL".into()),
            extractor,
            title: "Loopback Synthetic Clip".into(),
            webpage_url: page_url,
            status: "queued".into(),
            ..Default::default()
        })
        .await
        .expect("replay discovery");
    assert!(
        !reinserted,
        "replayed discovery must not re-insert or re-queue downloaded video"
    );

    let replay_batch = engine
        .process_queue_batch(1)
        .await
        .expect("replay process_queue_batch");
    assert_eq!(replay_batch["processed"], 0);
    assert_eq!(replay_batch["succeeded"], 0);
    assert_eq!(replay_batch["failed"], 0);

    let (media_files_count, import_effects_count): (i64, i64) = db
        .with_conn(move |conn| {
            let mf_cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM media_files", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let ie_cnt: i64 = conn
                .query_row("SELECT COUNT(*) FROM import_effects", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((mf_cnt, ie_cnt))
        })
        .await
        .expect("query receipt counts");
    assert_eq!(
        media_files_count, 1,
        "expected exactly one media_files row after replay"
    );
    assert_eq!(
        import_effects_count, 1,
        "expected exactly one archive receipt (import_effects) after replay"
    );
}
