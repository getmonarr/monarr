use super::*;
use axum::http::Request;
use monarr_core::{CatalogItem, MediaKind};
use monarr_db::MediaFileEntry;
use std::path::PathBuf;
use tempfile::tempdir;
use tower::ServiceExt;

async fn seed_hls_media_item_with_kind(
    db: &Database,
    kind: MediaKind,
    cat_id: &str,
    title: &str,
    mf_id: &str,
    path: PathBuf,
) {
    db.upsert_catalog_item(&CatalogItem {
        id: cat_id.into(),
        kind,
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
        quality_label: "1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: Utc::now(),
    })
    .await
    .unwrap();
    let rev = Database::capture_media_revision(&entry).await.unwrap();
    let owned_id = mf_id.to_string();
    db.with_conn(move |conn| rev.record(conn, &owned_id))
        .await
        .unwrap();
}

async fn seed_hls_media_item(db: &Database, cat_id: &str, title: &str, mf_id: &str, path: PathBuf) {
    seed_hls_media_item_with_kind(db, MediaKind::Movie, cat_id, title, mf_id, path).await;
}

fn mock_hls_manager_for_stream(
    script: &str,
    max_sessions: usize,
    base_dir: &Path,
) -> Arc<HlsSessionManager> {
    Arc::new(HlsSessionManager::with_command_and_base_dir(
        "sh",
        vec!["-c".to_string(), script.to_string()],
        max_sessions,
        DEFAULT_HLS_IDLE_TIMEOUT,
        base_dir,
    ))
}

async fn next_hls_body_frame(body: &mut Body) -> Option<std::result::Result<Vec<u8>, axum::Error>> {
    use axum::body::HttpBody;
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_frame(cx))
        .await
        .map(|res| res.map(|frame| frame.into_data().map(|b| b.to_vec()).unwrap_or_default()))
}

const STREAM_SEGMENT_SCRIPT: &str = "out=''; prev=''; input=''; \
    for arg in \"$@\"; do \
      if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
      prev=\"$arg\"; out=\"$arg\"; \
    done; \
    [ \"$input\" = /dev/fd/0 ] || exit 4; \
    seg=\"$(dirname \"$out\")/seg_000.ts\"; \
    cat \"$input\" > \"$seg\"; \
    printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
    exec sleep 60";

