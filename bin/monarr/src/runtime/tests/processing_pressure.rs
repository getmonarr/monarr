#![cfg(all(
    feature = "transcode",
    feature = "usenet",
    feature = "mediaserver",
    feature = "web"
))]

use super::{test_monarr_config, TempDirGuard};
use crate::runtime::*;
use chrono::Utc;
use monarr_core::config::{HwAccelMode, NntpServerConfig};
use monarr_core::{
    AddTransferRequest, CatalogItem, MediaKind, MonarrError, SecretString, TransferBackend,
    TransferSource, TransferState,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::MediaFileEntry;
use monarr_web::{WebAppState, WebServerModule};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn make_yenc_part(name: &str, data: &[u8]) -> Vec<u8> {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    let sum = crc.sum();
    let mut out = Vec::with_capacity(data.len() + 128);
    out.extend_from_slice(
        format!(
            "=ybegin part=1 total=1 line=128 size={} name={name}\r\n=ypart begin=1 end={}\r\n",
            data.len(),
            data.len()
        )
        .as_bytes(),
    );
    let mut encoded = Vec::with_capacity(data.len() + data.len() / 64 + 16);
    let mut col = 0usize;
    for &b in data {
        let enc = b.wrapping_add(42);
        if matches!(enc, 0 | b'\n' | b'\r' | b'=') {
            encoded.push(b'=');
            encoded.push(enc.wrapping_add(64));
            col += 2;
        } else {
            encoded.push(enc);
            col += 1;
        }
        if col >= 128 {
            encoded.extend_from_slice(b"\r\n");
            col = 0;
        }
    }
    if col > 0 {
        encoded.extend_from_slice(b"\r\n");
    }
    for line in encoded.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b".") {
            out.push(b'.');
        }
        out.extend_from_slice(line);
    }
    out.extend_from_slice(
        format!("=yend size={} part=1 pcrc32={sum:08x}\r\n", data.len()).as_bytes(),
    );
    out
}

