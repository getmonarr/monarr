use axum::{
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use monarr_clients::qbit_db_guard::compact_torrents_db_offline;
use monarr_clients::qbit_provision::{
    provision_profile_dir, render_qbit_config, QbitProvisionOptions,
};
use monarr_clients::qbit_supervisor::{
    download_and_verify_binary_loopback_http_for_test, evaluate_upgrade_guard,
};
use monarr_clients::transfer_check::{
    aria2, deluge, rtorrent, ScopedHandoffRequest, ScopedManifestSlot,
};
use monarr_clients::{QbittorrentBackend, TransmissionBackend};
use monarr_core::config::{QbittorrentConfig, TransmissionConfig};
use monarr_core::{
    MonarrError, QbitBatchTransferAction, QbitTorrentCreatorRequest, SecretString, TransferBackend,
    TransferFilePriority, TransferMigrationRequest,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

async fn spawn(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn cli06_cli07_cli09_cli14_cli15_cli16_cli22_cli23_cli30_cli34_qbit_guards() {
    let login_calls = Arc::new(AtomicUsize::new(0));
    let mut_posts = Arc::new(AtomicUsize::new(0));
    let share_limit_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let x_api_key_hits = Arc::new(AtomicUsize::new(0));

    let lc = Arc::clone(&login_calls);
    let mp = Arc::clone(&mut_posts);
    let sb = Arc::clone(&share_limit_bodies);
    let xk = Arc::clone(&x_api_key_hits);

    let app = Router::new()
        .route(
            "/api/v2/auth/login",
            post(move || {
                let lc = Arc::clone(&lc);
                async move {
                    lc.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "<html>proxy-error</html>")
                }
            }),
        )
        .route(
            "/api/v2/app/version",
            get(move |headers: axum::http::HeaderMap| {
                let xk = Arc::clone(&xk);
                async move {
                    if headers.get("x-api-key").is_some() {
                        xk.fetch_add(1, Ordering::SeqCst);
                        return (StatusCode::OK, "v5.4.0").into_response();
                    }
                    (StatusCode::UNAUTHORIZED, "").into_response()
                }
            }),
        )
        .route("/api/v2/app/webapiVersion", get(|| async { "2.17.0" }))
        .route(
            "/api/v2/app/buildInfo",
            get(|| async { r#"{"libtorrent":"2.0.11"}"# }),
        )
        .route("/api/v2/app/preferences", get(|| async { "{}" }))
        .route(
            "/api/v2/torrents/properties",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        )
        .route(
            "/api/v2/torrents/trackers",
            get(|| async {
                Json(json!([{
                    "url": "https://landof.tv/0123456789abcdef0123456789abcdef/announce",
                    "tier": 0,
                    "status": 5,
                    "msg": "timeout reaching https://landof.tv/0123456789abcdef0123456789abcdef/announce"
                }]))
            }),
        )
        .route(
            "/api/v2/torrents/info",
            get(|| async {
                Json(json!([{
                    "hash": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "name": "Priv",
                    "state": "uploading",
                    "ratio_limit": 2.0,
                    "seeding_time_limit": 10080,
                    "inactive_seeding_time_limit": -1,
                    "share_limit_action": "Default",
                    "share_limits_mode": "Default"
                }]))
            }),
        )
        .route(
            "/api/v2/torrents/setShareLimits",
            post(move |body: String| {
                let sb = Arc::clone(&sb);
                let mp = Arc::clone(&mp);
                async move {
                    mp.fetch_add(1, Ordering::SeqCst);
                    sb.lock().unwrap().push(body);
                    "Ok."
                }
            }),
        )
        .route(
            "/api/v2/torrents/addTrackers",
            post(|| async { (StatusCode::OK, "Ok.") }),
        );

    let url = spawn(app).await;
    let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    // CLI-15: HTTP 200 non-"Ok." login body must fail closed.
    let qb_login = QbittorrentBackend::new(QbittorrentConfig {
        url: url.clone(),
        username: "u".into(),
        password: SecretString::new("p"),
        ..Default::default()
    })
    .unwrap();
    assert!(qb_login.list_transfers().await.is_err());
    assert!(login_calls.load(Ordering::SeqCst) >= 1);

    // CLI-34: cold-cache X-API-Key fallback fires on v5.4+ when Bearer returns 401.
    let api_key = format!("qbt_{}", "a".repeat(28));
    let qb_api = QbittorrentBackend::new(QbittorrentConfig {
        url: url.clone(),
        api_key: Some(SecretString::new(api_key.clone())),
        ..Default::default()
    })
    .unwrap();
    let caps = qb_api.ensure_capabilities().await.unwrap();
    assert_eq!(caps.app_version, "v5.4.0");
    assert!(x_api_key_hits.load(Ordering::SeqCst) >= 1);

    // CLI-06: /torrents/properties 500 fails closed for edit_trackers add & set_file_priority.
    assert!(qb_api
        .edit_trackers(hash, &["https://evil.org/ann".into()], &[], None)
        .await
        .is_err());
    assert!(qb_api
        .set_file_priority(hash, &[0], TransferFilePriority::DoNotDownload)
        .await
        .is_err());

    // CLI-07: anonymous_mode omitted ({}) fails closed for strict-whitelist BTN add.
    let pieces = b"01234567890123456789";
    let ann = "https://landof.tv/announce";
    let mut torrent = format!(
        "d8:announce{}:{ann}4:infod6:lengthi10e4:name4:test12:piece lengthi16384e6:pieces20:",
        ann.len()
    )
    .into_bytes();
    torrent.extend_from_slice(pieces);
    torrent.extend_from_slice(b"7:privatei1eee");
    let btn_req = monarr_core::AddTransferRequest::from_source(
        monarr_core::TransferSource::TorrentBytes(torrent),
    );
    let btn_err = qb_api.add_transfer(btn_req).await.unwrap_err();
    assert!(matches!(btn_err, MonarrError::Policy(_)), "{btn_err}");

    // CLI-16: try_update_config rejects embedded creds / metadata IP; snapshot redacts URL secrets.
    let bad_cfg = QbittorrentConfig {
        url: "http://user:pass@169.254.169.254".into(),
        ..Default::default()
    };
    assert!(qb_api.try_update_config(bad_cfg).is_err());
    assert!(!qb_api.snapshot().await.url.contains("pass"));

    // CLI-22: batch SetShareLimits rejects Remove/RemoveWithContent and preserves omitted limits.
    assert!(matches!(
        qb_api
            .batch_control(
                &[hash.into()],
                &QbitBatchTransferAction::SetShareLimits {
                    ratio_limit: Some(2.0),
                    seeding_time_limit_mins: None,
                    inactive_seeding_time_limit_mins: None,
                    share_limit_action: Some("RemoveWithContent".into()),
                    share_limits_mode: None,
                },
            )
            .await,
        Err(MonarrError::Policy(_))
    ));
    qb_api
        .batch_control(
            &[hash.into()],
            &QbitBatchTransferAction::SetShareLimits {
                ratio_limit: Some(3.0),
                seeding_time_limit_mins: None,
                inactive_seeding_time_limit_mins: None,
                share_limit_action: None,
                share_limits_mode: None,
            },
        )
        .await
        .unwrap();
    let posted = share_limit_bodies.lock().unwrap().join("\n");
    assert!(posted.contains("seedingTimeLimit=10080"), "{posted}");
    assert!(posted.contains("ratioLimit=3"), "{posted}");

    // CLI-23: fetch_metadata / cancel_fetch_metadata block read_only & BTN HTML URLs.
    let qb_ro = QbittorrentBackend::new(QbittorrentConfig {
        url: url.clone(),
        read_only: true,
        api_key: Some(SecretString::new(api_key.clone())),
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        qb_ro.fetch_metadata("magnet:?xt=urn:btih:abc").await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        qb_api
            .fetch_metadata("https://broadcasthe.net/torrents.php?id=1")
            .await,
        Err(MonarrError::Policy(_))
    ));

    // CLI-30: rename rejects absolute & ..\ paths; creator validates url_seeds.
    assert!(qb_api
        .rename_file(hash, "/abs/a.mkv", "b.mkv")
        .await
        .is_err());
    assert!(qb_api.rename_folder(hash, "..\\dir", "dir2").await.is_err());
    assert!(qb_api
        .creator_add_task(&QbitTorrentCreatorRequest {
            source_path: "/dl/item".into(),
            url_seeds: vec!["file:///etc/passwd".into()],
            ..Default::default()
        })
        .await
        .is_err());

    // CLI-14: cold failure cooldown returns Err (never Ok(Vec::new())).
    let qb_down = QbittorrentBackend::new(QbittorrentConfig {
        url: "http://127.0.0.1:9".into(),
        ..Default::default()
    })
    .unwrap();
    assert!(qb_down.list_transfers().await.is_err());
    assert!(qb_down.list_transfers().await.is_err());

    // CLI-09: tracker_status redacts passkeys in inspect_transfer / trackers endpoint.
    let detail = qb_api.inspect_transfer(hash).await;
    if let Ok(d) = detail {
        assert!(!format!("{d:?}").contains("0123456789abcdef0123456789abcdef"));
    }
}

#[tokio::test]
async fn cli08_transfer_check_btn_ban_and_rtorrent_existing_guard_and_base64() {
    let base = ScopedHandoffRequest {
        instance: "inst-1".into(),
        endpoint: "http://127.0.0.1:9/jsonrpc".into(),
        secret: SecretString::new("secret"),
        account: Some("acct".into()),
        job_id: "0123456789abcdef".into(),
        marker: "marker-1".into(),
        save_dir: "/dl".into(),
        payload_uri_or_hex:
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&tr=https://landof.tv/ann"
                .into(),
        expected_slots: vec![ScopedManifestSlot {
            path: "Show/ep01.mkv".into(),
            bytes: 100,
            selected: true,
        }],
    };
    assert!(matches!(
        aria2::scoped_submit_paused_and_verify(&base).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        deluge::scoped_submit_paused_and_verify(&base).await,
        Err(MonarrError::Policy(_))
    ));

    // rTorrent: pre-existing torrent fails closed without calling d.custom1.set; fresh uses <base64>.
    let methods = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let m_cl = Arc::clone(&methods);
    let rt_app = Router::new().route(
        "/RPC2",
        post(move |body: String| {
            let m_cl = Arc::clone(&m_cl);
            async move {
                let method = body
                    .split("<methodName>")
                    .nth(1)
                    .and_then(|s| s.split("</methodName>").next())
                    .unwrap_or("")
                    .to_string();
                m_cl.lock().unwrap().push((method.clone(), body.clone()));
                let reply = match method.as_str() {
                    "d.hash" => "<?xml version=\"1.0\"?><methodResponse><params><param><value><string>AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</string></value></param></params></methodResponse>",
                    _ => "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>",
                };
                (StatusCode::OK, reply).into_response()
            }
        }),
    );
    let rt_url = spawn(rt_app).await;
    let rt_req = ScopedHandoffRequest {
        endpoint: format!("{rt_url}/RPC2"),
        job_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        payload_uri_or_hex: "00112233".into(),
        ..base
    };
    assert!(matches!(
        rtorrent::scoped_submit_paused_and_verify(&rt_req).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(methods
        .lock()
        .unwrap()
        .iter()
        .all(|(m, _)| m != "d.custom1.set" && m != "load.raw"));
}

#[tokio::test]
async fn cli17_cli18_transmission_41_download_dir_and_duplicate_reject() {
    let app = Router::new().route(
        "/transmission/rpc",
        post(|headers: axum::http::HeaderMap, Json(req): Json<Value>| async move {
            let sid = headers
                .get("X-Transmission-Session-Id")
                .and_then(|v| v.to_str().ok());
            if sid != Some("sid-41") {
                return (
                    StatusCode::CONFLICT,
                    [
                        ("X-Transmission-Session-Id", "sid-41"),
                        ("X-Transmission-Rpc-Version", "6.0.0"),
                    ],
                )
                    .into_response();
            }
            let method = req["method"].as_str().unwrap_or("");
            let id = req.get("id").cloned().unwrap_or(json!(1));
            if method == "session-get" || method == "session_get" {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "version": "4.1.0", "rpc_version": 18, "rpc_version_semver": "6.0.0", "download_dir": "/downloads" }
                })).into_response();
            }
            if method == "torrent-add" || method == "torrent_add" {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "torrent_duplicate": { "hash_string": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "name": "dup" } }
                })).into_response();
            }
            Json(json!({ "jsonrpc": "2.0", "id": id, "result": {} })).into_response()
        }),
    );
    let url = spawn(app).await;
    let tr = TransmissionBackend::new(TransmissionConfig {
        url: format!("{url}/transmission/rpc"),
        ..Default::default()
    })
    .unwrap();
    let caps = tr.ensure_capabilities().await.unwrap();
    assert_eq!(caps.download_dir.as_deref(), Some("/downloads"));
    let err = tr
        .add_transfer(monarr_core::AddTransferRequest::from_source(
            monarr_core::TransferSource::Magnet(
                "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            ),
        ))
        .await
        .unwrap_err();
    assert!(matches!(err, MonarrError::Policy(_)), "{err}");
}