#[cfg(unix)]
#[tokio::test]
async fn hls_segment_stream_invalidates_second_frame_on_seek_and_stop_retaining_other_viewer() {
    let dir = tempdir().unwrap();
    let hls_base = tempdir().unwrap();

    let alice_path = dir.path().join("alice-stream.mkv");
    let bob_path = dir.path().join("bob-stream.mkv");
    std::fs::write(&alice_path, vec![b'A'; 192 * 1024]).unwrap();
    std::fs::write(&bob_path, vec![b'B'; 192 * 1024]).unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_hls_media_item(&db, "c_alice", "Alice Film", "mf_alice", alice_path.clone()).await;
    seed_hls_media_item(&db, "c_bob", "Bob Film", "mf_bob", bob_path).await;

    let hls_mgr = mock_hls_manager_for_stream(STREAM_SEGMENT_SCRIPT, 4, hls_base.path());
    let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_user_token("bob", "bob-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
    let app = srv.clone().router();

    let send = |method: &str, uri: String, token: &str, body: &'static str| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-emby-token", token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
    };

    let alice_start_resp = send("POST", "/Videos/mf_alice/hls/start".into(), "alice-tok", "")
        .await
        .unwrap();
    assert_eq!(alice_start_resp.status(), StatusCode::OK);
    let alice_start: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(alice_start_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let alice_sid_1 = alice_start["session_id"].as_str().unwrap().to_string();

    let bob_start_resp = send("POST", "/Videos/mf_bob/hls/start".into(), "bob-tok", "")
        .await
        .unwrap();
    assert_eq!(bob_start_resp.status(), StatusCode::OK);
    let bob_start: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(bob_start_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!bob_start["session_id"]
        .as_str()
        .unwrap_or_default()
        .is_empty());

    let alice_master = send(
        "GET",
        "/Videos/mf_alice/hls/master.m3u8".into(),
        "alice-tok",
        "",
    )
    .await
    .unwrap();
    assert_eq!(alice_master.status(), StatusCode::OK);
    let alice_master_body = String::from_utf8(
        axum::body::to_bytes(alice_master.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(alice_master_body.contains("#EXTM3U"));
    assert!(alice_master_body.contains("seg_000.ts"));

    let bob_master = send(
        "GET",
        "/Videos/mf_bob/hls/master.m3u8".into(),
        "bob-tok",
        "",
    )
    .await
    .unwrap();
    assert_eq!(bob_master.status(), StatusCode::OK);
    let bob_master_body = String::from_utf8(
        axum::body::to_bytes(bob_master.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(bob_master_body.contains("#EXTM3U"));
    assert!(bob_master_body.contains("seg_000.ts"));

    // Hold cached >64 KiB segment streams for both Alice and Bob after reading the first frame.
    let alice_seg_resp = send(
        "GET",
        "/Videos/mf_alice/hls/seg_000.ts".into(),
        "alice-tok",
        "",
    )
    .await
    .unwrap();
    assert_eq!(alice_seg_resp.status(), StatusCode::OK);
    let mut alice_body = alice_seg_resp.into_body();
    let alice_frame_1 = next_hls_body_frame(&mut alice_body)
        .await
        .expect("expected first frame for alice")
        .expect("first frame for alice should succeed");
    assert_eq!(alice_frame_1.len(), 64 * 1024);
    assert!(alice_frame_1.iter().all(|&b| b == b'A'));

    let bob_seg_resp = send("GET", "/Videos/mf_bob/hls/seg_000.ts".into(), "bob-tok", "")
        .await
        .unwrap();
    assert_eq!(bob_seg_resp.status(), StatusCode::OK);
    let mut bob_body = bob_seg_resp.into_body();
    let bob_frame_1 = next_hls_body_frame(&mut bob_body)
        .await
        .expect("expected first frame for bob")
        .expect("first frame for bob should succeed");
    assert_eq!(bob_frame_1.len(), 64 * 1024);
    assert!(bob_frame_1.iter().all(|&b| b == b'B'));

    // Same viewer seeks -> old incarnation's held segment must fail before second frame.
    let seek_resp = send(
        "POST",
        format!("/hls/sessions/{alice_sid_1}/seek"),
        "alice-tok",
        r#"{"position_secs": 15.0}"#,
    )
    .await
    .unwrap();
    assert_eq!(seek_resp.status(), StatusCode::OK);
    let seek_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(seek_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let alice_sid_2 = seek_json["session_id"].as_str().unwrap().to_string();
    assert_ne!(alice_sid_2, alice_sid_1);

    let alice_frame_2 = next_hls_body_frame(&mut alice_body)
        .await
        .expect("expected error on second frame after seek");
    let err = alice_frame_2.expect_err("seek must invalidate held segment before second frame");
    let err_text = err.to_string();
    assert!(!err_text.contains("mf_alice"));
    assert!(!err_text.contains(&alice_path.to_string_lossy().to_string()));
    assert!(!err_text.contains("alice-tok"));
    drop(alice_body);

    // Independent viewer Bob continues receiving the rest of his segment cleanly.
    let mut bob_remaining = Vec::new();
    while let Some(frame) = next_hls_body_frame(&mut bob_body).await {
        bob_remaining.extend_from_slice(&frame.expect("bob stream must stay valid"));
    }
    assert_eq!(bob_remaining.len(), 128 * 1024);
    assert!(bob_remaining.iter().all(|&b| b == b'B'));
    drop(bob_body);

    // Same viewer stops -> held segment from the new session must fail before second frame.
    let alice_master_2 = send(
        "GET",
        "/Videos/mf_alice/hls/master.m3u8".into(),
        "alice-tok",
        "",
    )
    .await
    .unwrap();
    assert_eq!(alice_master_2.status(), StatusCode::OK);
    let alice_master_2_body = String::from_utf8(
        axum::body::to_bytes(alice_master_2.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(alice_master_2_body.contains("#EXTM3U"));
    assert!(alice_master_2_body.contains("seg_000.ts"));
    let alice_seg_resp_2 = send(
        "GET",
        "/Videos/mf_alice/hls/seg_000.ts".into(),
        "alice-tok",
        "",
    )
    .await
    .unwrap();
    assert_eq!(alice_seg_resp_2.status(), StatusCode::OK);
    let mut alice_body_2 = alice_seg_resp_2.into_body();
    let alice_2_frame_1 = next_hls_body_frame(&mut alice_body_2)
        .await
        .expect("expected first frame for sought session")
        .expect("first frame for sought session should succeed");
    assert_eq!(alice_2_frame_1.len(), 64 * 1024);

    let stop_resp = send(
        "POST",
        format!("/hls/sessions/{alice_sid_2}/stop"),
        "alice-tok",
        "",
    )
    .await
    .unwrap();
    assert_eq!(stop_resp.status(), StatusCode::OK);
    let stop_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(stop_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stop_json["ok"], serde_json::Value::Bool(true));
    assert_eq!(stop_json["terminated"], alice_sid_2);

    let alice_2_frame_2 = next_hls_body_frame(&mut alice_body_2)
        .await
        .expect("expected error on second frame after stop");
    assert!(alice_2_frame_2.is_err());
    drop(alice_body_2);

    hls_mgr.shutdown_all().await;
    assert!(!srv.retention_stream_hold());
}

#[cfg(unix)]
#[tokio::test]
async fn hls_master_playlist_releases_retention_hold_only_after_body_consumed() {
    let dir = tempdir().unwrap();
    let hls_base = tempdir().unwrap();

    let media_path = dir.path().join("master-hold.mkv");
    std::fs::write(&media_path, vec![b'M'; 192 * 1024]).unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_hls_media_item(&db, "c_master", "Master Hold Film", "mf_master", media_path).await;

    let hls_mgr = mock_hls_manager_for_stream(STREAM_SEGMENT_SCRIPT, 2, hls_base.path());
    let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
    let app = srv.clone().router();

    let send = |method: &str, uri: String| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-emby-token", "alice-tok")
                .body(Body::empty())
                .unwrap(),
        )
    };

    let start_resp = send("POST", "/Videos/mf_master/hls/start".into())
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let start_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(start_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(start_json["owner_uid"], "alice");
    assert_eq!(start_json["media_file_id"], "mf_master");
    assert_eq!(
        start_json["master_url"],
        "/media/Videos/mf_master/hls/master.m3u8"
    );
    assert_eq!(start_json["reused"], serde_json::Value::Bool(false));
    let sid = start_json["session_id"].as_str().unwrap().to_string();

    let master_resp = send("GET", "/Videos/mf_master/hls/master.m3u8".into())
        .await
        .unwrap();
    assert_eq!(master_resp.status(), StatusCode::OK);
    let content_length: usize = master_resp
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .expect("master playlist response must include content-length")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(srv.retention_stream_hold());

    let mut master_body = master_resp.into_body();
    let first_frame = next_hls_body_frame(&mut master_body)
        .await
        .expect("expected master playlist frame")
        .expect("master playlist frame should succeed");
    assert_eq!(first_frame.len(), content_length);
    let master_text = String::from_utf8(first_frame).unwrap();
    assert!(master_text.contains("#EXTM3U"));
    assert!(master_text.contains("seg_000.ts"));
    assert!(srv.retention_stream_hold());

    let stop_resp = send("POST", format!("/hls/sessions/{sid}/stop"))
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), StatusCode::OK);
    let stop_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(stop_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stop_json["ok"], serde_json::Value::Bool(true));
    assert_eq!(stop_json["terminated"], sid);

    hls_mgr.shutdown_all().await;
    assert!(hls_mgr.list_sessions_for_user("alice").await.is_empty());
    assert!(!hls_mgr.retention_stream_hold());
    assert!(
        srv.retention_stream_hold(),
        "held master playlist body must keep retention hold after shutdown"
    );

    assert!(
        next_hls_body_frame(&mut master_body).await.is_none(),
        "completed single-frame master playlist body must reach clean EOF"
    );
    drop(master_body);

    assert!(!srv.retention_stream_hold());
}

#[cfg(unix)]
#[tokio::test]
async fn hls_segment_stream_invalidates_second_frame_on_revoke_and_path_swap() {
    let dir = tempdir().unwrap();
    let hls_base = tempdir().unwrap();

    let rev_dir = dir.path().join("rev");
    let swap_dir = dir.path().join("swap");
    std::fs::create_dir_all(&rev_dir).unwrap();
    std::fs::create_dir_all(&swap_dir).unwrap();
    let rev_path = rev_dir.join("rev-hls.mkv");
    let swap_path = swap_dir.join("swap-hls.mkv");
    std::fs::write(&rev_path, vec![b'R'; 192 * 1024]).unwrap();
    std::fs::write(&swap_path, vec![b'S'; 192 * 1024]).unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_hls_media_item(&db, "c_rev", "Revoked HLS", "mf_rev", rev_path.clone()).await;
    seed_hls_media_item(&db, "c_swap", "Swapped HLS", "mf_swap", swap_path.clone()).await;

    let hls_mgr = mock_hls_manager_for_stream(STREAM_SEGMENT_SCRIPT, 4, hls_base.path());
    let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_allowed_media_roots(vec![dir.path().to_path_buf()]);
    let app = srv.clone().router();

    let send = |method: &str, uri: String| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-emby-token", "alice-tok")
                .body(Body::empty())
                .unwrap(),
        )
    };

    // 1. Revoke catalog grant mid-segment after first frame -> no second frame.
    assert_eq!(
        send("POST", "/Videos/mf_rev/hls/start".into())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send("GET", "/Videos/mf_rev/hls/master.m3u8".into())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let rev_resp = send("GET", "/Videos/mf_rev/hls/seg_000.ts".into())
        .await
        .unwrap();
    assert_eq!(rev_resp.status(), StatusCode::OK);
    let mut rev_body = rev_resp.into_body();
    let rev_frame_1 = next_hls_body_frame(&mut rev_body)
        .await
        .expect("expected first frame before revoke")
        .expect("first frame should succeed");
    assert_eq!(rev_frame_1.len(), 64 * 1024);

    db.with_conn(|conn| {
        conn.execute(
            "UPDATE catalog_items SET kind = 'adult' WHERE id = 'c_rev'",
            [],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let rev_frame_2 = next_hls_body_frame(&mut rev_body)
        .await
        .expect("expected error on second frame after revoke");
    let rev_err = rev_frame_2.expect_err("revocation must fail closed before second frame");
    let rev_err_text = rev_err.to_string();
    assert!(!rev_err_text.contains("mf_rev"));
    assert!(!rev_err_text.contains(&rev_path.to_string_lossy().to_string()));
    drop(rev_body);
    assert!(hls_mgr.list_sessions_for_user("alice").await.is_empty());

    // 2. Actual path swap on disk mid-segment after first frame -> no second frame.
    assert_eq!(
        send("POST", "/Videos/mf_swap/hls/start".into())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send("GET", "/Videos/mf_swap/hls/master.m3u8".into())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let swap_resp = send("GET", "/Videos/mf_swap/hls/seg_000.ts".into())
        .await
        .unwrap();
    assert_eq!(swap_resp.status(), StatusCode::OK);
    let mut swap_body = swap_resp.into_body();
    let swap_frame_1 = next_hls_body_frame(&mut swap_body)
        .await
        .expect("expected first frame before path swap")
        .expect("first frame should succeed");
    assert_eq!(swap_frame_1.len(), 64 * 1024);

    let tmp_swap = dir.path().join("swap-hls.tmp");
    std::fs::write(&tmp_swap, vec![b'X'; 192 * 1024]).unwrap();
    std::fs::rename(&tmp_swap, &swap_path).unwrap();

    let swap_frame_2 = next_hls_body_frame(&mut swap_body)
        .await
        .expect("expected error on second frame after path swap");
    let swap_err = swap_frame_2.expect_err("path swap must fail closed before second frame");
    let swap_err_text = swap_err.to_string();
    assert!(!swap_err_text.contains("mf_swap"));
    assert!(!swap_err_text.contains(&swap_path.to_string_lossy().to_string()));
    drop(swap_body);
    assert!(hls_mgr.list_sessions_for_user("alice").await.is_empty());

    hls_mgr.shutdown_all().await;
    assert!(!srv.retention_stream_hold());
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|st| st.success())
}

#[cfg(unix)]
fn find_pid_for_session(pid_log: &Path, session_id: &str) -> u32 {
    let raw = std::fs::read_to_string(pid_log).expect("expected pid log file");
    raw.lines()
        .find_map(|line| {
            let (pid_str, sid) = line.split_once(' ')?;
            (sid.trim() == session_id)
                .then(|| pid_str.trim().parse::<u32>().ok())
                .flatten()
        })
        .expect("expected recorded child PID for session")
}

#[cfg(unix)]
#[tokio::test]
async fn revalidate_active_feed_sessions_revokes_paused_feed_releases_capacity_and_preserves_other_sessions(
) {
    let media_root = tempdir().unwrap();
    let feed_root_allowed = tempdir().unwrap();
    let feed_root_revoked = tempdir().unwrap();
    let hls_base = tempdir().unwrap();
    let pid_dir = tempdir().unwrap();
    let pid_log = pid_dir.path().join("pids.log");

    let movie_1_path = media_root.path().join("movie-1.mkv");
    let movie_2_path = media_root.path().join("movie-2.mkv");
    let feed_kept_path = feed_root_allowed.path().join("feed-kept.ts");
    let feed_revoked_path = feed_root_revoked.path().join("feed-revoked.ts");
    std::fs::write(&movie_1_path, vec![b'M'; 192 * 1024]).unwrap();
    std::fs::write(&movie_2_path, vec![b'N'; 192 * 1024]).unwrap();
    std::fs::write(&feed_kept_path, vec![b'K'; 192 * 1024]).unwrap();
    std::fs::write(&feed_revoked_path, vec![b'F'; 192 * 1024]).unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_hls_media_item(&db, "c_m1", "Movie 1", "mf_m1", movie_1_path).await;
    seed_hls_media_item(&db, "c_m2", "Movie 2", "mf_m2", movie_2_path).await;
    seed_hls_media_item_with_kind(
        &db,
        MediaKind::ChannelFeed,
        "c_feed_kept",
        "Kept Feed",
        "mf_feed_kept",
        feed_kept_path,
    )
    .await;
    seed_hls_media_item_with_kind(
        &db,
        MediaKind::ChannelFeed,
        "c_feed_revoked",
        "Revoked Feed",
        "mf_feed_revoked",
        feed_revoked_path,
    )
    .await;

    let script = format!(
        "out=''; prev=''; input=''; \
        for arg in \"$@\"; do \
          if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
          prev=\"$arg\"; out=\"$arg\"; \
        done; \
        [ \"$input\" = /dev/fd/0 ] || exit 4; \
        printf '%s %s\\n' \"$$\" \"$(basename \"$(dirname \"$out\")\")\" >> \"{}\"; \
        seg=\"$(dirname \"$out\")/seg_000.ts\"; \
        cat \"$input\" > \"$seg\"; \
        printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
        exec sleep 60",
        pid_log.display()
    );
    let hls_mgr = mock_hls_manager_for_stream(&script, 3, hls_base.path());

    let feed_roots_state = Arc::new(std::sync::RwLock::new(Some(vec![
        feed_root_allowed.path().to_path_buf(),
        feed_root_revoked.path().to_path_buf(),
    ])));
    let policy_state = Arc::clone(&feed_roots_state);

    let srv = MediaServerEngine::new(
        MediaServerConfig {
            record_playback_history: true,
            ..Default::default()
        },
        db.clone(),
    )
    .with_hls_manager(hls_mgr.clone())
    .with_user_token("alice", "alice-tok")
    .with_user_token("bob", "bob-tok")
    .with_allowed_media_roots(vec![media_root.path().to_path_buf()])
    .with_feed_access(move || policy_state.read().unwrap().clone());
    let app = srv.clone().router();

    let send = |method: &str, uri: String, token: &str| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-emby-token", token)
                .body(Body::empty())
                .unwrap(),
        )
    };

    // Start 3 sessions to fill capacity: revoked feed, kept feed, and unrelated movie.
    let rev_start = send(
        "POST",
        "/Videos/mf_feed_revoked/hls/start".into(),
        "alice-tok",
    )
    .await
    .unwrap();
    assert_eq!(rev_start.status(), StatusCode::OK);
    let rev_sid = serde_json::from_slice::<serde_json::Value>(
        &axum::body::to_bytes(rev_start.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let kept_start = send("POST", "/Videos/mf_feed_kept/hls/start".into(), "alice-tok")
        .await
        .unwrap();
    assert_eq!(kept_start.status(), StatusCode::OK);
    let kept_sid = serde_json::from_slice::<serde_json::Value>(
        &axum::body::to_bytes(kept_start.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let m1_start = send("POST", "/Videos/mf_m1/hls/start".into(), "bob-tok")
        .await
        .unwrap();
    assert_eq!(m1_start.status(), StatusCode::OK);
    let m1_sid = serde_json::from_slice::<serde_json::Value>(
        &axum::body::to_bytes(m1_start.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Simulate player fetching initial playlist/segment and then pausing (no next fetch).
    assert_eq!(
        send(
            "GET",
            "/Videos/mf_feed_revoked/hls/master.m3u8".into(),
            "alice-tok"
        )
        .await
        .unwrap()
        .status(),
        StatusCode::OK
    );
    let rev_seg = send(
        "GET",
        "/Videos/mf_feed_revoked/hls/seg_000.ts".into(),
        "alice-tok",
    )
    .await
    .unwrap();
    assert_eq!(rev_seg.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(rev_seg.into_body(), 512 * 1024)
        .await
        .unwrap();

    assert_eq!(
        send(
            "GET",
            "/Videos/mf_feed_kept/hls/master.m3u8".into(),
            "alice-tok"
        )
        .await
        .unwrap()
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        send("GET", "/Videos/mf_m1/hls/master.m3u8".into(), "bob-tok")
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let rev_pid = find_pid_for_session(&pid_log, &rev_sid);
    let kept_pid = find_pid_for_session(&pid_log, &kept_sid);
    let m1_pid = find_pid_for_session(&pid_log, &m1_sid);
    assert!(pid_is_alive(rev_pid));
    assert!(pid_is_alive(kept_pid));
    assert!(pid_is_alive(m1_pid));

    // Capacity is full (3/3): starting another session is rejected.
    assert_eq!(
        send("POST", "/Videos/mf_m2/hls/start".into(), "bob-tok")
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    // Narrow feed roots (drop lock before calling revalidate_active_feed_sessions).
    {
        let mut g = feed_roots_state.write().unwrap();
        *g = Some(vec![feed_root_allowed.path().to_path_buf()]);
    }
    srv.revalidate_active_feed_sessions().await;

    // Revoked feed child is killed and its session/capacity is released.
    assert!(!pid_is_alive(rev_pid));
    assert_eq!(hls_mgr.active_count().await, 2);

    // Kept feed session and unrelated non-feed movie session remain alive and untouched.
    assert!(pid_is_alive(kept_pid));
    assert!(pid_is_alive(m1_pid));
    let alice_sessions = hls_mgr.list_sessions_for_user("alice").await;
    assert_eq!(alice_sessions.len(), 1);
    assert_eq!(alice_sessions[0].session_id, kept_sid);
    let bob_sessions = hls_mgr.list_sessions_for_user("bob").await;
    assert_eq!(bob_sessions.len(), 1);
    assert_eq!(bob_sessions[0].session_id, m1_sid);
    assert_eq!(
        send("GET", "/Videos/mf_m1/hls/seg_000.ts".into(), "bob-tok")
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Freed slot allows starting a new unrelated session.
    assert_eq!(
        send("POST", "/Videos/mf_m2/hls/start".into(), "bob-tok")
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Revoked feed refuses new start, playlist, and segment fetches.
    assert_eq!(
        send(
            "POST",
            "/Videos/mf_feed_revoked/hls/start".into(),
            "alice-tok"
        )
        .await
        .unwrap()
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            "GET",
            "/Videos/mf_feed_revoked/hls/master.m3u8".into(),
            "alice-tok"
        )
        .await
        .unwrap()
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            "GET",
            "/Videos/mf_feed_revoked/hls/seg_000.ts".into(),
            "alice-tok"
        )
        .await
        .unwrap()
        .status(),
        StatusCode::FORBIDDEN
    );

    // Revocation must not record watch completion.
    assert!(db
        .list_watch_events("c_feed_revoked")
        .await
        .unwrap()
        .is_empty());

    hls_mgr.shutdown_all().await;
    assert!(!srv.retention_stream_hold());
}

#[cfg(unix)]
#[tokio::test]
async fn revalidate_active_feed_sessions_releases_admission_slot_on_paused_feed_and_allows_regrant()
{
    use monarr_kernel::memory::{ContainerMemoryBudget, MIB};

    let ctrl =
        SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(1024 * MIB)));
    let feed_root = tempdir().unwrap();
    let hls_base = tempdir().unwrap();
    let pid_dir = tempdir().unwrap();
    let pid_log = pid_dir.path().join("pids.log");

    let feed_path = feed_root.path().join("live-feed.ts");
    std::fs::write(&feed_path, vec![b'L'; 192 * 1024]).unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_hls_media_item_with_kind(
        &db,
        MediaKind::ChannelFeed,
        "c_live",
        "Live Feed",
        "mf_live",
        feed_path,
    )
    .await;

    let script = format!(
        "out=''; prev=''; input=''; \
        for arg in \"$@\"; do \
          if [ \"$prev\" = -i ]; then input=\"$arg\"; fi; \
          prev=\"$arg\"; out=\"$arg\"; \
        done; \
        [ \"$input\" = /dev/fd/0 ] || exit 4; \
        printf '%s %s\\n' \"$$\" \"$(basename \"$(dirname \"$out\")\")\" >> \"{}\"; \
        seg=\"$(dirname \"$out\")/seg_000.ts\"; \
        cat \"$input\" > \"$seg\"; \
        printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_000.ts\\n' > \"$out\"; \
        exec sleep 60",
        pid_log.display()
    );
    let hls_mgr = Arc::new(
        HlsSessionManager::with_command_and_base_dir(
            "sh",
            vec!["-c".to_string(), script],
            2,
            DEFAULT_HLS_IDLE_TIMEOUT,
            hls_base.path(),
        )
        .with_admission(ctrl.clone()),
    );

    let feed_roots_state = Arc::new(std::sync::RwLock::new(Some(vec![feed_root
        .path()
        .to_path_buf()])));
    let policy_state = Arc::clone(&feed_roots_state);

    let srv = MediaServerEngine::new_with_admission(MediaServerConfig::default(), db, ctrl.clone())
        .with_hls_manager(hls_mgr.clone())
        .with_user_token("alice", "alice-tok")
        .with_feed_access(move || policy_state.read().unwrap().clone());
    let app = srv.clone().router();

    let send = |method: &str, uri: String| {
        app.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("x-emby-token", "alice-tok")
                .body(Body::empty())
                .unwrap(),
        )
    };

    let start_resp = send("POST", "/Videos/mf_live/hls/start".into())
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let sid = serde_json::from_slice::<serde_json::Value>(
        &axum::body::to_bytes(start_resp.into_body(), 16 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(
        send("GET", "/Videos/mf_live/hls/master.m3u8".into())
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let pid = find_pid_for_session(&pid_log, &sid);
    assert!(pid_is_alive(pid));
    assert_eq!(ctrl.snapshot().ffmpeg_available, 0);
    assert!(srv.retention_stream_hold());

    // Disable feed access policy (drop lock) and revalidate paused session.
    {
        let mut g = feed_roots_state.write().unwrap();
        *g = None;
    }
    srv.revalidate_active_feed_sessions().await;

    assert!(!pid_is_alive(pid));
    assert_eq!(ctrl.snapshot().ffmpeg_available, 1);
    assert!(!srv.retention_stream_hold());
    assert_eq!(
        send("POST", "/Videos/mf_live/hls/start".into())
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Re-granting feed access allows starting a new session cleanly.
    {
        let mut g = feed_roots_state.write().unwrap();
        *g = Some(vec![feed_root.path().to_path_buf()]);
    }
    let restart_resp = send("POST", "/Videos/mf_live/hls/start".into())
        .await
        .unwrap();
    assert_eq!(restart_resp.status(), StatusCode::OK);
    assert_eq!(ctrl.snapshot().ffmpeg_available, 0);

    hls_mgr.shutdown_all().await;
    assert_eq!(ctrl.snapshot().ffmpeg_available, 1);
    assert!(!srv.retention_stream_hold());
}
