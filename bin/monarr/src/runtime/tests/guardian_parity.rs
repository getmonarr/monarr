//! Run Guardian's three entry points against one runtime, backend and file set.
use super::*;
use reqwest::{Client, StatusCode};
use std::path::Path;
use tokio::sync::Mutex;

struct PruneClient<'a> {
    client: &'a Client,
    base: &'a str,
}

impl PruneClient<'_> {
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth("alice-secret")
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn web(&self, args: Value) -> reqwest::Response {
        self.post("/api/v1/guardian/prune", args).await
    }

    async fn mcp(&self, args: Value, expect_error: bool) -> Value {
        let response = self
            .post(
                "/mcp",
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": "monarr_guardian_prune", "arguments": args }
                }),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["result"]["isError"], expect_error, "{body}");
        body["result"]["structuredContent"].clone()
    }

    /// Both previews must evaluate only the requested transfer with the same policy.
    /// Build apply requests from each channel's separate principal-bound receipt.
    async fn review(&self, hash: &str) -> (Value, Value) {
        let args = json!({ "hashes": [hash], "policy": "safe_hardlink" });
        let web: Value = self.web(args.clone()).await.json().await.unwrap();
        let mcp = self.mcp(args, false).await;
        for preview in [&web, &mcp] {
            assert_eq!(preview["dry_run"], true, "{preview}");
            assert_eq!(preview["safe_to_remove"], true, "{preview}");
            assert_eq!(preview["pruned"], json!([hash]), "{preview}");
            assert_eq!(preview["items"][0]["action"], "would_prune");
        }
        let mut apply = json!({
            "info_hashes": [hash], "dry_run": false, "delete_policy": "safe_hardlink"
        });
        let confirm = self.mcp(apply.clone(), false).await;
        assert_eq!(confirm["confirmation_required"], true);
        assert_eq!(confirm["prune_preview"]["pruned"], web["pruned"]);
        assert_eq!(confirm["policy_digest"], web["policy_digest"]);
        assert_ne!(confirm["review_digest"], web["review_digest"]);
        let mut web_apply = apply.clone();
        for field in ["review_digest", "policy_digest"] {
            web_apply[field] = web[field].clone();
            apply[field] = confirm[field].clone();
        }
        apply["confirm_token"] = confirm["confirm_token"].clone();
        (web_apply, apply)
    }
}

async fn scheduled(rt: &MonarrRuntime) -> monarr_guardian::GuardianPruneResult {
    rt.guardian
        .prune_with_auth(
            monarr_core::RemovalApplyAuth::AutomatedPolicy {
                scheduler_owner: "guardian_scheduler".into(),
                policy_digest: None,
            },
            None,
        )
        .await
        .unwrap()
}