fn make_nzb(files: &[(&str, usize, &str)]) -> Vec<u8> {
    let mut xml = String::from(r#"<?xml version="1.0" encoding="utf-8"?><nzb>"#);
    for (name, bytes, msg_id) in files {
        xml.push_str(&format!(
            r#"<file poster="test@monarr.local" subject="{name}"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="{bytes}" number="1">{msg_id}</segment></segments></file>"#
        ));
    }
    xml.push_str("</nzb>");
    xml.into_bytes()
}

async fn spawn_loopback_nntp(
    articles: Arc<HashMap<String, Vec<u8>>>,
) -> (u16, CancellationToken, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback NNTP listener");
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();

    let handle = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = stop_srv.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((socket, _)) = accepted else {
                break;
            };
            let arts = Arc::clone(&articles);
            let conn_stop = stop_srv.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut lines = BufReader::new(reader).lines();
                if writer.write_all(b"200 ready\r\n").await.is_err() {
                    return;
                }
                loop {
                    let line = tokio::select! {
                        _ = conn_stop.cancelled() => break,
                        res = lines.next_line() => match res {
                            Ok(Some(l)) => l,
                            _ => break,
                        },
                    };
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("QUIT") {
                        let _ = writer.write_all(b"205 bye\r\n").await;
                        break;
                    }
                    if trimmed.starts_with("AUTHINFO USER ") {
                        if writer
                            .write_all(b"381 Password required\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if trimmed.starts_with("AUTHINFO PASS ") {
                        if writer.write_all(b"281 OK\r\n").await.is_err() {
                            break;
                        }
                    } else if let Some(rest) = trimmed
                        .strip_prefix("BODY ")
                        .or_else(|| trimmed.strip_prefix("body "))
                    {
                        let key = rest.trim().trim_start_matches('<').trim_end_matches('>');
                        if let Some(payload) = arts.get(key) {
                            let header = format!("222 0 <{key}> body\r\n");
                            if writer.write_all(header.as_bytes()).await.is_err() {
                                break;
                            }
                            if writer.write_all(payload).await.is_err() {
                                break;
                            }
                            if writer.write_all(b".\r\n").await.is_err() {
                                break;
                            }
                        } else if writer.write_all(b"430 no such article\r\n").await.is_err() {
                            break;
                        }
                    } else if writer.write_all(b"500 unknown command\r\n").await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    (port, stop, handle)
}

async fn seed_verified_movie_file(
    db: &monarr_db::Database,
    cat_id: &str,
    mf_id: &str,
    media_root: &Path,
    file_path: &Path,
) {
    let now = Utc::now();
    let item = CatalogItem {
        id: cat_id.to_string(),
        kind: MediaKind::Movie,
        title: "Pressure Fixture".to_string(),
        year: Some(2025),
        external_id: None,
        monitored: true,
        quality_profile: "default".to_string(),
        root_path: media_root.to_path_buf(),
        status: "available".to_string(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let meta = std::fs::metadata(file_path).expect("stat fixture media file");
    let mut entry = MediaFileEntry::discovered(cat_id, file_path.to_path_buf(), &meta);
    entry.id = mf_id.to_string();
    entry.quality_label = "1080p".to_string();
    db.register_verified_media(&[item], vec![entry])
        .await
        .expect("register verified movie file");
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

fn sanitize_diag(raw: &str, redact: &[&str]) -> String {
    let mut cleaned = monarr_core::redact_embedded_urls(raw);
    for needle in redact {
        if !needle.is_empty() {
            cleaned = cleaned.replace(needle, "[redacted]");
        }
    }
    let normalized: String = cleaned
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_LEN: usize = 200;
    if trimmed.len() <= MAX_LEN {
        trimmed
    } else {
        let mut end = MAX_LEN;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &trimmed[..end])
    }
}

async fn wait_for_usenet_state(
    rt: &MonarrRuntime,
    job_id: &str,
    want: TransferState,
    deadline: Duration,
) -> monarr_core::TransferInfo {
    wait_for_usenet_state_redacted(rt, job_id, want, deadline, &[]).await
}

async fn wait_for_usenet_state_redacted(
    rt: &MonarrRuntime,
    job_id: &str,
    want: TransferState,
    deadline: Duration,
    redact: &[&str],
) -> monarr_core::TransferInfo {
    let engine = rt.usenet.native_queue().expect("native usenet queue");
    let mut last_state: Option<TransferState> = None;
    let mut last_client_state: Option<String> = None;
    let mut last_reason: Option<String> = None;

    let res = tokio::time::timeout(deadline, async {
        loop {
            if let Some(info) = engine.get_transfer(job_id).await.expect("get_transfer") {
                if info.state == want {
                    return info;
                }
                let reason = info
                    .tracker_status
                    .as_deref()
                    .map(|s| sanitize_diag(s, redact))
                    .unwrap_or_default();
                if info.state == TransferState::Error && want != TransferState::Error {
                    let durable = read_durable_usenet_state(rt, &info.info_hash).await;
                    panic!(
                        "usenet transfer entered terminal Error state while waiting for {want:?}: \
                         client_state={:?}, durable_state={durable:?}, reason={reason}",
                        info.client_state
                    );
                }
                if info.state == TransferState::Completed && want != TransferState::Completed {
                    let durable = read_durable_usenet_state(rt, &info.info_hash).await;
                    panic!(
                        "usenet transfer reached Completed without entering {want:?} (missed transition): \
                         client_state={:?}, durable_state={durable:?}, reason={reason}",
                        info.client_state
                    );
                }
                last_state = Some(info.state);
                last_client_state = info.client_state.clone();
                last_reason = Some(reason);
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await;

    match res {
        Ok(info) => info,
        Err(_) => {
            let durable = read_durable_usenet_state(rt, job_id).await;
            panic!(
                "timed out waiting for usenet transfer state {want:?} after {deadline:?}: \
                 last_state={last_state:?}, client_state={last_client_state:?}, \
                 durable_state={durable:?}, reason={}",
                last_reason.as_deref().unwrap_or("<none>")
            );
        }
    }
}

async fn read_durable_usenet_state(rt: &MonarrRuntime, info_hash: &str) -> Option<String> {
    let hash = info_hash.to_string();
    rt.db
        .with_conn(move |conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT checkpoint FROM usenet_jobs WHERE info_hash=?1 AND instance_id='usenet' AND removed=0",
                    params![hash],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(raw.and_then(|s| {
                serde_json::from_str::<Value>(&s)
                    .ok()
                    .and_then(|v| v["info"]["state"].as_str().map(str::to_string))
            }))
        })
        .await
        .expect("query usenet_jobs checkpoint")
}

/// Validates strict admission overlap, durable status persistence, failure
/// propagation, and zero leaked permits on a single `MonarrRuntime` without
/// requiring external `ffmpeg`/`par2` binaries.
///
/// Gaps vs full external-tool run:
/// - Playback and offline transcode contention are exercised using held
///   `SharedAdmissionController` leases (`Ffmpeg` / `OfflineTranscode`) and a
///   non-existent `ffprobe_bin` rather than spawning a live `libx264` encoder.
/// - Usenet native queue runs end-to-end over loopback NNTP with `verify_par2`
///   disabled; real `par2` repair and real `ffmpeg` encode/HLS are covered by
///   `external_tools_overlap_cpu_hls_offline_transcode_and_par2_repair`.
#[tokio::test]
async fn admission_overlap_usenet_queue_offline_transcode_and_hls_capacity_contend_on_single_runtime(
) {
    let tmp = TempDirGuard::new("monarr-pressure-core");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let media_root = root.join("media");
    let usenet_dir = root.join("usenet");
    std::fs::create_dir_all(&media_root).expect("create media root");
    std::fs::create_dir_all(&usenet_dir).expect("create usenet dir");

    let good_bytes = vec![b'A'; 64];
    let mut articles = HashMap::new();
    articles.insert(
        "good-part@pressure.test".to_string(),
        make_yenc_part("clip.mkv", &good_bytes),
    );
    let (nntp_port, nntp_stop, nntp_handle) = spawn_loopback_nntp(Arc::new(articles)).await;

    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.web.auth_token = Some(SecretString::new("pressure-test-secret"));
    cfg.mediaserver.hw_accel = HwAccelMode::None;
    cfg.media.ffprobe_bin = root.join("missing-ffprobe").to_string_lossy().into_owned();
    cfg.storage.media_roots = vec![media_root.clone()];
    cfg.media.movie_root = media_root.clone();
    cfg.usenet.download_dir = usenet_dir.clone();
    cfg.usenet.verify_par2 = false;
    cfg.usenet.servers = vec![NntpServerConfig {
        name: "loopback".to_string(),
        host: "127.0.0.1".to_string(),
        port: nntp_port,
        use_tls: false,
        username: None,
        password: None,
        connections: 1,
        priority: 0,
    }];
    cfg.modules.transcode = true;
    cfg.arr.transcode.dry_run = false;
    cfg.modules.usenet = true;
    cfg.modules.mediaserver = true;
    cfg.modules.web = true;

    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build single runtime");
    rt.registry.start_enabled().await;

    let media_file = media_root.join("fixture.mkv");
    std::fs::write(&media_file, b"not-a-valid-mkv-container").expect("write fixture media");
    seed_verified_movie_file(
        &rt.db,
        "cat-pressure-1",
        "mf-pressure-1",
        &media_root,
        &media_file,
    )
    .await;

    let (base, client, web_cancel, web_srv) = start_loopback_web(&rt, cfg.web.clone()).await;
    let auth = "Bearer pressure-test-secret";
    let deadline = Duration::from_secs(5);

    // Phase 1: Held Ffmpeg lease blocks offline transcode in heavy queue and
    // causes loopback HLS start to return 503 CapacityExceeded without leaking.
    let playback_lease = rt.admission.acquire_ffmpeg().await.expect("acquire ffmpeg");
    assert_eq!(rt.admission.snapshot().heavy_available, 0);
    assert_eq!(rt.admission.snapshot().ffmpeg_available, 0);

    let transcode_req = json!({
        "id": "tdarr:mf-pressure-1",
        "media_file_id": "mf-pressure-1",
        "source_path": media_file,
        "target_codec": "hevc",
        "copy_on_write_required": true,
        "dry_run": false,
        "status": "planned"
    });
    let mut offline_task = Box::pin(rt.cp_execute_transcode_job(transcode_req));
    tokio::time::timeout(deadline, async {
        while rt.admission.snapshot().heavy_waiting == 0 {
            tokio::select! {
                res = &mut offline_task => panic!("offline transcode bypassed admission: {res:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
    })
    .await
    .expect("offline transcode entered heavy queue");

    let hls_resp = client
        .post(format!("{base}/media/Videos/mf-pressure-1/hls/start"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
        .expect("send loopback HLS start");
    assert_eq!(hls_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rt.admission.snapshot().heavy_waiting, 1);

    drop(playback_lease);
    let transcode_err = tokio::time::timeout(deadline, offline_task)
        .await
        .expect("offline transcode completed after lease drop")
        .expect_err("offline transcode must propagate ffprobe failure");
    assert!(
        matches!(&transcode_err, MonarrError::Storage(reason) if reason.contains("ffprobe")),
        "expected the original probe failure, got {transcode_err:?}"
    );

    let jobs = rt
        .db
        .list_postprocess_jobs(None)
        .await
        .expect("list postprocess_jobs");
    let failed_job = jobs
        .iter()
        .find(|j| j.id == "tdarr:mf-pressure-1")
        .expect("persisted transcode job row");
    assert_eq!(failed_job.status, "dead_letter");
    assert_eq!(failed_job.detail_json["reason"], transcode_err.to_string());

    let snap_after_transcode = rt.admission.snapshot();
    assert_eq!(snap_after_transcode.heavy_available, 1);
    assert_eq!(snap_after_transcode.ffmpeg_available, 1);
    assert_eq!(snap_after_transcode.heavy_waiting, 0);

    // Phase 2: Held OfflineTranscode lease blocks HLS start in the shared heavy
    // queue while native Usenet NNTP download (with verify_par2 disabled) stays
    // independently live, completes, and persists durable status.
    let offline_lease = rt
        .admission
        .acquire_offline_transcode()
        .await
        .expect("acquire offline transcode lease");
    let engine = rt.usenet.native_queue().expect("native usenet queue");
    let good_nzb = make_nzb(&[("clip.mkv", good_bytes.len(), "good-part@pressure.test")]);
    let added_good = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            good_nzb,
        )))
        .await
        .expect("enqueue good nzb");

    let completed =
        wait_for_usenet_state(&rt, &added_good.id, TransferState::Completed, deadline).await;
    assert_eq!(
        std::fs::read(completed.save_path.join("clip.mkv")).expect("read downloaded clip"),
        good_bytes
    );
    assert_eq!(
        read_durable_usenet_state(&rt, &added_good.info_hash)
            .await
            .as_deref(),
        Some("completed")
    );

    let hls_blocked_by_offline = client
        .post(format!("{base}/media/Videos/mf-pressure-1/hls/start"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
        .expect("send loopback HLS start while offline lease held");
    assert_eq!(
        hls_blocked_by_offline.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );

    drop(offline_lease);

    let snap_after_usenet = rt.admission.snapshot();
    assert_eq!(snap_after_usenet.heavy_available, 1);
    assert_eq!(snap_after_usenet.ffmpeg_available, 1);
    assert_eq!(snap_after_usenet.heavy_waiting, 0);

    // Phase 3: Missing article failure propagates to durable Error without
    // leaking any admission permit.
    let missing_nzb = make_nzb(&[("broken.mkv", 32, "missing-part@pressure.test")]);
    let added_err = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            missing_nzb,
        )))
        .await
        .expect("enqueue missing-article nzb");
    let errored = wait_for_usenet_state(&rt, &added_err.id, TransferState::Error, deadline).await;
    assert_eq!(errored.state, TransferState::Error);
    assert_eq!(
        read_durable_usenet_state(&rt, &added_err.info_hash)
            .await
            .as_deref(),
        Some("error")
    );

    let final_snap = rt.admission.snapshot();
    assert_eq!(final_snap.heavy_available, 1);
    assert_eq!(final_snap.ffmpeg_available, 1);
    assert_eq!(final_snap.heavy_waiting, 0);

    web_cancel.cancel();
    let _ = web_srv.await;
    nntp_stop.cancel();
    let _ = nntp_handle.await;
    rt.shutdown(Duration::from_secs(3)).await;
}

#[test]
fn yenc_dot_stuffing_and_diag_sanitization_are_bounded_and_lossless() {
    // 0x04 encodes to '.' (0x2e) after +42; ensure 128-byte line wrapping and
    // NNTP dot-unstuffing preserve all bytes including control/escape values.
    let mut payload = vec![0x04u8; 300];
    payload[0] = 0x04;
    payload[128] = 0x04;
    payload[150] = b'=';
    payload[151] = b'\r';
    payload[152] = b'\n';
    payload[153] = 0;

    let wire = make_yenc_part("binary.par2", &payload);
    let mut unstuffed = Vec::new();
    for line in wire.split_inclusive(|&b| b == b'\n') {
        unstuffed.extend_from_slice(monarr_usenet::yenc::dot_unstuff_line(line));
    }
    let decoded = monarr_usenet::decode_yenc(&unstuffed).expect("decode dot-stuffed yenc");
    assert_eq!(decoded, payload);

    let noisy = format!(
        "error at /private/tmp/secret/file.mkv\n\rwith https://user:pass@host/path and {}",
        "x".repeat(250)
    );
    let sanitized = sanitize_diag(&noisy, &["/private/tmp/secret"]);
    assert!(!sanitized.contains("/private/tmp/secret"));
    assert!(!sanitized.contains("pass"));
    assert!(!sanitized.contains('\n'));
    assert!(!sanitized.contains('\r'));
    assert!(sanitized.len() <= 203);
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

fn assert_bytes_match(label: &str, actual: &[u8], expected: &[u8], expected_hash: &str) {
    let actual_hash = sha256_hex(actual);
    if actual == expected && actual_hash == expected_hash {
        return;
    }
    let first_mismatch = actual
        .iter()
        .zip(expected.iter())
        .position(|(a, b)| a != b)
        .or_else(|| (actual.len() != expected.len()).then_some(actual.len().min(expected.len())));
    let detail = match first_mismatch {
        Some(idx) => format!(
            "first_mismatch_idx={idx}, actual_byte={:?}, expected_byte={:?}",
            actual.get(idx),
            expected.get(idx)
        ),
        None => "bytes matched but digest differed".to_string(),
    };
    panic!(
        "{label} mismatch: actual_len={}, expected_len={}, actual_sha256={actual_hash}, expected_sha256={expected_hash}, {detail}",
        actual.len(),
        expected.len()
    );
}

fn tool_runs_ok(bin: &str, args: &[&str]) -> bool {
    std::process::Command::new(bin)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn sandbox_launcher_present() -> bool {
    #[cfg(unix)]
    return super::archive_worker::binary().is_some();
    #[cfg(not(unix))]
    false
}

/// Exercise CPU HLS playback and offline conversion on a single
/// `MonarrRuntime` and `SharedAdmissionController`. Include Rust PAR2 repair
/// when the fixture generator, MONARR_TEST_WORKER_BIN and platform isolation
/// are present, or require it with `MONARR_REQUIRE_PAR2=1`.
///
/// Guarded by `MONARR_TEST_EXTERNAL_TOOLS=1` so default `cargo test` runs do
/// not fail when the `ffmpeg` or `par2` fixture generators are absent.
#[tokio::test]
async fn external_tools_overlap_cpu_hls_offline_transcode_and_par2_repair() {
    if std::env::var_os("MONARR_TEST_EXTERNAL_TOOLS").is_none() {
        return;
    }
    if !tool_runs_ok("ffmpeg", &["-version"]) {
        return;
    }
    let require_par2 = std::env::var_os("MONARR_REQUIRE_PAR2").is_some_and(|v| v == "1");
    let par2_available = sandbox_launcher_present() && tool_runs_ok("par2", &["--version"]);
    if require_par2 {
        assert!(
            par2_available,
            "requires par2 fixture generator, MONARR_TEST_WORKER_BIN and platform isolation"
        );
    }

    let tmp = TempDirGuard::new("monarr-pressure-ext");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let root_str = root.to_string_lossy().into_owned();
    let media_root = root.join("media");
    let usenet_dir = root.join("usenet");
    std::fs::create_dir_all(&media_root).expect("create media root");
    std::fs::create_dir_all(&usenet_dir).expect("create usenet dir");

    let source_mp4 = media_root.join("tiny-cpu.mp4");
    let gen_out = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=45:size=128x128:rate=24",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=stereo",
            "-t",
            "45",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
        ])
        .arg(&source_mp4)
        .output()
        .expect("run ffmpeg fixture generator");
    assert!(
        gen_out.status.success(),
        "ffmpeg failed to generate test mp4: status={}, reason={}",
        gen_out.status,
        sanitize_diag(&String::from_utf8_lossy(&gen_out.stderr), &[&root_str])
    );

    let mut articles = HashMap::new();
    let mut nzb_entries: Vec<(String, usize, String)> = Vec::new();
    let expected_payload = vec![b'P'; 4096];
    let expected_hash = sha256_hex(&expected_payload);
    let mut corrupted_info: Option<(Vec<u8>, String)> = None;

    if par2_available {
        let par2_work = root.join("par2-gen");
        std::fs::create_dir_all(&par2_work).expect("create par2 gen dir");
        let target_media = par2_work.join("repaired.mkv");
        std::fs::write(&target_media, &expected_payload).expect("write par2 payload");
        let par2_ok = std::process::Command::new("par2")
            .args(["create", "-r15", "-n1"])
            .arg(&target_media)
            .current_dir(&par2_work)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run par2 create")
            .success();
        assert!(par2_ok, "par2 create failed");

        let mut corrupted = expected_payload.clone();
        corrupted[0] ^= 0x01;
        let mut payload_hashes = std::collections::HashSet::new();
        let corrupted_hash = sha256_hex(&corrupted);
        assert_ne!(
            corrupted_hash, expected_hash,
            "corrupted payload must have a distinct hash from expected payload"
        );
        assert!(payload_hashes.insert(corrupted_hash.clone()));
        corrupted_info = Some((corrupted.clone(), corrupted_hash));

        articles.insert(
            "par2-data@pressure.test".to_string(),
            make_yenc_part("repaired.mkv", &corrupted),
        );
        nzb_entries.push((
            "repaired.mkv".to_string(),
            corrupted.len(),
            "par2-data@pressure.test".to_string(),
        ));

        for (idx, entry) in std::fs::read_dir(&par2_work)
            .expect("read par2 dir")
            .flatten()
            .enumerate()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".par2") {
                let bytes = std::fs::read(entry.path()).expect("read par2 file");
                assert!(
                    payload_hashes.insert(sha256_hex(&bytes)),
                    "repair NZB payload {name} must have a distinct hash"
                );
                let mid = format!("par2-vol-{idx}@pressure.test");
                articles.insert(mid.clone(), make_yenc_part(&name, &bytes));
                nzb_entries.push((name, bytes.len(), mid));
            }
        }
    }

    let (nntp_port, nntp_stop, nntp_handle) = spawn_loopback_nntp(Arc::new(articles)).await;

    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.web.auth_token = Some(SecretString::new("pressure-ext-secret"));
    cfg.mediaserver.hw_accel = HwAccelMode::None;
    cfg.mediaserver.ffmpeg_bin = "ffmpeg".to_string();
    cfg.media.ffprobe_bin = "native".to_string();
    cfg.storage.media_roots = vec![media_root.clone()];
    cfg.media.movie_root = media_root.clone();
    cfg.usenet.download_dir = usenet_dir.clone();
    cfg.usenet.verify_par2 = par2_available;
    cfg.usenet.processing.enabled = par2_available;
    cfg.usenet.processing.repair = par2_available;
    cfg.usenet.processing.par2_bin = "monarr-par2".to_string();
    #[cfg(unix)]
    let _archive_worker = if par2_available {
        Some(
            super::archive_worker::attach(&mut cfg.usenet)
                .await
                .expect("attach native worker"),
        )
    } else {
        None
    };
    cfg.usenet.servers = vec![NntpServerConfig {
        name: "loopback".to_string(),
        host: "127.0.0.1".to_string(),
        port: nntp_port,
        use_tls: false,
        username: None,
        password: None,
        connections: 1,
        priority: 0,
    }];
    cfg.modules.transcode = true;
    cfg.modules.usenet = true;
    cfg.modules.mediaserver = true;
    cfg.modules.web = true;

    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime for external tools");
    rt.registry.start_enabled().await;
    seed_verified_movie_file(&rt.db, "cat-ext-1", "mf-ext-1", &media_root, &source_mp4).await;

    let (base, client, web_cancel, web_srv) = start_loopback_web(&rt, cfg.web.clone()).await;
    let auth = "Bearer pressure-ext-secret";
    let deadline = Duration::from_secs(30);

    // 1. Start real CPU HLS playback (libx264 with -re pacing) over loopback HTTP.
    let start_resp = client
        .post(format!("{base}/media/Videos/mf-ext-1/hls/start"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
        .expect("start CPU HLS playback");
    let start_status = start_resp.status();
    if start_status != reqwest::StatusCode::OK {
        let body = start_resp.text().await.unwrap_or_default();
        panic!(
            "HLS start failed: status={start_status}, reason={}",
            sanitize_diag(&body, &[&root_str, auth])
        );
    }
    assert_eq!(rt.admission.snapshot().ffmpeg_available, 0);
    assert_eq!(rt.admission.snapshot().heavy_available, 0);

    // 2. While CPU HLS playback holds the single heavy slot, queue offline
    // conversion and (if par2 is present) a real PAR2 repair job.
    let mut offline_task = Box::pin(rt.cp_execute_transcode_job(json!({
        "id": "tdarr:mf-ext-1",
        "media_file_id": "mf-ext-1",
        "source_path": source_mp4,
        "target_codec": "h264",
        "copy_on_write_required": true,
        "dry_run": false,
        "status": "planned"
    })));

    let usenet_job_id = if par2_available {
        let refs: Vec<(&str, usize, &str)> = nzb_entries
            .iter()
            .map(|(n, s, m)| (n.as_str(), *s, m.as_str()))
            .collect();
        let nzb = make_nzb(&refs);
        let engine = rt.usenet.native_queue().expect("native usenet queue");
        let added = engine
            .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
                nzb,
            )))
            .await
            .expect("enqueue par2 repair nzb");
        Some(added)
    } else {
        None
    };

    let expected_waiters = if par2_available { 2 } else { 1 };
    tokio::time::timeout(deadline, async {
        while rt.admission.snapshot().heavy_waiting < expected_waiters {
            tokio::select! {
                res = &mut offline_task => panic!("offline transcode ran during live HLS: {res:?}"),
                _ = tokio::time::sleep(Duration::from_millis(15)) => {}
            }
        }
    })
    .await
    .expect("queued workloads observed waiting behind live CPU HLS");

    // Verify live HLS playback serves HTTP 200 playlist + non-empty segment bytes
    // while both competing jobs remain queued behind it.
    let segment_name = tokio::time::timeout(deadline, async {
        loop {
            let master_resp = client
                .get(format!("{base}/media/Videos/mf-ext-1/hls/master.m3u8"))
                .header(reqwest::header::AUTHORIZATION, auth)
                .send()
                .await
                .expect("fetch HLS master playlist");
            let master_status = master_resp.status();
            if master_status != reqwest::StatusCode::OK {
                let body = master_resp.text().await.unwrap_or_default();
                let sessions = rt
                    .mediaserver
                    .hls_manager()
                    .list_sessions_for_user("default")
                    .await;
                let snap = rt.admission.snapshot();
                panic!(
                    "HLS master.m3u8 failed: status={master_status}, reason={}, active_sessions={}, admission={snap:?}",
                    sanitize_diag(&body, &[&root_str, auth]),
                    sessions.len()
                );
            }
            let playlist = master_resp.text().await.expect("read playlist body");
            assert!(playlist.contains("#EXTM3U"));
            if let Some(seg) = playlist
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
            {
                return seg.to_string();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("HLS playlist emitted a segment while jobs queued");

    let seg_resp = client
        .get(format!("{base}/media/Videos/mf-ext-1/hls/{segment_name}"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
        .expect("fetch HLS segment");
    assert_eq!(seg_resp.status(), reqwest::StatusCode::OK);
    let seg_bytes = seg_resp.bytes().await.expect("read HLS segment bytes");
    assert!(!seg_bytes.is_empty(), "HLS segment must be non-empty");
    assert_eq!(rt.admission.snapshot().heavy_waiting, expected_waiters);

    // 3. Stop HLS playback so queued repair (Transfer priority) and offline
    // conversion (Background priority) drain cleanly.
    rt.mediaserver.hls_manager().shutdown_all().await;

    if let Some(ref repair_job) = usenet_job_id {
        let done = wait_for_usenet_state_redacted(
            &rt,
            &repair_job.id,
            TransferState::Completed,
            deadline,
            &[&root_str],
        )
        .await;
        assert_eq!(
            done.client_state.as_deref(),
            Some("verified"),
            "PAR2 repair job must complete in verified state, not skip processing"
        );
        assert_eq!(done.files.len(), 1, "verified manifest must contain 1 file");

        let raw_path = done.save_path.join("repaired.mkv");
        let effective_path = &done.files[0].path;
        assert_ne!(
            effective_path, &raw_path,
            "copy-on-write repair must publish to verified output rather than overwriting raw input"
        );
        assert_eq!(
            effective_path.file_name(),
            Some(std::ffi::OsStr::new("repaired.mkv"))
        );

        let manifest = match rt
            .db
            .usenet_import(&repair_job.info_hash)
            .await
            .expect("query verified usenet manifest")
        {
            monarr_db::UsenetImport::Ready(info) => info,
            monarr_db::UsenetImport::Pending => {
                panic!("usenet verified manifest unexpectedly Pending after Completed")
            }
            monarr_db::UsenetImport::Unknown => {
                panic!("usenet verified manifest unexpectedly Unknown after Completed")
            }
        };
        assert_eq!(manifest.files.len(), 1);
        assert_eq!(manifest.files[0].path, *effective_path);

        let repaired = std::fs::read(&manifest.files[0].path).unwrap_or_else(|e| {
            let reason = done
                .tracker_status
                .as_deref()
                .map(|s| sanitize_diag(s, &[&root_str]))
                .unwrap_or_default();
            panic!(
                "missing effective repaired.mkv after completion: err={e}, client_state={:?}, reason={reason}",
                done.client_state
            );
        });
        assert_bytes_match(
            "effective repaired.mkv",
            &repaired,
            &expected_payload,
            &expected_hash,
        );

        let (corrupted_bytes, corrupted_hash) = corrupted_info
            .as_ref()
            .expect("corrupted fixture recorded when par2_available");
        let raw_bytes = std::fs::read(&raw_path).expect("raw corrupted input must remain intact");
        assert_bytes_match(
            "untouched raw repaired.mkv",
            &raw_bytes,
            corrupted_bytes,
            corrupted_hash,
        );
        assert!(
            !std::fs::read_dir(&done.save_path)
                .expect("read usenet job dir")
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(".processing-")),
            "no leftover .processing-* scratch directory may remain after completion"
        );
    }

    let transcode_out = tokio::time::timeout(deadline, offline_task)
        .await
        .expect("offline transcode finished")
        .expect("offline transcode succeeded");
    assert_eq!(transcode_out["status"], "succeeded");
    assert_eq!(transcode_out["mode"], "copy_on_write");
    assert_eq!(transcode_out["executed"], true);

    let jobs = rt
        .db
        .list_postprocess_jobs(None)
        .await
        .expect("list postprocess_jobs");
    let row = jobs
        .iter()
        .find(|j| j.id == "tdarr:mf-ext-1")
        .expect("durable transcode job row");
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.detail_json["execution_mode"], "copy_on_write");

    let final_snap = rt.admission.snapshot();
    assert_eq!(final_snap.heavy_available, 1);
    assert_eq!(final_snap.ffmpeg_available, 1);
    assert_eq!(final_snap.heavy_waiting, 0);

    if let Some(ref repair_job) = usenet_job_id {
        let info = rt
            .usenet
            .native_queue()
            .expect("native usenet queue")
            .get_transfer(&repair_job.id)
            .await
            .expect("get completed repair job")
            .expect("repair job exists");
        std::fs::write(&info.files[0].path, b"tampered").expect("tamper effective file");
        assert!(
            rt.db.usenet_import(&repair_job.info_hash).await.is_err(),
            "verified manifest must reject post-completion tampering of published output"
        );
    }

    web_cancel.cancel();
    let _ = web_srv.await;
    nntp_stop.cancel();
    let _ = nntp_handle.await;
    rt.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn usenet_par2_holds_pending_when_processing_disabled_without_leaking_permits() {
    let tmp = TempDirGuard::new("monarr-pressure-par2-disabled");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let root_str = root.to_string_lossy().into_owned();
    let usenet_dir = root.join("usenet");
    std::fs::create_dir_all(&usenet_dir).expect("create usenet dir");

    let media_bytes = vec![b'M'; 64];
    let par2_bytes = b"PAR2\0stub".to_vec();
    let mut articles = HashMap::new();
    articles.insert(
        "media-part@pressure.test".to_string(),
        make_yenc_part("clip.mkv", &media_bytes),
    );
    articles.insert(
        "par2-part@pressure.test".to_string(),
        make_yenc_part("clip.mkv.par2", &par2_bytes),
    );
    let (nntp_port, nntp_stop, nntp_handle) = spawn_loopback_nntp(Arc::new(articles)).await;

    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.usenet.download_dir = usenet_dir;
    cfg.usenet.verify_par2 = true;
    // Defaults: processing.enabled == false, processing.repair == false.
    assert!(!cfg.usenet.processing.enabled);
    assert!(!cfg.usenet.processing.repair);
    cfg.usenet.servers = vec![NntpServerConfig {
        name: "loopback".to_string(),
        host: "127.0.0.1".to_string(),
        port: nntp_port,
        use_tls: false,
        username: None,
        password: None,
        connections: 1,
        priority: 0,
    }];
    cfg.modules.usenet = true;

    let rt = MonarrRuntime::build(cfg)
        .await
        .expect("build runtime for disabled processing regression");
    rt.registry.start_enabled().await;

    let nzb = make_nzb(&[
        ("clip.mkv", media_bytes.len(), "media-part@pressure.test"),
        ("clip.mkv.par2", par2_bytes.len(), "par2-part@pressure.test"),
    ]);
    let engine = rt.usenet.native_queue().expect("native usenet queue");
    let added = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            nzb,
        )))
        .await
        .expect("enqueue par2 nzb with processing disabled");

    let checking = wait_for_usenet_state_redacted(
        &rt,
        &added.id,
        TransferState::Checking,
        Duration::from_secs(5),
        &[&root_str],
    )
    .await;
    let status = sanitize_diag(
        checking.tracker_status.as_deref().unwrap_or(""),
        &[&root_str],
    );
    assert!(
        status.contains("processing disabled"),
        "expected processing disabled status, got: {status}"
    );

    let snap = rt.admission.snapshot();
    assert_eq!(snap.heavy_available, 1);
    assert_eq!(snap.ffmpeg_available, 1);
    assert_eq!(snap.heavy_waiting, 0);

    nntp_stop.cancel();
    let _ = nntp_handle.await;
    rt.shutdown(Duration::from_secs(3)).await;
}

/// Focused regression for copy-on-write PAR2 repair: verifies that repair
/// publishes canonical bytes via the verified manifest while leaving the raw
/// corrupted download untouched and rejecting post-completion tampering.
#[tokio::test]
async fn par2_copy_on_write_repair_publishes_verified_manifest_and_preserves_raw_input() {
    if std::env::var_os("MONARR_TEST_EXTERNAL_TOOLS").is_none() {
        return;
    }
    let require_par2 = std::env::var_os("MONARR_REQUIRE_PAR2").is_some_and(|v| v == "1");
    let par2_available = sandbox_launcher_present() && tool_runs_ok("par2", &["--version"]);
    if require_par2 {
        assert!(
            par2_available,
            "requires par2 fixture generator, MONARR_TEST_WORKER_BIN and platform isolation"
        );
    } else if !par2_available {
        return;
    }

    let tmp = TempDirGuard::new("monarr-pressure-par2-cow");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let root_str = root.to_string_lossy().into_owned();
    let usenet_dir = root.join("usenet");
    let par2_work = root.join("par2-gen");
    std::fs::create_dir_all(&usenet_dir).expect("create usenet dir");
    std::fs::create_dir_all(&par2_work).expect("create par2 gen dir");

    let expected_payload = vec![b'P'; 4096];
    let expected_hash = sha256_hex(&expected_payload);
    let target_media = par2_work.join("repaired.mkv");
    std::fs::write(&target_media, &expected_payload).expect("write par2 payload");
    let par2_ok = std::process::Command::new("par2")
        .args(["create", "-r15", "-n1"])
        .arg(&target_media)
        .current_dir(&par2_work)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run par2 create")
        .success();
    assert!(par2_ok, "par2 create failed");

    let mut corrupted = expected_payload.clone();
    corrupted[0] ^= 0x01;
    let corrupted_hash = sha256_hex(&corrupted);
    assert_ne!(corrupted_hash, expected_hash);

    let mut articles = HashMap::new();
    let mut nzb_entries = Vec::new();
    articles.insert(
        "par2-cow-data@pressure.test".to_string(),
        make_yenc_part("repaired.mkv", &corrupted),
    );
    nzb_entries.push((
        "repaired.mkv".to_string(),
        corrupted.len(),
        "par2-cow-data@pressure.test".to_string(),
    ));

    for (idx, entry) in std::fs::read_dir(&par2_work)
        .expect("read par2 dir")
        .flatten()
        .enumerate()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".par2") {
            let bytes = std::fs::read(entry.path()).expect("read par2 file");
            let mid = format!("par2-cow-vol-{idx}@pressure.test");
            articles.insert(mid.clone(), make_yenc_part(&name, &bytes));
            nzb_entries.push((name, bytes.len(), mid));
        }
    }

    let (nntp_port, nntp_stop, nntp_handle) = spawn_loopback_nntp(Arc::new(articles)).await;

    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.usenet.download_dir = usenet_dir;
    cfg.usenet.verify_par2 = true;
    cfg.usenet.processing.enabled = true;
    cfg.usenet.processing.repair = true;
    cfg.usenet.processing.par2_bin = "monarr-par2".to_string();
    #[cfg(unix)]
    let _archive_worker = if par2_available {
        Some(
            super::archive_worker::attach(&mut cfg.usenet)
                .await
                .expect("attach native worker"),
        )
    } else {
        None
    };
    cfg.usenet.servers = vec![NntpServerConfig {
        name: "loopback".to_string(),
        host: "127.0.0.1".to_string(),
        port: nntp_port,
        use_tls: false,
        username: None,
        password: None,
        connections: 1,
        priority: 0,
    }];
    cfg.modules.usenet = true;

    let rt = MonarrRuntime::build(cfg)
        .await
        .expect("build runtime for par2 copy-on-write regression");
    rt.registry.start_enabled().await;

    let refs: Vec<(&str, usize, &str)> = nzb_entries
        .iter()
        .map(|(n, s, m)| (n.as_str(), *s, m.as_str()))
        .collect();
    let nzb = make_nzb(&refs);
    let engine = rt.usenet.native_queue().expect("native usenet queue");
    let added = engine
        .add_transfer(AddTransferRequest::from_source(TransferSource::NzbBytes(
            nzb,
        )))
        .await
        .expect("enqueue par2 cow nzb");

    let done = wait_for_usenet_state_redacted(
        &rt,
        &added.id,
        TransferState::Completed,
        Duration::from_secs(20),
        &[&root_str],
    )
    .await;
    assert_eq!(done.client_state.as_deref(), Some("verified"));
    assert_eq!(done.files.len(), 1);

    let raw_path = done.save_path.join("repaired.mkv");
    assert_ne!(done.files[0].path, raw_path);

    let manifest = match rt
        .db
        .usenet_import(&added.info_hash)
        .await
        .expect("query verified manifest")
    {
        monarr_db::UsenetImport::Ready(info) => info,
        other => panic!(
            "expected UsenetImport::Ready, got {}",
            match other {
                monarr_db::UsenetImport::Pending => "Pending",
                monarr_db::UsenetImport::Unknown => "Unknown",
                monarr_db::UsenetImport::Ready(_) => unreachable!(),
            }
        ),
    };
    assert_eq!(manifest.files.len(), 1);
    assert_eq!(manifest.files[0].path, done.files[0].path);

    let repaired = std::fs::read(&manifest.files[0].path).expect("read effective repaired.mkv");
    assert_bytes_match(
        "effective repaired.mkv",
        &repaired,
        &expected_payload,
        &expected_hash,
    );

    let raw_bytes = std::fs::read(&raw_path).expect("read untouched raw repaired.mkv");
    assert_bytes_match(
        "untouched raw repaired.mkv",
        &raw_bytes,
        &corrupted,
        &corrupted_hash,
    );

    std::fs::write(&manifest.files[0].path, b"tampered").expect("tamper effective file");
    assert!(
        rt.db.usenet_import(&added.info_hash).await.is_err(),
        "verified manifest must reject post-completion tampering"
    );

    let snap = rt.admission.snapshot();
    assert_eq!(snap.heavy_available, 1);
    assert_eq!(snap.ffmpeg_available, 1);
    assert_eq!(snap.heavy_waiting, 0);

    nntp_stop.cancel();
    let _ = nntp_handle.await;
    rt.shutdown(Duration::from_secs(3)).await;
}

#[cfg(feature = "integrity")]
#[tokio::test]
async fn unified_postprocess_stages_recover_across_two_restarts_and_drain_permits() {
    let tmp = TempDirGuard::new("monarr-pressure-p09-unified-restarts");
    let root = tmp.0.canonicalize().expect("canonicalize temp root");
    let media_root = root.join("media");
    std::fs::create_dir_all(&media_root).expect("create media root");

    let movie_file = media_root.join("Unified.Stage.Movie.2026.mp4");
    // Both tracks must decode successfully on every boot without helper tools.
    let mp4_payload =
        include_bytes!("../../../../../crates/monarr-probe/tests/fixtures/gray-silence.mp4");
    std::fs::write(&movie_file, mp4_payload).expect("write test MP4");

    let missing_ffprobe = root.join("missing-ffprobe-offline");
    let make_cfg = || {
        let mut cfg = test_monarr_config(&root);
        cfg.general.lock_runtime_mutations = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.storage.media_roots = vec![media_root.clone()];
        cfg.media.movie_root = media_root.clone();
        cfg.media.ffprobe_bin = missing_ffprobe.to_string_lossy().to_string();
        cfg.mediaserver.ffmpeg_bin = root.join("missing-ffmpeg").to_string_lossy().to_string();
        cfg.modules.transcode = true;
        cfg.modules.integrity = true;
        cfg.modules.web = false;
        cfg.arr.postprocess.poll_interval_secs = 1;
        cfg
    };

    let wait_for_pp_status =
        |db: monarr_db::Database,
         job_id: &'static str,
         expected: monarr_postprocess::PostProcessJobStatus| async move {
            tokio::time::timeout(Duration::from_secs(10), async move {
                loop {
                    if let Some(rec) = monarr_postprocess::get_postprocess_job(&db, job_id)
                        .await
                        .expect("query postprocess job")
                    {
                        if rec.status == expected {
                            return rec;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {job_id} -> {}", expected.as_str()))
        };

    // Boot 1: enqueue concurrent transcode (held preset) + integrity_check, let them settle,
    // then seed an interrupted foreign-boot running job before restart #1.
    let rt1 = MonarrRuntime::build_for_serve(make_cfg())
        .await
        .expect("build runtime boot 1");
    rt1.registry.start_enabled().await;
    seed_verified_movie_file(&rt1.db, "cat-p09-1", "mf-p09-1", &media_root, &movie_file).await;

    let mut held_tx = monarr_postprocess::EnqueuePostprocessJob::new(
        "p09-transcode-held-1",
        "transcode",
        monarr_core::PostProcessJobKind::Transcode,
        false,
    );
    held_tx.catalog_item_id = Some("cat-p09-1".to_string());
    held_tx.media_file_id = Some("mf-p09-1".to_string());
    held_tx.detail_json = json!({
        "preset": {
            "source": "tdarr",
            "flowPlugins": [
                { "pluginName": "Tdarr_Plugin_Unrecognized_Custom_Stage_999" }
            ]
        }
    });

    let mut int_live = monarr_postprocess::EnqueuePostprocessJob::new(
        "p09-integrity-live-1",
        "integrity",
        monarr_core::PostProcessJobKind::IntegrityCheck,
        false,
    );
    int_live.catalog_item_id = Some("cat-p09-1".to_string());
    int_live.media_file_id = Some("mf-p09-1".to_string());
    int_live.detail_json = json!({
        "use_ffprobe": true,
        "include_sha256": true
    });

    rt1.postprocess_worker
        .enqueue(&held_tx)
        .await
        .expect("enqueue held transcode");
    rt1.postprocess_worker
        .enqueue(&int_live)
        .await
        .expect("enqueue live integrity");

    let held_rec = wait_for_pp_status(
        rt1.db.clone(),
        "p09-transcode-held-1",
        monarr_postprocess::PostProcessJobStatus::Blocked,
    )
    .await;
    assert_eq!(held_rec.attempts, 1);

    let int_rec = wait_for_pp_status(
        rt1.db.clone(),
        "p09-integrity-live-1",
        monarr_postprocess::PostProcessJobStatus::Succeeded,
    )
    .await;
    assert_eq!(int_rec.attempts, 1);
    assert_eq!(int_rec.result_json["healthy"], true);

    rt1.shutdown(Duration::from_secs(3)).await;
    drop(rt1);

    // Simulate an interrupted running stage left behind when boot 1 crashed mid-execution.
    {
        let db =
            monarr_db::Database::open(&root.join("monarr.db")).expect("reopen sqlite after boot 1");
        let mut interrupted1 = monarr_postprocess::EnqueuePostprocessJob::new(
            "p09-restart-recover-1",
            "integrity",
            monarr_core::PostProcessJobKind::IntegrityCheck,
            false,
        );
        interrupted1.catalog_item_id = Some("cat-p09-1".to_string());
        interrupted1.media_file_id = Some("mf-p09-1".to_string());
        interrupted1.detail_json = json!({
            "use_ffprobe": true,
            "include_sha256": true
        });
        monarr_postprocess::enqueue_or_requeue_postprocess_job(&db, &interrupted1)
            .await
            .expect("seed interrupted job 1");
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs
                 SET status = 'running',
                     attempts = 1,
                     lease_owner = 'crashed-boot-1#claim-1',
                     lease_expires_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+300 seconds')
                 WHERE id = 'p09-restart-recover-1'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("mark job 1 running under crashed boot 1");
    }

    // Boot 2 (restart #1): must recover p09-restart-recover-1 without replaying completed/blocked jobs.
    let rt2 = MonarrRuntime::build_for_serve(make_cfg())
        .await
        .expect("build runtime boot 2");
    rt2.registry.start_enabled().await;

    let _reclaimed1 = wait_for_pp_status(
        rt2.db.clone(),
        "p09-restart-recover-1",
        monarr_postprocess::PostProcessJobStatus::RetryWait,
    )
    .await;
    rt2.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs
                 SET next_run_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 seconds')
                 WHERE id = 'p09-restart-recover-1' AND status = 'retry_wait'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("make recovered job 1 immediately due");
    rt2.postprocess_worker.notify_wakeup();

    let rec1 = wait_for_pp_status(
        rt2.db.clone(),
        "p09-restart-recover-1",
        monarr_postprocess::PostProcessJobStatus::Succeeded,
    )
    .await;
    assert_eq!(rec1.result_json["healthy"], true);

    let int_after_boot2 = monarr_postprocess::get_postprocess_job(&rt2.db, "p09-integrity-live-1")
        .await
        .expect("load p09-integrity-live-1")
        .expect("job exists");
    assert_eq!(
        int_after_boot2.status,
        monarr_postprocess::PostProcessJobStatus::Succeeded
    );
    assert_eq!(
        int_after_boot2.attempts, 1,
        "completed stage must not replay across restart #1"
    );
    let held_after_boot2 = monarr_postprocess::get_postprocess_job(&rt2.db, "p09-transcode-held-1")
        .await
        .expect("load p09-transcode-held-1")
        .expect("job exists");
    assert_eq!(
        held_after_boot2.status,
        monarr_postprocess::PostProcessJobStatus::Blocked
    );
    assert_eq!(held_after_boot2.attempts, 1);

    rt2.shutdown(Duration::from_secs(3)).await;
    drop(rt2);

    // Seed a second interrupted running stage before restart #2.
    {
        let db =
            monarr_db::Database::open(&root.join("monarr.db")).expect("reopen sqlite after boot 2");
        let mut interrupted2 = monarr_postprocess::EnqueuePostprocessJob::new(
            "p09-restart-recover-2",
            "integrity",
            monarr_core::PostProcessJobKind::IntegrityCheck,
            false,
        );
        interrupted2.catalog_item_id = Some("cat-p09-1".to_string());
        interrupted2.media_file_id = Some("mf-p09-1".to_string());
        interrupted2.detail_json = json!({
            "use_ffprobe": true,
            "include_sha256": true
        });
        monarr_postprocess::enqueue_or_requeue_postprocess_job(&db, &interrupted2)
            .await
            .expect("seed interrupted job 2");
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs
                 SET status = 'running',
                     attempts = 1,
                     lease_owner = 'crashed-boot-2#claim-1',
                     lease_expires_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+300 seconds')
                 WHERE id = 'p09-restart-recover-2'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("mark job 2 running under crashed boot 2");
    }

    // Boot 3 (restart #2): recovers p09-restart-recover-2 once, leaves prior completed jobs untouched,
    // and drains all admission permits to baseline.
    let rt3 = MonarrRuntime::build_for_serve(make_cfg())
        .await
        .expect("build runtime boot 3");
    rt3.registry.start_enabled().await;

    let _reclaimed2 = wait_for_pp_status(
        rt3.db.clone(),
        "p09-restart-recover-2",
        monarr_postprocess::PostProcessJobStatus::RetryWait,
    )
    .await;
    rt3.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs
                 SET next_run_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-1 seconds')
                 WHERE id = 'p09-restart-recover-2' AND status = 'retry_wait'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("make recovered job 2 immediately due");
    rt3.postprocess_worker.notify_wakeup();

    let rec2 = wait_for_pp_status(
        rt3.db.clone(),
        "p09-restart-recover-2",
        monarr_postprocess::PostProcessJobStatus::Succeeded,
    )
    .await;
    assert_eq!(rec2.result_json["healthy"], true);

    for done_id in ["p09-integrity-live-1", "p09-restart-recover-1"] {
        let row = monarr_postprocess::get_postprocess_job(&rt3.db, done_id)
            .await
            .expect("query completed job")
            .expect("completed job exists");
        assert_eq!(
            row.status,
            monarr_postprocess::PostProcessJobStatus::Succeeded
        );
    }
    assert_eq!(
        std::fs::read(&movie_file).expect("source movie intact"),
        mp4_payload.as_slice()
    );

    let snap = rt3.admission.snapshot();
    assert_eq!(snap.heavy_available, 1);
    assert_eq!(snap.ffmpeg_available, 1);
    assert_eq!(snap.heavy_waiting, 0);

    rt3.shutdown(Duration::from_secs(3)).await;
}