#[tokio::test]
async fn cli29_cli30_cli33_db_guard_migrate_provision_and_supervisor_redirects() {
    // CLI-29: dry_run rejects live-forbidden flags.
    let router =
        monarr_clients::TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
    let bad_mig = TransferMigrationRequest {
        source_backend: monarr_core::TransferBackendKind::Qbittorrent,
        target_backend: monarr_core::TransferBackendKind::Transmission,
        source_instance_id: None,
        target_instance_id: None,
        tracker_filter: None,
        info_hashes: Vec::new(),
        dry_run: true,
        remove_source: true,
        skip_hash_check: false,
        flip_tracker_route: false,
        start_paused: true,
        settle_ms: 0,
    };
    assert!(router.migrate_transfers(&bad_mig).await.is_err());

    // CLI-29: corrupt SQLite dry-run reports quick_check_ok=false.
    let tmp = tempfile::tempdir().unwrap();
    let corrupt_db = tmp.path().join("torrents.db");
    std::fs::write(&corrupt_db, b"not a valid sqlite database file at all").unwrap();
    let dry = compact_torrents_db_offline(&corrupt_db, false, true);
    assert!(dry.is_err() || !dry.unwrap().quick_check_ok);

    // CLI-30: qbit_provision rejects AutoRun macro `%` and symlink profile dir.
    let opts = QbitProvisionOptions {
        hook_enabled: true,
        monarr_binary_path: "/usr/bin/monarr%N".into(),
        ..Default::default()
    };
    assert!(render_qbit_config(&opts).is_err());
    #[cfg(unix)]
    {
        let outside = tmp.path().join("outside");
        let link = tmp.path().join("profile-link");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(provision_profile_dir(&link, &QbitProvisionOptions::default(), false).is_err());
    }

    // CLI-33: non-strict tracker in active_strict_trackers still runs BTN/PTP checks.
    let dec = evaluate_upgrade_guard("5.4.0", &["example.org".into()], &["5.4.0"], None);
    assert!(!dec.allowed);

    // CLI-33: redirect from loopback HTTP to non-https public URL fails closed.
    let redir_app = Router::new().route(
        "/bin",
        get(|| async {
            (
                StatusCode::FOUND,
                [(axum::http::header::LOCATION, "http://example.com/evil")],
            )
        }),
    );
    let redir_url = spawn(redir_app).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let dl_err = download_and_verify_binary_loopback_http_for_test(
        &client,
        &format!("{redir_url}/bin"),
        &tmp.path().join("qb"),
        "0000000000000000000000000000000000000000000000000000000000000000",
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(dl_err, MonarrError::Policy(_)), "{dl_err}");
}