#[cfg(feature = "mediaserver")]
async fn open_playback(rt: &MonarrRuntime, api: &PruneClient<'_>) -> reqwest::Response {
    let root = rt.config.read().await.storage.media_roots[0].clone();
    let movie = root.join("stream.mp4");
    // Keep a sparse response open behind socket backpressure until the client drops it.
    let file = std::fs::File::create(&movie).unwrap();
    file.set_len(64 * 1024 * 1024).unwrap();
    let entry = monarr_db::MediaFileEntry::discovered("stream", movie, &file.metadata().unwrap());
    let now = chrono::Utc::now();
    rt.db
        .upsert_catalog_item(&monarr_core::CatalogItem {
            id: "stream".into(),
            kind: MediaKind::Movie,
            title: "Playback".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root,
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    rt.db.insert_media_file(&entry).await.unwrap();
    let response = api
        .client
        .get(format!("{}/media/Videos/{}/stream", api.base, entry.id))
        .bearer_auth("alice-secret")
        .header("Range", "bytes=0-")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert!(rt.mediaserver.retention_stream_hold());
    response
}

pub(super) async fn compare_prune(
    rt: &MonarrRuntime,
    client: &Client,
    base: &str,
    downloads: &Path,
    transfers: &Mutex<Vec<TransferInfo>>,
    removed: &Mutex<Vec<(String, DeletePolicy)>>,
) {
    let api = PruneClient { client, base };
    let mut cfg = rt.guardian.config();
    cfg.auto_prune = true;
    cfg.dry_run = false;
    cfg.unregistered_grace_secs = 0;
    rt.guardian.update_config(cfg);
    // Omission from an interactive call must not inherit live timer defaults.
    for (route, tool) in [
        (
            "/api/v1/guardian/automation/run",
            "monarr_guardian_run_automation",
        ),
        ("/api/v1/hygiene/execute", "monarr_cleanuperr_execute"),
    ] {
        let web: Value = api.post(route, json!({})).await.json().await.unwrap();
        assert_eq!(web["dry_run"], true, "{web}");
        let mcp: Value = api
            .post(
                "/mcp",
                json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call",
                    "params": {"name":tool, "arguments":{}}
                }),
            )
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(mcp["result"]["structuredContent"]["dry_run"], true, "{mcp}");
    }
    let initial = removed.lock().await.len();
    let hashes = ["1".repeat(40), "2".repeat(40), "3".repeat(40)];
    let bytes = b"parity-payload";
    let path = |h: &str| downloads.join(format!("{h}.mkv"));
    for hash in &hashes {
        std::fs::write(path(hash), bytes).unwrap();
        let at = chrono::Utc::now() - chrono::Duration::hours(96);
        transfers.lock().await.push(TransferInfo {
            id: hash.clone(),
            info_hash: hash.clone(),
            instance_id: "qbit-web".into(),
            name: format!("Release.{hash}"),
            backend: TransferBackendKind::Qbittorrent,
            state: monarr_core::TransferState::Seeding,
            is_private: false,
            save_path: downloads.into(),
            total_bytes: bytes.len() as u64,
            downloaded_bytes: bytes.len() as u64,
            progress: 1.0,
            tracker_domain: Some(format!("{hash}.test")),
            tracker_status: Some("Unregistered torrent".into()),
            has_tracker_error: Some(true),
            ratio: 2.0,
            seed_time_secs: 96 * 3600,
            added_at: at,
            completed_at: Some(at),
            files: vec![monarr_core::TransferFile {
                path: path(hash),
                size_bytes: bytes.len() as u64,
                verified_bytes: bytes.len() as u64,
                progress: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        });
    }

    // Neither API may silently omit or narrow an explicit, malformed selection.
    let [first, second, third] = &hashes;
    for args in [
        json!({"info_hashes":[]}),
        json!({"hashes":[]}),
        json!({"info_hashes":null}),
        json!({"info_hashes":first}),
        json!({"info_hashes":[first, false]}),
        json!({"info_hashes":[first, "  "]}),
        json!({"info_hashes":[first], "hashes":[second]}),
        json!({"info_hashes":[first], "delete_policy":"unknown"}),
    ] {
        assert!(api.web(args.clone()).await.status().is_client_error());
        api.mcp(args, true).await;
    }

    // An unregistered tracker cannot establish peer coverage, even if a
    // stale count is high. Check both preview channels and the live scheduler.
    let args = json!({"hashes": [first], "policy": "safe_hardlink"});
    let web: Value = api.web(args.clone()).await.json().await.unwrap();
    let mcp = api.mcp(args, false).await;
    for held in [web, mcp] {
        assert_eq!(held["safe_to_remove"], false);
        assert_eq!(held["pruned"], json!([]));
        assert!(held["skipped"]
            .to_string()
            .contains("Tracker confirmation unavailable"));
    }
    assert!(scheduled(rt).await.pruned.is_empty());
    assert_eq!(removed.lock().await.len(), initial);
    for row in transfers.lock().await.iter_mut() {
        if hashes.contains(&row.info_hash) {
            assert_eq!(std::fs::read(path(&row.info_hash)).unwrap(), bytes);
            row.tracker_domain = Some(format!("healthy.{}.test", row.info_hash));
            row.tracker_status = None;
            row.has_tracker_error = Some(false);
        }
    }

    // Revoke authority after both reviews. The scheduler checks the live gate too.
    let (web, mcp) = api.review(first).await;
    rt.config.write().await.general.lock_runtime_mutations = true;
    assert_eq!(api.web(web).await.status(), StatusCode::FORBIDDEN);
    api.mcp(mcp, true).await;
    let held = scheduled(rt).await;
    assert!(held.pruned.is_empty());
    assert!(held
        .skipped
        .iter()
        .any(|reason| reason.contains("held_writer_fence")));
    rt.config.write().await.general.lock_runtime_mutations = false;

    // After preview a cutover can acquire the writer lock. All three
    // channels must then refuse the effect, even with a valid receipt.
    let (web, mcp) = api.review(first).await;
    let cutover = rt
        .try_acquire_transition_write_gate("test_cutover")
        .unwrap();
    assert!(api.web(web).await.status().is_client_error());
    api.mcp(mcp, true).await;
    let held = scheduled(rt).await;
    assert!(held.pruned.is_empty());
    assert!(held
        .skipped
        .iter()
        .any(|reason| reason.contains("transition cutover")));
    assert_eq!(removed.lock().await.len(), initial);
    drop(cutover);

    // A reader appearing after preview protects the same payload on all routes.
    let (web, mcp) = api.review(first).await;
    #[cfg(feature = "mediaserver")]
    let playback = open_playback(rt, &api).await;
    #[cfg(not(feature = "mediaserver"))]
    let saved_check = rt.guardian.active_reader_check();
    #[cfg(not(feature = "mediaserver"))]
    rt.guardian
        .set_active_reader_check(Some(Arc::new(|_| true)));
    let query = json!({"info_hashes":[first]});
    let blocked_web: Value = api.web(query.clone()).await.json().await.unwrap();
    let blocked_mcp = api.mcp(query, false).await;
    for preview in [blocked_web, blocked_mcp] {
        assert_eq!(preview["safe_to_remove"], false, "{preview}");
        assert_eq!(preview["pruned"], json!([]));
    }
    api.mcp(json!({"info_hashes":[first], "dry_run":false}), true)
        .await;
    assert!(api.web(web).await.status().is_client_error());
    api.mcp(mcp, true).await;
    let held = scheduled(rt).await;
    assert!(held.pruned.is_empty());
    assert_eq!(held.skipped.len(), hashes.len());
    #[cfg(feature = "mediaserver")]
    {
        drop(playback);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while rt.mediaserver.retention_stream_hold() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    #[cfg(not(feature = "mediaserver"))]
    rt.guardian.set_active_reader_check(saved_check);
    // Configured Plex must be observable, including after a module stop.
    #[cfg(feature = "plex")]
    {
        let mut plex_cfg = rt.config.read().await.clone();
        plex_cfg.plex.enabled = true;
        rt.config.write().await.plex.enabled = true;
        rt.plex.update_config(&plex_cfg);
        assert!(rt.plex.retention_stream_hold());
        assert!(scheduled(rt).await.pruned.is_empty());
        rt.registry
            .set_enabled(ModuleId::Plex, false)
            .await
            .unwrap();
        assert!(scheduled(rt).await.pruned.is_empty());
        rt.config.write().await.plex.enabled = false;
        rt.plex.update_config(&rt.config.read().await.clone());
    }
    assert_eq!(removed.lock().await.len(), initial);
    for hash in &hashes {
        assert_eq!(std::fs::read(path(hash)).unwrap(), bytes);
    }

    // Cross-channel receipt reuse and a mid-session MCP permission downgrade fail.
    let (_, mcp) = api.review(first).await;
    assert_eq!(api.web(mcp.clone()).await.status(), StatusCode::CONFLICT);
    rt.config.write().await.mcp.read_only = true;
    api.mcp(mcp.clone(), true).await;
    assert_eq!(removed.lock().await.len(), initial);
    rt.config.write().await.mcp.read_only = false;
    assert_eq!(api.mcp(mcp.clone(), false).await["pruned"], json!([first]));
    api.mcp(mcp, true).await;

    let (web, _) = api.review(second).await;
    let applied: Value = api.web(web).await.json().await.unwrap();
    assert_eq!(applied["pruned"], json!([second]));
    let mut disabled = transfers.lock().await[0].clone();
    assert_eq!(scheduled(rt).await.pruned, vec![third.clone()]);
    let log = removed.lock().await;
    assert_eq!(log.len(), initial + 3);
    for (i, hash) in hashes.iter().enumerate() {
        assert_eq!(log[initial + i], (hash.clone(), DeletePolicy::TorrentOnly));
        assert!(!path(hash).exists());
    }
    drop(log);

    // Simulate a queued tick already holding an engine reference at disable.
    let fourth = "4".repeat(40);
    disabled.id = fourth.clone();
    disabled.info_hash = fourth.clone();
    disabled.files[0].path = path(&fourth);
    std::fs::write(path(&fourth), bytes).unwrap();
    transfers.lock().await.push(disabled);
    let (web, mcp) = api.review(&fourth).await;
    rt.registry
        .set_enabled(ModuleId::Guardian, false)
        .await
        .unwrap();
    assert_eq!(api.web(web).await.status(), StatusCode::SERVICE_UNAVAILABLE);
    api.mcp(mcp, true).await;
    let held = scheduled(rt).await;
    assert!(held.pruned.is_empty());
    assert!(held
        .skipped
        .iter()
        .any(|reason| reason.contains("disabled")));
    assert_eq!(removed.lock().await.len(), initial + 3);
    assert_eq!(std::fs::read(path(&fourth)).unwrap(), bytes);
}
