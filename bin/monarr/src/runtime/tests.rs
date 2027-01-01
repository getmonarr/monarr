use super::*;

mod vault_client;

struct TempDirGuard(std::path::PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn test_monarr_config(dir: &std::path::Path) -> MonarrConfig {
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = dir.to_path_buf();
    cfg.general.db_path = Some(dir.join("monarr.db"));
    cfg
}

async fn build_test_runtime(dir: &std::path::Path) -> Arc<MonarrRuntime> {
    let mut cfg = test_monarr_config(dir);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    MonarrRuntime::build(cfg).await.expect("build runtime")
}

#[cfg(feature = "transcode")]
#[tokio::test]
async fn offline_transcode_rechecks_policy_after_playback_and_releases_waiters() {
    use std::time::Duration;
    let tmp = TempDirGuard::new("monarr-offline-transcode");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.transcode = true;
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg).await.unwrap();
    // The missing catalog row is a sentinel. Dry runs can reach validation
    // immediately while a live job must first wait behind active playback.
    let request = |dry_run| {
        json!({
            "id":"tdarr:missing", "media_file_id":"missing",
            "source_path":tmp.0.join("missing.mkv"), "target_codec":"hevc",
            "copy_on_write_required":true, "dry_run":dry_run, "status":"planned"
        })
    };
    let deadline = Duration::from_secs(3);
    for shutdown in [false, true] {
        let playback = rt.admission.acquire_ffmpeg().await.unwrap();
        if !shutdown {
            let dry = tokio::time::timeout(deadline, rt.cp_execute_transcode_job(request(true)))
                .await
                .unwrap();
            assert!(matches!(dry, Err(MonarrError::NotFound(_))), "{dry:?}");
        }
        let mut queued = Box::pin(rt.cp_execute_transcode_job(request(false)));
        tokio::time::timeout(deadline, async {
            while rt.admission.snapshot().heavy_waiting == 0 {
                tokio::select! {
                    result = &mut queued => panic!("transcode skipped admission: {result:?}"),
                    _ = tokio::task::yield_now() => {}
                }
            }
        })
        .await
        .unwrap();
        if shutdown {
            rt.core_cancel.cancel();
        } else {
            rt.config.write().await.general.lock_runtime_mutations = true;
            drop(playback);
        }
        let err = tokio::time::timeout(deadline, queued)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            err.to_string()
                .contains(if shutdown { "shutdown" } else { "locked" }),
            "{err}"
        );
        assert_eq!(rt.admission.snapshot().heavy_waiting, 0);
        rt.config.write().await.general.lock_runtime_mutations = false;
    }
}

#[tokio::test]
async fn ptp_secret_hot_wires_and_deletes_cleanly() {
    let tmp = TempDirGuard::new("monarr-ptp-wire");
    let rt = build_test_runtime(&tmp.0).await;

    let res1 = rt
        .secrets_set(
            "ptp.api_user",
            json!({ "value": "secret-user-1234", "verify": true }),
        )
        .await
        .expect("set ptp.api_user");
    assert_eq!(res1["verify_result"]["ok"], false);
    assert!(res1["verify_result"]["error"]
        .as_str()
        .unwrap_or("")
        .contains("Save both `ptp.api_user` and `ptp.api_key` to verify live."));
    assert!(!rt
        .indexers
        .list_status()
        .await
        .iter()
        .any(|s| s.id == "ptp-native"));

    let res2 = rt
        .secrets_set(
            "ptp.api_key",
            json!({ "value": "secret-key-567890", "verify": false }),
        )
        .await
        .expect("set ptp.api_key");
    assert_eq!(res2["wired"], true);
    let ptp = rt
        .indexers
        .list_status()
        .await
        .into_iter()
        .find(|s| s.id == "ptp-native")
        .expect("ptp-native wired");
    assert_eq!(ptp.source_app, "vault");
    assert_eq!(ptp.privacy.as_deref(), Some("private"));

    rt.secrets_delete("ptp.api_key")
        .await
        .expect("delete ptp.api_key");
    assert!(!rt
        .indexers
        .list_status()
        .await
        .iter()
        .any(|s| s.id == "ptp-native"));
}

#[tokio::test]
async fn native_indexer_crud_preserves_slots_and_never_leaks_secrets() {
    let tmp = TempDirGuard::new("monarr-native-crud");
    let rt = build_test_runtime(&tmp.0).await;

    let presets = rt.indexer_presets().await.expect("presets");
    assert!(!presets["presets"].as_array().unwrap().is_empty());
    assert!(!presets["groups"].as_array().unwrap().is_empty());

    let bad = rt
        .upsert_native_indexer(json!({
            "name": "Bad URL",
            "kind": "torznab",
            "url": "ftp://tracker.example"
        }))
        .await;
    assert!(bad.is_err());

    let secret_val = "super-secret-torznab-key-9999";
    let created = rt
        .upsert_native_indexer(json!({
            "name": "My Tracker",
            "kind": "torznab",
            "url": "https://tracker.example/api",
            "priority": 15,
            "categories": [2000, 5000],
            "credentials": {
                "api_key": secret_val
            }
        }))
        .await
        .expect("create custom torznab");
    assert_eq!(created["ok"], true);
    assert_eq!(created["id"], "my-tracker");
    assert!(!created.to_string().contains(secret_val));

    let row = rt
        .db
        .get_native_indexer("my-tracker")
        .await
        .unwrap()
        .expect("db row");
    assert_eq!(
        row.api_key_slot.as_deref(),
        Some("indexer.my-tracker.api_key")
    );

    // Edit without credentials must preserve slot ref
    let updated = rt
        .upsert_native_indexer(json!({
            "id": "my-tracker",
            "name": "My Tracker Renamed",
            "kind": "torznab",
            "url": "https://tracker.example/api",
            "priority": 5
        }))
        .await
        .expect("update without creds");
    assert_eq!(updated["indexer"]["priority"], 5);
    let row2 = rt
        .db
        .get_native_indexer("my-tracker")
        .await
        .unwrap()
        .expect("db row after edit");
    assert_eq!(
        row2.api_key_slot.as_deref(),
        Some("indexer.my-tracker.api_key")
    );

    // Reload from DB works after fresh rebuild
    let loaded = rt.load_native_indexers_from_db().await.expect("reload");
    assert_eq!(loaded, 1);

    // Delete removes DB row, runtime entry, and per-indexer secret
    let del = rt
        .delete_native_indexer("my-tracker")
        .await
        .expect("delete custom");
    assert_eq!(del["deleted"], true);
    assert!(rt
        .db
        .get_native_indexer("my-tracker")
        .await
        .unwrap()
        .is_none());
    assert!(rt
        .db
        .get_vault_secret_blob("indexer.my-tracker.api_key")
        .await
        .unwrap()
        .is_none());

    // Preset PTP uses canonical ptp.* slots and delete preserves canonical vault secrets
    let ptp_res = rt
        .upsert_native_indexer(json!({
            "preset_id": "ptp",
            "credentials": {
                "api_user": "ptp-user-1234",
                "api_key": "ptp-key-123456"
            }
        }))
        .await
        .expect("create ptp preset");
    assert_eq!(ptp_res["id"], "ptp");
    let ptp_row = rt.db.get_native_indexer("ptp").await.unwrap().unwrap();
    assert_eq!(ptp_row.api_user_slot.as_deref(), Some("ptp.api_user"));
    assert_eq!(ptp_row.api_key_slot.as_deref(), Some("ptp.api_key"));

    rt.delete_native_indexer("ptp").await.expect("delete ptp");
    assert!(rt
        .db
        .get_vault_secret_blob("ptp.api_key")
        .await
        .unwrap()
        .is_some());
}

#[cfg(all(feature = "indexers", feature = "web"))]
#[tokio::test]
async fn full_indexer_persistence_avistaz_flaresolverr_naming_patch_and_mcp_audit_e2e() {
    let tmp = TempDirGuard::new("monarr-idx-e2e");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.auth_token = Some(monarr_core::SecretString::new("e2e-web-secret"));
    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime");
    rt.toggle_module(ModuleId::Indexers, true)
        .await
        .expect("enable indexers");
    rt.toggle_module(ModuleId::MediaTv, true)
        .await
        .expect("enable media-tv");

    let free_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
        probe.local_addr().unwrap().port()
    };
    let mut web_cfg = cfg.web.clone();
    web_cfg.bind_addr = format!("127.0.0.1:{free_port}");

    let web_mod = WebServerModule::with_live_config(
        WebAppState {
            cfg: web_cfg,
            control: rt.clone(),
            mcp: None,
            events: rt.events.clone(),
        },
        None,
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
        .expect("reqwest client");
    let base = format!("http://127.0.0.1:{free_port}");
    let auth = "Bearer e2e-web-secret";

    let mut ready = false;
    for _ in 0..40 {
        if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
            if r.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(ready, "test web server did not become ready on {base}");

    // 1. POST /api/v1/indexers with credentials + seeding/FlareSolverr + preset_id
    let post_resp = client
        .post(format!("{base}/api/v1/indexers"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .json(&json!({
            "preset_id": "torznab-generic",
            "name": "Custom Tracker",
            "kind": "torznab",
            "url": "https://tracker.example.org/api",
            "priority": 18,
            "categories": [2000, 5000],
            "requests_per_minute": 24,
            "burst": 6,
            "max_queries_per_hour": 240,
            "interactive_reserve": 20,
            "seed_ratio": 2.25,
            "seed_time_mins": 2880,
            "flaresolverr_enabled": true,
            "credentials": {
                "api_key": "nested-secret-key-111"
            },
            "api_key": "top-level-ignored-key"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(post_resp.status(), reqwest::StatusCode::OK);
    let post_body: Value = post_resp.json().await.unwrap();
    assert!(!post_body.to_string().contains("nested-secret-key-111"));
    assert_eq!(post_body["indexer"]["preset_id"], "torznab-generic");
    assert_eq!(post_body["indexer"]["burst"], 6);
    assert_eq!(post_body["indexer"]["max_queries_per_hour"], 240);
    assert_eq!(post_body["indexer"]["interactive_reserve"], 20);
    assert_eq!(post_body["indexer"]["seed_ratio"], 2.25);
    assert_eq!(post_body["indexer"]["seed_time_mins"], 2880);
    assert_eq!(post_body["indexer"]["flaresolverr_enabled"], true);
    assert_eq!(post_body["indexer"]["flaresolverr_forbidden"], false);
    assert_eq!(
        post_body["indexer"]["configured_credentials"]["api_key"],
        true
    );

    let opened_key = rt
        .open_vault_secret_opt("indexer.torznab-generic.api_key")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened_key.expose_secret(), "nested-secret-key-111");

    // Top-level api_key fallback works when credentials object does not provide it.
    let legacy_resp = client
        .post(format!("{base}/api/v1/indexers"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .json(&json!({
            "id": "legacy-torznab",
            "name": "Legacy Torznab",
            "kind": "torznab",
            "url": "https://legacy.example.org/api",
            "api_key": "legacy-top-secret-222"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_resp.status(), reqwest::StatusCode::OK);
    let legacy_opened = rt
        .open_vault_secret_opt("indexer.legacy-torznab.api_key")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(legacy_opened.expose_secret(), "legacy-top-secret-222");

    // AvistaZ seals pid into Vault api_key slot without leaking raw pid in extra_json or status.
    let avz_resp = client
        .post(format!("{base}/api/v1/indexers"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .json(&json!({
            "preset_id": "avistaz",
            "credentials": {
                "api_user": "avz-user-secret",
                "passkey": "avz-pass-secret"
            },
            "extra_params": {
                "pid": "avz-pid-secret-32chars",
                "freeleech_only": "true"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(avz_resp.status(), reqwest::StatusCode::OK);
    let avz_json: Value = avz_resp.json().await.unwrap();
    assert!(!avz_json.to_string().contains("avz-pid-secret-32chars"));
    assert!(!avz_json.to_string().contains("avz-pass-secret"));
    assert_eq!(
        avz_json["indexer"]["configured_credentials"]["api_key"],
        true
    );
    assert_eq!(
        avz_json["indexer"]["configured_credentials"]["api_user"],
        true
    );
    assert_eq!(
        avz_json["indexer"]["configured_credentials"]["passkey"],
        true
    );
    let avz_row = rt.db.get_native_indexer("avistaz").await.unwrap().unwrap();
    assert!(!avz_row.extra_params.contains_key("pid"));
    assert_eq!(
        rt.open_vault_secret_opt("indexer.avistaz.api_key")
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "avz-pid-secret-32chars"
    );

    // Updating AvistaZ with redacted pid ("***") and omitted passkey preserves Vault secrets.
    let avz_edit_resp = client
        .post(format!("{base}/api/v1/indexers"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .json(&json!({
            "id": "avistaz",
            "preset_id": "avistaz",
            "name": "AvistaZ",
            "kind": "avistaz",
            "url": "https://avistaz.to",
            "priority": 12,
            "extra_params": {
                "pid": "***",
                "freeleech_only": "false"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(avz_edit_resp.status(), reqwest::StatusCode::OK);
    let avz_edit_json: Value = avz_edit_resp.json().await.unwrap();
    assert_eq!(
        avz_edit_json["indexer"]["configured_credentials"]["api_key"],
        true
    );
    assert_eq!(
        avz_edit_json["indexer"]["configured_credentials"]["passkey"],
        true
    );
    assert_eq!(
        avz_edit_json["indexer"]["extra_params"]["freeleech_only"],
        "false"
    );
    assert_eq!(
        rt.open_vault_secret_opt("indexer.avistaz.api_key")
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "avz-pid-secret-32chars"
    );
    assert_eq!(
        rt.open_vault_secret_opt("indexer.avistaz.passkey")
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "avz-pass-secret"
    );

    // 2. FlareSolverr policy rejection on BTN and PTP (403 Forbidden).
    for (pid, kind, url) in [
        ("btn", "btn_json_rpc", "https://api.broadcasthe.net/"),
        ("ptp", "ptp", "https://passthepopcorn.me"),
    ] {
        let rej = client
            .post(format!("{base}/api/v1/indexers"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "preset_id": pid,
                "kind": kind,
                "url": url,
                "flaresolverr_enabled": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            rej.status(),
            reqwest::StatusCode::FORBIDDEN,
            "expected 403 for {pid}"
        );
    }

    // 3. PATCH /api/v1/indexers/{id} persists edits + rotated Vault credential across reload.
    let patch_resp = client
        .patch(format!("{base}/api/v1/indexers/torznab-generic"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .json(&json!({
            "name": "Custom Tracker Edited",
            "priority": 7,
            "requests_per_minute": 30,
            "burst": 9,
            "max_queries_per_hour": 360,
            "interactive_reserve": 35,
            "categories": [5000, 5070],
            "seed_ratio": 3.0,
            "seed_time_mins": 4320,
            "flaresolverr_enabled": false,
            "privacy": "semi-private",
            "api_key": "rotated-secret-key-333"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), reqwest::StatusCode::OK);
    let patch_body: Value = patch_resp.json().await.unwrap();
    assert_eq!(patch_body["name"], "Custom Tracker Edited");
    assert_eq!(patch_body["burst"], 9);
    assert_eq!(patch_body["flaresolverr_enabled"], false);
    assert!(!patch_body.to_string().contains("rotated-secret-key-333"));

    let db_after_patch = rt
        .db
        .get_native_indexer("torznab-generic")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(db_after_patch.name, "Custom Tracker Edited");
    assert_eq!(db_after_patch.priority, 7);
    assert_eq!(db_after_patch.requests_per_minute, 30);
    assert_eq!(db_after_patch.burst, 9);
    assert_eq!(db_after_patch.max_queries_per_hour, Some(360));
    assert_eq!(db_after_patch.interactive_reserve, Some(35));
    assert_eq!(db_after_patch.categories, vec![5000, 5070]);
    assert_eq!(db_after_patch.seed_ratio, Some(3.0));
    assert_eq!(db_after_patch.seed_time_mins, Some(4320));
    assert!(!db_after_patch.flaresolverr_enabled);
    assert_eq!(db_after_patch.privacy, "semi-private");
    assert_eq!(
        rt.open_vault_secret_opt("indexer.torznab-generic.api_key")
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "rotated-secret-key-333"
    );

    // Simulate restart hydration from DB onto IndexerHub.
    assert!(rt.indexers.remove_runtime_indexer("torznab-generic").await);
    rt.load_native_indexers_from_db().await.unwrap();
    let reloaded = rt
        .indexers
        .list_status()
        .await
        .into_iter()
        .find(|s| s.id == "torznab-generic")
        .unwrap();
    assert_eq!(reloaded.name, "Custom Tracker Edited");
    assert_eq!(reloaded.preset_id.as_deref(), Some("torznab-generic"));
    assert_eq!(reloaded.burst, 9);
    assert_eq!(reloaded.seed_ratio, Some(3.0));
    assert_eq!(reloaded.seed_time_mins, Some(4320));
    assert!(!reloaded.flaresolverr_enabled);
    assert!(reloaded.configured_credentials.api_key);

    // 4. PATCH /api/v1/naming/tv returns 200 (not 405).
    let naming_patch = client
        .patch(format!("{base}/api/v1/naming/tv"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .json(&json!({ "renameEpisodes": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(naming_patch.status(), reqwest::StatusCode::OK);

    // 5. GET /api/v1/mcp/audit enforces 401 unauth and 200 authed with SQLite rows.
    rt.db
        .record_mcp_audit("monarr_status", "read", true, false, "ok", "test row")
        .await
        .unwrap();
    let audit_unauth = client
        .get(format!("{base}/api/v1/mcp/audit"))
        .send()
        .await
        .unwrap();
    assert_eq!(audit_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    let audit_auth = client
        .get(format!("{base}/api/v1/mcp/audit?limit=10"))
        .header(reqwest::header::AUTHORIZATION, auth)
        .send()
        .await
        .unwrap();
    assert_eq!(audit_auth.status(), reqwest::StatusCode::OK);
    let audit_json: Value = audit_auth.json().await.unwrap();
    assert_eq!(audit_json["items"][0]["tool"], "monarr_status");

    // 6. POST /api/v1/indexers and PATCH /api/v1/indexers/{id} reject SSRF/invalid URLs with 4xx (not 502) and persist nothing.
    for (bad_id, bad_url, expected_status) in [
        (
            "ssrf-meta",
            "http://169.254.169.254/latest/meta-data",
            reqwest::StatusCode::FORBIDDEN,
        ),
        (
            "ssrf-v6-meta",
            "http://[::ffff:169.254.169.254]/",
            reqwest::StatusCode::FORBIDDEN,
        ),
        (
            "bad-port0",
            "http://127.0.0.1:0/",
            reqwest::StatusCode::BAD_REQUEST,
        ),
        (
            "bad-empty-host",
            "http://",
            reqwest::StatusCode::BAD_REQUEST,
        ),
    ] {
        let post_bad = client
            .post(format!("{base}/api/v1/indexers"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({
                "id": bad_id,
                "name": format!("Bad {bad_id}"),
                "kind": "torznab",
                "url": bad_url,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            post_bad.status(),
            expected_status,
            "POST /api/v1/indexers must reject {bad_url} with {expected_status}"
        );
        assert!(
            rt.db.get_native_indexer(bad_id).await.unwrap().is_none(),
            "rejected POST must not persist {bad_id} to SQLite"
        );
        assert!(
            rt.indexers
                .list_status()
                .await
                .into_iter()
                .all(|s| s.id != bad_id),
            "rejected POST must not register {bad_id} in IndexerHub"
        );

        let patch_bad = client
            .patch(format!("{base}/api/v1/indexers/torznab-generic"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .json(&json!({ "url": bad_url }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            patch_bad.status(),
            expected_status,
            "PATCH /api/v1/indexers/torznab-generic must reject {bad_url} with {expected_status}"
        );
        let unchanged = rt
            .db
            .get_native_indexer("torznab-generic")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.url, "https://tracker.example.org/api");
    }

    cancel.cancel();
    let _ = srv.await;
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn onboarding_status_reports_full_stack_readiness() {
    let tmp = TempDirGuard::new("monarr-onboard");
    let rt = build_test_runtime(&tmp.0).await;

    let missing = tmp.0.join("unmounted");
    {
        let mut cfg = rt.config.write().await;
        cfg.storage.media_roots = vec![tmp.0.clone()];
        cfg.storage.download_roots = vec![missing.clone()];
    }
    let initial = rt.onboarding_status().await.expect("onboarding_status");
    assert_eq!(
        initial["folders"]["media"],
        json!({"configured":1,"readable":1})
    );
    assert_eq!(
        initial["folders"]["downloads"],
        json!({"configured":1,"readable":0})
    );
    assert!(!missing.exists());
    assert_eq!(initial["vault"]["ready"], false);
    assert_eq!(initial["metadata"]["ready"], false);
    assert_eq!(initial["indexers"]["ready"], false);
    assert_eq!(initial["plex"]["ready"], false);
    assert_eq!(initial["readiness"]["core_total_count"], 5);
    assert_eq!(initial["readiness"]["optional_total_count"], 3);
    assert_eq!(initial["readiness"]["core_done_count"], 0);
    assert_eq!(initial["readiness"]["core_ready"], false);
    assert!(initial.get("email").is_some());
    assert!(initial.get("irc").is_some());
    assert!(initial.get("irc_bridge").is_some());
    assert!(initial.get("assistant").is_some());
    assert!(initial.get("safety").is_some());

    rt.secrets_set(
        "media.tmdb_api_key",
        json!({ "value": "tmdb-test-key-123456" }),
    )
    .await
    .unwrap();
    rt.secrets_set("ptp.api_user", json!({ "value": "user-123456" }))
        .await
        .unwrap();
    rt.secrets_set("ptp.api_key", json!({ "value": "key-123456789" }))
        .await
        .unwrap();

    let updated = rt.onboarding_status().await.expect("onboarding_status");
    assert_eq!(updated["vault"]["ready"], true);
    assert_eq!(updated["metadata"]["ready"], true);
    assert_eq!(updated["indexers"]["ready"], true);
    assert_eq!(updated["indexers"]["ptp_native"], true);
    assert_eq!(updated["readiness"]["vault_ready"], true);
    assert_eq!(updated["readiness"]["metadata_ready"], true);
    assert_eq!(updated["readiness"]["indexers_ready"], true);
    assert_eq!(updated["readiness"]["core_done_count"], 3);
}

#[tokio::test]
async fn metadata_refresh_allows_cache_only_under_lock_and_blocks_sidecar_write() {
    let tmp = TempDirGuard::new("monarr-meta-lock");
    let rt = build_test_runtime(&tmp.0).await;

    {
        let mut cfg = rt.config.write().await;
        cfg.general.lock_runtime_mutations = true;
        cfg.media.artwork_sidecar_write = false;
    }
    let cache_only = rt
        .metadata_refresh(json!({ "missing_only": true, "force": false, "limit": 5 }))
        .await
        .expect("cache-only backfill succeeds while lock_runtime_mutations = true");
    assert_eq!(cache_only["processed"], 0);

    {
        let mut cfg = rt.config.write().await;
        cfg.media.artwork_sidecar_write = true;
    }
    let err = rt
        .metadata_refresh(json!({ "missing_only": true, "force": false, "limit": 5 }))
        .await
        .expect_err("sidecar write must enforce lock_runtime_mutations");
    assert!(matches!(err, MonarrError::Policy(_)));
}

#[tokio::test]
async fn secrets_visibility_persists_and_secrets_test_validates() {
    let tmp = TempDirGuard::new("monarr-secrets-vis-test");
    let rt = build_test_runtime(&tmp.0).await;

    let initial = rt.secrets_list().await.expect("initial secrets_list");
    assert_eq!(initial["hidden_slots"], json!([]));
    assert_eq!(initial["shown_slots"], json!([]));

    let h1 = rt
        .secrets_visibility_set(json!({ "action": "hide", "id": "hdbits" }))
        .await
        .expect("hide hdbits");
    assert_eq!(h1["ok"], true);
    assert_eq!(h1["hidden_slots"], json!(["hdbits"]));
    assert_eq!(h1["shown_slots"], json!([]));

    let h2 = rt
        .secrets_visibility_set(json!({ "action": "hide", "id": "bhd" }))
        .await
        .expect("hide bhd");
    assert_eq!(h2["hidden_slots"], json!(["bhd", "hdbits"]));

    let listed = rt.secrets_list().await.expect("listed after hide");
    assert_eq!(listed["hidden_slots"], json!(["bhd", "hdbits"]));
    let onb = rt.onboarding_status().await.expect("onboarding_status");
    assert_eq!(onb["vault"]["hidden_slots"], json!(["bhd", "hdbits"]));

    let s1 = rt
        .secrets_visibility_set(json!({ "action": "show", "id": "hdbits" }))
        .await
        .expect("show hdbits");
    assert_eq!(s1["hidden_slots"], json!(["bhd"]));
    assert_eq!(s1["shown_slots"], json!(["hdbits"]));

    let h3 = rt
        .secrets_visibility_set(json!({ "action": "hide", "id": "hdbits" }))
        .await
        .expect("re-hide hdbits");
    assert_eq!(h3["hidden_slots"], json!(["bhd", "hdbits"]));
    assert_eq!(h3["shown_slots"], json!([]));

    let reset = rt
        .secrets_visibility_set(json!({ "action": "reset" }))
        .await
        .expect("reset visibility");
    assert_eq!(reset["hidden_slots"], json!([]));

    let invalid = rt.secrets_test("bad key!").await;
    assert!(invalid.is_err());

    let missing_ptp = rt
        .secrets_test("ptp.api_key")
        .await
        .expect("secrets_test ptp");
    assert_eq!(missing_ptp["ok"], false);
    assert!(missing_ptp["error"]
        .as_str()
        .unwrap_or("")
        .contains("Save both `ptp.api_user` and `ptp.api_key` to verify live."));
}

#[tokio::test]
async fn shadow_lock_enforces_domain_isolation_on_tags_and_add_library_item() {
    let tmp = TempDirGuard::new("monarr-shadow-radarr-tags");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = true;
    cfg.general.allow_tv_mutations_in_shadow = false;
    cfg.general.allow_movie_mutations_in_shadow = false;
    let movies_root = tmp.0.join("movies");
    let tv_root = tmp.0.join("tv");
    std::fs::create_dir_all(&movies_root).expect("create movies root");
    std::fs::create_dir_all(&tv_root).expect("create tv root");
    cfg.storage.media_roots = vec![movies_root.clone(), tv_root.clone()];
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    // When movie shadow mutations are disabled, both radarr and sonarr tag creation fail closed.
    let err_radarr = rt.arr_compat_tag_create("radarr", "hdr").await.unwrap_err();
    assert!(
        matches!(err_radarr, MonarrError::Policy(_)),
        "got {err_radarr:?}"
    );

    // Enable movie shadow mutations while keeping TV locked.
    {
        let mut w = rt.config.write().await;
        w.general.allow_movie_mutations_in_shadow = true;
    }
    let radarr_tag = rt
        .arr_compat_tag_create("radarr", "hdr")
        .await
        .expect("radarr tag create must succeed when movie shadow mutations are allowed");
    assert_eq!(radarr_tag["label"], "hdr");

    let err_sonarr = rt
        .arr_compat_tag_create("sonarr", "anime")
        .await
        .unwrap_err();
    assert!(
        matches!(err_sonarr, MonarrError::Policy(_)),
        "sonarr tag create must stay locked while tv shadow mutations are disabled: {err_sonarr:?}"
    );

    let movie_item = rt
        .add_library_item(json!({
            "kind": "movie",
            "title": "Shadow Canary Movie",
            "year": 2025,
            "monitored": true,
            "root_path": movies_root
        }))
        .await
        .expect("adding movie must respect allow_movie_mutations_in_shadow");
    assert_eq!(movie_item.kind, MediaKind::Movie);

    let err_tv = rt
        .add_library_item(json!({
            "kind": "tv",
            "title": "Locked Series",
            "monitored": true,
            "root_path": tv_root
        }))
        .await
        .unwrap_err();
    assert!(matches!(err_tv, MonarrError::Policy(_)), "got {err_tv:?}");
}

#[tokio::test]
async fn email_alert_gate_suppresses_repeats_flaps_and_restart_spam() {
    let db = Database::open_in_memory().expect("in-memory db");
    let t0 = chrono::Utc::now();
    let ev_down = monarr_core::MonarrEvent::IndexerHealthChanged {
        indexer_id: "ptp-native".into(),
        healthy: false,
        reason: Some("HTTP 400 Bad Request: Malformed Api Credentials".into()),
        at: t0,
    };
    let ev_up = monarr_core::MonarrEvent::IndexerHealthChanged {
        indexer_id: "ptp-native".into(),
        healthy: true,
        reason: None,
        at: t0,
    };

    let mut gate = EmailAlertGate::load_from_db(&db).await;
    assert!(gate.should_send(&ev_down, t0), "first outage alerts once");
    assert!(
        !gate.should_send(&ev_down, t0 + chrono::Duration::minutes(15)),
        "repeat outage suppressed"
    );

    // Flapping back up and down inside the 6h cooldown must not re-email.
    assert!(!gate.should_send(&ev_up, t0 + chrono::Duration::minutes(20)));
    assert!(
        !gate.should_send(&ev_down, t0 + chrono::Duration::minutes(30)),
        "flapping inside cooldown suppressed"
    );
    gate.persist_to_db(&db, t0).await;

    // Simulate container restart while ptp-native is already unhealthy in DB:
    // must NOT send another alert on restart.
    db.record_indexer_result(
        "ptp-native",
        false,
        Some("HTTP 400 Bad Request: Malformed Api Credentials".into()),
        None,
    )
    .await
    .expect("record indexer failure");
    let mut reloaded = EmailAlertGate::load_from_db(&db).await;
    assert!(
        !reloaded.should_send(&ev_down, t0 + chrono::Duration::hours(1)),
        "restarted instance must not resend alert for already-degraded indexer"
    );

    // Once recovered AND past cooldown, a genuine new outage alerts again.
    assert!(!reloaded.should_send(&ev_up, t0 + chrono::Duration::hours(7)));
    assert!(
        reloaded.should_send(&ev_down, t0 + chrono::Duration::hours(7)),
        "new outage after recovery + cooldown should alert"
    );
}

#[cfg(all(feature = "media-tv", feature = "media-movies"))]
#[tokio::test]
async fn wanted_unreleased_deduplicates_fs_vs_arr_preferring_arr() {
    let tmp = TempDirGuard::new("monarr-wanted-dedup");
    let rt = build_test_runtime(&tmp.0).await;
    let now = chrono::Utc::now();
    let future_air = now + chrono::Duration::days(14);

    // Seed overlapping fs:tv:* and sonarr:* series for the same title + episodes S03E05, S03E06.
    for (item_id, ext_id) in [
        ("fs:tv:aa0649b7709d69e8", "tvdb:415151"),
        ("sonarr:415151", "tvdb:415151"),
    ] {
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: item_id.to_string(),
                kind: MediaKind::Tv,
                title: "Percy Jackson and the Olympians".to_string(),
                year: Some(2023),
                external_id: Some(ext_id.to_string()),
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/tv"),
                status: "continuing".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        for (ep, ep_title) in [(5, "Ep Five"), (6, "Ep Six")] {
            rt.db
                .upsert_catalog_node(&monarr_core::CatalogNode {
                    id: format!("{item_id}:s03e0{ep}"),
                    catalog_item_id: item_id.to_string(),
                    parent_node_id: Some(format!("{item_id}:s03")),
                    node_kind: monarr_core::CatalogNodeKind::Episode,
                    index_number: Some(3),
                    secondary_index: Some(ep),
                    title: ep_title.to_string(),
                    monitored: true,
                    air_or_release_at: Some(future_air + chrono::Duration::days(ep as i64)),
                    status: monarr_core::NodeStatus::Missing,
                    cutoff_met: false,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();
        }
    }

    let res = rt
        .wanted_unreleased(Some(MediaKind::Tv), None)
        .await
        .unwrap();
    assert_eq!(
        res["count"], 2,
        "must deduplicate fs:tv vs sonarr: episodes"
    );
    assert_eq!(res["stage_counts"]["upcoming"], 2);
    assert_eq!(res["stage_counts"]["total"], 2);
    let items = res["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for it in items {
        assert_eq!(it["catalog_item_id"], "sonarr:415151");
    }

    // Also verify payload-level deduplication for fs:* vs radarr:* movies.
    let mut movie_payload = json!({
        "count": 2,
        "stage_counts": { "in_cinemas": 0, "upcoming": 2, "tba": 0, "total": 2 },
        "items": [
            {
                "kind": "movie",
                "catalog_item_id": "fs:movie:1234",
                "title": "The Odyssey",
                "year": 2026,
                "availability_state": "upcoming",
            },
            {
                "kind": "movie",
                "catalog_item_id": "radarr:99",
                "title": "The Odyssey",
                "year": 2026,
                "availability_state": "upcoming",
            }
        ]
    });
    deduplicate_wanted_payload(&mut movie_payload);
    assert_eq!(movie_payload["count"], 1);
    assert_eq!(movie_payload["stage_counts"]["upcoming"], 1);
    assert_eq!(movie_payload["stage_counts"]["total"], 1);
    assert_eq!(movie_payload["items"][0]["catalog_item_id"], "radarr:99");
}

#[tokio::test]
async fn discover_local_arr_reports_configured_qbittorrent_reachable() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let req = String::from_utf8_lossy(&buf);
                let resp = if req.contains("POST /api/v2/auth/login") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nOk."
                } else if req.contains("GET /api/v2/app/version") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nv5.2.3"
                } else if req.contains("GET /api/v2/app/webapiVersion") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n2.11.4"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDirGuard::new("monarr-discover-qbit");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: Some("qbit-main".to_string()),
        url: format!("http://127.0.0.1:{}", addr.port()),
        username: "admin".to_string(),
        password: SecretString::new("pass".to_string()),
        default_category: None,
        read_only: true,
        allowed_write_categories: vec![],
        audit_concurrency: 4,
        ..Default::default()
    });
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let disc = rt.discover_local_arr().await.expect("discover_local_arr");
    server.abort();

    let apps = disc["apps"].as_array().unwrap();
    for retired_id in ["sabnzbd", "nzbget", "sonarr", "radarr"] {
        assert!(
            !apps.iter().any(|a| a["id"] == retired_id),
            "retired service {retired_id} must be absent from discover_local_arr"
        );
    }
    let qbit = apps
        .iter()
        .find(|a| a["id"] == "qbittorrent")
        .expect("qbittorrent app entry");
    assert_eq!(qbit["configured"], true);
    assert_eq!(qbit["reachable"], true);
    assert_eq!(qbit["port"], addr.port());
    assert_eq!(qbit["version"], "v5.2.3");
}

#[tokio::test]
async fn discover_local_arr_omits_and_never_probes_retired_services() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sonarr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sonarr_port = sonarr_listener.local_addr().unwrap().port();
    let radarr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let radarr_port = radarr_listener.local_addr().unwrap().port();

    let probe_hits = Arc::new(AtomicUsize::new(0));
    let sonarr_hits = Arc::clone(&probe_hits);
    let sonarr_srv = tokio::spawn(async move {
        while let Ok((_sock, _)) = sonarr_listener.accept().await {
            sonarr_hits.fetch_add(1, Ordering::SeqCst);
        }
    });
    let radarr_hits = Arc::clone(&probe_hits);
    let radarr_srv = tokio::spawn(async move {
        while let Ok((_sock, _)) = radarr_listener.accept().await {
            radarr_hits.fetch_add(1, Ordering::SeqCst);
        }
    });

    let tmp = TempDirGuard::new("monarr-discover-retired");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.arr_sync = vec![
        monarr_core::config::ArrSourceConfig {
            id: "old-sonarr".to_string(),
            name: "Old Sonarr".to_string(),
            kind: monarr_core::config::ArrAppKind::Sonarr,
            url: format!("http://127.0.0.1:{sonarr_port}"),
            api_key: SecretString::new("sonarr-key".to_string()),
            enabled: true,
            sync_indexers: true,
            sync_library: true,
        },
        monarr_core::config::ArrSourceConfig {
            id: "old-radarr".to_string(),
            name: "Old Radarr".to_string(),
            kind: monarr_core::config::ArrAppKind::Radarr,
            url: format!("http://127.0.0.1:{radarr_port}"),
            api_key: SecretString::new("radarr-key".to_string()),
            enabled: true,
            sync_indexers: true,
            sync_library: true,
        },
    ];
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let disc = rt.discover_local_arr().await.expect("discover_local_arr");
    sonarr_srv.abort();
    radarr_srv.abort();
    rt.shutdown(std::time::Duration::from_secs(2)).await;

    assert_eq!(
        probe_hits.load(Ordering::SeqCst),
        0,
        "retired Sonarr/Radarr configured ports must not be probed"
    );
    let apps = disc["apps"].as_array().expect("apps array");
    for retired_id in ["sabnzbd", "nzbget", "sonarr", "radarr"] {
        assert!(
            !apps.iter().any(|a| a["id"] == retired_id),
            "retired service {retired_id} must be absent from discover_local_arr"
        );
    }
    assert_eq!(disc["configured_count"], 0);
    let recs = disc["recommended_modules"]
        .as_array()
        .expect("recommended_modules array");
    assert!(!recs.iter().any(|m| m == "media-tv" || m == "media-movies"));
}

#[tokio::test]
async fn library_artwork_enrichment_uses_ttl_cache_and_invalidates() {
    let tmp = TempDirGuard::new("monarr-enrich-cache");
    let rt = build_test_runtime(&tmp.0).await;
    let now = chrono::Utc::now();

    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "radarr:1".into(),
            kind: MediaKind::Movie,
            title: "First Movie".into(),
            year: Some(2024),
            external_id: Some("tmdb:1".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "available".into(),
            metadata_json: json!({ "poster_url": "https://image.tmdb.org/t/p/w342/a.jpg" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    let first = rt.library_artwork_enrichment().await.unwrap();
    assert!(first["items"].get("radarr:1").is_some());
    assert!(first["items"].get("radarr:2").is_none());

    // Insert a second item while cache is still warm.
    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "radarr:2".into(),
            kind: MediaKind::Movie,
            title: "Second Movie".into(),
            year: Some(2025),
            external_id: Some("tmdb:2".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "available".into(),
            metadata_json: json!({ "poster_url": "https://image.tmdb.org/t/p/w342/b.jpg" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    let cached = rt.library_artwork_enrichment().await.unwrap();
    assert!(
        cached["items"].get("radarr:2").is_none(),
        "should return cached snapshot within TTL"
    );

    rt.artwork_enrichment_cache.invalidate();
    let refreshed = rt.library_artwork_enrichment().await.unwrap();
    assert!(
        refreshed["items"].get("radarr:2").is_some(),
        "should reflect new item after invalidation"
    );
}

#[tokio::test]
async fn transfer_titles_name_only_one_clear_visible_title_with_the_library_poster() {
    let tmp = TempDirGuard::new("monarr-transfer-titles");
    let rt = build_test_runtime(&tmp.0).await;
    let now = chrono::Utc::now();
    let poster = json!({ "poster_url": "https://image.tmdb.org/t/p/w342/a.jpg" });
    for (id, kind, metadata_json) in [
        ("movie", MediaKind::Movie, poster.clone()),
        ("bare", MediaKind::Movie, json!({})),
        ("other", MediaKind::Movie, json!({})),
        ("hidden", MediaKind::Adult, poster),
    ] {
        let item = CatalogItem {
            id: id.into(),
            kind,
            title: format!("Title {id}"),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "HD".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "wanted".into(),
            metadata_json,
            created_at: now,
            updated_at: now,
        };
        // Public writes refuse a restricted title. Restored libraries can hold one.
        if kind.is_restricted() {
            rt.db
                .with_conn(move |conn| {
                    conn.execute(
                        "INSERT INTO catalog_items (id, kind, title, monitored, quality_profile,
                            root_path, status, metadata_json, created_at, updated_at)
                         VALUES (?1, 'adult', ?2, 1, 'HD', '/movies', 'wanted', ?3, ?4, ?4)",
                        [
                            item.id,
                            item.title,
                            item.metadata_json.to_string(),
                            now.to_rfc3339(),
                        ],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap();
        } else {
            rt.db.upsert_catalog_item(&item).await.unwrap();
        }
    }
    let hash = |c: char| c.to_string().repeat(40);
    for (n, (c, item)) in [
        ('a', "movie"),
        ('b', "bare"),
        ('c', "bare"),
        ('c', "other"),
        ('d', "hidden"),
    ]
    .into_iter()
    .enumerate()
    {
        let (id, hash) = (format!("binding-{n}"), hash(c));
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, node_ids_json,
                        release_title, grab_explanation_json, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, '[]', 'release', '{}', 'snatched', ?4, ?4)",
                    [id, hash, item.into(), now.to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
    }
    let titles = rt
        .transfer_titles(&['a', 'b', 'c', 'd', 'e'].map(hash))
        .await
        .unwrap();
    let library = rt.library_artwork_enrichment().await.unwrap();
    assert_eq!(
        titles[&hash('a')],
        json!({
            "title": "Title movie",
            "item_id": "movie",
            "item_kind": "movie",
            "poster_url": library["items"]["movie"]["signed_poster_url"],
        })
    );
    assert!(titles[&hash('a')]["poster_url"].is_string());
    assert_eq!(
        titles[&hash('b')],
        json!({ "title": "Title bare", "item_id": "bare", "item_kind": "movie" })
    );
    // Two titles, a restricted title and an unknown transfer all stay unnamed.
    assert_eq!(titles.len(), 2);

    // The wall names the same transfers. It never lists a restricted title, or one
    // whose only transfer could belong to something else.
    let wall = rt.transfer_library().await.unwrap();
    let names: Vec<_> = wall.titles.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(names, ["Title bare", "Title movie"]);
    let posters: Vec<_> = wall.titles.iter().map(|t| t.poster_url.is_some()).collect();
    assert_eq!(posters, [false, true]);
    assert_eq!(wall.links.len(), 2);
    assert_eq!(wall.links[&hash('a')], 1);
    assert_eq!(wall.links[&hash('b')], 0);

    // The calendar shows the same poster, unless the entry brought its own.
    let (bare, movie) = (&wall.titles[0], &wall.titles[1]);
    let hidden = rt.db.list_all_transfer_bindings().await.unwrap();
    let mut calendar = json!({ "count": 9, "items": [
        { "catalog_item_id": movie.id }, { "catalog_item_id": movie.id, "poster_url": " " },
        { "catalog_item_id": movie.id, "poster_url": "https://pictures.test/own.jpg" },
        { "catalog_item_id": bare.id }, { "title": "Not in the library" },
    ]});
    let own: Vec<_> = hidden
        .iter()
        .map(|b| b.catalog_item_id.as_str())
        .filter(|id| *id != movie.id && *id != bare.id)
        .collect();
    assert!(!own.is_empty(), "a restricted title is linked too");
    for id in &own {
        let entry = json!({ "catalog_item_id": id });
        calendar["items"].as_array_mut().unwrap().push(entry);
    }
    rt.add_calendar_posters(&mut calendar).await.unwrap();
    let shown: Vec<_> = calendar["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["poster_url"].as_str())
        .collect();
    assert_eq!(shown[0], movie.poster_url.as_deref());
    assert_eq!(shown[1], movie.poster_url.as_deref());
    assert_eq!(shown[2], Some("https://pictures.test/own.jpg"));
    assert!(shown[3..].iter().all(Option::is_none));
    assert_eq!(calendar["count"], 9);

    // The poster cannot be fetched here, so the picture is drawn with a gap and
    // tried again later. A changed address or an old picture is refused.
    let url = url::Url::parse("http://monarr.test")
        .unwrap()
        .join(&wall.sheet_url.unwrap())
        .unwrap();
    let id = url.path_segments().unwrap().next_back().unwrap();
    let id = percent_encoding_decode(id);
    let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    let exp = query["exp"].parse().unwrap();
    let sheet = |id: String, sig: String| {
        let rt = &rt;
        async move { rt.artwork_signed(&id, "poster", -1, None, exp, &sig).await }
    };
    let (bytes, kind) = sheet(id.clone(), query["sig"].clone()).await.unwrap();
    assert_eq!(kind, "image/jpeg");
    assert!(bytes.starts_with(&[0xff, 0xd8, 0xff]));
    assert!(sheet(id, "0".repeat(64)).await.is_err());
    let old = rt.artwork_store.sign_url_with_exp("poster-sheet-old", exp);
    let sig = old.rsplit("sig=").next().unwrap().to_string();
    assert!(sheet("poster-sheet-old".into(), sig).await.is_err());

    // Verify TV season-pack -> season node, single-episode -> episode node, and blocklisted flag.
    let show = CatalogItem {
        id: "tv-show".into(),
        kind: MediaKind::Tv,
        title: "Show One".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "HD".into(),
        root_path: std::path::PathBuf::from("/tv"),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    rt.db.upsert_catalog_item(&show).await.unwrap();
    for (nid, parent, kind, idx) in [
        ("tv-s1", None, monarr_core::CatalogNodeKind::Season, 1),
        (
            "tv-s1e1",
            Some("tv-s1"),
            monarr_core::CatalogNodeKind::Episode,
            1,
        ),
        (
            "tv-s1e2",
            Some("tv-s1"),
            monarr_core::CatalogNodeKind::Episode,
            2,
        ),
    ] {
        rt.db
            .upsert_catalog_node(&monarr_core::CatalogNode {
                id: nid.into(),
                catalog_item_id: "tv-show".into(),
                parent_node_id: parent.map(str::to_owned),
                node_kind: kind,
                index_number: Some(idx),
                secondary_index: None,
                title: nid.into(),
                monitored: true,
                air_or_release_at: None,
                status: monarr_core::NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
    }
    for (id, c, node_ids_json, blocklisted) in [
        ("bind-ep", 'f', r#"["tv-s1e1"]"#, 0i64),
        ("bind-pack", 'g', r#"["tv-s1e1","tv-s1e2"]"#, 1i64),
    ] {
        let h = hash(c);
        let nids = node_ids_json.to_string();
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO transfer_bindings (id, info_hash, catalog_item_id, node_ids_json,
                        release_title, grab_explanation_json, state, blocklisted, created_at, updated_at)
                     VALUES (?1, ?2, 'tv-show', ?3, 'release', '{}', 'snatched', ?4, ?5, ?5)",
                    monarr_db::rusqlite::params![id, h, nids, blocklisted, now.to_rfc3339()],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
    }
    let tv_titles = rt.transfer_titles(&['f', 'g'].map(hash)).await.unwrap();
    assert_eq!(
        tv_titles[&hash('f')],
        json!({
            "title": "Show One",
            "item_id": "tv-show",
            "item_kind": "tv",
            "search_node_id": "tv-s1e1",
            "search_node_kind": "episode",
        })
    );
    assert_eq!(
        tv_titles[&hash('g')],
        json!({
            "title": "Show One",
            "item_id": "tv-show",
            "item_kind": "tv",
            "search_node_id": "tv-s1",
            "search_node_kind": "season",
            "blocklisted": true,
        })
    );
}

fn percent_encoding_decode(raw: &str) -> String {
    raw.replace("%2D", "-")
}

fn assert_no_unsigned_artwork_urls(val: &Value) {
    match val {
        Value::String(s) => {
            if s.contains("/api/v1/artwork/") {
                assert!(
                    s.contains("sig="),
                    "unsigned /api/v1/artwork/ URL emitted: {s}"
                );
            }
        }
        Value::Array(arr) => {
            for v in arr {
                assert_no_unsigned_artwork_urls(v);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                assert_no_unsigned_artwork_urls(v);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn control_plane_new_ops_respect_lock_policy_and_artwork_signing() {
    let tmp = TempDirGuard::new("monarr-cp-new-ops");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = true;
    cfg.general.allow_tv_mutations_in_shadow = false;
    cfg.general.allow_movie_mutations_in_shadow = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let now = chrono::Utc::now();

    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "radarr:55".into(),
            kind: MediaKind::Movie,
            title: "Locked Movie".into(),
            year: Some(2024),
            external_id: Some("tmdb:55".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tmp.0.join("movies/Locked Movie"),
            status: "wanted".into(),
            metadata_json: json!({
                "tmdb_id": 55,
                "poster_url": "https://image.tmdb.org/t/p/w342/locked.jpg",
                "digital_release": now.to_rfc3339()
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "sonarr:66".into(),
            kind: MediaKind::Tv,
            title: "Locked Show".into(),
            year: Some(2024),
            external_id: Some("tvdb:66".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tmp.0.join("tv/Locked Show"),
            status: "wanted".into(),
            metadata_json: json!({ "sonarr_id": 66, "tvdb_id": 66 }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    // Locked mutations fail closed with Policy error
    assert!(matches!(
        rt.movie_update("radarr:55", Some(false), None).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.sonarr_compat_series_delete(66, true, false).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.sonarr_compat_episode_file_delete(1).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.arr_compat_tag_update("radarr", 11, "x").await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.arr_compat_tag_delete("sonarr", 11).await,
        Err(MonarrError::Policy(_))
    ));

    // F-029: calendar_events & library_artwork_enrichment never emit unsigned /api/v1/artwork/ URLs
    let enrich = rt.library_artwork_enrichment().await.unwrap();
    assert_no_unsigned_artwork_urls(&enrich);
    let cal = rt
        .calendar_events(None, None, true, Some("off"))
        .await
        .unwrap();
    assert_no_unsigned_artwork_urls(&cal);

    // Unlock mutations and verify round-trip through ControlPlane
    {
        let mut w = rt.config.write().await;
        w.general.lock_runtime_mutations = false;
        rt.media.set_mutation_policy(w.general.mutation_policy());
    }
    let m_upd = rt
        .movie_update("radarr:55", Some(false), None)
        .await
        .unwrap();
    assert_eq!(m_upd["item"]["monitored"], false);

    let tag = rt.arr_compat_tag_create("radarr", "remux").await.unwrap();
    let tid = tag["id"].as_u64().unwrap();
    assert_eq!(
        rt.arr_compat_tags("radarr")
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let tag_upd = rt
        .arr_compat_tag_update("radarr", tid, "remux-4k")
        .await
        .unwrap();
    assert_eq!(tag_upd["label"], "remux-4k");
    let tag_del = rt.arr_compat_tag_delete("radarr", tid).await.unwrap();
    assert_eq!(tag_del["deleted"], true);
    assert!(rt
        .arr_compat_tags("radarr")
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());

    let ser_del = rt
        .sonarr_compat_series_delete(66, false, true)
        .await
        .unwrap();
    assert_eq!(ser_del["deleted"], true);
    assert_eq!(ser_del["exclusion_added"], true);
}

#[tokio::test]
async fn movie_exclusions_list_emits_tmdb_id_alongside_external_id() {
    let tmp = TempDirGuard::new("monarr-exclusions-tmdb");
    let rt = build_test_runtime(&tmp.0).await;
    let now = chrono::Utc::now();

    rt.db
        .upsert_import_exclusion(&monarr_db::ImportExclusionRow {
            id: "monarr:ex:movie:950387".into(),
            kind: MediaKind::Movie,
            external_id: "950387".into(),
            title: "A Minecraft Movie".into(),
            year: Some(2025),
            created_at: now,
        })
        .await
        .unwrap();
    rt.db
        .upsert_import_exclusion(&monarr_db::ImportExclusionRow {
            id: "monarr:ex:movie:tt1234567".into(),
            kind: MediaKind::Movie,
            external_id: "tt1234567".into(),
            title: "Legacy IMDb Exclusion".into(),
            year: Some(2020),
            created_at: now,
        })
        .await
        .unwrap();

    let listed = rt.movie_exclusions_list().await.unwrap();
    let arr = listed.as_array().unwrap();
    assert_eq!(arr.len(), 2);

    let num_row = arr
        .iter()
        .find(|r| r["external_id"] == "950387")
        .expect("numeric exclusion");
    assert_eq!(num_row["tmdb_id"], json!(950387));

    let str_row = arr
        .iter()
        .find(|r| r["external_id"] == "tt1234567")
        .expect("string exclusion");
    assert_eq!(str_row["tmdb_id"], json!("tt1234567"));
}

#[tokio::test]
async fn secrets_list_falls_back_to_runtime_config_without_exposing_plaintext() {
    let tmp = TempDirGuard::new("monarr-secrets-fallback");
    let rt = build_test_runtime(&tmp.0).await;

    {
        let mut cfg = rt.config.write().await;
        cfg.media.plex_token = Some(SecretString::new("plex-fallback-secret-1234"));
        cfg.media.tmdb_api_key = Some(SecretString::new("tmdb-fallback-secret-5678"));
        cfg.media.tvdb_api_key = Some(SecretString::new("tvdb-fallback-secret-9012"));
        cfg.web.auth_token = Some(SecretString::new("web-fallback-secret-abcd"));
        cfg.mcp.auth_token = Some(SecretString::new("mcp-fallback-secret-efgh"));
        cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
            id: None,
            url: "http://127.0.0.1:8080".into(),
            username: "admin".into(),
            password: SecretString::new("qbit-fallback-secret-ijkl"),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
            ..Default::default()
        });
        cfg.racer
            .irc_networks
            .push(monarr_core::config::IrcNetworkConfig {
                nickserv_password: Some(SecretString::new("irc-fallback-secret-mnop")),
                ..Default::default()
            });
    }

    let listed = rt.secrets_list().await.unwrap();
    let dumped = listed.to_string();
    for raw in [
        "plex-fallback-secret-1234",
        "tmdb-fallback-secret-5678",
        "tvdb-fallback-secret-9012",
        "web-fallback-secret-abcd",
        "mcp-fallback-secret-efgh",
        "qbit-fallback-secret-ijkl",
        "irc-fallback-secret-mnop",
    ] {
        assert!(!dumped.contains(raw), "plaintext secret '{raw}' leaked");
    }

    let entries = listed["secrets"].as_array().unwrap();
    for (key, expected_hint) in [
        ("plex.token", "••••1234"),
        ("media.tmdb_api_key", "••••5678"),
        ("media.tvdb_api_key", "••••9012"),
        ("web.auth_token", "••••abcd"),
        ("mcp.auth_token", "••••efgh"),
        ("qbit.password", "••••ijkl"),
        ("irc.nickserv_password", "••••mnop"),
    ] {
        let entry = entries
            .iter()
            .find(|e| e["key"] == key)
            .unwrap_or_else(|| panic!("missing secret entry {key}"));
        assert_eq!(entry["configured"], true, "key {key} should be configured");
        assert_eq!(entry["hint"], expected_hint, "wrong hint for {key}");
    }
}

#[tokio::test]
async fn sign_in_token_restart_warning_reports_active_hint_after_a_restart() {
    let tmp = TempDirGuard::new("monarr-web-token-source");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.auth_token = Some(SecretString::new("configured-start-value-abcd"));
    let rt = MonarrRuntime::build(cfg).await.unwrap();
    // Simulate a Vault row from an earlier run shadowed by a configured token.
    let key = "web.auth_token";
    let (ciphertext, nonce) = rt.vault.seal(key, "stored-replacement-efgh").unwrap();
    rt.db
        .upsert_vault_secret(key, &ciphertext, &nonce, "Web token", "••••efgh")
        .await
        .unwrap();
    let result = rt.cp_secrets_list().await.unwrap();
    let row = result["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == key)
        .unwrap();
    assert_eq!(row["startup_override"], true);
    assert_eq!(row["hint"], "••••abcd");
    let text = row.to_string();
    assert!(!text.contains("configured-start-value") && !text.contains("stored-replacement"));
}

#[tokio::test]
async fn globe_snapshot_cold_start_does_not_block_on_wan_detection() {
    let tmp = TempDirGuard::new("monarr-globe-cold");
    let rt = build_test_runtime(&tmp.0).await;

    let started = std::time::Instant::now();
    let snap = rt.globe_snapshot(None, None).await.unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "globe_snapshot blocked for {:?}",
        started.elapsed()
    );
    assert!(snap.get("home").is_some());
}

#[cfg(all(feature = "policy-sync", feature = "guardian"))]
#[tokio::test]
async fn policy_bundle_and_duplicate_review_obey_runtime_writer_lock() {
    let tmp = TempDirGuard::new("monarr-policy-review");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.policy_sync = true;
    cfg.modules.guardian = true;
    cfg.general.lock_runtime_mutations = true;
    let rt = MonarrRuntime::build(cfg).await.unwrap();
    let review = rt.guardian_review_duplicates(None, 5, None).await.unwrap();
    assert_eq!(review["review_only"], true);
    assert_eq!(review["scanned_items"], 0);
    let mut request = json!({
        "source":"configarr","application":"sonarr","instance":"local","revision":"v1",
        "document":"quality_profiles: [{name: Review, qualities: [{name: WEBDL-1080p}]}]"
    });
    let preview = rt
        .import_policy_profiles(request.clone(), true)
        .await
        .unwrap();
    assert_eq!(preview["ready"], true);
    request["plan_id"] = preview["plan_id"].clone();
    assert!(rt
        .import_policy_profiles(request.clone(), false)
        .await
        .is_err());
    rt.config.write().await.general.lock_runtime_mutations = false;
    let applied = rt.import_policy_profiles(request, false).await.unwrap();
    assert_eq!(applied["applied"], 1);
    let rows = monarr_scoring::list_canonical_quality_profiles(&rt.db, Some(MediaKind::Tv))
        .await
        .unwrap();
    assert!(rows.iter().any(|row| row.name == "Review"));
}

#[tokio::test]
async fn parity_fixes_scoring_btn_torznab_and_recyclarr_config_sync() {
    let tmp = TempDirGuard::new("monarr-parity-a");
    let rt = build_test_runtime(&tmp.0).await;
    rt.toggle_module(ModuleId::PolicySync, true)
        .await
        .expect("enable policy-sync");

    // A#1: sync_policy_bundle resolves policy_sync_configs row before builtin bundle fallback.
    let cfg_id = "custom-sonarr-hd-cfg";
    monarr_scoring::upsert_policy_sync_config(
        &rt.db,
        &monarr_scoring::PolicySyncConfigRow {
            id: cfg_id.to_string(),
            name: "Custom Sonarr HD".to_string(),
            kind: MediaKind::Tv,
            enabled: true,
            source_repo: "builtin".to_string(),
            source_branch: "master".to_string(),
            delete_old_custom_formats: false,
            replace_existing_custom_formats: true,
            quality_definition_type: None,
            naming_preset_json: json!({}),
            quality_profiles_json: json!([]),
            custom_formats_json: json!([]),
            raw_yaml: None,
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .expect("upsert policy_sync_config");
    let sync_res = rt
        .sync_policy_bundle(cfg_id, Some(true))
        .await
        .expect("sync_policy_bundle on config row");
    assert_eq!(sync_res["dry_run"], json!(true));

    // A#6: canonical QP/CF/naming normalization + invalid regex rejection.
    let qp = rt
        .quality_profile_upsert(json!({
            "kind": "movie",
            "name": "TRaSH UHD",
            "trash_id": "trash-qp-uhd",
            "score_set": "uhd-bluray",
            "managed_by": "trash",
            "upgradeAllowed": true,
            "minFormatScore": 100
        }))
        .await
        .expect("canonical qp upsert");
    assert_eq!(qp["trash_id"], json!("trash-qp-uhd"));
    assert_eq!(qp["score_set"], json!("uhd-bluray"));
    assert_eq!(qp["managed_by"], json!("trash"));

    let bad_cf = rt
        .custom_format_upsert(json!({
            "kind": "movie",
            "name": "Bad Regex CF",
            "specifications": [{
                "name": "Broken",
                "implementation": "ReleaseTitleSpecification",
                "fields": { "value": "(unclosed[" }
            }]
        }))
        .await;
    assert!(bad_cf.is_err(), "invalid regex in CF must be rejected");

    let good_cf = rt
        .custom_format_upsert(json!({
            "kind": "movie",
            "name": "HDR10Plus",
            "trash_id": "cf-hdr10plus",
            "default_score": 250,
            "specifications": [{
                "name": "HDR10+",
                "implementation": "ReleaseTitleSpecification",
                "fields": { "value": "\\bHDR10(\\+|Plus)\\b" }
            }]
        }))
        .await
        .expect("canonical cf upsert");
    assert_eq!(good_cf["trash_id"], json!("cf-hdr10plus"));
    assert_eq!(good_cf["default_score"], json!(250));

    let naming = rt
        .naming_config_set(
            MediaKind::Movie,
            json!({
                "renameMovies": true,
                "movieFolderFormat": "{Movie Title} ({Release Year})"
            }),
        )
        .await
        .expect("canonical naming upsert");
    assert_eq!(naming["rename_movies"], json!(true));

    // A#5: single BtnJsonRpcClient instance shared between IndexerHub and MonarrRuntime.
    rt.secrets_set(
        "btn.api_key",
        json!({ "value": "btn-test-key-1234567890", "verify": false }),
    )
    .await
    .expect("set btn key");
    let hub_btn = rt
        .indexers
        .btn_rpc_client()
        .expect("hub btn client registered");
    let rt_btn = rt
        .btn_rpc
        .read()
        .await
        .clone()
        .expect("runtime btn client registered");
    assert!(
        Arc::ptr_eq(&hub_btn, &rt_btn),
        "wire_btn_secret must share a single BtnJsonRpcClient instance"
    );

    // A#2: Torznab caps/proxy uses empty download prefix (no double /torznab/{id}/download).
    let caps = rt
        .torznab_proxy_request(
            Some("all"),
            std::collections::BTreeMap::from([("t".to_string(), "caps".to_string())]),
        )
        .await
        .expect("torznab caps");
    assert_eq!(caps["status_code"], json!(200));
}

#[tokio::test]
async fn parity_fixes_racer_probe_feeds_worker_and_crossseed_auth() {
    let tmp = TempDirGuard::new("monarr-parity-b");
    let rt = build_test_runtime(&tmp.0).await;
    for id in [ModuleId::Racer, ModuleId::MediaFeeds, ModuleId::CrossSeed] {
        rt.toggle_module(id, true)
            .await
            .unwrap_or_else(|e| panic!("enable {} failed: {e}", id.as_str()));
    }

    // B#05 #3: racer_test_filter __probe_action_id enforces SSRF and probes local mock when allowed.
    let flt = rt
        .racer_upsert_filter(json!({
            "id": "flt-1",
            "name": "Test Filter",
            "enabled": true
        }))
        .await
        .expect("upsert filter");
    let flt_id = flt["id"].as_str().unwrap().to_string();
    let ssrf_action = rt
        .racer_upsert_action(json!({
            "filter_id": flt_id,
            "name": "Private Hook Blocked",
            "action_type": "webhook",
            "config_json": {
                "webhook_url": "http://127.0.0.1:9/hook",
                "allow_private_url": false
            }
        }))
        .await
        .expect("upsert ssrf action");
    let ssrf_id = ssrf_action["id"].as_str().unwrap();
    let ssrf_probe = rt
        .racer_test_filter(json!({ "__probe_action_id": ssrf_id }))
        .await;
    assert!(ssrf_probe.is_err(), "SSRF private IP must be blocked");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });
    let ok_action = rt
        .racer_upsert_action(json!({
            "filter_id": flt_id,
            "name": "Local Mock Hook",
            "action_type": "webhook",
            "config_json": {
                "webhook_url": format!("http://{addr}/hook"),
                "allow_private_url": true
            }
        }))
        .await
        .expect("upsert local hook action");
    let ok_id = ok_action["id"].as_str().unwrap();
    let ok_probe = rt
        .racer_test_filter(json!({ "__probe_action_id": ok_id }))
        .await
        .expect("local probe succeeds");
    assert_eq!(ok_probe["reachable"], json!(true));
    assert_eq!(ok_probe["ssrf_checked"], json!(true));

    // B#06 #1: media_feeds PostProcessHandler executes feed_mediainfo_probe job.
    let job = rt
        .postprocess_enqueue_job(json!({
            "module_id": "media_feeds",
            "job_kind": "feed_mediainfo_probe",
            "dry_run": true,
            "detail_json": { "path": "/tmp/sample.mp4" }
        }))
        .await
        .expect("enqueue media_feeds job");
    assert_eq!(job["module_id"], json!("media_feeds"));
    assert_eq!(job["job_kind"], json!("feed_mediainfo_probe"));

    // B#07 #2: crossseed_webhook checks _auth_token constant-time.
    {
        let mut cfg = rt.config.write().await;
        cfg.crossseed.webhook_secret = Some(SecretString::new("cs-secret-xyz"));
    }
    let bad_wh = rt
        .crossseed_webhook(json!({
            "_auth_token": "wrong-token",
            "payload": { "name": "Test.Release.1080p", "dryRun": true }
        }))
        .await;
    assert!(bad_wh.is_err(), "mismatched webhook token must fail");
    let good_wh = rt
        .crossseed_webhook(json!({
            "_auth_token": "cs-secret-xyz",
            "payload": { "name": "Test.Release.1080p", "dryRun": true }
        }))
        .await
        .expect("matching webhook token succeeds");
    assert!(good_wh.is_object());
}

#[tokio::test]
async fn parity_fixes_bazarr_seerr_and_kometa_originals() {
    let tmp = TempDirGuard::new("monarr-parity-c");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.storage.media_roots.push(tmp.0.join("movies"));
    cfg.plex.machine_id = Some("srv-1".to_string());
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    for id in [
        ModuleId::MediaSubtitles,
        ModuleId::Requests,
        ModuleId::Collections,
        ModuleId::Plex,
    ] {
        rt.toggle_module(id, true)
            .await
            .unwrap_or_else(|e| panic!("enable {} failed: {e}", id.as_str()));
    }

    // C#09: Bazarr item profile null/empty clear, manual upload, blacklist, delete, wanted.
    let movie_dir = tmp.0.join("movies").join("Test Movie (2024)");
    std::fs::create_dir_all(&movie_dir).unwrap();
    let video_path = movie_dir.join("Test.Movie.2024.1080p.mkv");
    std::fs::write(&video_path, b"fake-mkv-data").unwrap();
    let item = rt
        .media
        .add_item(AddCatalogRequest {
            kind: MediaKind::Movie,
            title: "Test Movie".into(),
            year: Some(2024),
            external_id: Some("tmdb:603".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: Some(tmp.0.join("movies")),
        })
        .await
        .expect("add movie");
    let mf_id = uuid::Uuid::new_v4().to_string();
    rt.db
        .insert_media_file(&monarr_db::MediaFileEntry {
            id: mf_id.clone(),
            catalog_item_id: item.id.clone(),
            path: video_path.clone(),
            size_bytes: 13,
            dev: 0,
            ino: 0,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: chrono::Utc::now(),
        })
        .await
        .expect("insert media file");

    // Clear profile with "" without FK violation.
    let cleared = rt
        .subtitles_set_item_profile(&item.id, "")
        .await
        .expect("clear subtitle profile");
    assert!(cleared["profile_id"].is_null());

    // Wanted computation via __wanted__ sentinel.
    let wanted = rt
        .subtitles_item_tracks("__wanted__")
        .await
        .expect("wanted slots");
    assert_eq!(wanted["wanted"], json!(true));
    assert!(wanted["count"].as_u64().unwrap_or(0) >= 1);

    // A block controls provider selection, while deletion requires its own action.
    let uploaded = rt
        .subtitles_download(json!({
            "action": "manual_upload",
            "media_file_id": mf_id,
            "language": "en",
            "hi": true,
            "content": "1\n00:00:01,000 --> 00:00:03,000\nHello world\n"
        }))
        .await
        .expect("manual subtitle upload");
    let track_id = uploaded["id"].as_str().unwrap().to_string();
    let saved = std::path::Path::new(uploaded["path"].as_str().unwrap());
    assert!(saved.to_string_lossy().ends_with(".en.sdh.srt"));
    assert_eq!(uploaded["hearing_impaired"], true);
    let original = std::fs::read(saved).unwrap();
    let fingerprint = hex::encode(ring::digest::digest(&ring::digest::SHA256, &original).as_ref());
    assert_eq!(uploaded["sha256"], fingerprint);
    let conflict = rt
        .subtitles_download(json!({
            "action": "manual_upload", "media_file_id": mf_id,
            "language": "en", "hearing_impaired": true,
            "content": "1\n00:00:01,000 --> 00:00:03,000\nChanged\n"
        }))
        .await
        .unwrap_err();
    assert!(matches!(conflict, MonarrError::Policy(msg) if msg.starts_with("conflict: ")));
    assert_eq!(std::fs::read(saved).unwrap(), original);

    let tracks_view = rt
        .subtitles_item_tracks(&item.id)
        .await
        .expect("tracks view");
    assert!(
        tracks_view["files"][0]["sidecar_tracks"]
            .as_array()
            .unwrap()
            .len()
            == 1
    );

    let mut track = monarr_postprocess::providers::get_subtitle_track(&rt.db, &track_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(track.sha256.as_deref(), Some(fingerprint.as_str()));
    track.provider = Some("opensubtitles".into());
    track.provider_sub_id = Some("sub-44".into());
    monarr_postprocess::providers::upsert_subtitle_track(&rt.db, &track)
        .await
        .unwrap();
    let block = |tid: &str, sub_id: &str| {
        json!({
            "action": "blacklist_track", "track_id": tid,
            "options": {
                "reason": "out of sync",
                "expected": {
                    "media_file_id": mf_id, "provider": "opensubtitles", "provider_sub_id": sub_id
                }
            },
            "media_file_id": mf_id, "provider_sub_id": "unexpected fallback"
        })
    };
    assert!(matches!(
        rt.subtitles_download(block("gone", "sub-44")).await,
        Err(MonarrError::NotFound(_))
    ));
    assert!(matches!(
        rt.subtitles_download(block(&track_id, "sub-43")).await,
        Err(MonarrError::Policy(msg)) if msg.starts_with("conflict: ")
    ));
    assert!(
        monarr_postprocess::providers::list_subtitle_blacklist_for_file(&rt.db, &mf_id)
            .await
            .unwrap()
            .is_empty()
    );
    let bl = rt
        .subtitles_download(block(&track_id, "sub-44"))
        .await
        .expect("block one automatic subtitle result");
    assert_eq!(bl["provider_sub_id"], "sub-44");
    assert_eq!(std::fs::read(saved).unwrap(), original);
    assert!(
        monarr_postprocess::providers::get_subtitle_track(&rt.db, &track_id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(bl["reason"], json!("out of sync"));
    let stale = json!({
        "media_file_id": mf_id, "provider":"opensubtitles", "provider_sub_id":"sub-44",
        "updated_at": "2000-01-01T00:00:00Z"
    });
    let delete = json!({"action":"delete_track", "track_id": track_id, "expected":stale});
    assert!(matches!(rt.subtitles_download(delete).await,
        Err(MonarrError::Policy(msg)) if msg.starts_with("conflict: ")));
    assert!(
        matches!(rt.subtitles_sync(json!({"track_id":track_id,"expected":stale})).await,
        Err(MonarrError::Policy(msg)) if msg.starts_with("conflict: "))
    );
    assert_eq!(std::fs::read(saved).unwrap(), original);
    let list = rt.subtitles_blacklist(None).await.unwrap();
    assert!(list["items"][0]["title"]
        .as_str()
        .unwrap()
        .contains("Test Movie"));
    let blocked = rt.subtitles_item_tracks(&item.id).await.unwrap();
    assert_eq!(blocked["files"][0]["download_blocks"][&track_id], bl["id"]);
    let old = json!({"action":"unblock_track", "block_id":bl["id"]});
    let again = rt
        .subtitles_download(block(&track_id, "sub-44"))
        .await
        .unwrap();
    assert_ne!(again["id"], bl["id"]);
    assert!(matches!(
        rt.subtitles_download(old).await,
        Err(MonarrError::NotFound(_))
    ));
    let undo = json!({"action":"unblock_track", "block_id":again["id"]});
    assert_eq!(
        rt.subtitles_download(undo.clone()).await.unwrap()["unblocked"],
        true
    );
    assert_eq!(std::fs::read(saved).unwrap(), original);
    let allowed = rt.subtitles_item_tracks(&item.id).await.unwrap();
    assert_eq!(allowed["files"][0]["download_blocks"], json!({}));
    let later = rt
        .subtitles_download(block(&track_id, "sub-44"))
        .await
        .unwrap();
    assert_ne!(later["id"], bl["id"]);
    assert!(matches!(
        rt.subtitles_download(undo).await,
        Err(MonarrError::NotFound(_))
    ));
    assert_eq!(
        rt.subtitles_item_tracks(&item.id).await.unwrap()["files"][0]["download_blocks"][&track_id],
        later["id"]
    );

    // C#10: Seerr decline with reason + delete_as RBAC + Plex PIN mock.
    let req_row = rt
        .submit_request(json!({
            "kind": "movie",
            "title": "Dune",
            "requested_by": "alice"
        }))
        .await
        .expect("submit request");
    let req_id = req_row["id"].as_str().unwrap().to_string();

    let denied_del = rt
        .submit_request(json!({
            "__action": "delete_as",
            "request_id": req_id,
            "actor_username": "bob",
            "is_admin": false
        }))
        .await;
    assert!(denied_del.is_err(), "bob must not delete alice's request");

    let declined = rt
        .submit_request(json!({
            "__action": "decline_with_reason",
            "request_id": req_id,
            "actor": "admin",
            "reason": "Already archived"
        }))
        .await
        .expect("decline with reason");
    assert_eq!(declined["status"], json!("declined"));
    assert_eq!(declined["declined_reason"], json!("Already archived"));

    let ok_del = rt
        .submit_request(json!({
            "__action": "delete_as",
            "request_id": req_id,
            "actor_username": "alice",
            "is_admin": false
        }))
        .await
        .expect("alice deletes own request");
    assert_eq!(ok_del["deleted"], json!(true));

    // C#10: Plex PIN authentication via mock plex.tv server.
    let plex_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plex_addr = plex_listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut sock, _)) = plex_listener.accept().await {
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&buf[..n]);
            let body = if req_str.contains("/api/v2/pins/42") {
                json!({ "id": 42, "code": "WXYZ", "authToken": "plex-tok-99" }).to_string()
            } else if req_str.contains("/api/v2/resources") {
                json!([{
                    "name": "HomePlex",
                    "clientIdentifier": "srv-1",
                    "provides": "server",
                    "owned": true,
                    "connections": []
                }])
                .to_string()
            } else {
                json!({
                    "id": 9001,
                    "username": "plexuser",
                    "email": "plexuser@example.com"
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let pin_login = rt
        .seerr_authenticate_plex_pin(
            &json!({
                "pin_id": 42,
                "code": "WXYZ",
                "plex_tv_base_url": format!("http://{plex_addr}")
            })
            .to_string(),
        )
        .await
        .expect("plex pin login");
    assert_eq!(pin_login["user"]["username"], json!("plexuser"));
    assert!(!pin_login["token"].as_str().unwrap().is_empty());

    // C#12: Kometa __fetch_original returns original poster bytes from originals_store.
    #[cfg(feature = "collections")]
    {
        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        let rel = monarr_arr::postops::kometa::overlays::OverlayOriginalsStore::sanitized_rel_path(
            &item.id,
            "image/jpeg",
        );
        rt.kometa
            .compositor()
            .originals_store()
            .write_atomic(&rel, &fake_jpeg)
            .expect("write original poster");
        let fetched = rt
            .kometa_overlay_preview(&item.id, json!({ "__fetch_original": true }))
            .await
            .expect("fetch original poster");
        assert_eq!(fetched["content_type"], json!("image/jpeg"));
        assert_eq!(fetched["bytes"], json!(fake_jpeg.len()));
    }
}

#[test]
fn sanitize_config_patch_normalizes_module_kebab_aliases() {
    let patch = json!({
        "modules": {
            "cross-seed": false,
            "media-server": true,
            "guardian": true
        },
        "web": {
            "auth_token": "should-be-stripped"
        }
    });
    let sanitized = sanitize_config_patch_for_overlay(&patch);
    let mods = sanitized
        .get("modules")
        .and_then(Value::as_object)
        .expect("modules object");
    assert_eq!(mods.get("crossseed"), Some(&json!(false)));
    assert_eq!(mods.get("mediaserver"), Some(&json!(true)));
    assert_eq!(mods.get("guardian"), Some(&json!(true)));
    assert!(!mods.contains_key("cross-seed"));
    assert!(!mods.contains_key("media-server"));
    assert!(sanitized.get("web").is_none());
}

#[cfg(feature = "media-music")]
#[tokio::test]
async fn module_toggle_survives_restart_and_preserves_other_settings() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-module-restart");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.web = false;
    cfg.modules.music_catalog = false;
    let rt = MonarrRuntime::build_for_inspection(cfg.clone()).await?;
    rt.patch_config(json!({
        "general": { "instance_name": "saved" },
        "modules": { "indexers": false }
    }))
    .await?;
    assert!(rt.toggle_module(ModuleId::MediaMusic, true).await?.enabled);
    rt.shutdown(std::time::Duration::from_secs(2)).await;
    drop(rt);

    let reopened = MonarrRuntime::build_for_inspection(cfg).await?;
    assert!(reopened.registry.is_enabled_sync(ModuleId::MediaMusic));
    assert!(!reopened.registry.is_enabled_sync(ModuleId::Indexers));
    {
        let current = reopened.config.read().await;
        assert!(current.modules.music_catalog);
        assert!(!current.modules.web);
        assert_eq!(current.general.instance_name, "saved");
    }
    let off = reopened.toggle_module(ModuleId::MediaMusic, false).await?;
    assert!(!off.enabled);
    let overlay = reopened.db.get_kv("runtime:config_overlay").await?.unwrap();
    assert_eq!(
        overlay["modules"],
        json!({"music_catalog": false, "indexers": false})
    );
    reopened.shutdown(std::time::Duration::from_secs(2)).await;
    Ok(())
}

#[tokio::test]
async fn module_toggle_rolls_back_when_save_fails() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-module-save-failed");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.indexers = false;
    cfg.modules.web = false;
    let rt = MonarrRuntime::build_for_inspection(cfg).await?;
    let before = rt.db.get_kv("runtime:config_overlay").await?;
    rt.db
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_toggle BEFORE INSERT ON kv_settings
                 WHEN new.key='runtime:config_overlay'
                 BEGIN SELECT RAISE(ABORT, 'module save denied'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    let err = rt
        .toggle_module(ModuleId::Indexers, true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("module save denied"), "{err}");
    assert!(!rt.registry.is_enabled_sync(ModuleId::Indexers));
    assert!(!rt.config.read().await.modules.indexers);
    assert_eq!(rt.db.get_kv("runtime:config_overlay").await?, before);
    rt.shutdown(std::time::Duration::from_secs(2)).await;
    Ok(())
}

#[tokio::test]
async fn phase1_runtime_status_postprocess_telemetry_and_invites_consolidations() {
    let tmp = TempDirGuard::new("monarr-phase1");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.web = false;
    cfg.modules.media_subtitles = true;
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    // Additive postprocess_available flag in GET /api/v1/status.
    let status = rt.status_json().await.expect("status_json");
    assert_eq!(status["postprocess_available"], json!(true));
    assert_eq!(status["unconfirmed_torrent_submissions"], json!(0));
    assert!(status["compat_shims"]
        .as_object()
        .unwrap()
        .values()
        .all(|v| v == false));

    // Local playback telemetry requires a tracked file belonging to the item.
    let now = chrono::Utc::now();
    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "item-1".to_string(),
            kind: MediaKind::Movie,
            title: "Phase 1 Test Movie".to_string(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: tmp.0.clone(),
            status: "released".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed catalog item");

    let movie = tmp.0.join("movie.mkv");
    std::fs::write(&movie, b"movie").unwrap();
    let file = monarr_storage::StorageEngine::inspect_file(&movie).unwrap();
    rt.db
        .insert_media_file(&monarr_db::MediaFileEntry {
            id: "file-1".into(),
            catalog_item_id: "item-1".into(),
            path: movie,
            size_bytes: file.size_bytes,
            dev: file.dev,
            ino: file.ino,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .expect("seed tracked movie file");

    // Unconditional DB-backed watch telemetry record + summary.
    let rec = rt
        .record_watch_event(json!({
            "catalog_item_id": "item-1",
            "media_file_id": "file-1",
            "profile_name": "alice",
            "position_secs": 120.0,
            "duration_secs": 120.0,
            "completed": true
        }))
        .await
        .expect("record_watch_event");
    assert_eq!(rec["catalog_item_id"], json!("item-1"));
    let summary = rt.telemetry_summary().await.expect("telemetry_summary");
    assert_eq!(summary["total_events"], json!(1));
    assert_eq!(summary["completed_plays"], json!(1));

    // Invites routed through AuthService under feature = "requests" (live on nas-mediacenter & full).
    #[cfg(feature = "requests")]
    {
        let created = rt
            .create_invite(json!({
                "created_by": "operator",
                "max_uses": 1
            }))
            .await
            .expect("create_invite");
        let code = created["code"].as_str().expect("invite code").to_string();
        let listed = rt.list_invites().await.expect("list_invites");
        assert!(listed
            .as_array()
            .expect("array")
            .iter()
            .any(|i| i["code"].as_str() == Some(code.as_str())));

        let redeemed = rt.redeem_invite(&code).await.expect("redeem_invite");
        assert_eq!(redeemed["uses"], json!(1));
        assert!(
            rt.redeem_invite(&code).await.is_err(),
            "exhausted invite must fail"
        );
    }

    // Web self-kill guard via toggle_module.
    let web_err = rt.toggle_module(ModuleId::Web, false).await.unwrap_err();
    assert!(matches!(web_err, MonarrError::Policy(_)));
}

#[tokio::test]
async fn phase2_module_counts_and_live_http_endpoints_match_profile() {
    let tmp = TempDirGuard::new("monarr-phase2");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.auth_token = Some(monarr_core::SecretString::new("p2-test-token"));
    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime");

    let modules = rt.list_modules().await;
    assert_eq!(ModuleId::ALL.len(), 27);
    assert_eq!(modules.len(), 27);
    let _compiled_count = modules.iter().filter(|m| m.compiled).count();
    #[cfg(feature = "full")]
    assert_eq!(
        _compiled_count, 27,
        "full build compiles all 27 ModuleIds including ModuleId::Swarm"
    );
    #[cfg(all(feature = "nas-mediacenter", not(feature = "full")))]
    assert_eq!(
        _compiled_count, 20,
        "nas-mediacenter build must compile exactly 20 ModuleIds including ModuleId::Swarm"
    );
    #[cfg(feature = "swarm")]
    {
        assert!(!rt.registry.is_enabled_sync(ModuleId::Swarm));
        assert!(
            !cfg.general.data_dir.join("swarm-data").exists(),
            "modules.swarm = false must leave swarm-data/ uncreated"
        );
    }

    #[cfg(feature = "web")]
    {
        let free_port = {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
            probe.local_addr().unwrap().port()
        };
        let mut web_cfg = cfg.web.clone();
        web_cfg.bind_addr = format!("127.0.0.1:{free_port}");
        let web_mod = WebServerModule::new(
            WebAppState {
                cfg: web_cfg,
                control: rt.clone(),
                mcp: None,
                events: rt.events.clone(),
            },
            None,
        );
        let cancel = CancellationToken::new();
        let cancel_srv = cancel.clone();
        let srv = tokio::spawn(async move {
            let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client");
        let base = format!("http://127.0.0.1:{free_port}");

        // Wait for server listener to become ready.
        let mut ready = false;
        for _ in 0..40 {
            if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
                if r.status().is_success() {
                    ready = true;
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(ready, "test web server did not become ready on {base}");

        // GET /api/v1/telemetry -> 200 on all profiles (unconditional core DB)
        let tel = client
            .get(format!("{base}/api/v1/telemetry"))
            .header("Authorization", "Bearer p2-test-token")
            .send()
            .await
            .expect("GET /api/v1/telemetry");
        assert_eq!(tel.status().as_u16(), 200);

        // GET /api/v1/invites -> 200 on nas-mediacenter and full (AuthService)
        #[cfg(feature = "requests")]
        {
            let inv = client
                .get(format!("{base}/api/v1/invites"))
                .header("Authorization", "Bearer p2-test-token")
                .send()
                .await
                .expect("GET /api/v1/invites");
            assert_eq!(inv.status().as_u16(), 200);
        }

        // POST /api/v1/hygiene/evaluate -> 200 on guardian-enabled builds
        #[cfg(feature = "guardian")]
        {
            let hyg = client
                .post(format!("{base}/api/v1/hygiene/evaluate"))
                .header("Authorization", "Bearer p2-test-token")
                .json(&json!({ "dry_run": true }))
                .send()
                .await
                .expect("POST /api/v1/hygiene/evaluate");
            assert_eq!(hyg.status().as_u16(), 200);
        }

        // POST /api/v1/hunt/run -> 410 Gone with Deprecation: true
        let hunt = client
            .post(format!("{base}/api/v1/hunt/run"))
            .header("Authorization", "Bearer p2-test-token")
            .json(&json!({ "execute_searches": false }))
            .send()
            .await
            .expect("POST /api/v1/hunt/run");
        assert_eq!(hunt.status().as_u16(), 410);
        assert_eq!(
            hunt.headers()
                .get("deprecation")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        cancel.cancel();
        let _ = srv.await;
    }
}

#[cfg(all(feature = "web", feature = "mcp"))]
#[tokio::test]
async fn toggle_off_rejects_api_compat_and_mcp_with_structured_503_and_toggle_on_resumes() {
    let tmp = TempDirGuard::new("monarr-p4a-gating");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.auth_token = Some(monarr_core::SecretString::new("p4a-secret-token"));
    cfg.web.enable_mcp_http = true;
    cfg.mcp.enable_http = true;
    cfg.web.enable_sonarr_compat = true;
    cfg.web.enable_radarr_compat = true;
    cfg.web.enable_torznab_proxy = true;
    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime");

    let free_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
        probe.local_addr().unwrap().port()
    };
    let mut web_cfg = cfg.web.clone();
    web_cfg.bind_addr = format!("127.0.0.1:{free_port}");

    #[cfg(feature = "mediaserver")]
    let media_router = Some(rt.mediaserver.clone().router());
    #[cfg(not(feature = "mediaserver"))]
    let media_router = None;

    let mcp_bridge: Arc<dyn monarr_kernel::McpHttpBridge> = Arc::new(
        McpServer::with_config_and_db(rt.clone(), cfg.mcp.clone(), rt.db.clone()),
    );
    let web_mod = WebServerModule::with_live_config(
        WebAppState {
            cfg: web_cfg,
            control: rt.clone(),
            mcp: Some(mcp_bridge),
            events: rt.events.clone(),
        },
        media_router,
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
        .expect("reqwest client");
    let base = format!("http://127.0.0.1:{free_port}");
    let auth = "Bearer p4a-secret-token";

    let mut ready = false;
    for _ in 0..40 {
        if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
            if r.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(ready, "test web server did not become ready on {base}");

    // Helper to assert structured 503 JSON contract.
    let assert_503_json = |resp_status: u16,
                           hdr_unavail: Option<String>,
                           hdr_state: Option<String>,
                           body: &Value,
                           expected_state: &str,
                           expected_code: &str,
                           expected_module: &str,
                           label: &str| {
        assert_eq!(resp_status, 503, "{label}: expected 503, body={body}");
        assert_eq!(
            hdr_unavail.as_deref(),
            Some("1"),
            "{label}: missing x-monarr-module-unavailable: 1"
        );
        assert_eq!(
            hdr_state.as_deref(),
            Some(expected_state),
            "{label}: wrong x-monarr-module-state"
        );
        assert_eq!(
            body.get("code").and_then(Value::as_str),
            Some(expected_code),
            "{label}: wrong json code, body={body}"
        );
        assert_eq!(
            body.get("state").and_then(Value::as_str),
            Some(expected_state),
            "{label}: wrong json state, body={body}"
        );
        assert_eq!(
            body.get("module").and_then(Value::as_str),
            Some(expected_module),
            "{label}: wrong json module, body={body}"
        );
    };

    // 1. Self-kill guards: web=false rejected with 403 via both toggle and patch_config.
    let web_toggle = client
        .post(format!("{base}/api/v1/modules/web/toggle"))
        .header("Authorization", auth)
        .json(&json!({ "enabled": false }))
        .send()
        .await
        .expect("toggle web off");
    assert_eq!(web_toggle.status().as_u16(), 403);

    let web_patch = client
        .patch(format!("{base}/api/v1/config"))
        .header("Authorization", auth)
        .json(&json!({ "modules": { "web": false } }))
        .send()
        .await
        .expect("patch web off");
    assert_eq!(web_patch.status().as_u16(), 403);
    assert!(rt.registry.is_enabled_sync(ModuleId::Web));

    // 2. Toggle off compiled domain modules and verify structured 503 across REST, *arr, Torznab, /media, and /mcp.
    let mut to_disable = vec![
        ModuleId::Horizon,
        ModuleId::Guardian,
        ModuleId::Indexers,
        ModuleId::MediaTv,
        ModuleId::MediaMovies,
        ModuleId::Racer,
        ModuleId::Retention,
        ModuleId::CrossSeed,
        ModuleId::Requests,
        ModuleId::BtExternal,
        ModuleId::Mcp,
    ];
    if rt.registry.is_compiled_sync(ModuleId::Usenet) {
        to_disable.push(ModuleId::Usenet);
    }
    if rt.registry.is_compiled_sync(ModuleId::MediaServer) {
        to_disable.push(ModuleId::MediaServer);
    }

    for id in &to_disable {
        let r = client
            .post(format!("{base}/api/v1/modules/{}/toggle", id.as_str()))
            .header("Authorization", auth)
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap_or_else(|e| panic!("toggle {} off failed: {e}", id.as_str()));
        assert_eq!(
            r.status().as_u16(),
            200,
            "toggle {} off should succeed",
            id.as_str()
        );
    }

    // REST API + *arr compat + /qbit routes -> 503 disabled
    let disabled_json_checks: &[(&str, &str)] = &[
        ("/api/v1/horizon/status", "horizon"),
        ("/api/v1/guardian/audit", "guardian"),
        ("/api/v1/indexers", "indexers"),
        ("/api/v1/racer/status", "racer"),
        ("/api/v1/retention/rules", "retention"),
        ("/api/v1/crossseed/status", "cross-seed"),
        ("/api/v1/requests", "requests"),
        ("/api/v1/library?kind=tv", "media-tv"),
        ("/api/v1/library?kind=movie", "media-movies"),
        ("/prowlarr/api/v1/indexer", "indexers"),
        ("/sonarr/api/v3/series", "media-tv"),
        ("/radarr/api/v3/movie", "media-movies"),
        ("/api/v1/qbit/instances", "bt-external"),
    ];
    for (path, expected_mod) in disabled_json_checks {
        let r = client
            .get(format!("{base}{path}"))
            .header("Authorization", auth)
            .header("X-Api-Key", "p4a-secret-token")
            .send()
            .await
            .unwrap_or_else(|e| panic!("GET {path} failed: {e}"));
        let status = r.status().as_u16();
        let h_unavail = r
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let h_state = r
            .headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body: Value = r.json().await.expect("json body");
        assert_503_json(
            status,
            h_unavail,
            h_state,
            &body,
            "disabled",
            "module_disabled",
            expected_mod,
            path,
        );
    }

    // Torznab XML 503 <error code="203" .../>
    let tz = client
        .get(format!(
            "{base}/torznab/all/api?t=caps&apikey=p4a-secret-token"
        ))
        .send()
        .await
        .expect("GET /torznab/all/api");
    assert_eq!(tz.status().as_u16(), 503);
    assert_eq!(
        tz.headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        tz.headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok()),
        Some("disabled")
    );
    assert!(tz
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .contains("application/xml"));
    let tz_xml = tz.text().await.expect("torznab xml body");
    assert!(
        tz_xml.contains("<error code=\"203\""),
        "expected Torznab XML error code 203, got: {tz_xml}"
    );

    // /media/* -> 503 disabled (full) or not_compiled (nas-mediacenter)
    let media_resp = client
        .get(format!("{base}/media/System/Info/Public"))
        .header("Authorization", auth)
        .send()
        .await
        .expect("GET /media/System/Info/Public");
    let media_status = media_resp.status().as_u16();
    let media_h_unavail = media_resp
        .headers()
        .get("x-monarr-module-unavailable")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let media_h_state = media_resp
        .headers()
        .get("x-monarr-module-state")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let media_body: Value = media_resp.json().await.expect("media json body");
    if rt.registry.is_compiled_sync(ModuleId::MediaServer) {
        assert_503_json(
            media_status,
            media_h_unavail,
            media_h_state,
            &media_body,
            "disabled",
            "module_disabled",
            "media-server",
            "/media/System/Info/Public",
        );
    } else {
        assert_503_json(
            media_status,
            media_h_unavail,
            media_h_state,
            &media_body,
            "not_compiled",
            "module_not_compiled",
            "media-server",
            "/media/System/Info/Public",
        );
    }

    // POST /mcp: unauth still 401; authed while MCP disabled -> 503 + JSON-RPC -32010
    let mcp_unauth = client
        .post(format!("{base}/mcp"))
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
        .send()
        .await
        .expect("unauth POST /mcp");
    assert_eq!(mcp_unauth.status().as_u16(), 401);

    let mcp_dis = client
        .post(format!("{base}/mcp"))
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#)
        .send()
        .await
        .expect("disabled POST /mcp");
    assert_eq!(mcp_dis.status().as_u16(), 503);
    assert_eq!(
        mcp_dis
            .headers()
            .get("x-monarr-module-unavailable")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        mcp_dis
            .headers()
            .get("x-monarr-module-state")
            .and_then(|v| v.to_str().ok()),
        Some("disabled")
    );
    let mcp_dis_body: Value = mcp_dis.json().await.expect("mcp disabled json");
    assert_eq!(mcp_dis_body["id"], json!(7));
    assert_eq!(mcp_dis_body["error"]["code"], json!(-32010));
    assert_eq!(
        mcp_dis_body["error"]["data"]["code"],
        json!("module_disabled")
    );
    assert_eq!(mcp_dis_body["error"]["data"]["module"], json!("mcp"));
    assert_eq!(mcp_dis_body["error"]["data"]["state"], json!("disabled"));

    // Re-enable MCP while horizon is still disabled -> MCP tools/call returns structuredContent
    let mcp_on = client
        .post(format!("{base}/api/v1/modules/mcp/toggle"))
        .header("Authorization", auth)
        .json(&json!({ "enabled": true }))
        .send()
        .await
        .expect("toggle mcp on");
    assert_eq!(mcp_on.status().as_u16(), 200);

    let mcp_tool_dis = client
        .post(format!("{base}/mcp"))
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "monarr_horizon_status", "arguments": {} }
        }))
        .send()
        .await
        .expect("POST /mcp tools/call horizon");
    assert_eq!(mcp_tool_dis.status().as_u16(), 200);
    let mcp_tool_body: Value = mcp_tool_dis.json().await.expect("mcp tool json");
    assert_eq!(mcp_tool_body["result"]["isError"], json!(true));
    assert_eq!(
        mcp_tool_body["result"]["structuredContent"]["code"],
        json!("module_disabled")
    );
    assert_eq!(
        mcp_tool_body["result"]["structuredContent"]["module"],
        json!("horizon")
    );
    assert_eq!(
        mcp_tool_body["result"]["structuredContent"]["state"],
        json!("disabled")
    );

    // 3. nas-mediacenter not_compiled checks (REST, MCP tool, and patch_config rejection)
    #[cfg(all(feature = "nas-mediacenter", not(feature = "full")))]
    {
        let bt_gone = client
            .get(format!("{base}/api/v1/transfers/bt-telemetry"))
            .header("Authorization", auth)
            .send()
            .await
            .expect("GET /api/v1/transfers/bt-telemetry");
        assert_eq!(bt_gone.status().as_u16(), 410);

        let mcp_nc = client
            .post(format!("{base}/mcp"))
            .header("Authorization", auth)
            .header("Content-Type", "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": { "name": "monarr_mediaserver_status", "arguments": {} }
            }))
            .send()
            .await
            .expect("POST /mcp tools/call mediaserver");
        let mcp_nc_body: Value = mcp_nc.json().await.expect("mcp nc json");
        assert_eq!(mcp_nc_body["result"]["isError"], json!(true));
        assert_eq!(
            mcp_nc_body["result"]["structuredContent"]["code"],
            json!("module_not_compiled")
        );
        assert_eq!(
            mcp_nc_body["result"]["structuredContent"]["module"],
            json!("media-server")
        );
        assert_eq!(
            mcp_nc_body["result"]["structuredContent"]["state"],
            json!("not_compiled")
        );

        // Attempting to enable an uncompiled module via patch_config fails with 503.
        let patch_nc = client
            .patch(format!("{base}/api/v1/config"))
            .header("Authorization", auth)
            .json(&json!({ "modules": { "media-server": true } }))
            .send()
            .await
            .expect("patch uncompiled module");
        assert_eq!(patch_nc.status().as_u16(), 503);
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaServer));
    }

    // 4. Intentionally Open endpoints stay 200 while optional modules (incl. requests) are disabled,
    // and web_telemetry_middleware recorded 0 site errors from all 503 module-unavailable responses.
    for open_path in [
        "/healthz",
        "/api/v1/status",
        "/api/v1/modules",
        "/api/v1/auth/me",
        "/api/v1/invites",
        "/api/v1/secrets",
        "/api/v1/telemetry",
        "/api/v1/email/status",
        "/api/v1/globe/status",
    ] {
        let r = client
            .get(format!("{base}{open_path}"))
            .header("Authorization", auth)
            .send()
            .await
            .unwrap_or_else(|e| panic!("GET {open_path} failed: {e}"));
        assert_eq!(
            r.status().as_u16(),
            200,
            "open endpoint {open_path} must remain 200 while optional modules are disabled"
        );
    }

    let web_tel: Value = client
        .get(format!("{base}/api/v1/web/telemetry"))
        .header("Authorization", auth)
        .send()
        .await
        .expect("GET /api/v1/web/telemetry")
        .json()
        .await
        .expect("web telemetry json");
    let server_5xx = web_tel
        .get("http_5xx_total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let active_errors = web_tel
        .get("active_errors")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    assert_eq!(
        server_5xx, 0,
        "module-unavailable 503s must not trip http_5xx_total: {web_tel}"
    );
    assert_eq!(
        active_errors, 0,
        "module-unavailable 503s must not record auto-triage site errors: {web_tel}"
    );

    // 5. patch_config syncs module toggles (including kebab-case aliases like "cross-seed") into registry.
    let patch_re = client
        .patch(format!("{base}/api/v1/config"))
        .header("Authorization", auth)
        .json(&json!({ "modules": { "horizon": true, "cross-seed": true } }))
        .send()
        .await
        .expect("patch re-enable horizon & cross-seed");
    assert_eq!(patch_re.status().as_u16(), 200);
    assert!(rt.registry.is_enabled_sync(ModuleId::Horizon));
    assert!(rt.registry.is_enabled_sync(ModuleId::CrossSeed));

    // 6. Toggle remaining modules back on and verify REST, *arr, Torznab, and MCP resume cleanly.
    for id in &to_disable {
        if matches!(id, ModuleId::Horizon | ModuleId::CrossSeed | ModuleId::Mcp) {
            continue;
        }
        let r = client
            .post(format!("{base}/api/v1/modules/{}/toggle", id.as_str()))
            .header("Authorization", auth)
            .json(&json!({ "enabled": true }))
            .send()
            .await
            .unwrap_or_else(|e| panic!("toggle {} on failed: {e}", id.as_str()));
        assert_eq!(r.status().as_u16(), 200);
    }

    for resumed_path in [
        "/api/v1/horizon/status",
        "/api/v1/crossseed/status",
        "/api/v1/guardian/audit",
        "/api/v1/indexers",
        "/api/v1/racer/status",
        "/api/v1/retention/rules",
        "/api/v1/requests",
        "/prowlarr/api/v1/indexer",
        "/sonarr/api/v3/series",
        "/radarr/api/v3/movie",
        "/api/v1/qbit/instances",
        "/torznab/all/api?t=caps&apikey=p4a-secret-token",
    ] {
        let r = client
            .get(format!("{base}{resumed_path}"))
            .header("Authorization", auth)
            .header("X-Api-Key", "p4a-secret-token")
            .send()
            .await
            .unwrap_or_else(|e| panic!("resumed GET {resumed_path} failed: {e}"));
        assert_eq!(
            r.status().as_u16(),
            200,
            "resumed endpoint {resumed_path} must return 200 after toggle-on"
        );
    }

    if rt.registry.is_compiled_sync(ModuleId::MediaServer) {
        let media_ok = client
            .get(format!("{base}/media/System/Info/Public"))
            .header("Authorization", auth)
            .send()
            .await
            .expect("resumed GET /media/System/Info/Public");
        assert_eq!(media_ok.status().as_u16(), 200);
    }

    let mcp_ok = client
        .post(format!("{base}/mcp"))
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .json(&json!({ "jsonrpc": "2.0", "id": 10, "method": "ping" }))
        .send()
        .await
        .expect("resumed POST /mcp");
    assert_eq!(mcp_ok.status().as_u16(), 200);

    let mcp_hor_ok = client
        .post(format!("{base}/mcp"))
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "monarr_horizon_status", "arguments": {} }
        }))
        .send()
        .await
        .expect("resumed POST /mcp horizon tool");
    assert_eq!(mcp_hor_ok.status().as_u16(), 200);
    let mcp_hor_body: Value = mcp_hor_ok.json().await.expect("mcp hor ok json");
    assert_eq!(mcp_hor_body["result"]["isError"], json!(false));

    cancel.cancel();
    let _ = srv.await;
}

#[tokio::test]
async fn graceful_shutdown_drains_core_tasks_and_truncates_wal_without_shm() {
    let tmp = TempDirGuard::new("monarr-p4c-shutdown");
    let free_port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind free port");
        probe.local_addr().unwrap().port()
    };
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.bind_addr = format!("127.0.0.1:{free_port}");
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.globe.home_lat = Some(40.7128);
    cfg.globe.home_lon = Some(-74.0060);
    cfg.modules.racer = false;
    cfg.modules.retention = true;

    let rt = MonarrRuntime::build_for_serve(cfg)
        .await
        .expect("build runtime");
    rt.registry.start_enabled().await;

    // 1. Core non-module background tasks are captured and tracked for graceful drain.
    let initial_core_count = rt.core_tasks.lock().await.len();
    assert!(
        initial_core_count >= 4,
        "expected core background tasks captured in MonarrRuntime.core_tasks, found {initial_core_count}"
    );

    let sentinel_drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let cancel = rt.core_cancel.child_token();
        let flag = Arc::clone(&sentinel_drained);
        let h = tokio::spawn(async move {
            cancel.cancelled().await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        rt.register_core_task("shutdown_sentinel", h).await;
    }

    // 2. Supervised Racer lifecycle activates/deactivates RacerNetworkSupervisor strictly with module state.
    #[cfg(feature = "racer")]
    {
        assert!(
            !rt.racer_supervisor.is_active(),
            "racer_supervisor must stay inactive while ModuleId::Racer is disabled"
        );
        rt.toggle_module(ModuleId::Racer, true)
            .await
            .expect("enable racer");
        let mut became_active = false;
        for _ in 0..40 {
            if rt.racer_supervisor.is_active() {
                became_active = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        assert!(
            became_active,
            "racer_supervisor must activate inside RacerEngine::run when enabled"
        );
        rt.toggle_module(ModuleId::Racer, false)
            .await
            .expect("disable racer");
        assert!(
            !rt.racer_supervisor.is_active(),
            "racer_supervisor must deactivate cleanly when ModuleId::Racer is disabled"
        );
    }

    // 3. TransferRouter predicate + strict-whitelist BTN fail-closed when BtExternal is disabled.
    #[cfg(feature = "bt-external")]
    {
        rt.toggle_module(ModuleId::BtExternal, false)
            .await
            .expect("disable bt-external");
        let mut btn_req = monarr_core::AddTransferRequest::from_source(
            monarr_core::TransferSource::Magnet(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https%3A%2F%2Flandof.tv%2Fannounce".to_string(),
            ),
        );
        btn_req.category = Some("tv".to_string());
        btn_req.paused = true;
        btn_req.tracker_hint = Some("broadcasthe.net".to_string());
        let btn_res = monarr_core::TransferBackend::add_transfer(&rt.transfers, btn_req).await;
        assert!(
            matches!(
                btn_res,
                Err(MonarrError::ModuleDisabled(ModuleId::BtExternal))
            ),
            "disabling bt-external must fail closed with ModuleDisabled(BtExternal) for BTN: {btn_res:?}"
        );
    }

    // 4. AuthService::prune_expired_sessions removes expired sessions while preserving live ones.
    #[cfg(feature = "requests")]
    {
        let now = chrono::Utc::now();
        let now_s = now.to_rfc3339();
        let expired_s = (now - chrono::Duration::hours(2)).to_rfc3339();
        let future_s = (now + chrono::Duration::hours(24)).to_rfc3339();
        rt.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO users (id, username, role, auth_provider, enabled, created_at, updated_at)
                     VALUES ('u-prune-1', 'prune-user', 'admin', 'local', 1, ?1, ?1)",
                    monarr_db::rusqlite::params![now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO user_sessions (id, user_id, token_hash, created_at, last_seen_at, expires_at)
                     VALUES ('s-expired', 'u-prune-1', 'hash-expired', ?1, ?1, ?2)",
                    monarr_db::rusqlite::params![now_s, expired_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO user_sessions (id, user_id, token_hash, created_at, last_seen_at, expires_at)
                     VALUES ('s-active', 'u-prune-1', 'hash-active', ?1, ?1, ?2)",
                    monarr_db::rusqlite::params![now_s, future_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .expect("seed user_sessions");

        let pruned = rt
            .auth_service
            .prune_expired_sessions()
            .await
            .expect("prune expired sessions");
        assert_eq!(pruned, 1, "expected exactly 1 expired session pruned");

        let remaining: i64 = rt
            .db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM user_sessions", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .expect("count remaining sessions");
        assert_eq!(remaining, 1, "active session must remain after pruning");
    }

    // Write WAL frames before graceful shutdown.
    rt.db
        .set_kv("p4c:shutdown_probe", &json!({ "ok": true }))
        .await
        .expect("write kv before shutdown");

    // 5. Execute bounded <= 16s graceful shutdown.
    let summary = rt.shutdown(std::time::Duration::from_secs(16)).await;
    assert!(
        summary.elapsed < std::time::Duration::from_secs(16),
        "shutdown exceeded 16s budget: {:?}",
        summary.elapsed
    );
    assert!(
        sentinel_drained.load(std::sync::atomic::Ordering::SeqCst),
        "core_tasks sentinel did not drain via core_cancel"
    );
    assert_eq!(
        summary.core_tasks_aborted, 0,
        "all core_tasks must drain cleanly without abort: {summary:?}"
    );
    assert!(
        summary.core_tasks_drained > initial_core_count,
        "expected all core_tasks drained: {summary:?}"
    );
    assert!(
        rt.core_tasks.lock().await.is_empty(),
        "core_tasks vec must be emptied by shutdown"
    );
    assert!(
        summary.telemetry_flushed,
        "telemetry_db coalescer must flush cleanly on shutdown"
    );
    let (busy, _log, _ckpt) = summary
        .wal_checkpoint
        .expect("WAL checkpoint_truncate must succeed on shutdown");
    assert_eq!(
        busy, 0,
        "WAL checkpoint_truncate must complete with busy == 0 after all tasks drain"
    );

    // 6. Verify SQLite PRAGMAs and zero monarr.db-shm on disk.
    let (locking_mode, synchronous, journal_mode): (String, i64, String) = rt
        .db
        .with_conn(|conn| {
            let lm: String = conn
                .query_row("PRAGMA locking_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let sync_mode: i64 = conn
                .query_row("PRAGMA synchronous;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let jm: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok((lm, sync_mode, jm))
        })
        .await
        .expect("query SQLite pragmas");

    assert_eq!(
        locking_mode.to_ascii_lowercase(),
        "exclusive",
        "monarr.db must preserve PRAGMA locking_mode = EXCLUSIVE"
    );
    assert_eq!(
        synchronous, 2,
        "monarr.db must preserve PRAGMA synchronous = FULL (2)"
    );
    assert_eq!(
        journal_mode.to_ascii_lowercase(),
        "wal",
        "monarr.db must stay in WAL mode"
    );

    assert!(
        tmp.0.join("monarr.db").exists(),
        "monarr.db must exist on disk"
    );
    assert!(
        !tmp.0.join("monarr.db-shm").exists(),
        "monarr.db-shm MUST NOT exist under EXCLUSIVE locking mode"
    );
    if tmp.0.join("monarr.db-wal").exists() {
        let wal_len = std::fs::metadata(tmp.0.join("monarr.db-wal"))
            .map(|m| m.len())
            .unwrap_or(1);
        assert_eq!(
            wal_len, 0,
            "monarr.db-wal must be truncated to 0 bytes after checkpoint_truncate"
        );
    }
}

#[cfg(feature = "media-subtitles")]
#[tokio::test]
async fn subtitles_wanted_bulk_pagination_uses_mediainfo_cache_without_disk_stat() {
    let tmp = TempDirGuard::new("monarr-sub-wanted-fast");
    let rt = build_test_runtime(&tmp.0).await;
    rt.toggle_module(ModuleId::MediaSubtitles, true)
        .await
        .expect("enable media-subtitles");

    let now_s = chrono::Utc::now().to_rfc3339();
    // Seed 3,000 media files pointing to non-existent paths in a single SQLite transaction:
    // - 200 catalog items (100 tv, 100 movie), 15 files each = 3,000 files
    // - Every 3rd file has DB-cached embedded English subtitle track in `mediainfo_json` -> satisfied!
    // - 1 movie item has `item_subtitle_profiles.disabled = 1` -> excluded!
    // - 1 superseded file (`superseded = 1`) -> excluded!
    rt.db
        .with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let embedded_en = serde_json::json!({
                "subtitle_tracks": [{
                    "stream_index": 2,
                    "codec": "subrip",
                    "language": "eng",
                    "forced": false,
                    "hearing_impaired": false
                }]
            })
            .to_string();
            for i in 0..200usize {
                let kind = if i % 2 == 0 { "movie" } else { "tv" };
                let item_id = format!("item-{i:03}");
                let title = format!("Title {i:03}");
                tx.execute(
                    "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 2024, NULL, 1, 'default', '/nonexistent/root', 'available', '{}', ?4, ?4)",
                    monarr_db::rusqlite::params![item_id, kind, title, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                if i == 0 {
                    tx.execute(
                        "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
                         VALUES (?1, NULL, 1, ?2)",
                        monarr_db::rusqlite::params![item_id, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                for f in 0..15usize {
                    let mf_id = format!("mf-{i:03}-{f:02}");
                    let path = format!("/nonexistent/media/{item_id}/file-{f:02}.mkv");
                    tx.execute(
                        "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                         VALUES (?1, ?2, ?3, 1024, 0, 0, '1080p', 100, NULL, ?4, 0)",
                        monarr_db::rusqlite::params![mf_id, item_id, path, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if f % 3 == 0 {
                        tx.execute(
                            "INSERT INTO media_file_details (media_file_id, node_ids_json, quality_json, custom_formats_json, languages_json, mediainfo_json, mediainfo_probed_at, mediainfo_fingerprint, updated_at)
                             VALUES (?1, '[]', '{}', '[]', '[]', ?2, ?3, '0:0:0:0', ?3)",
                            monarr_db::rusqlite::params![mf_id, embedded_en, now_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }
            }
            // Extra superseded file must never appear in wanted.
            tx.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at, superseded)
                 VALUES ('mf-superseded', 'item-002', '/nonexistent/media/item-002/old.mkv', 1024, 0, 0, '720p', 50, NULL, ?1, 1)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("seed 3000 media files");

    // Item 000 is disabled (15 files), remaining 199 items each have 10 uncached files missing `en` (5/15 have embedded `en`) => 1,990 wanted.
    let started = std::time::Instant::now();
    let page1 = rt
        .subtitles_item_tracks("__wanted__?offset=10&limit=25")
        .await
        .expect("paginated wanted");
    let cold_elapsed = started.elapsed();
    assert!(
        cold_elapsed < std::time::Duration::from_millis(500),
        "cold paginated wanted across 3,000 files took {cold_elapsed:?}"
    );
    assert_eq!(page1["wanted"], json!(true));
    assert_eq!(page1["paginated"], json!(true));
    assert_eq!(page1["total"], json!(1990));
    assert_eq!(page1["count"], json!(1990));
    assert_eq!(page1["offset"], json!(10));
    assert_eq!(page1["limit"], json!(25));
    let items = page1["items"].as_array().unwrap();
    assert_eq!(items.len(), 25);
    assert_eq!(items[0]["catalog_item_id"], json!("item-002"));
    assert_eq!(items[0]["quality_label"], "1080p");
    assert_eq!(items[0]["language_flags"][0]["code"], "en");
    assert_eq!(items[0]["language_flags"][0]["wanted"], true);
    assert!(!items
        .iter()
        .any(|v| v["media_file_id"] == json!("mf-superseded")));

    // Page 0 starts with item-001 (10 wanted files).
    let page0 = rt
        .subtitles_item_tracks("__wanted__?offset=0&limit=5")
        .await
        .expect("page0 wanted");
    assert_eq!(page0["items"][0]["catalog_item_id"], json!("item-001"));

    // Kind-filtered pagination (movies only: 99 active movie items * 10 wanted = 990).
    let movies_page = rt
        .subtitles_item_tracks("__wanted__:movie?offset=0&limit=5")
        .await
        .expect("movie wanted");
    assert_eq!(movies_page["total"], json!(990));
    assert_eq!(movies_page["items"].as_array().unwrap().len(), 5);
    assert_eq!(
        movies_page["items"][0]["catalog_item_id"],
        json!("item-002")
    );

    // Mutating an item profile invalidates wanted cache immediately.
    rt.subtitles_set_item_profile("item-001", "__disable__")
        .await
        .expect("disable item-001");
    let after_disable = rt
        .subtitles_item_tracks("__wanted__?offset=0&limit=5")
        .await
        .expect("wanted after disable");
    assert_eq!(after_disable["total"], json!(1980));
    assert_eq!(
        after_disable["items"][0]["catalog_item_id"],
        json!("item-002")
    );

    // A profile created without an ID or default flag must stay local to
    // assigned items. An English track must still satisfy the other titles.
    assert!(rt
        .subtitles_upsert_profile(json!({"items":[{}]}))
        .await
        .is_err());
    let custom = rt
        .subtitles_upsert_profile(json!({
            "name":"Japanese and Arabic",
            "items":[{"lang":"jpn","audio_exclude":true},{"lang":"ar"}]
        }))
        .await
        .unwrap();
    let id = custom["id"].as_str().unwrap();
    assert_ne!(id, "default-en");
    assert_eq!(custom["is_default"], false);
    let saved = rt.subtitles_list_profiles().await.unwrap();
    assert_eq!(saved["count"], 2);
    assert_eq!(saved["profiles"][0]["id"], "default-en");
    assert_eq!(saved["profiles"][1]["items"][0]["audio_exclude"], true);
    rt.subtitles_set_item_profile("item-002", id).await.unwrap();
    let mixed = rt
        .subtitles_item_tracks("__wanted__?offset=0&limit=16")
        .await
        .unwrap();
    assert_eq!(mixed["total"], 1985);
    let rows = &mixed["items"];
    assert_eq!(rows[0]["profile_id"], id);
    assert_eq!(rows[0]["missing_slots"][0]["lang"], "ja");
    assert_eq!(rows[0]["missing_slots"][1]["lang"], "ar");
    assert_eq!(rows[15]["profile_id"], "default-en");
    assert_eq!(rows[15]["missing_slots"][0]["lang"], "en");
}

#[cfg(feature = "bt-external")]
#[tokio::test]
async fn globe_snapshot_cold_bounded_and_swr_cached() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let info_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let info_calls_srv = Arc::clone(&info_calls);
    let peer_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peer_calls_srv = Arc::clone(&peer_calls);

    let mut torrents = Vec::new();
    for i in 0..20 {
        torrents.push(json!({
            "hash": format!("dormant{i:033}"),
            "name": format!("Dormant {i}"),
            "state": "stalledUP",
            "dlspeed": 0,
            "upspeed": 0,
            "num_seeds": 0,
            "num_leechs": 0,
            "connections_count": 0
        }));
    }
    for i in 0..30 {
        torrents.push(json!({
            "hash": format!("active{i:034}"),
            "name": format!("Active {i}"),
            "state": "uploading",
            "dlspeed": 0,
            "upspeed": 1000 + i,
            "num_seeds": 0,
            "num_leechs": 1,
            "connections_count": 1
        }));
    }
    let info_body = Arc::new(serde_json::to_string(&torrents).unwrap());
    let slow_hash = format!("active{:034}", 29);

    let srv_handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let info_calls_c = Arc::clone(&info_calls_srv);
            let peer_calls_c = Arc::clone(&peer_calls_srv);
            let info_body_c = Arc::clone(&info_body);
            let slow_hash_c = slow_hash.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body = if path.starts_with("/api/v2/torrents/info") {
                    info_calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (*info_body_c).clone()
                } else if path.starts_with("/api/v2/sync/torrentPeers") {
                    peer_calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if path.contains(&slow_hash_c) {
                        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                    }
                    json!({
                        "peers": {
                            "8.8.8.8:51413": {
                                "ip": "8.8.8.8",
                                "port": 51413,
                                "client": "qBittorrent/5.0.0",
                                "progress": 1.0,
                                "dl_speed": 0,
                                "up_speed": 4096,
                                "downloaded": 0,
                                "uploaded": 4096,
                                "flags": "U",
                                "connection": "BT",
                                "country_code": "US"
                            }
                        }
                    })
                    .to_string()
                } else if path.starts_with("/api/v2/app/version") {
                    "v5.0.0".to_string()
                } else if path.starts_with("/api/v2/app/webapiVersion") {
                    "2.11.0".to_string()
                } else if path.starts_with("/api/v2/app/buildInfo") {
                    r#"{"libtorrent":"2.0.10"}"#.to_string()
                } else {
                    "Ok.".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDirGuard::new("monarr-globe-swr");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: None,
        url: format!("http://{addr}"),
        username: String::new(),
        password: SecretString::new(""),
        default_category: None,
        read_only: false,
        allowed_write_categories: Vec::new(),
        audit_concurrency: 4,
        ..Default::default()
    });
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let started = std::time::Instant::now();
    let snap1 = rt.globe_snapshot(None, None).await.expect("cold snapshot");
    let cold_elapsed = started.elapsed();
    assert!(
        cold_elapsed < std::time::Duration::from_millis(2000),
        "cold globe_snapshot exceeded budget: {cold_elapsed:?}"
    );
    assert!(
        !snap1["peers"].as_array().unwrap().is_empty(),
        "expected mapped peers in snapshot"
    );
    assert!(!snap1.to_string().contains("8.8.8.8"));

    // Second call within TTL uses cache with zero extra qBittorrent requests.
    let calls_before_warm = info_calls.load(std::sync::atomic::Ordering::SeqCst);
    let warm_started = std::time::Instant::now();
    let _snap2 = rt.globe_snapshot(None, None).await.expect("warm snapshot");
    assert!(warm_started.elapsed() < std::time::Duration::from_millis(100));
    assert_eq!(
        info_calls.load(std::sync::atomic::Ordering::SeqCst),
        calls_before_warm
    );

    // Age cached snapshot beyond fresh TTL (3s) into stale-while-revalidate window (<120s).
    {
        let mut g = rt.globe_inputs_cache.state.lock().unwrap();
        if let Some(ref mut cached) = g.1 {
            cached.fetched_at = std::time::Instant::now() - std::time::Duration::from_secs(10);
        }
    }
    let swr_started = std::time::Instant::now();
    let snap3 = rt.globe_snapshot(None, None).await.expect("swr snapshot");
    assert!(
        swr_started.elapsed() < std::time::Duration::from_millis(100),
        "SWR globe_snapshot must return immediately without blocking"
    );
    assert!(!snap3["peers"].as_array().unwrap().is_empty());

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    srv_handle.abort();
}

#[cfg(feature = "media-subtitles")]
#[tokio::test]
async fn compute_wanted_subtitle_records_db_handles_chunked_boundaries_and_filters() {
    let tmp = TempDirGuard::new("monarr-wanted-subs-chunk");
    let rt = build_test_runtime(&tmp.0).await;
    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339();

    for (id, kind, title) in [
        ("tv-a", MediaKind::Tv, "Alpha Show"),
        ("tv-disabled", MediaKind::Tv, "Disabled Show"),
        ("mv-b", MediaKind::Movie, "Beta Movie"),
    ] {
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind,
                title: title.into(),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "HD-1080p".into(),
                root_path: tmp.0.join(id),
                status: "available".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
    }

    // Seed >1,000 media_files and >1,000 subtitle_tracks across two keyset pages each.
    rt.db
        .with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
                 VALUES ('tv-disabled', NULL, 1, ?1)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;

            {
                let mut ins_mf = tx
                    .prepare(
                        "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                         VALUES (?1, ?2, ?3, 1000, 0, 0, '1080p', 0, ?4, 0)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut ins_tr = tx
                    .prepare(
                        "INSERT INTO subtitle_tracks (id, media_file_id, catalog_item_id, path, language, format, forced, hearing_impaired, synced, sync_engine, size_bytes, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'srt', 0, 0, ?6, 'none', 100, ?7, ?7)",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                for i in 0..600_usize {
                    let mf_id = format!("mf-tv-{i:04}");
                    let path = format!("/tv/alpha/ep-{i:04}.mkv");
                    ins_mf
                        .execute(monarr_db::rusqlite::params![mf_id, "tv-a", path, now_s])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if i != 599 {
                        // First 599 files have synced English tracks; file 599 is missing subs.
                        let tr_id = format!("tr-tv-en-{i:04}");
                        let tr_path = format!("/tv/alpha/ep-{i:04}.en.srt");
                        ins_tr
                            .execute(monarr_db::rusqlite::params![
                                tr_id, mf_id, "tv-a", tr_path, "en", 1, now_s
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                    if i < 250 {
                        // Extra synced French tracks to push subtitle_tracks > 1000 rows.
                        let tr_id = format!("tr-tv-fr-{i:04}");
                        let tr_path = format!("/tv/alpha/ep-{i:04}.fr.srt");
                        ins_tr
                            .execute(monarr_db::rusqlite::params![
                                tr_id, mf_id, "tv-a", tr_path, "fr", 1, now_s
                            ])
                            .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }

                for i in 0..200_usize {
                    let mf_id = format!("mf-dis-{i:04}");
                    let path = format!("/tv/disabled/ep-{i:04}.mkv");
                    ins_mf
                        .execute(monarr_db::rusqlite::params![
                            mf_id,
                            "tv-disabled",
                            path,
                            now_s
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }

                for i in 0..210_usize {
                    let mf_id = format!("mf-mv-{i:04}");
                    let path = format!("/movies/beta/part-{i:04}.mkv");
                    ins_mf
                        .execute(monarr_db::rusqlite::params![mf_id, "mv-b", path, now_s])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let tr_id = format!("tr-mv-{i:04}");
                    let tr_path = format!("/movies/beta/part-{i:04}.en.srt");
                    let synced = i64::from(i != 209);
                    ins_tr
                        .execute(monarr_db::rusqlite::params![
                            tr_id, mf_id, "mv-b", tr_path, "en", synced, now_s
                        ])
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
            }

            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    let all = rt.compute_wanted_subtitle_records_db(None).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].catalog_item_id, "tv-a");
    assert_eq!(all[0].media_file_id, "mf-tv-0599");
    assert!(!all[0].missing_slots.is_empty());
    assert!(all[0].unsynced_track_ids.is_empty());

    assert_eq!(all[1].catalog_item_id, "mv-b");
    assert_eq!(all[1].media_file_id, "mf-mv-0209");
    assert!(all[1].missing_slots.is_empty());
    assert_eq!(all[1].unsynced_track_ids, vec!["tr-mv-0209"]);

    let tv_only = rt
        .compute_wanted_subtitle_records_db(Some(MediaKind::Tv))
        .await
        .unwrap();
    assert_eq!(tv_only.len(), 1);
    assert_eq!(tv_only[0].media_file_id, "mf-tv-0599");

    let mv_only = rt
        .compute_wanted_subtitle_records_db(Some(MediaKind::Movie))
        .await
        .unwrap();
    assert_eq!(mv_only.len(), 1);
    assert_eq!(mv_only[0].media_file_id, "mf-mv-0209");

    let slots = rt
        .compute_wanted_subtitle_slots("subtitles:wanted?offset=0&limit=10")
        .await
        .unwrap();
    assert_eq!(slots["total"], 2);
    assert_eq!(slots["items"].as_array().unwrap().len(), 2);

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn patch_config_rejects_mcp_weakening() {
    let tmp = TempDirGuard::new("monarr-patch-policy");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.mcp.read_only = true;
    cfg.mcp.require_explicit_confirm_for_destructive = true;
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    for bad_patch in [
        json!({ "mcp": { "read_only": false } }),
        json!({ "mcp": { "require_explicit_confirm_for_destructive": false } }),
    ] {
        let err = rt
            .patch_config(bad_patch.clone())
            .await
            .expect_err(&format!("expected Policy error for {bad_patch}"));
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected MonarrError::Policy for {bad_patch}, got {err:?}"
        );
    }

    // Verify live config remained completely unchanged after rejected patches.
    let cfg_after = rt.config.read().await;
    assert!(cfg_after.mcp.read_only);
    assert!(cfg_after.mcp.require_explicit_confirm_for_destructive);
    drop(cfg_after);

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn set_transfer_location_rejects_outside_root_traversal_and_symlink_escapes() {
    let tmp = TempDirGuard::new("monarr-loc-guard");
    let dl_root = tmp.0.join("downloads");
    let outside_dir = tmp.0.join("outside");
    std::fs::create_dir_all(&dl_root).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();

    #[cfg(unix)]
    let symlink_escape = {
        let link = dl_root.join("escape_link");
        std::os::unix::fs::symlink(&outside_dir, &link).unwrap();
        link
    };

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.storage.download_roots = vec![dl_root.clone()];
    cfg.usenet.download_dir = dl_root.clone();
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    // Direct ControlPlane::set_transfer_location must reject /tmp/outside-root with Policy.
    let err_outside = rt
        .set_transfer_location(
            "0123456789abcdef0123456789abcdef01234567",
            "/tmp/outside-root",
        )
        .await
        .expect_err("must reject /tmp/outside-root");
    assert!(
        matches!(err_outside, MonarrError::Policy(_)),
        "expected Policy error, got {err_outside:?}"
    );

    let traversal = format!("{}/../outside", dl_root.display());
    let err_trav = rt
        .set_transfer_location("0123456789abcdef0123456789abcdef01234567", &traversal)
        .await
        .expect_err("must reject .. traversal");
    assert!(
        matches!(err_trav, MonarrError::Policy(_)),
        "expected Policy error, got {err_trav:?}"
    );

    #[cfg(unix)]
    {
        let escape_target = format!("{}/subdir", symlink_escape.display());
        let err_sym = rt
            .set_transfer_location("0123456789abcdef0123456789abcdef01234567", &escape_target)
            .await
            .expect_err("must reject symlink escape");
        assert!(
            matches!(err_sym, MonarrError::Policy(_)),
            "expected Policy error, got {err_sym:?}"
        );
    }

    // Valid path inside configured download root resolves cleanly.
    let inside = dl_root.join("tv").join("show");
    let resolved = validate_and_resolve_transfer_location(
        &inside.display().to_string(),
        std::slice::from_ref(&dl_root),
    )
    .expect("inside root should resolve");
    let canon_root = std::fs::canonicalize(&dl_root).unwrap();
    assert!(resolved.starts_with(&canon_root));

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "bt-external")]
#[tokio::test]
async fn manual_torrent_admission_pins_options_and_never_replays_a_lost_reply() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    const LOST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OK: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HELD: &str = "cccccccccccccccccccccccccccccccccccccccc";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let requests = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let observed = requests.clone();
    let server = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let mut sock = BufReader::new(sock);
            let mut line = String::new();
            sock.read_line(&mut line).await.unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                if sock.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            assert!(length < 65536);
            let mut payload = vec![0; length];
            sock.read_exact(&mut payload).await.unwrap();
            let body = if line.starts_with("POST /api/v2/torrents/add") {
                let data = String::from_utf8(payload).unwrap();
                let lost = data.contains(LOST);
                observed.lock().await.push(data);
                if lost {
                    continue;
                }
                json!({"success_count":1,"failure_count":0,"pending_count":0,"added_torrent_ids":[OK]}).to_string()
            } else if line.starts_with("GET /api/v2/torrents/info") {
                "[]".to_string()
            } else if line.starts_with("GET /api/v2/app/webapiVersion") {
                "2.16.0".to_string()
            } else if line.starts_with("GET /api/v2/app/version") {
                "v5.3.1".to_string()
            } else {
                "{}".to_string()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
        }
    });
    let tmp = TempDirGuard::new("monarr-manual-bt");
    let rt = build_test_runtime(&tmp.0).await;
    let qb = QbittorrentBackend::new(monarr_core::config::QbittorrentConfig {
        id: Some("manual".into()),
        url: format!("http://{addr}"),
        read_only: false,
        ..Default::default()
    })?;
    rt.transfers.register_qbit_backend(Arc::new(qb)).await;
    let request = |hash: &str| AddTransferRequest {
        instance_id: Some("manual".into()),
        ..AddTransferRequest::from_source(monarr_core::TransferSource::Magnet(format!(
            "magnet:?xt=urn:btih:{hash}"
        )))
    };
    let opts = monarr_core::QbitAddOptions {
        forced: Some(true),
        ..Default::default()
    };
    rt.db
        .set_kv(
            &format!("bt.handoff.v1.{HELD}"),
            &json!({"stage":"submitting"}),
        )
        .await?;
    assert!(rt.add_transfer(request(HELD)).await.is_err());
    assert!(rt
        .add_transfer_with_options(request(HELD), opts.clone())
        .await
        .is_err());
    let mut conflict = request(OK);
    conflict.preferred_backend = Some(TransferBackendKind::Transmission);
    assert!(rt
        .add_transfer_with_options(conflict, opts.clone())
        .await
        .is_err());
    let mut forged = request(OK);
    forged.tags = vec!["movie, monarr-other".into()];
    assert!(rt.add_transfer(forged).await.is_err());
    assert!(requests.lock().await.is_empty());

    assert!(rt
        .add_transfer_with_options(request(LOST), opts.clone())
        .await
        .is_err());
    let jobs = rt.db.torrent_attempts_for_hash(LOST).await?;
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].remote_id.is_none());
    assert!(rt.add_transfer(request(LOST)).await.is_err());
    assert!(rt
        .add_transfer_with_options(request(LOST), opts.clone())
        .await
        .is_err());
    assert!(rt
        .control_transfer(LOST, TransferAction::Resume, DeletePolicy::TorrentOnly)
        .await
        .is_err());
    assert_eq!(requests.lock().await.len(), 1);

    let accepted = rt.add_transfer_with_options(request(OK), opts).await?;
    assert_eq!(accepted.instance_id, "manual");
    let current = rt.db.torrent_attempts_for_hash(OK).await?;
    assert_eq!(current.len(), 1);
    assert!(current[0].owns_live_row(&accepted));
    assert!(rt.db.find_transfer_bindings_by_hash(OK).await?.is_empty());
    let sent = requests.lock().await;
    assert_eq!(sent.len(), 2);
    assert!(sent[0].contains(&jobs[0].marker()));
    assert!(sent[1].contains(&current[0].marker()));
    assert!(sent.iter().all(|s| s.contains("name=\"forced\"")));
    drop(sent);
    server.abort();
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}

/// Removal needs a live count of at least five other seeders from every tracker.
/// Mock clients that stand for a healthy seed must report one.
#[cfg(any(feature = "bt-external", feature = "guardian"))]
async fn healthy_seed_detail(
    backend: &dyn TransferBackend,
    hash: &str,
) -> Result<monarr_core::TransferDetailView> {
    let mut info = backend
        .get_transfer(hash)
        .await?
        .ok_or_else(|| MonarrError::NotFound("mock transfer missing".into()))?;
    info.instance_id = backend.instance_id().to_owned();
    let host = info.tracker_domain.as_deref().unwrap_or("tracker.example");
    let tracker = monarr_core::TransferTrackerInfo {
        url: format!("https://{host}/announce"),
        status: "working".into(),
        num_seeds: Some(6),
        ..Default::default()
    };
    Ok(monarr_core::TransferDetailView {
        info,
        trackers: vec![tracker],
        ..Default::default()
    })
}

#[cfg(feature = "bt-external")]
#[tokio::test]
async fn control_transfer_safe_hardlink_preserves_nlink2_and_unlinks_unshared_file() {
    let tmp = TempDirGuard::new("monarr-safe-hl-ctrl");
    let dl_root = tmp.0.join("downloads");
    let lib_root = tmp.0.join("library");
    std::fs::create_dir_all(dl_root.join("Show.S01")).unwrap();
    std::fs::create_dir_all(&lib_root).unwrap();

    let shared_file = dl_root.join("Show.S01/ep1.mkv");
    let lib_hardlink = lib_root.join("ep1.mkv");
    let unshared_file = dl_root.join("Show.S01/sample.mkv");
    std::fs::write(&shared_file, b"shared-payload").unwrap();
    std::fs::hard_link(&shared_file, &lib_hardlink).unwrap();
    std::fs::write(&unshared_file, b"unshared-sample").unwrap();

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.storage.download_roots = vec![dl_root.clone()];
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    use std::sync::atomic::{AtomicUsize, Ordering};
    struct SafeHlMockBackend {
        file_inventories: AtomicUsize,
        name: &'static str,
        transfers: tokio::sync::Mutex<Vec<TransferInfo>>,
        removed_policies: tokio::sync::Mutex<Vec<(String, DeletePolicy)>>,
    }
    #[async_trait]
    impl TransferBackend for SafeHlMockBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            self.name
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().await.clone())
        }
        async fn removal_inventory(&self, with_files: bool) -> Result<Vec<TransferInfo>> {
            let mut rows = self.list_transfers().await?;
            if with_files {
                self.file_inventories.fetch_add(1, Ordering::Relaxed);
            } else {
                // A qBit listing can show just content_path for a whole pack.
                for row in &mut rows {
                    row.files.truncate(1);
                }
            }
            Ok(rows)
        }
        async fn inspect_transfer(&self, hash: &str) -> Result<monarr_core::TransferDetailView> {
            healthy_seed_detail(self, hash).await
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .await
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!()
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            delete_policy: DeletePolicy,
        ) -> Result<()> {
            if action == TransferAction::Remove {
                self.removed_policies
                    .lock()
                    .await
                    .push((info_hash.to_string(), delete_policy));
                self.transfers
                    .lock()
                    .await
                    .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
            }
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let backend = Arc::new(SafeHlMockBackend {
        file_inventories: AtomicUsize::new(0),
        name: "safe_hl_mock_qbit",
        transfers: tokio::sync::Mutex::new(vec![TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            name: "Show.S01".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: monarr_core::TransferState::Seeding,
            save_path: dl_root.clone(),
            files: vec![
                monarr_core::TransferFile {
                    index: 0,
                    path: shared_file.clone(),
                    size_bytes: 14,
                    progress: 1.0,
                    ..Default::default()
                },
                monarr_core::TransferFile {
                    index: 1,
                    path: unshared_file.clone(),
                    size_bytes: 15,
                    progress: 1.0,
                    ..Default::default()
                },
            ],
            ..TransferInfo::default()
        }]),
        removed_policies: tokio::sync::Mutex::new(Vec::new()),
    });
    rt.transfers.register_backend(backend.clone()).await;

    // Dry-run preview via transfer_batch_control reports 1 hardlink preserved & 1 unshared file to delete.
    let preview = rt
        .transfer_batch_control(json!({
            "hashes": [hash],
            "action": { "action": "remove", "delete_policy": "safe_hardlink" },
            "dry_run": true,
        }))
        .await
        .expect("safe_hardlink dry_run preview");
    assert_eq!(preview["dry_run"], json!(true));
    assert_eq!(preview["hardlinks_preserved"], json!(1));
    assert_eq!(preview["unshared_files_to_delete"], json!(1));
    assert_eq!(
        preview["files_to_remove"],
        json!([unshared_file.file_name().unwrap().to_string_lossy()])
    );
    assert!(unshared_file.exists());
    assert!(shared_file.exists());

    // Unreviewed live control_transfer(Remove, SafeHardlink) must fail closed.
    assert!(matches!(
        rt.control_transfer(hash, TransferAction::Remove, DeletePolicy::SafeHardlink)
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert!(backend.removed_policies.lock().await.is_empty());

    // Live reviewed remove (SafeHardlink) removes torrent with TorrentOnly (deleteFiles=false),
    // preserves nlink==2 file, and unlinks/stages verified nlink==1 file!
    rt.control_transfer_reviewed(
        hash,
        DeletePolicy::SafeHardlink,
        Some(false),
        "local-default",
        preview["review_digest"].as_str(),
        preview["policy_digest"].as_str(),
        None,
    )
    .await
    .expect("safe_hardlink control_transfer_reviewed");

    assert_eq!(
        *backend.removed_policies.lock().await,
        vec![(hash.to_string(), DeletePolicy::TorrentOnly)]
    );
    assert!(
        shared_file.exists(),
        "hardlinked file (nlink == 2) must be preserved"
    );
    assert!(lib_hardlink.exists(), "library hardlink must remain intact");
    assert!(
        !unshared_file.exists(),
        "unshared file (nlink == 1) must be unlinked to prevent silent orphan leaks"
    );

    // The same hash on another instance must never be included in an unscoped
    // deletion, or lose an nlink=1 file when the other instance is targeted.
    let file = |path: &std::path::Path| monarr_core::TransferFile {
        path: path.to_path_buf(),
        progress: 1.0,
        ..Default::default()
    };
    let same_path = dl_root.join("same.mkv");
    let only_second = dl_root.join("only-second.mkv");
    std::fs::write(&same_path, b"shared").unwrap();
    std::fs::write(&only_second, b"second").unwrap();
    let first = TransferInfo {
        info_hash: hash.into(),
        backend: TransferBackendKind::Qbittorrent,
        save_path: dl_root.clone(),
        files: vec![file(&same_path)],
        ..Default::default()
    };
    backend.transfers.lock().await.push(first.clone());
    let second = Arc::new(SafeHlMockBackend {
        file_inventories: AtomicUsize::new(0),
        name: "second",
        transfers: tokio::sync::Mutex::new(vec![TransferInfo {
            files: vec![file(&same_path), file(&only_second)],
            ..first
        }]),
        removed_policies: tokio::sync::Mutex::new(Vec::new()),
    });
    rt.transfers.register_backend(second.clone()).await;
    let mut req = json!({
        "hashes": [hash, hash.to_ascii_uppercase()],
        "action": { "action": "remove", "delete_policy": "safe_hardlink" },
        "dry_run": false,
    });
    assert!(matches!(
        rt.transfer_batch_control(req.clone()).await,
        Err(MonarrError::Policy(_))
    ));
    for policy in [DeletePolicy::TorrentOnly, DeletePolicy::ForceDelete] {
        assert!(matches!(
            rt.control_transfer(hash, TransferAction::Remove, policy)
                .await,
            Err(MonarrError::Policy(_))
        ));
    }

    // A missing or protected second target must veto the entire batch before
    // even the first transfer is removed, including explicit ForceDelete.
    let invalid_batch = json!({
        "hashes": [hash, "missing"],
        "instance_id": "second",
        "action": { "action": "remove", "delete_policy": "force_delete" },
        "dry_run": false,
    });
    assert!(rt
        .transfer_batch_control(invalid_batch.clone())
        .await
        .is_err());
    #[cfg(feature = "guardian")]
    {
        second.transfers.lock().await.push(TransferInfo {
            info_hash: "private".into(),
            is_private: true,
            progress: 1.0,
            ..Default::default()
        });
        let mut invalid_batch = invalid_batch;
        invalid_batch["hashes"][1] = json!("private");
        assert!(matches!(
            rt.transfer_batch_control(invalid_batch.clone()).await,
            Err(MonarrError::Policy(msg)) if msg.contains("review_digest")
        ));
        invalid_batch["dry_run"] = json!(true);
        let before = second.file_inventories.load(Ordering::Relaxed);
        assert!(backend.file_inventories.load(Ordering::Relaxed) > 0);
        for policy in ["torrent_only", "safe_hardlink", "force_delete"] {
            invalid_batch["action"]["delete_policy"] = json!(policy);
            assert!(matches!(
                rt.transfer_batch_control(invalid_batch.clone()).await,
                Err(MonarrError::Policy(msg)) if msg.contains("HnR")
            ));
        }
        // The listing looks like an episode whose one-day duty is complete.
        // The selected transfer actually contains a still-protected season.
        {
            let mut rows = second.transfers.lock().await;
            let pack = rows.last_mut().unwrap();
            pack.instance_id = "second".into();
            pack.tracker_domain = Some("landof.tv".into());
            pack.seed_time_secs = 48 * 3600;
            pack.files = vec![file(&only_second); 4];
        }
        assert!(matches!(
            rt.transfer_batch_control(invalid_batch).await,
            Err(MonarrError::Policy(msg)) if msg.contains("HnR")
        ));
        assert_eq!(
            second.file_inventories.load(Ordering::Relaxed),
            before,
            "a protected preview must not fetch the fleet's file lists"
        );
        second.transfers.lock().await.pop();
    }
    req["instance_id"] = json!("unknown");
    assert!(rt.transfer_batch_control(req.clone()).await.is_err());
    req["instance_id"] = json!("SECOND");
    req["dry_run"] = json!(true);
    // Six reported seeds cannot prove five other seeders when we may
    // own two. Even a scoped preview must retain both copies.
    assert!(matches!(
        rt.transfer_batch_control(req.clone()).await,
        Err(MonarrError::Policy(msg)) if msg.contains("Another local client")
    ));
    assert!(second.removed_policies.lock().await.is_empty());
    assert!(same_path.exists() && only_second.exists());
    // With distinct swarms the shared file is still protected by identity.
    backend.transfers.lock().await[0].info_hash = "f".repeat(40);
    let preview = rt.transfer_batch_control(req.clone()).await.unwrap();
    assert_eq!(preview["affected_transfers"], 1);
    assert_eq!(preview["crossseed_siblings_preserved"], 1);
    assert_eq!(preview["unshared_files_to_delete"], 1);
    assert!(second.removed_policies.lock().await.is_empty());
    assert!(same_path.exists() && only_second.exists());

    let mut omitted_req = req.clone();
    omitted_req.as_object_mut().unwrap().remove("dry_run");
    let omitted_preview = rt.transfer_batch_control(omitted_req).await.unwrap();
    assert_eq!(omitted_preview["dry_run"], json!(true));
    assert_eq!(omitted_preview["affected_transfers"], 1);
    assert_eq!(omitted_preview["crossseed_siblings_preserved"], 1);
    assert_eq!(omitted_preview["unshared_files_to_delete"], 1);
    assert!(second.removed_policies.lock().await.is_empty());
    assert_eq!(second.transfers.lock().await.len(), 1);
    assert!(same_path.exists() && only_second.exists());

    for bad_dry_run in [json!("true"), Value::Null, json!(1)] {
        req["dry_run"] = bad_dry_run;
        assert!(matches!(
            rt.transfer_batch_control(req.clone()).await,
            Err(MonarrError::Parse(_))
        ));
    }
    assert!(second.removed_policies.lock().await.is_empty());
    assert!(same_path.exists() && only_second.exists());

    req["dry_run"] = json!(false);
    assert!(matches!(
        rt.transfer_batch_control(req.clone()).await,
        Err(MonarrError::Policy(_))
    ));
    req["review_digest"] = omitted_preview["review_digest"].clone();
    req["policy_digest"] = omitted_preview["policy_digest"].clone();
    let sibling_files = std::mem::take(&mut backend.transfers.lock().await[0].files);
    assert!(rt.transfer_batch_control(req.clone()).await.is_err());
    assert!(second.removed_policies.lock().await.is_empty());
    backend.transfers.lock().await[0].files = sibling_files;
    let fresh_prev = rt
        .transfer_batch_control(json!({
            "hashes": [hash, hash.to_ascii_uppercase()],
            "instance_id": "SECOND",
            "action": { "action": "remove", "delete_policy": "safe_hardlink" },
            "dry_run": true,
        }))
        .await
        .unwrap();
    req["review_digest"] = fresh_prev["review_digest"].clone();
    req["policy_digest"] = fresh_prev["policy_digest"].clone();
    let removed = rt.transfer_batch_control(req).await.unwrap();
    assert_eq!(removed["deleted_files"], 1);
    assert_eq!(removed["crossseed_siblings_preserved"], 1);
    assert!(same_path.exists() && !only_second.exists());
    assert_eq!(backend.removed_policies.lock().await.len(), 1);
    assert_eq!(
        *second.removed_policies.lock().await,
        vec![(hash.to_string(), DeletePolicy::TorrentOnly)]
    );

    #[cfg(feature = "bt-external")]
    {
        // A deliberate re-add may reuse the same remote ID and payload hash.
        // Old generations must never act on the new client row.
        let now = chrono::Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "safe-removal".into(),
                kind: monarr_core::MediaKind::Movie,
                title: "same".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "HD".into(),
                root_path: lib_root.clone(),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let mut previous = None;
        for generation in 1..=2 {
            let binding = monarr_core::TransferBinding {
                id: format!("safe-job-{generation}"),
                info_hash: hash.into(),
                catalog_item_id: "safe-removal".into(),
                node_ids: Vec::new(),
                indexer_id: None,
                release_title: "same".into(),
                grab_score: None,
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: monarr_core::TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };
            let owner = rt
                .db
                .reserve_torrent_target(second.kind(), second.instance_id(), None, &binding, true)
                .await
                .unwrap();
            let remote = TransferInfo {
                id: hash.into(),
                info_hash: hash.into(),
                instance_id: "second".into(),
                backend: second.kind(),
                is_private: false,
                tags: vec![owner.marker()],
                ..Default::default()
            };
            rt.db.accept_torrent(&owner.job_id, &remote).await.unwrap();
            second.transfers.lock().await.push(remote);
            let token = rt.transfer_attempts(hash).await.unwrap().remove(0);
            assert_eq!(token.generation, generation);
            let mut duplicate = second.transfers.lock().await[0].clone();
            duplicate.id = "different-remote".into();
            second.transfers.lock().await.push(duplicate);
            assert!(rt
                .control_transfer_attempt(&token, TransferAction::Resume, DeletePolicy::TorrentOnly)
                .await
                .is_err());
            second.transfers.lock().await.pop();
            if let Some(stale) = previous.as_ref() {
                assert!(rt
                    .control_transfer_attempt(
                        stale,
                        TransferAction::Remove,
                        DeletePolicy::TorrentOnly
                    )
                    .await
                    .is_err());
                assert!(rt
                    .control_transfer(hash, TransferAction::Remove, DeletePolicy::TorrentOnly)
                    .await
                    .is_err());
                let writes = [
                    rt.set_transfer_file_priority(hash, vec![0], 1).await,
                    rt.bt_reannounce(hash).await,
                    rt.bt_set_queue_priority(hash, "top").await,
                    rt.bt_rename_file(hash, "a.mkv", "b.mkv").await,
                    rt.bt_rename_folder(hash, "one", "two").await,
                    rt.transfer_rename(hash, "renamed").await,
                    rt.bt_toggle_sequential(hash).await,
                    rt.bt_toggle_first_last(hash).await,
                    rt.bt_set_share_limits(hash, Some(1.0), None).await,
                    rt.tune_transfer(hash, json!({})).await,
                    rt.transfer_batch_control(json!({
                        "instance_id": "second", "hashes": [hash], "action": {"action":"pause"}
                    }))
                    .await,
                ];
                for result in writes {
                    assert!(
                        matches!(result, Err(MonarrError::Policy(ref reason))
                        if reason.contains("current attempt reference")),
                        "{result:?}"
                    );
                }
                assert_eq!(second.transfers.lock().await.len(), 1);
            }
            assert!(matches!(
                rt.control_transfer_attempt(
                    &token,
                    TransferAction::Remove,
                    DeletePolicy::TorrentOnly
                )
                .await,
                Err(MonarrError::Policy(_))
            ));
            let att_prev = rt
                .control_transfer_reviewed(
                    hash,
                    DeletePolicy::TorrentOnly,
                    Some(true),
                    "local-default",
                    None,
                    None,
                    Some(&token),
                )
                .await
                .unwrap();
            rt.control_transfer_reviewed(
                hash,
                DeletePolicy::TorrentOnly,
                Some(false),
                "local-default",
                att_prev["review_digest"].as_str(),
                att_prev["policy_digest"].as_str(),
                Some(&token),
            )
            .await
            .unwrap();
            assert!(rt.transfer_attempts(hash).await.unwrap().is_empty());
            assert!(second.transfers.lock().await.is_empty());
            assert_eq!(backend.transfers.lock().await.len(), 1);
            previous = Some(token);
        }
    }

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "bt-external")]
#[tokio::test]
async fn transfer_batch_control_tags_rejects_malformed_dry_run_without_mutation() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    const HASH: &str = "dddddddddddddddddddddddddddddddddddddddd";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let info_calls = Arc::new(AtomicUsize::new(0));
    let info_calls_srv = Arc::clone(&info_calls);
    let post_lines = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let post_lines_srv = Arc::clone(&post_lines);
    let server = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let mut sock = BufReader::new(sock);
            let mut line = String::new();
            if sock.read_line(&mut line).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut length = 0;
            loop {
                let mut header = String::new();
                if sock.read_line(&mut header).await.unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            assert!(length < 65536);
            let mut payload = vec![0; length];
            sock.read_exact(&mut payload).await.unwrap();
            let body = if line.starts_with("GET /api/v2/torrents/info") {
                info_calls_srv.fetch_add(1, Ordering::SeqCst);
                json!([{
                    "hash": HASH,
                    "name": "Batch Tag Target",
                    "state": "stalledUP",
                    "dlspeed": 0,
                    "upspeed": 0,
                    "num_seeds": 0,
                    "num_leechs": 0,
                    "connections_count": 0
                }])
                .to_string()
            } else if line.starts_with("POST ") {
                post_lines_srv.lock().await.push(line.trim().to_string());
                "Ok.".to_string()
            } else if line.starts_with("GET /api/v2/app/webapiVersion") {
                "2.16.0".to_string()
            } else if line.starts_with("GET /api/v2/app/version") {
                "v5.3.1".to_string()
            } else {
                "{}".to_string()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
        }
    });

    let tmp = TempDirGuard::new("monarr-batch-tag-dryrun");
    let rt = build_test_runtime(&tmp.0).await;
    let qb = QbittorrentBackend::new(monarr_core::config::QbittorrentConfig {
        id: Some("tagbox".into()),
        url: format!("http://{addr}"),
        read_only: false,
        ..Default::default()
    })?;
    rt.transfers.register_qbit_backend(Arc::new(qb)).await;

    for bad_dry_run in [json!("true"), json!("false"), Value::Null, json!(1)] {
        let err = rt
            .transfer_batch_control(json!({
                "hashes": [HASH],
                "instance_id": "tagbox",
                "action": { "action": "add_tags", "tags": ["keep"] },
                "dry_run": bad_dry_run,
            }))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Parse(_)), "{err:?}");
    }
    assert_eq!(info_calls.load(Ordering::SeqCst), 0);
    assert!(post_lines.lock().await.is_empty());

    let preview = rt
        .transfer_batch_control(json!({
            "hashes": [HASH],
            "instance_id": "tagbox",
            "action": { "action": "add_tags", "tags": ["keep"] },
            "dry_run": true,
        }))
        .await?;
    assert_eq!(preview["ok"], true);
    assert_eq!(preview["dry_run"], true);
    assert!(post_lines.lock().await.is_empty());

    let omitted = rt
        .transfer_batch_control(json!({
            "hashes": [HASH],
            "instance_id": "tagbox",
            "action": { "action": "add_tags", "tags": ["keep"] },
        }))
        .await?;
    assert_eq!(omitted["ok"], true);
    assert_eq!(omitted["dry_run"], false);
    assert_eq!(post_lines.lock().await.len(), 1);

    let live = rt
        .transfer_batch_control(json!({
            "hashes": [HASH],
            "instance_id": "tagbox",
            "action": { "action": "add_tags", "tags": ["keep"] },
            "dry_run": false,
        }))
        .await?;
    assert_eq!(live["ok"], true);
    assert_eq!(live["dry_run"], false);
    assert_eq!(post_lines.lock().await.len(), 2);

    server.abort();
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
#[test]
fn classify_torrent_stall_deterministically_attributes_all_causes() {
    use monarr_core::TransferState;
    let base_transfer = |state: TransferState| TransferInfo {
        id: "t-1".into(),
        info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
        name: "Test.Torrent".into(),
        backend: TransferBackendKind::Qbittorrent,
        state,
        is_private: true,
        tracker_domain: Some("tracker.example".into()),
        tracker_status: Some("ok".into()),
        category: Some("tv".into()),
        tags: vec![],
        save_path: std::path::PathBuf::from("/downloads"),
        total_bytes: 1_000_000,
        downloaded_bytes: 500_000,
        uploaded_bytes: 0,
        download_rate_bps: 0,
        upload_rate_bps: 0,
        progress: 0.5,
        ratio: 0.0,
        seed_time_secs: 0,
        added_at: chrono::Utc::now(),
        completed_at: None,
        files: vec![],
        last_activity_at: None,
        ratio_limit: None,
        seeding_time_limit_mins: None,
        inactive_seeding_time_limit_mins: None,
        client_state: None,
        ..TransferInfo::default()
    };

    // 1. disk_full_auto_paused
    let mut t = base_transfer(TransferState::Paused);
    t.tracker_status = Some("ENOSPC: no space left on device".into());
    assert_eq!(
        classify_torrent_stall(&t, None)["cause"],
        "disk_full_auto_paused"
    );

    // 2. paused
    let t = base_transfer(TransferState::Paused);
    assert_eq!(classify_torrent_stall(&t, None)["cause"], "paused");

    // 3. queued
    let t = base_transfer(TransferState::Queued);
    assert_eq!(classify_torrent_stall(&t, None)["cause"], "queued");

    // 4. tracker_rejected
    let mut t = base_transfer(TransferState::Downloading);
    t.tracker_status = Some("unregistered torrent".into());
    assert_eq!(
        classify_torrent_stall(&t, None)["cause"],
        "tracker_rejected"
    );

    // An error alone is not evidence of a tracker failure.
    let mut t = base_transfer(TransferState::Error);
    assert_eq!(classify_torrent_stall(&t, None)["cause"], "transfer_error");
    t.has_tracker_error = Some(true);
    assert_eq!(
        classify_torrent_stall(&t, None)["cause"],
        "tracker_rejected"
    );
    t.has_tracker_error = Some(false);
    t.has_other_announce_error = Some(true);
    assert_eq!(
        classify_torrent_stall(&t, None)["cause"],
        "tracker_rejected"
    );
    t.client_state = Some("missingFiles".into());
    assert_eq!(classify_torrent_stall(&t, None)["cause"], "missing_files");
    let mut t = base_transfer(TransferState::Error);
    t.backend = TransferBackendKind::Usenet;
    t.tracker_status = Some("article download error".into());
    assert_eq!(classify_torrent_stall(&t, None)["cause"], "usenet_error");
    t.tracker_status = Some("ENOSPC".into());
    assert_eq!(
        classify_torrent_stall(&t, None)["cause"],
        "disk_full_auto_paused"
    );

    // 5. rate_limited
    let mut t = base_transfer(TransferState::Downloading);
    t.download_rate_bps = 950_000;
    let rl_detail = json!({ "download_limit_bps": 1_000_000, "peers": [{ "flags": "ID" }] });
    assert_eq!(
        classify_torrent_stall(&t, Some(&rl_detail))["cause"],
        "rate_limited"
    );

    // 6. zero_peers
    let t = base_transfer(TransferState::Downloading);
    let zp_detail = json!({ "peers": [] });
    assert_eq!(
        classify_torrent_stall(&t, Some(&zp_detail))["cause"],
        "zero_peers"
    );

    let mut t = base_transfer(TransferState::Downloading);
    t.client_state = Some("stalledDL".into());
    let unknown = classify_torrent_stall(&t, None);
    assert_eq!(unknown["cause"], "stalled");
    assert_eq!(unknown["evidence"]["connected_peers"], 0);
    t.num_seeds = Some(0);
    t.num_leechs = Some(3);
    let partial = classify_torrent_stall(&t, Some(&zp_detail));
    assert_eq!(partial["cause"], "stalled");
    assert_eq!(partial["evidence"]["connected_peers"], 3);
    t.num_leechs = Some(0);
    assert_eq!(classify_torrent_stall(&t, None)["cause"], "zero_peers");

    // 7. all_peers_choked
    let t = base_transfer(TransferState::Downloading);
    let choked_detail = json!({ "peers": [{ "flags": "I" }, { "flags": "I" }] });
    assert_eq!(
        classify_torrent_stall(&t, Some(&choked_detail))["cause"],
        "all_peers_choked"
    );

    // 8. no_needed_pieces_available
    let t = base_transfer(TransferState::Downloading);
    let no_need_detail = json!({ "peers": [{ "flags": "" }, { "flags": "U" }] });
    assert_eq!(
        classify_torrent_stall(&t, Some(&no_need_detail))["cause"],
        "no_needed_pieces_available"
    );

    // 9. healthy
    let mut t = base_transfer(TransferState::Downloading);
    t.download_rate_bps = 10_000_000;
    let ok_detail = json!({ "download_limit_bps": 0, "peers": [{ "flags": "ID" }] });
    assert_eq!(
        classify_torrent_stall(&t, Some(&ok_detail))["cause"],
        "healthy"
    );
}

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
#[test]
fn normalize_discover_detail_value_populates_tmdb_artwork_external_ids_and_runtime() {
    let mut tv = json!({
        "name": "Severance",
        "first_air_date": "2022-02-18",
        "poster_path": "/lFf6LLrQjYldcZItzOkGmMMigP7.jpg",
        "backdrop_path": "/49WJfeN0moxb9IPfGn8AIqMGskD.jpg",
        "external_ids": {
            "imdb_id": "tt11280740",
            "tvdb_id": 371980
        },
        "episode_run_time": [47]
    });
    normalize_discover_detail_value(&mut tv, "tv", 95396);
    assert_eq!(tv["media_type"], "tv");
    assert_eq!(tv["kind"], "tv");
    assert_eq!(tv["tmdb_id"], 95396);
    assert_eq!(tv["id"], 95396);
    assert_eq!(tv["title"], "Severance");
    assert_eq!(tv["year"], 2022);
    assert_eq!(
        tv["poster_url"],
        "https://image.tmdb.org/t/p/w342/lFf6LLrQjYldcZItzOkGmMMigP7.jpg"
    );
    assert_eq!(
        tv["backdrop_url"],
        "https://image.tmdb.org/t/p/w1280/49WJfeN0moxb9IPfGn8AIqMGskD.jpg"
    );
    assert_eq!(tv["imdb_id"], "tt11280740");
    assert_eq!(tv["tvdb_id"], 371980);
    assert_eq!(tv["runtime"], 47);
}

#[cfg(all(
    feature = "media-tv",
    feature = "media-movies",
    feature = "media-feeds"
))]
#[tokio::test]
async fn add_library_item_normalizes_youtube_and_wanted_missing_enriches_rows() {
    let tmp = TempDirGuard::new("monarr-yt-wanted-enrich");
    let yt_root = tmp.0.join("youtube");
    std::fs::create_dir_all(&yt_root).expect("create youtube root");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.storage.media_roots = vec![yt_root];
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    rt.toggle_module(ModuleId::MediaFeeds, true)
        .await
        .expect("enable media-feeds");
    rt.toggle_module(ModuleId::MediaTv, true)
        .await
        .expect("enable media-tv");

    let feed_root = tmp.0.join("youtube").join("Tech Channel");
    let created = rt
        .add_library_item(json!({
            "kind": "youtube",
            "title": "Tech Channel",
            "root_path": feed_root,
            "monitored": true
        }))
        .await
        .expect("add_library_item with kind=youtube");
    assert_eq!(created.kind, MediaKind::ChannelFeed);

    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339();
    let yt_show_root = tmp.0.join("youtube").join("YT Web Series");
    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "tv-yt-show".into(),
            kind: MediaKind::Tv,
            title: "YT Web Series".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: yt_show_root.clone(),
            status: "continuing".into(),
            metadata_json: json!({ "network": "YouTube" }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    rt.db
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_nodes (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                 VALUES ('ep-yt-1', 'tv-yt-show', NULL, 'episode', 1, 2, 'Pilot Followup', 1, '2020-01-01T00:00:00Z', 'wanted', 0, '{}', ?1, ?1)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    let all_missing = rt.wanted_missing(None).await.expect("wanted_missing all");
    let items = all_missing["items"].as_array().expect("items array");
    assert_eq!(all_missing["count"], items.len());
    let feed_row = items
        .iter()
        .find(|r| r["catalog_item_id"] == created.id)
        .expect("channel_feed row included");
    assert_eq!(feed_row["kind"], "channel_feed");
    assert_eq!(feed_row["is_youtube"], true);

    let tv_row = items
        .iter()
        .find(|r| r["catalog_item_id"] == "tv-yt-show")
        .expect("tv row included");
    assert_eq!(tv_row["is_youtube"], true);
    assert_eq!(tv_row["network"], "YouTube");
    assert_eq!(
        tv_row["root_path"].as_str(),
        Some(yt_show_root.to_string_lossy().as_ref())
    );

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "media-subtitles")]
#[tokio::test]
async fn compute_wanted_subtitle_records_db_resolves_episode_code_and_dedupes_slots() {
    let tmp = TempDirGuard::new("monarr-wanted-subs-ep");
    let rt = build_test_runtime(&tmp.0).await;
    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339();

    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "tv-ep".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: tmp.0.join("tv-ep"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    rt.db
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO subtitle_language_profiles (id, name, is_default, items_json, created_at, updated_at)
                 VALUES ('dup-en', 'Dup English', 0, '[{\"lang\":\"en\",\"forced\":false,\"hi\":\"exclude\",\"audio_exclude\":false},{\"lang\":\"en\",\"forced\":false,\"hi\":\"exclude\",\"audio_exclude\":false},{\"lang\":\"en\",\"forced\":true,\"hi\":\"exclude\",\"audio_exclude\":false}]', ?1, ?1)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO item_subtitle_profiles (catalog_item_id, profile_id, disabled, updated_at)
                 VALUES ('tv-ep', 'dup-en', 0, ?1)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, imported_at, superseded)
                 VALUES ('mf-ep-node', 'tv-ep', '/tv/Severance/Season 2/chapter_five.mkv', 1000, 0, 0, '1080p', 0, ?1, 0),
                        ('mf-ep-path', 'tv-ep', '/tv/Severance/Severance.S03E09.1080p.mkv', 1000, 0, 0, '1080p', 0, ?1, 0)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO catalog_nodes (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, status, domain_meta_json, created_at, updated_at)
                 VALUES ('cn-ep-node', 'tv-ep', NULL, 'episode', 2, 5, 'Trojan Horse', 1, 'available', '{\"episode_file_id\":\"mf-ep-node\"}', ?1, ?1)",
                monarr_db::rusqlite::params![now_s],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    let records = rt
        .compute_wanted_subtitle_records_db(Some(MediaKind::Tv))
        .await
        .expect("compute wanted subtitle records");
    let rec_node = records
        .iter()
        .find(|r| r.media_file_id == "mf-ep-node")
        .expect("node record");
    assert_eq!(rec_node.episode_code.as_deref(), Some("S02E05"));
    assert_eq!(rec_node.season, Some(2));
    assert_eq!(rec_node.episode, Some(5));
    assert_eq!(rec_node.file_name, "chapter_five.mkv");
    assert_eq!(rec_node.missing_slots.len(), 2);
    let j = rec_node.to_json();
    assert_eq!(j["episode_code"], "S02E05");
    assert_eq!(j["file_name"], "chapter_five.mkv");

    let rec_path = records
        .iter()
        .find(|r| r.media_file_id == "mf-ep-path")
        .expect("path fallback record");
    assert_eq!(rec_path.episode_code.as_deref(), Some("S03E09"));
    assert_eq!(rec_path.file_name, "Severance.S03E09.1080p.mkv");
    assert_eq!(rec_path.missing_slots.len(), 2);

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn activity_history_and_blocklist_enrich_indexer_names_and_channels() {
    let tmp = TempDirGuard::new("monarr-hist-enrich");
    let tv_root = tmp.0.join("tv");
    std::fs::create_dir_all(&tv_root).expect("create tv root");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.storage.media_roots = vec![tv_root];
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    for id in [ModuleId::MediaTv, ModuleId::Indexers] {
        rt.toggle_module(id, true).await.expect("enable module");
    }
    #[cfg(feature = "indexers")]
    {
        rt.indexers
            .upsert_runtime_indexer_with_meta(
                monarr_core::config::IndexerConfig {
                    id: "prowlarr:2".into(),
                    name: "TorrentLeech".into(),
                    kind: monarr_core::config::IndexerKind::Torznab,
                    url: "http://127.0.0.1:9696/2/api".into(),
                    api_key: None,
                    cookie: None,
                    enabled: true,
                    requests_per_minute: 60,
                    burst: 10,
                    priority: 10,
                    categories: vec![5000],
                    proxy_url: None,
                    max_queries_per_hour: Some(100),
                    interactive_reserve: Some(10),
                    hunt_enabled: true,
                    seed_ratio: None,
                    seed_time_mins: None,
                    flaresolverr_enabled: false,
                    passkey: None,
                    extra_params: std::collections::BTreeMap::new(),
                    ..Default::default()
                },
                "prowlarr",
                None,
                None,
            )
            .await;
    }

    let item = rt
        .media
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Enrich Show".into(),
            year: Some(2025),
            external_id: Some("tvdb:998877".into()),
            quality_profile: Some("default".into()),
            monitored: true,
            root_path: Some(tmp.0.join("tv")),
        })
        .await
        .expect("add series");

    let now = chrono::Utc::now();
    for (idx, indexer_id) in ["irc:btn", "btn-rpc", "prowlarr:2"].iter().enumerate() {
        rt.db
            .insert_grab_history(&monarr_core::GrabHistoryRecord {
                id: format!("gh-{idx}"),
                indexer_id: (*indexer_id).to_string(),
                catalog_item_id: item.id.clone(),
                node_id: None,
                info_hash: Some(format!("hash-{idx}")),
                release_title: format!("Enrich.Show.S01E0{}", idx + 1),
                score: 100,
                outcome: "snatched".into(),
                reason: Some("matched".into()),
                created_at: now + chrono::Duration::seconds(idx as i64),
            })
            .await
            .expect("insert grab history");
    }
    rt.db
        .insert_blocklist_entry(&monarr_db::BlocklistEntryRow {
            id: "bl-prowlarr".into(),
            catalog_item_id: Some(item.id.clone()),
            node_ids: vec![],
            source_title: "Bad.Release.1080p".into(),
            info_hash: None,
            protocol: "torrent".into(),
            indexer: Some("prowlarr:2".into()),
            quality_json: json!({}),
            languages_json: json!([]),
            message: Some("rejected".into()),
            created_at: now,
        })
        .await
        .expect("insert blocklist");

    let hist = rt
        .activity_history(None, 50)
        .await
        .expect("activity_history");
    let rows = hist.as_array().expect("array");
    let by_id = |iid: &str| {
        rows.iter()
            .find(|r| r["indexer_id"] == iid)
            .expect("matching history row")
    };
    assert_eq!(by_id("irc:btn")["indexer_name"], "BTN");
    assert_eq!(by_id("irc:btn")["indexer_channel"], "IRC");
    assert_eq!(by_id("btn-rpc")["indexer_name"], "BTN");
    assert_eq!(by_id("btn-rpc")["indexer_channel"], "API");
    #[cfg(feature = "indexers")]
    {
        assert_eq!(by_id("prowlarr:2")["indexer_name"], "TorrentLeech");
        assert_eq!(by_id("prowlarr:2")["indexer_channel"], "Prowlarr");
    }

    let bl = rt.blocklist_list(None).await.expect("blocklist_list");
    let bl_rows = bl.as_array().expect("blocklist array");
    assert_eq!(bl_rows[0]["indexer"], "prowlarr:2");
    #[cfg(feature = "indexers")]
    {
        assert_eq!(bl_rows[0]["indexer_name"], "TorrentLeech");
        assert_eq!(bl_rows[0]["indexer_channel"], "Prowlarr");
    }

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(all(feature = "collections", feature = "plex"))]
#[tokio::test]
async fn kometa_overlay_apply_reports_plex_status_eligible_counts_and_reason() {
    let tmp = TempDirGuard::new("monarr-overlay-shape");
    let rt = build_test_runtime(&tmp.0).await;
    for id in [ModuleId::Collections, ModuleId::Plex] {
        rt.toggle_module(id, true).await.expect("enable module");
    }

    // 1. Plex unconfigured -> returns diagnostic fields with plex_configured=false and reason.
    let unconf = rt
        .kometa_overlay_apply(json!({ "dry_run": true }))
        .await
        .expect("overlay apply unconfigured");
    assert_eq!(unconf["dry_run"], true);
    assert_eq!(unconf["plex_configured"], false);
    assert_eq!(unconf["eligible_plex_items"], 0);
    assert_eq!(unconf["applied"], 0);
    assert_eq!(unconf["skipped"], 0);
    assert_eq!(unconf["count"], 0);
    assert!(unconf["reason"]
        .as_str()
        .is_some_and(|s| s.contains("Plex")));
    assert!(unconf["results"].is_array());

    // 2. Plex configured with 0 synced items -> plex_configured=true, actionable reason.
    {
        let mut cfg = rt.config.write().await;
        cfg.plex.url = Some("http://127.0.0.1:32400".into());
        cfg.plex.token = Some(SecretString::new("test-plex-token"));
        rt.plex.update_config(&cfg);
    }
    let no_items = rt
        .kometa_overlay_apply(json!({ "dry_run": false }))
        .await
        .expect("overlay apply configured empty");
    assert_eq!(no_items["dry_run"], false);
    assert_eq!(no_items["plex_configured"], true);
    assert_eq!(no_items["eligible_plex_items"], 0);
    assert_eq!(no_items["applied"], 0);
    assert_eq!(no_items["skipped"], 0);
    assert!(no_items["reason"]
        .as_str()
        .is_some_and(|s| s.contains("synced")));

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(all(feature = "collections", feature = "plex"))]
#[tokio::test]
async fn kometa_fetch_original_hides_restricted_posters_like_absent_ids() {
    use monarr_arr::postops::kometa::overlays::OverlayOriginalsStore;
    let tmp = TempDirGuard::new("monarr-p13a-originals");
    let rt = build_test_runtime(&tmp.0).await;
    for id in [ModuleId::Collections, ModuleId::Plex] {
        rt.toggle_module(id, true).await.expect("enable module");
    }
    let now = chrono::Utc::now().to_rfc3339();
    let root = tmp.0.join("movies").to_string_lossy().into_owned();
    rt.db
        .with_conn(move |conn| {
            for id in ["p13a-direct", "p13a-linked"] {
                conn.execute(
                    "INSERT INTO catalog_items (id, kind, title, root_path, created_at, updated_at)
                     VALUES (?1, 'movie', 'Synthetic Twin', ?2, ?3, ?3)",
                    monarr_db::rusqlite::params![id, root, now],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            conn.execute(
                "INSERT INTO plex_items (rating_key, section_key, item_type, title, catalog_item_id, updated_at)
                 VALUES ('rk-p13a-linked', '1', 'movie', 'Synthetic Twin', 'p13a-linked', ?1),
                        ('rk-p13a-plex-only', '1', 'movie', 'Synthetic Twin', NULL, ?1)",
                monarr_db::rusqlite::params![now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .expect("seed catalog and plex rows");
    let store = rt.kometa.compositor().originals_store();
    for key in ["p13a-direct", "rk-p13a-linked", "rk-p13a-plex-only"] {
        store
            .write_atomic(
                &OverlayOriginalsStore::sanitized_rel_path(key, "image/jpeg"),
                &[0xFF, 0xD8, 0xFF, 0xE0],
            )
            .expect("write original poster");
    }
    let fetch =
        |id: &'static str| rt.kometa_overlay_preview(id, json!({ "__fetch_original": true }));
    let probes = ["p13a-direct", "p13a-linked", "rk-p13a-linked"];
    for id in probes.into_iter().chain(["rk-p13a-plex-only"]) {
        let ok = fetch(id).await.expect("visible original is served");
        assert_eq!(ok["bytes"], json!(4), "{id}");
    }

    rt.db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE catalog_items SET kind = 'adult' WHERE id LIKE 'p13a-%'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .expect("restrict catalog rows");
    let absent = fetch("p13a-absent").await.expect_err("absent id");
    let baseline = absent.to_string().replace("p13a-absent", "<id>");
    assert!(matches!(absent, MonarrError::NotFound(_)), "{absent:?}");
    for id in probes {
        let err = fetch(id)
            .await
            .expect_err("restricted original must be hidden");
        assert!(matches!(err, MonarrError::NotFound(_)), "{id}: {err:?}");
        assert_eq!(err.to_string().replace(id, "<id>"), baseline, "{id}");
    }
    let open = fetch("rk-p13a-plex-only")
        .await
        .expect("unrestricted Plex-only original");
    assert_eq!(open["rating_key"], json!("rk-p13a-plex-only"));

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "bt-external")]
#[tokio::test]
async fn qbit_tuner_loopback_preview_apply_and_rollback_are_guarded() {
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let writes = Arc::new(AtomicUsize::new(0));
    let threads = Arc::new(AtomicI64::new(4));
    // Simulate an independent WebUI edit immediately after the next
    // preferences snapshot, without relying on a timing delay.
    let edit_after_read = Arc::new(AtomicI64::new(0));
    let edit_after_read_srv = Arc::clone(&edit_after_read);
    let lose_reply = Arc::new(AtomicBool::new(false));
    let lose_reply_srv = Arc::clone(&lose_reply);
    let hold_next_prefs_read = Arc::new(AtomicBool::new(false));
    let hold_next_prefs_read_srv = Arc::clone(&hold_next_prefs_read);
    let prefs_read_started = Arc::new(tokio::sync::Notify::new());
    let prefs_read_started_srv = Arc::clone(&prefs_read_started);
    let release_prefs_read = Arc::new(tokio::sync::Notify::new());
    let release_prefs_read_srv = Arc::clone(&release_prefs_read);
    let writes_srv = Arc::clone(&writes);
    let threads_srv = Arc::clone(&threads);
    let server = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let mut sock = BufReader::new(sock);
            let mut first = String::new();
            sock.read_line(&mut first).await.unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                if sock.read_line(&mut header).await.unwrap() == 0 || header == "\r\n" {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            assert!(length < 4096);
            let mut payload = vec![0; length];
            sock.read_exact(&mut payload).await.unwrap();
            let body = if first.starts_with("GET /api/v2/sync/maindata") {
                json!({"rid": 1, "full_update": true,
                    "server_state": {
                        "dl_info_speed": 10485760,
                        "dl_info_data": 1048576,
                        "up_info_data": 524288,
                        "total_wasted_session": 4096
                    }
                })
                .to_string()
            } else if first.starts_with("GET /api/v2/app/preferences") {
                if hold_next_prefs_read_srv.swap(false, Ordering::SeqCst) {
                    prefs_read_started_srv.notify_one();
                    release_prefs_read_srv.notified().await;
                }
                let observed = threads_srv.load(Ordering::SeqCst);
                let edit = edit_after_read_srv.swap(0, Ordering::SeqCst);
                if edit != 0 {
                    threads_srv.store(edit, Ordering::SeqCst);
                }
                json!({"hashing_threads": observed}).to_string()
            } else if first.starts_with("POST /api/v2/app/setPreferences") {
                let (_, form) = url::form_urlencoded::parse(&payload)
                    .find(|(k, _)| k == "json")
                    .unwrap();
                let patch: Value = serde_json::from_str(&form).unwrap();
                assert_eq!(patch.as_object().unwrap().len(), 1);
                threads_srv.store(patch["hashing_threads"].as_i64().unwrap(), Ordering::SeqCst);
                writes_srv.fetch_add(1, Ordering::SeqCst);
                if lose_reply_srv.swap(false, Ordering::SeqCst) {
                    continue; // The preference took effect before the disconnect.
                }
                "Ok.".to_owned()
            } else {
                "{}".to_owned()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(response.as_bytes()).await;
        }
    });
    let tmp = TempDirGuard::new("monarr-qbit-tuner");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: Some("testbox".into()),
        url: format!("http://{addr}"),
        username: String::new(),
        password: SecretString::new(""),
        tuner_enabled: true,
        tuner_dry_run: true,
        read_only: false,
        ..Default::default()
    });
    let key = MonarrRuntime::qbit_tuner_key(cfg.clients.qbittorrent.as_ref().unwrap());
    let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
    let seeded_account = monarr_db::TrackerAccountStateRecord {
        tracker_domain: "example.invalid".into(),
        hnr_count: 2,
        bonus_points: 1234.5,
        lumens: 67.25,
        user_class: "Power User".into(),
        last_web_login_at: Some(
            chrono::DateTime::parse_from_rfc3339("2026-01-15T11:30:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        ),
        synced_at: chrono::DateTime::parse_from_rfc3339("2026-01-15T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc),
    };
    rt.db
        .upsert_tracker_account_state(&seeded_account)
        .await
        .unwrap();
    let assert_tracker_account_persisted = |actual: monarr_db::TrackerAccountStateRecord| {
        assert_eq!(actual.tracker_domain, seeded_account.tracker_domain);
        assert_eq!(actual.hnr_count, seeded_account.hnr_count);
        assert_eq!(actual.bonus_points, seeded_account.bonus_points);
        assert_eq!(actual.lumens, seeded_account.lumens);
        assert_eq!(actual.user_class, seeded_account.user_class);
        assert_eq!(actual.last_web_login_at, seeded_account.last_web_login_at);
        assert_eq!(actual.synced_at, seeded_account.synced_at);
    };
    let qb = rt.transfers.qbit_backend(Some("testbox")).await.unwrap();
    qb.sync_maindata_detailed().await.unwrap();
    let control = |req| rt.qbit_tuner_control("testbox", req);
    let preview = control(json!({"action":"apply","dry_run":false}))
        .await
        .unwrap();
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["applied"], false);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert!(rt.db.get_kv(&key).await.unwrap().is_none());

    // Interrupt an actual running dry-run preview deterministically during
    // the loopback preferences read, cancel the future, then rebuild with
    // the same local DB and config before any apply.
    let baseline_state = qb.cached_server_state().await;
    let baseline_prefs = qb.get_safe_preferences().await.unwrap();
    hold_next_prefs_read.store(true, Ordering::SeqCst);
    {
        let interrupted_preview = control(json!({"action":"apply","dry_run":true}));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                res = interrupted_preview => {
                    panic!("preview completed before loopback read interruption: {res:?}");
                }
                _ = prefs_read_started.notified() => {}
            }
        })
        .await
        .expect("preview reached loopback preferences read");
    }
    release_prefs_read.notify_one();
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert!(rt.db.get_kv(&key).await.unwrap().is_none());

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(qb);
    drop(rt);

    let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
    let qb = rt.transfers.qbit_backend(Some("testbox")).await.unwrap();
    qb.sync_maindata_detailed().await.unwrap();
    let reloaded_state = qb.cached_server_state().await;
    assert_eq!(reloaded_state.dl_info_data, baseline_state.dl_info_data);
    assert_eq!(reloaded_state.up_info_data, baseline_state.up_info_data);
    assert_eq!(
        reloaded_state.total_wasted_session,
        baseline_state.total_wasted_session
    );
    let reloaded_prefs = qb.get_safe_preferences().await.unwrap();
    assert_eq!(
        reloaded_prefs.hashing_threads,
        baseline_prefs.hashing_threads
    );
    assert_eq!(threads.load(Ordering::SeqCst), 4);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert!(rt.db.get_kv(&key).await.unwrap().is_none());
    let status_after_reload = rt.qbit_tuner_status("testbox").await.unwrap();
    assert_eq!(status_after_reload["dry_run"], true);
    assert_eq!(status_after_reload["recovery_required"], false);
    assert_eq!(status_after_reload["rollback_available"], false);
    assert!(status_after_reload["active_trial"].is_null());
    let reloaded_account = rt
        .db
        .get_tracker_account_state("example.invalid")
        .await
        .unwrap()
        .expect("tracker account state persisted across reboot");
    assert_tracker_account_persisted(reloaded_account);

    let control = |req| rt.qbit_tuner_control("testbox", req);
    let repeat_preview = control(json!({"action":"apply","dry_run":true}))
        .await
        .unwrap();
    assert_eq!(repeat_preview["dry_run"], true);
    assert_eq!(repeat_preview["applied"], false);
    assert_eq!(repeat_preview["patch"], preview["patch"]);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    assert!(rt.db.get_kv(&key).await.unwrap().is_none());
    let after_repeat_account = rt
        .db
        .get_tracker_account_state("example.invalid")
        .await
        .unwrap()
        .expect("tracker account state persisted after repeat preview");
    assert_tracker_account_persisted(after_repeat_account);

    control(json!({"action":"set_dry_run","dry_run":false}))
        .await
        .unwrap();
    // An administrator independently choosing the same value as our
    // proposal must not give us permission to undo their edit later.
    let manual = preview["patch"]["hashing_threads"].as_i64().unwrap();
    edit_after_read.store(manual, Ordering::SeqCst);
    assert!(matches!(
        control(json!({"action":"apply"})).await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(Value::Null));
    assert_eq!(
        control(json!({"action":"rollback"})).await.unwrap()["applied"],
        false
    );
    assert_eq!(threads.load(Ordering::SeqCst), manual);
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    threads.store(4, Ordering::SeqCst);
    let (first, second) = tokio::join!(
        control(json!({"action":"apply"})),
        control(json!({"action":"apply"}))
    );
    let first = first.unwrap();
    let second = second.unwrap();
    assert_ne!(first["applied"], second["applied"]);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    let chosen = threads.swap(8, Ordering::SeqCst);
    assert_ne!(chosen, 4);
    assert!(matches!(
        control(json!({"action":"rollback"})).await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    threads.store(chosen, Ordering::SeqCst);
    let rolled = control(json!({"action":"rollback"})).await.unwrap();
    assert_eq!(rolled["applied"], true);
    assert_eq!(threads.load(Ordering::SeqCst), 4);
    let duplicate = control(json!({"action":"rollback"})).await.unwrap();
    assert_eq!(duplicate["applied"], false);
    assert_eq!(writes.load(Ordering::SeqCst), 2);

    // Losing the rollback reply during a live trial also freezes evaluation
    // in the current process. Reconciliation observes the restored value.
    assert_eq!(
        control(json!({"action":"apply"})).await.unwrap()["applied"],
        true
    );
    lose_reply.store(true, Ordering::SeqCst);
    assert!(control(json!({"action":"rollback"})).await.is_err());
    let interrupted = rt.qbit_tuner_status("testbox").await.unwrap();
    assert_eq!(interrupted["recovery_required"], true);
    assert!(interrupted["active_trial"].is_null());
    assert!(control(json!({"action":"step"})).await.is_err());
    assert_eq!(
        control(json!({"action":"rollback"})).await.unwrap()["applied"],
        false
    );
    assert_eq!(writes.load(Ordering::SeqCst), 4);

    // A new manual value wins over a previous trial. The operator can
    // discard stale rollback data without restoring the intermediate value.
    assert_eq!(
        control(json!({"action":"apply"})).await.unwrap()["applied"],
        true
    );
    rt.cp_qbit_instance_preferences_patch("testbox", json!({"hashing_threads":8}))
        .await
        .unwrap();
    assert!(control(json!({"action":"rollback"})).await.is_err());
    let before = writes.load(Ordering::SeqCst);
    let preview = control(json!({"action":"abandon","dry_run":true}))
        .await
        .unwrap();
    assert_eq!(preview["abandoned"], false);
    assert_eq!(preview["status"]["rollback_available"], true);
    let abandoned = control(json!({"action":"abandon"})).await.unwrap();
    assert_eq!(abandoned["abandoned"], true);
    assert!(abandoned["status"]["active_trial"].is_null());
    assert_eq!(abandoned["status"]["rollback_available"], false);
    assert_eq!(threads.load(Ordering::SeqCst), 8);
    assert_eq!(writes.load(Ordering::SeqCst), before);
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(Value::Null));

    // Lost apply response. Persist only the dial and the reversible values.
    lose_reply.store(true, Ordering::SeqCst);
    assert!(control(json!({"action":"apply"})).await.is_err());
    let after = threads.load(Ordering::SeqCst);
    assert_ne!(after, 8);
    let saved = json!({"dial":"hashing_threads","before":8,"after":after});
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(saved.clone()));
    assert!(control(json!({"action":"step"})).await.is_err());
    assert_eq!(writes.load(Ordering::SeqCst), before + 1);

    // Reusing an instance name for a new endpoint must never inherit a
    // previous trial or its live-mode authorization.
    let mut replacement = cfg.clone();
    replacement.clients.qbittorrent.as_mut().unwrap().url = "http://127.0.0.1:9".into();
    *rt.config.write().await = replacement.clone();
    rt.reconcile_external_transfer_backends(&replacement)
        .await
        .unwrap();
    let other = rt.qbit_tuner_status("testbox").await.unwrap();
    assert_eq!(other["rollback_available"], false);
    assert_eq!(other["dry_run"], true);
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(saved.clone()));
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(qb);
    drop(rt);

    // A fresh runtime must detect an unfinished trial without resuming the
    // sample window or restoring the previous live mode.
    let rt = MonarrRuntime::build(cfg).await.unwrap();
    let control = |req| rt.qbit_tuner_control("testbox", req);
    let status = rt.qbit_tuner_status("TestBox").await.unwrap();
    assert_eq!(status["recovery_required"], true);
    assert_eq!(status["rollback_available"], true);
    assert!(status["active_trial"].is_null());
    assert_eq!(status["dry_run"], true);
    assert_eq!(
        control(json!({"action":"rollback"})).await.unwrap()["applied"],
        false
    );
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(saved.clone()));
    control(json!({"action":"set_dry_run","dry_run":false}))
        .await
        .unwrap();
    assert!(control(json!({"action":"apply"})).await.is_err());
    threads.store(2, Ordering::SeqCst);
    assert!(control(json!({"action":"rollback"})).await.is_err());
    assert_eq!(writes.load(Ordering::SeqCst), before + 1);

    // A recovered rollback must also detect changes that happen after
    // its initial check. Preserve the manual value and the original undo.
    threads.store(after, Ordering::SeqCst);
    edit_after_read.store(2, Ordering::SeqCst);
    assert!(matches!(
        control(json!({"action":"rollback"})).await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(threads.load(Ordering::SeqCst), 2);
    assert_eq!(writes.load(Ordering::SeqCst), before + 1);
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(saved.clone()));

    // A lost rollback reply must not cause another POST when a fresh
    // preferences read proves the original value already took effect.
    threads.store(after, Ordering::SeqCst);
    lose_reply.store(true, Ordering::SeqCst);
    assert!(control(json!({"action":"rollback"})).await.is_err());
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(saved));
    assert_eq!(threads.load(Ordering::SeqCst), 8);
    let resolved = control(json!({"action":"rollback"})).await.unwrap();
    assert_eq!(resolved["applied"], false);
    assert_eq!(resolved["status"]["recovery_required"], false);
    assert_eq!(resolved["status"]["rollback_available"], false);
    assert_eq!(writes.load(Ordering::SeqCst), before + 2);
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(Value::Null));

    // Restoration by the operator after our initial read is sufficient.
    // Consume the undo without replaying the already-completed write.
    let qb = rt.transfers.qbit_backend(Some("testbox")).await.unwrap();
    qb.sync_maindata_detailed().await.unwrap();
    assert_eq!(
        control(json!({"action":"apply"})).await.unwrap()["applied"],
        true
    );
    edit_after_read.store(8, Ordering::SeqCst);
    let restored = control(json!({"action":"rollback"})).await.unwrap();
    assert_eq!(restored["applied"], false);
    assert_eq!(restored["status"]["rollback_available"], false);
    assert_eq!(threads.load(Ordering::SeqCst), 8);
    assert_eq!(writes.load(Ordering::SeqCst), before + 3);
    assert_eq!(rt.db.get_kv(&key).await.unwrap(), Some(Value::Null));
    server.abort();
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "bt-external")]
#[tokio::test]
async fn qbit_531_managed_hook_tuner_db_and_read_only_guards() {
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir_path = std::env::temp_dir().join(format!("monarr-qbit531-rt-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir_path).expect("tempdir");
    let _guard = TempDirGuard(dir_path.clone());
    let profile_dir = dir_path.join("qbit-profile");
    let hook_secret_path = dir_path.join("hook.secret");
    let dl_root = dir_path.join("downloads");
    std::fs::create_dir_all(&dl_root).unwrap();

    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = dir_path.join("data");
    cfg.storage.download_roots = vec![dl_root.clone()];
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: Some("seedbox".into()),
        url: "http://127.0.0.1:1".into(),
        username: "admin".into(),
        mode: monarr_core::QbittorrentMode::Managed,
        profile_dir: Some(profile_dir.to_string_lossy().to_string()),
        hook_enabled: true,
        hook_secret_path: Some(hook_secret_path.to_string_lossy().to_string()),
        read_only: false,
        ..Default::default()
    });
    cfg.clients
        .qbittorrent_instances
        .push(monarr_core::config::QbittorrentConfig {
            id: Some("ro-node".into()),
            url: "http://127.0.0.1:2".into(),
            username: "admin".into(),
            read_only: true,
            ..Default::default()
        });

    let rt = MonarrRuntime::build(cfg).await.expect("runtime build");

    // 1. init_config writes MigrationVersion=12, seals random qbt_ key in vault, writes 0600 hook secret, never leaks raw secret.
    let init = rt
        .qbit_managed_action("seedbox", json!({ "action": "init_config" }))
        .await
        .expect("init_config");
    assert_eq!(init["ok"], true);
    assert_eq!(init["vault_key"], "clients.qbittorrent.seedbox.api_key");
    assert_eq!(init["hook_secret_written"], true);
    let init_text = serde_json::to_string(&init).unwrap();
    assert!(
        !init_text.contains("qbt_"),
        "init_config JSON must never leak raw qbt_ API key"
    );
    let stored_key = rt
        .open_vault_secret_opt("clients.qbittorrent.seedbox.api_key")
        .await
        .unwrap()
        .expect("vault api_key persisted");
    assert!(monarr_core::is_valid_qbit_api_key(
        stored_key.expose_secret()
    ));

    // 2. Upgrade guard blocks v5.4.0 and prereleases fail-closed.
    let v540_err = rt
        .qbit_managed_action(
            "seedbox",
            json!({ "action": "upgrade", "target_version": "v5.4.0", "dry_run": false }),
        )
        .await
        .unwrap_err();
    assert!(matches!(v540_err, MonarrError::Policy(_)));
    let pre_err = rt
        .qbit_managed_action(
            "seedbox",
            json!({ "action": "upgrade", "target_version": "v5.3.1rc1", "dry_run": false }),
        )
        .await
        .unwrap_err();
    assert!(matches!(pre_err, MonarrError::Policy(_)));
    let check_531 = rt
        .qbit_managed_action(
            "seedbox",
            json!({ "action": "check_upgrade", "target_version": "5.3.1" }),
        )
        .await
        .expect("check_upgrade");
    assert_eq!(check_531["upgrade_guard"]["allowed"], true);

    // 3. Hook ingest: rejects bad sig, replay (>30s), insecure perms, accepts valid HMAC & records telemetry.
    let secret = monarr_clients::qbit_hook::read_hook_secret_file(&hook_secret_path).unwrap();
    let body = br#"{"instance_id":"seedbox","event":"finished","torrent_id":"deadbeef01","category":"tv-btn"}"#;
    let now = chrono::Utc::now().timestamp();
    let good_sig =
        monarr_clients::qbit_hook::sign_hook_payload(secret.expose_secret().as_bytes(), now, body);
    assert!(rt
        .qbit_hook_ingest("seedbox", &now.to_string(), "sha256=bad", body)
        .await
        .is_err());
    let old_ts = now - 60;
    let old_sig = monarr_clients::qbit_hook::sign_hook_payload(
        secret.expose_secret().as_bytes(),
        old_ts,
        body,
    );
    assert!(rt
        .qbit_hook_ingest("seedbox", &old_ts.to_string(), &old_sig, body)
        .await
        .is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_secret_path, std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(rt
            .qbit_hook_ingest("seedbox", &now.to_string(), &good_sig, body)
            .await
            .is_err());
        std::fs::set_permissions(&hook_secret_path, std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }

    let accepted = rt
        .qbit_hook_ingest("seedbox", &now.to_string(), &good_sig, body)
        .await
        .expect("valid hook accepted");
    assert_eq!(accepted["accepted"], true);
    assert_eq!(accepted["event"], "finished");
    assert_eq!(accepted["torrent_id"], "deadbeef01");

    let managed_st = rt
        .qbit_managed_status("seedbox")
        .await
        .expect("managed status");
    assert_eq!(managed_st["hook_status"]["enabled"], true);
    assert_eq!(managed_st["hook_status"]["total_hooks"], 1);
    assert_eq!(managed_st["hook_status"]["last_event"], "finished");

    // 4. Tuner defaults (disabled + dry_run=true) & control transitions + read_only fail-closed.
    let ts0 = rt.qbit_tuner_status("seedbox").await.expect("tuner status");
    assert_eq!(ts0["enabled"], false);
    assert_eq!(ts0["dry_run"], true);
    let ts1 = rt
        .qbit_tuner_control("seedbox", json!({ "action": "enable" }))
        .await
        .expect("tuner enable");
    assert_eq!(ts1["status"]["enabled"], true);
    assert_eq!(ts1["status"]["dry_run"], true);
    let ts2 = rt
        .qbit_tuner_control(
            "seedbox",
            json!({ "action": "set_dry_run", "dry_run": false }),
        )
        .await
        .expect("tuner set_dry_run");
    assert_eq!(ts2["status"]["dry_run"], false);

    // read_only instance rejects mutating controls fail-closed.
    assert!(matches!(
        rt.qbit_session_control("ro-node", "pause").await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.qbit_tuner_control("ro-node", json!({ "action": "enable" }))
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.qbit_managed_action("ro-node", json!({ "action": "stop" }))
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.qbit_rotate_api_key("ro-node").await,
        Err(MonarrError::Policy(_))
    ));

    // 5. Fleet IP audit & db health (non-existent torrents.db returns exists=false).
    let ip_audit = rt.qbit_fleet_ip_audit().await.expect("ip audit");
    assert_eq!(ip_audit["max_allowed"], 3);
    assert_eq!(ip_audit["exceeded"], false);
    let db_h = rt.qbit_db_health("seedbox").await.expect("db health");
    assert_eq!(db_h["exists"], false);

    // 6. Local torrent_create enforces canonical root confinement & BTN preflight when maker is compiled.
    #[cfg(feature = "maker")]
    {
        assert!(matches!(
            rt.torrent_create(json!({
                "mode": "local",
                "source_path": "/etc/passwd",
                "dry_run": true
            }))
            .await,
            Err(MonarrError::Policy(_))
        ));
        let media_file = dl_root.join("Show.S01E01.1080p.WEB-DL-NTb.mkv");
        std::fs::write(&media_file, b"sample-video-payload-123456").unwrap();
        let created = rt
            .torrent_create(json!({
                "mode": "local",
                "source_path": media_file.to_string_lossy(),
                "trackers": ["https://landof.tv/secretpasskey123/announce"],
                "private": true,
                "btn_preflight": true
            }))
            .await
            .expect("local torrent_create");
        assert_eq!(created["ok"], true);
        assert_eq!(created["private"], true);
        assert_eq!(created["btn_preflight"]["ok"], true);
        let path = std::path::Path::new(created["output_path"].as_str().unwrap());
        let first = std::fs::read(path).unwrap();
        for preview in [true, false] {
            let result = rt
                .torrent_create(json!({
                    "mode": "local",
                    "source_path": media_file.to_string_lossy(),
                    "fail_if_exists": true,
                    "dry_run": preview,
                }))
                .await;
            assert!(
                matches!(result, Err(MonarrError::Policy(msg)) if msg.contains("already exists"))
            );
        }
        assert_eq!(std::fs::read(path).unwrap(), first);
        assert!(
            !serde_json::to_string(&created)
                .unwrap()
                .contains("secretpasskey123"),
            "torrent_create response must never leak tracker passkey"
        );
    }

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "bt-external")]
#[tokio::test]
async fn qbit_boot_resolves_vault_placeholders_for_primary_and_fleet_api_keys() {
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir_path =
        std::env::temp_dir().join(format!("monarr-qbit531-boot-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir_path).expect("tempdir");
    let _guard = TempDirGuard(dir_path.clone());
    let data_dir = dir_path.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let primary_key = "qbt_0000000000000000000000000001";
    let fleet_key = "qbt_0000000000000000000000000002";
    assert!(monarr_core::is_valid_qbit_api_key(primary_key));
    assert!(monarr_core::is_valid_qbit_api_key(fleet_key));

    // Pre-seed SQLite Vault directly and drop the exclusive DB handle before booting
    // MonarrRuntime (simulating restart with `${secret:...}` templates in monarr.toml).
    {
        let mut seed_cfg = MonarrConfig::default();
        seed_cfg.general.data_dir = data_dir.clone();
        seed_cfg.rebase_default_data_paths();
        let seed_db = Database::open(&seed_cfg.resolved_db_path()).expect("seed db");
        let key_file_env = std::env::var("MONARR_VAULT_KEY_FILE").ok();
        let key_env = std::env::var("MONARR_VAULT_KEY").ok();
        let (vault, _) = init_persistent_vault(
            &seed_cfg.general.data_dir,
            key_file_env.as_deref(),
            key_env.as_deref(),
        )
        .expect("seed vault");
        for (slot, val, label) in [
            (
                "clients.qbittorrent.primary.api_key",
                primary_key,
                "Primary API Key",
            ),
            (
                "clients.qbittorrent.primary.password",
                "primary-pass-123",
                "Primary Password",
            ),
            (
                "clients.qbittorrent.node2.api_key",
                fleet_key,
                "Node2 API Key",
            ),
            (
                "clients.qbittorrent.node2.password",
                "node2-pass-456",
                "Node2 Password",
            ),
        ] {
            let (ct, nonce) = vault.seal(slot, val).unwrap();
            let hint = mask_secret_hint(val);
            seed_db
                .upsert_vault_secret(slot, &ct, &nonce, label, &hint)
                .await
                .unwrap();
        }
        drop(seed_db);
    }

    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = data_dir;
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        id: Some("primary".into()),
        url: "http://127.0.0.1:1".into(),
        username: "admin".into(),
        password: SecretString::new("${secret:clients.qbittorrent.primary.password}"),
        api_key: Some(SecretString::new(
            "${secret:clients.qbittorrent.primary.api_key}",
        )),
        ..Default::default()
    });
    cfg.clients
        .qbittorrent_instances
        .push(monarr_core::config::QbittorrentConfig {
            id: Some("node2".into()),
            url: "http://127.0.0.1:2".into(),
            username: String::new(),
            password: SecretString::new("${secret:clients.qbittorrent.node2.password}"),
            api_key: Some(SecretString::new(
                "${secret:clients.qbittorrent.node2.api_key}",
            )),
            ..Default::default()
        });
    // Also verify an unset ${secret:...} placeholder on a 3rd instance boots cleanly without literal leak.
    cfg.clients
        .qbittorrent_instances
        .push(monarr_core::config::QbittorrentConfig {
            id: Some("unset-node".into()),
            url: "http://127.0.0.1:3".into(),
            username: "admin".into(),
            password: SecretString::new("${secret:clients.qbittorrent.unset.password}"),
            api_key: Some(SecretString::new(
                "${secret:clients.qbittorrent.unset.api_key}",
            )),
            ..Default::default()
        });

    let rt = MonarrRuntime::build(cfg)
        .await
        .expect("boot with placeholders");
    let live_cfg = rt.config.read().await;
    let p = live_cfg.clients.qbittorrent.as_ref().unwrap();
    assert_eq!(p.password.expose_secret(), "primary-pass-123");
    assert_eq!(
        p.api_key.as_ref().map(|s| s.expose_secret()),
        Some(primary_key)
    );
    let n2 = live_cfg
        .clients
        .qbittorrent_instances
        .iter()
        .find(|q| q.effective_instance_id() == "node2")
        .unwrap();
    assert_eq!(n2.password.expose_secret(), "node2-pass-456");
    assert_eq!(
        n2.api_key.as_ref().map(|s| s.expose_secret()),
        Some(fleet_key)
    );
    drop(live_cfg);

    // Verify all 3 backends initialized cleanly (no Config error on unresolved placeholder).
    assert_eq!(rt.transfers.qbit_backends().await.len(), 3);
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "mediaserver")]
#[test]
fn mediaserver_allowed_roots_collects_configured_roots_and_stays_fail_closed_when_empty() {
    let mut cfg = MonarrConfig::default();
    cfg.storage.media_roots = vec![std::path::PathBuf::from("/media/lib")];
    cfg.media.discovery_roots = vec![std::path::PathBuf::from("/media/extra")];
    cfg.media.tv_root = std::path::PathBuf::from("/media/tv");
    cfg.media.movie_root = std::path::PathBuf::from("/media/movies");
    cfg.media.music_root = std::path::PathBuf::from("/media/lib"); // duplicate
    cfg.media.book_root = std::path::PathBuf::new(); // empty

    let roots = collect_mediaserver_allowed_roots(&cfg);
    assert_eq!(
        roots,
        vec![
            std::path::PathBuf::from("/media/lib"),
            std::path::PathBuf::from("/media/extra"),
            std::path::PathBuf::from("/media/tv"),
            std::path::PathBuf::from("/media/movies"),
        ]
    );

    let mut empty_cfg = MonarrConfig::default();
    empty_cfg.storage.media_roots.clear();
    empty_cfg.media.discovery_roots.clear();
    empty_cfg.media.tv_root = std::path::PathBuf::new();
    empty_cfg.media.movie_root = std::path::PathBuf::new();
    empty_cfg.media.music_root = std::path::PathBuf::new();
    empty_cfg.media.book_root = std::path::PathBuf::new();
    assert!(collect_mediaserver_allowed_roots(&empty_cfg).is_empty());

    #[cfg(feature = "web")]
    {
        let (sess_hdr, sess_nonce) = monarr_web::internal_session_auth_header();
        let (lan_hdr, lan_nonce) = monarr_web::internal_lan_bypass_header();
        assert!(!sess_hdr.is_empty() && !sess_nonce.is_empty());
        assert!(!lan_hdr.is_empty() && !lan_nonce.is_empty());
    }
}

#[tokio::test]
async fn swarm_renewal_hides_configuration_and_reserves_pending_slot() {
    let tmp = TempDirGuard::new("monarr-swarm-renewal-vault");
    let rt = build_test_runtime(&tmp.0).await;
    let key = "swarm.renewal_source";
    let raw = json!({"url":"https://issuer.example/renew","token":"x".repeat(32)}).to_string();
    let stored = rt.secrets_set(key, json!({"value":raw})).await.unwrap();
    assert_eq!(stored["hint"], "••••");
    let pending = "swarm.renewal_pending";
    assert!(rt.secrets_set(pending, json!({"value":raw})).await.is_err());
    let (cipher, nonce) = rt.vault.seal(pending, "private-fixture").unwrap();
    rt.db
        .upsert_vault_secret(pending, &cipher, &nonce, "Mycelium pending", "")
        .await
        .unwrap();
    assert!(rt.secrets_delete(pending).await.is_err());
    let listed = rt.secrets_list().await.unwrap().to_string();
    for private in [pending, "private-fixture", "issuer.example", &raw] {
        assert!(!listed.contains(private));
    }
}

#[tokio::test]
async fn archive_vault_slots_preserve_exact_values_and_never_publish_suffixes() {
    let tmp = TempDirGuard::new("monarr-archive-vault");
    let rt = build_test_runtime(&tmp.0).await;
    let key = "usenet.archive.0123456789abcdef0123456789abcdef01234567";
    let password = "  fixture with spaces 4991  ";
    for invalid in ["usenet.archive.invalid", &key.to_uppercase()] {
        assert!(rt
            .secrets_set(invalid, json!({"value": password}))
            .await
            .is_err());
    }
    assert!(rt
        .secrets_set(key, json!({"value": "ø".repeat(513)}))
        .await
        .is_err());
    let saved = rt
        .secrets_set(key, json!({"value":password}))
        .await
        .unwrap();
    assert_eq!(saved["hint"], "••••");
    assert!(!saved.to_string().contains("4991"));
    let blob = rt.db.get_vault_secret_blob(key).await.unwrap().unwrap();
    assert_eq!(blob.hint, "••••");
    assert_eq!(
        rt.vault
            .open(key, &blob.ciphertext, &blob.nonce)
            .unwrap()
            .expose_secret(),
        password
    );
    // A restored generic slot may still have a suffix in the database.
    rt.db
        .upsert_vault_secret(key, &blob.ciphertext, &blob.nonce, "archive", "••••4991")
        .await
        .unwrap();
    let entries = rt.secrets_list().await.unwrap();
    let entry = entries["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["key"] == key)
        .unwrap();
    assert_eq!(entry["hint"], "••••");
    let err = rt.secrets_extract_passkey(json!({
        "key": key,
        "announce_url":"https://tracker.custompriv.org/announce?torrent_pass=0123456789abcdef0123456789abcdef"
    })).await.unwrap_err();
    assert!(err.to_string().contains("archive password slots"));
    rt.secrets_set(
        "usenet.archive.example.org.password",
        json!({"value":password}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn fresh_vault_can_stage_a_provider_password_without_enabling_a_queue() {
    let tmp = TempDirGuard::new("monarr-provider-vault");
    let rt = build_test_runtime(&tmp.0).await;
    let key = "usenet.primary.password";
    let slot = |list: &Value| {
        let entries = list["secrets"].as_array().unwrap();
        let mut matches = entries.iter().filter(|s| s["key"] == key);
        let provider = matches.next().unwrap().clone();
        assert!(matches.next().is_none());
        assert_eq!(provider["verifies_live"], false);
        assert_eq!(provider["known"], true);
        provider
    };
    let initial = rt.secrets_list().await.unwrap();
    assert_eq!(slot(&initial)["configured"], false);
    let password = "generated-nntp-credential-1234";
    let saved = rt
        .secrets_set(key, json!({"value": password}))
        .await
        .unwrap();
    assert_eq!(saved["wired"], false);
    assert!(saved["verify_result"].is_null());
    let list = rt.secrets_list().await.unwrap();
    assert_eq!(slot(&list)["configured"], true);
    let mut cfg = MonarrConfig {
        usenet: serde_json::from_value(json!({
            "servers": [{"name":"primary","host":"news.invalid","username":"fixture",
                         "password":"${secret:usenet.primary.password}"}]
        }))
        .unwrap(),
        ..Default::default()
    };
    resolve_config_vault_placeholders(&rt.db, &rt.vault, &mut cfg).await;
    assert_eq!(
        cfg.usenet.servers[0]
            .password
            .as_ref()
            .unwrap()
            .expose_secret(),
        password
    );
    assert!(!cfg.web.usenet_compat.enabled);
    assert!(cfg.web.usenet_compat.api_key.is_none());
    assert!(!json!([saved, list, cfg.usenet])
        .to_string()
        .contains(password));
}

#[tokio::test]
async fn unresolved_vault_placeholders_are_cleared_instead_of_leaking_literals() {
    let db = Database::open_in_memory().expect("in-memory db");
    let vault = SecretVault::from_raw_key([0x5A; 32]);
    let (ct, nonce) = vault
        .seal("web.torznab_api_key", "resolved-torznab")
        .unwrap();
    db.upsert_vault_secret(
        "web.torznab_api_key",
        &ct,
        &nonce,
        "Torznab Key",
        &mask_secret_hint("resolved-torznab"),
    )
    .await
    .unwrap();

    let mut cfg = MonarrConfig::default();
    cfg.web.auth_token = Some(SecretString::new("${secret:web.auth_token}"));
    cfg.web.torznab_api_key = Some(SecretString::new("${secret:web.torznab_api_key}"));
    cfg.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        password: SecretString::new("${secret:clients.qbittorrent.missing.password}"),
        api_key: Some(SecretString::new(
            "${secret:clients.qbittorrent.missing.api_key}",
        )),
        ..Default::default()
    });

    cfg.usenet = serde_json::from_value(json!({
        "servers": [{"name":"fixture", "host":"news.invalid", "username":"test",
                     "password":"${secret:usenet.missing.password}"}],
        "queues": [{"id":"fixture", "api_key":"${secret:web.torznab_api_key}",
                    "password":"${secret:clients.missing.password}"}]
    }))
    .unwrap();
    resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;
    assert!(cfg.usenet.servers[0].password.as_ref().unwrap().is_empty());
    assert_eq!(
        cfg.usenet.queues[0]
            .api_key
            .as_ref()
            .unwrap()
            .expose_secret(),
        "${secret:web.torznab_api_key}"
    );
    assert_eq!(
        cfg.usenet.queues[0]
            .password
            .as_ref()
            .unwrap()
            .expose_secret(),
        "${secret:clients.missing.password}"
    );
    assert!(!serde_json::to_string(&cfg.usenet)
        .unwrap()
        .contains("resolved-torznab"));

    assert!(
        cfg.web.auth_token.is_none(),
        "unresolved Option<SecretString> template must clear to None"
    );
    assert_eq!(
        cfg.web.torznab_api_key.as_ref().map(|s| s.expose_secret()),
        Some("resolved-torznab")
    );
    let qb = cfg.clients.qbittorrent.as_ref().unwrap();
    assert!(
        qb.password.expose_secret().is_empty(),
        "unresolved SecretString template must clear to empty string"
    );
    assert!(qb.api_key.is_none());
}

#[tokio::test]
async fn usenet_cutover_rejects_enabled_legacy_queues_with_redacted_error_and_grants_no_roots() {
    use monarr_core::config::{UsenetQueueConfig, UsenetQueueDriver};

    let tmp = TempDirGuard::new("monarr-usenet-cutover");
    let legacy_root = tmp.0.join("secret-legacy-queue-root");
    let native_dir = tmp.0.join("native-usenet");
    let allowed_dl = tmp.0.join("allowed-downloads");

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.usenet = true;
    cfg.modules.web = false;
    cfg.storage.download_roots = vec![allowed_dl.clone()];
    cfg.usenet.download_dir = native_dir.clone();
    cfg.usenet.queues.push(UsenetQueueConfig {
        id: "secret-sab-id".into(),
        driver: UsenetQueueDriver::Sabnzbd,
        enabled: true,
        url: "https://sab.secret-host.invalid:8080/api".into(),
        username: Some("secret-sab-user".into()),
        api_key: Some(SecretString::new("secret-sab-apikey-12345")),
        password: Some(SecretString::new("secret-sab-password-67890")),
        local_root: legacy_root.clone(),
        ..Default::default()
    });

    // Neither enabled nor disabled legacy queues may expand filesystem download roots.
    let roots_with_enabled = configured_download_roots_for_config(&cfg);
    assert!(!roots_with_enabled.contains(&legacy_root));
    assert!(roots_with_enabled.contains(&allowed_dl));
    assert!(roots_with_enabled.contains(&native_dir));

    let err = MonarrRuntime::build(cfg.clone())
        .await
        .err()
        .expect("enabled legacy usenet queue must be refused");
    assert!(matches!(err, MonarrError::Config(_)), "got {err:?}");
    let msg = err.to_string();
    assert!(
        msg.contains("usenet.queues") && msg.contains("usenet.servers"),
        "expected actionable native migration error, got: {msg}"
    );
    for sensitive in [
        "secret-sab-id",
        "secret-host.invalid",
        "secret-sab-user",
        "secret-sab-apikey-12345",
        "secret-sab-password-67890",
        "secret-legacy-queue-root",
    ] {
        assert!(
            !msg.contains(sensitive),
            "config error leaked sensitive value '{sensitive}': {msg}"
        );
    }

    // Non-native default_instance is also refused with a redacted config error.
    let mut bad_default = test_monarr_config(&tmp.0);
    bad_default.modules.usenet = true;
    bad_default.modules.web = false;
    bad_default.usenet.default_instance = Some("secret-sab-id".into());
    let err_default = MonarrRuntime::build(bad_default)
        .await
        .err()
        .expect("non-native default_instance must be refused");
    assert!(
        matches!(err_default, MonarrError::Config(_)),
        "got {err_default:?}"
    );
    let msg_default = err_default.to_string();
    assert!(!msg_default.contains("secret-sab-id"));
    assert!(msg_default.contains("default_instance"));

    // Disabled legacy queue grants no filesystem roots and allows runtime build.
    cfg.usenet.queues[0].enabled = false;
    let roots_with_disabled = configured_download_roots_for_config(&cfg);
    assert!(!roots_with_disabled.contains(&legacy_root));
    let rt = MonarrRuntime::build(cfg)
        .await
        .expect("disabled legacy queue should not block runtime build");
    rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[test]
fn default_module_restart_policy_is_bounded_with_backoff() {
    let policy = default_module_restart_policy();
    assert!(policy.enabled);
    assert!(policy.max_restarts > 0 && policy.max_restarts <= 10);
    assert!(policy.base_backoff >= std::time::Duration::from_secs(1));
    assert!(policy.max_backoff >= policy.base_backoff);
    assert!(policy.stable_reset_after > std::time::Duration::ZERO);
}

#[cfg(unix)]
#[test]
fn init_persistent_vault_rejects_symlink_vault_key_and_decodes_hex_env() {
    let tmp = TempDirGuard::new("monarr-vault-symlink-hygiene");
    let hex_key = "ab".repeat(32);
    let decoded = decode_vault_key_env(&hex_key).expect("64-hex key decodes cleanly");
    assert_eq!(*decoded, [0xAB; 32]);

    let real_key = tmp.0.join("real.key");
    std::fs::write(&real_key, format!("{hex_key}\n")).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&real_key, std::fs::Permissions::from_mode(0o600)).unwrap();

    let data_dir = tmp.0.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let sym_plain = data_dir.join("vault.key");
    std::os::unix::fs::symlink(&real_key, &sym_plain).unwrap();
    assert!(
        init_persistent_vault(&data_dir, None, None).is_err(),
        "symlinked plain vault.key in data_dir must be rejected"
    );
}

#[cfg(feature = "media-movies")]
#[tokio::test]
async fn unified_search_add_serializes_competing_provider_ids_and_keeps_initial_bucket() {
    let tmp = TempDirGuard::new("monarr-unified-search-race");
    let rt = build_test_runtime(&tmp.0).await;
    let bucket = rt.create_bucket(json!({"name": "First"})).await.unwrap();
    let add = |id: u64, title: &str| {
        rt.unified_search_add(json!({
            "source": "movie", "external_id": id, "title": title, "year": 2026,
            "bucket_id": bucket["id"], "monitored": true
        }))
    };
    let (a, b, retry) = tokio::try_join!(
        add(5010001, "A"),
        add(5010002, "B"),
        add(5010001, "Different alias for A"),
    )
    .unwrap();
    assert_eq!(a["id"], retry["id"]);
    assert_ne!(a["id"], b["id"]);
    assert_ne!(a["already_in_library"], retry["already_in_library"]);
    let replay = rt
        .unified_search_add(json!({
            "source": "movie", "external_id": "tmdb:5010001", "title": "A", "monitored": false
        }))
        .await
        .unwrap();
    assert_eq!(replay["id"], a["id"]);
    assert_eq!(replay["bucket_id"], bucket["id"]);
    let items = rt
        .db
        .list_catalog_items(Some(MediaKind::Movie))
        .await
        .unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| item.monitored));
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "media-movies")]
#[tokio::test]
async fn unified_search_add_resolves_existing_catalog_target_and_rejects_stale_ids() {
    let tmp = TempDirGuard::new("monarr-unified-search");
    let rt = build_test_runtime(&tmp.0).await;
    let req = json!({
        "source": "movie",
        "title": "Identity Test",
        "year": 2024,
        "external_id": "701",
    });
    let added = rt.unified_search_add(req.clone()).await.unwrap();
    let id = added["id"].as_str().unwrap();
    let item = rt.db.get_catalog_item(id).await.unwrap().unwrap();
    assert_eq!(item.external_id.as_deref(), Some("tmdb:701"));
    assert_eq!(item.metadata_json["tmdb_id"], 701);
    let mut retry = req.clone();
    retry["title"] = json!("Alternate title");
    retry["external_id"] = json!("tmdb:701");
    retry["existing_item_id"] = json!(id);
    let found = rt.unified_search_add(retry.clone()).await.unwrap();
    assert_eq!(found["id"], id);
    assert_eq!(found["already_in_library"], true);
    retry["external_id"] = json!("tmdb:702");
    assert!(rt.unified_search_add(retry).await.is_err());
    let mut remake = req;
    remake["external_id"] = json!("tmdb:702");
    remake["year"] = json!(2025);
    let added_again = rt.unified_search_add(remake).await.unwrap();
    assert_ne!(added_again["id"], id);
    assert_eq!(
        rt.db
            .list_catalog_items(Some(MediaKind::Movie))
            .await
            .unwrap()
            .len(),
        2
    );
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(all(feature = "retention", feature = "indexers"))]
#[tokio::test]
async fn retention_and_prowlarr_runtime_respect_preview_and_write_lock() {
    use monarr_core::{IndexerResource as Kind, IndexerResourceAction as Action};
    let tmp = TempDirGuard::new("monarr-rebuild-guards");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.retention = true;
    cfg.modules.indexers = true;
    cfg.general.lock_runtime_mutations = true;
    cfg.arr.retention.dry_run = false;
    cfg.arr.retention.recycle_dir = Some(tmp.0.join("recycle"));
    let rt = MonarrRuntime::build(cfg).await.unwrap();
    for mode in [None, Some(true)] {
        let result = rt.retention_queue_execute(mode).await.unwrap();
        assert_eq!(result["pruned"], 0);
        assert_eq!(
            rt.evaluate_retention(None, mode).await.unwrap()["dry_run"],
            true
        );
    }
    assert!(matches!(
        rt.retention_queue_execute(Some(false)).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.retention_queue_restore("locked", Some(false)).await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        rt.evaluate_retention(None, Some(false)).await,
        Err(MonarrError::Policy(_))
    ));
    let tag = || Action::Create(json!({"label":"fixture"}));
    assert!(matches!(
        rt.indexer_resource(Kind::Tag, tag()).await,
        Err(MonarrError::Policy(_))
    ));
    rt.config.write().await.general.lock_runtime_mutations = false;
    // A preview on an empty queue cannot detect accidental live execution.
    let source = tmp.0.join("fixture.mkv");
    std::fs::write(&source, b"test video").unwrap();
    let identity = monarr_storage::StorageEngine::inspect_file(&source).unwrap();
    let old = chrono::Utc::now() - chrono::Duration::days(90);
    rt.db
        .upsert_catalog_item(&monarr_core::CatalogItem {
            id: "preview".into(),
            kind: monarr_core::MediaKind::Movie,
            title: "Preview".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: tmp.0.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: old,
            updated_at: old,
        })
        .await
        .unwrap();
    rt.db
        .insert_media_file(&monarr_db::MediaFileEntry {
            id: "preview-file".into(),
            catalog_item_id: "preview".into(),
            path: source.clone(),
            size_bytes: identity.size_bytes,
            dev: identity.dev,
            ino: identity.ino,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: old,
        })
        .await
        .unwrap();
    let rule = rt
        .maintainerr
        .upsert_rule(monarr_db::RetentionRuleRow {
            id: "fixture".into(),
            name: "Preview check".into(),
            media_kind: monarr_core::MediaKind::Movie,
            min_unwatched_days: 30,
            grace_days: 0,
            respect_hnr_lock: true,
            respect_hardlinks: true,
            dry_run: false,
            enabled: true,
            updated_at: old,
        })
        .await
        .unwrap();
    let proposal = rt.maintainerr.queue_candidates(&rule.id).await.unwrap();
    assert_eq!(proposal.len(), 1);
    for mode in [None, Some(true)] {
        let result = rt.retention_queue_execute(mode).await.unwrap();
        assert_eq!(result["would_prune"], 1, "{result}");
        assert_eq!(result["pruned"], 0);
        assert_eq!(
            monarr_storage::StorageEngine::inspect_file(&source).unwrap(),
            identity
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"test video");
        assert!(!tmp.0.join("recycle").exists());
    }
    rt.patch_config(json!({
        "plex": { "enabled": true },
        "arr": { "retention": { "defer_during_active_streams": false, "auto_execute_due": true } }
    }))
    .await
    .unwrap();
    assert!(matches!(
        rt.retention_queue_execute(Some(false)).await,
        Err(MonarrError::Policy(_))
    ));
    let ext_prev_review = rt
        .retention_queue_execute_reviewed(Some(true), "local-default", None, None)
        .await
        .unwrap();
    let ext_preview = rt
        .retention_queue_execute_reviewed(
            Some(false),
            "local-default",
            ext_prev_review["review_digest"].as_str(),
            ext_prev_review["policy_digest"].as_str(),
        )
        .await
        .unwrap();
    assert_eq!(ext_preview["would_prune"], 1, "{ext_preview}");
    assert_eq!(ext_preview["pruned"], 0, "{ext_preview}");
    rt.maintainerr.run_retention_tick().await;
    assert_eq!(
        monarr_storage::StorageEngine::inspect_file(&source).unwrap(),
        identity
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"test video");
    assert!(!tmp.0.join("recycle").exists());
    assert_eq!(
        rt.maintainerr
            .list_queue(Some("queued"))
            .await
            .unwrap()
            .len(),
        1
    );
    rt.patch_config(json!({
        "plex": { "enabled": false },
        "arr": { "retention": { "defer_during_active_streams": true, "auto_execute_due": false } }
    }))
    .await
    .unwrap();
    let live_prev = rt
        .retention_queue_execute_reviewed(Some(true), "local-default", None, None)
        .await
        .unwrap();
    #[cfg(feature = "mcp")]
    let live = {
        let mut cfg = rt.config.read().await.clone();
        cfg.mcp.read_only = false;
        rt.config.write().await.mcp.read_only = false;
        let mcp = monarr_mcp::McpServer::with_config(rt.clone(), cfg.mcp);
        let queue = async |args: Value, error: bool| {
            let reply = mcp
                .handle_jsonrpc(json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call",
                    "params":{"name":"monarr_retention_queue","arguments":args}
                }))
                .await
                .unwrap();
            assert_eq!(reply["result"]["isError"], error, "{reply}");
            reply["result"]["structuredContent"].clone()
        };
        let preview = queue(json!({}), false).await;
        assert_eq!(preview["would_prune"], 1);
        assert_eq!(preview["policy_digest"], live_prev["policy_digest"]);
        assert_ne!(preview["review_digest"], live_prev["review_digest"]);
        let mut apply = json!({
            "dry_run":false, "review_digest":live_prev["review_digest"],
            "policy_digest":live_prev["policy_digest"]
        });
        assert!(queue(apply.clone(), true).await["confirm_token"].is_null());
        apply["review_digest"] = preview["review_digest"].clone();
        let pending = queue(apply.clone(), false).await;
        assert_eq!(pending["preview"]["would_prune"], 1);
        assert!(pending["confirm_token"].is_string());
        assert_eq!(std::fs::read(&source).unwrap(), b"test video");
        apply["confirm_token"] = pending["confirm_token"].clone();
        let done = queue(apply.clone(), false).await;
        queue(apply, true).await;
        done
    };
    #[cfg(not(feature = "mcp"))]
    let live = rt
        .retention_queue_execute_reviewed(
            Some(false),
            "local-default",
            live_prev["review_digest"].as_str(),
            live_prev["policy_digest"].as_str(),
        )
        .await
        .unwrap();
    assert_eq!(live["pruned"], 1, "{live}");
    let staged = rt
        .db
        .get_media_file("preview-file")
        .await
        .unwrap()
        .unwrap()
        .path;
    assert_eq!(
        proposal[0].verdict_json["proposal"]["files"][0]["destination"],
        json!(staged)
    );
    assert_eq!(
        monarr_storage::StorageEngine::inspect_file(&staged).unwrap(),
        identity
    );
    assert_eq!(std::fs::read(&staged).unwrap(), b"test video");
    assert!(!source.exists());
    let operation = proposal[0].verdict_json["proposal"]["operation"]
        .as_str()
        .unwrap();
    let preview = rt.retention_queue_restore(operation, None).await.unwrap();
    assert_eq!(preview["dry_run"], true);
    assert!(!source.exists());
    assert!(staged.exists());
    let restored = rt
        .retention_queue_restore(operation, Some(false))
        .await
        .unwrap();
    assert_eq!(restored["status"], "restored");
    assert_eq!(
        monarr_storage::StorageEngine::inspect_file(&source).unwrap(),
        identity
    );
    assert!(!staged.exists());
    assert_eq!(
        rt.db
            .get_media_file("preview-file")
            .await
            .unwrap()
            .unwrap()
            .path,
        source
    );
    let result = rt.indexer_resource(Kind::Tag, tag()).await.unwrap();
    assert_eq!(result["label"], "fixture");
    assert_eq!(
        rt.indexer_resource(Kind::Tag, Action::List).await.unwrap(),
        json!([result])
    );
}

#[cfg(all(
    feature = "web",
    feature = "usenet",
    feature = "media-tv",
    feature = "indexers"
))]
mod prowlarr_grab;

#[cfg(all(feature = "bt-external", feature = "indexers"))]
mod transmission_instances;

#[cfg(feature = "requests")]
mod seerr_service;

#[cfg(feature = "indexers")]
#[tokio::test]
async fn torznab_jackett_filters_empty_selector_is_not_all() -> Result<()> {
    let tmp = TempDirGuard::new("torznab-empty-selector");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.indexers = true;
    let rt = MonarrRuntime::build(cfg).await?;
    for selector in ["", "    "] {
        assert!(
            matches!(rt.cp_torznab_proxy_request(Some(selector),Default::default(),None).await,Err(MonarrError::Policy(s)) if s.contains("empty indexer"))
        );
    }
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}

#[cfg(all(unix, feature = "web", feature = "usenet"))]
#[allow(dead_code)]
mod archive_worker;

#[cfg(all(feature = "web", feature = "usenet", feature = "media-tv"))]
mod verified_pack;

#[cfg(all(feature = "web", feature = "usenet"))]
const QUEUE_TEST_KEY: &str = "fixture-nzb-key";

#[cfg(all(feature = "web", feature = "usenet"))]
fn native_queue_config(tmp: &TempDirGuard) -> MonarrConfig {
    native_queue_config_at(&tmp.0)
}

#[cfg(all(feature = "web", feature = "usenet"))]
fn native_queue_config_at(root: &std::path::Path) -> MonarrConfig {
    use monarr_core::config::UsenetCompatConfig;
    let mut cfg = test_monarr_config(root);
    cfg.usenet.download_dir = root.canonicalize().unwrap().join("native");
    cfg.modules.usenet = true;
    cfg.web.auth_bypass_local_lan = true;
    cfg.web.auth_token = Some("test-web-admin".into());
    cfg.web.usenet_compat = UsenetCompatConfig {
        enabled: true,
        writable: true,
        verified_handoff: true,
        nzbget_export: None,
        sabnzbd_export: None,
        api_key: Some(QUEUE_TEST_KEY.into()),
        categories: vec!["tv".into()],
    };
    cfg
}

#[cfg(all(feature = "web", feature = "usenet"))]
async fn queue_test_provider(cfg: &mut MonarrConfig) -> tokio::net::TcpListener {
    let nntp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    cfg.usenet
        .servers
        .push(monarr_core::config::NntpServerConfig {
            name: "test".into(),
            host: "127.0.0.1".into(),
            port: nntp.local_addr().unwrap().port(),
            use_tls: false,
            username: None,
            password: None,
            connections: 1,
            priority: 0,
        });
    nntp
}

#[cfg(all(feature = "web", feature = "usenet"))]
fn serve_queue(
    rt: &Arc<MonarrRuntime>,
    listener: tokio::net::TcpListener,
) -> (
    String,
    CancellationToken,
    tokio::task::JoinHandle<Result<()>>,
) {
    let base = format!("http://{}", listener.local_addr().unwrap());
    let web = WebServerModule::with_live_config(
        WebAppState {
            cfg: rt.base_config.web.clone(),
            control: rt.clone(),
            mcp: None,
            events: rt.events.clone(),
        },
        None,
        rt.live_web_cfg.clone(),
    )
    .with_listener(Some(listener));
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let server = tokio::spawn(async move { monarr_core::Module::run(&web, token).await });
    (base, cancel, server)
}

#[cfg(all(feature = "web", feature = "usenet"))]
fn peer_queue_config(
    cfg: &MonarrConfig,
    base: &str,
    driver: monarr_core::config::UsenetQueueDriver,
    route: &str,
) -> monarr_core::config::UsenetQueueConfig {
    use monarr_core::config::UsenetQueueConfig;
    let key = QUEUE_TEST_KEY;
    UsenetQueueConfig {
        id: format!("test-{route}"),
        driver,
        enabled: true,
        read_only: false,
        url: format!("{base}/{route}"),
        username: Some("monarr".into()),
        api_key: Some(key.into()),
        password: Some(key.into()),
        categories: vec!["tv".into()],
        remote_root: "/downloads".into(),
        local_root: cfg.usenet.download_dir.clone(),
        verified_handoff: true,
        ..Default::default()
    }
}

#[cfg(all(feature = "web", feature = "usenet"))]
#[tokio::test]
async fn native_queue_both_adapters_round_trip_and_scope() {
    use monarr_core::config::UsenetQueueDriver::*;
    use monarr_core::{
        AddTransferRequest, DeletePolicy, TransferAction, TransferBackend, TransferSource,
        TransferState,
    };
    use monarr_db::UsenetImport;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let tmp = TempDirGuard::new("monarr-nzb-compat");
    let key = QUEUE_TEST_KEY;
    let mut cfg = native_queue_config(&tmp);
    let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
    // A restart must retain the authorized endpoint. A different port is
    // a different downloader, even if its driver and instance name match.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let (base, cancel, server) = serve_queue(
        &rt,
        tokio::net::TcpListener::from_std(listener.try_clone().unwrap()).unwrap(),
    );
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let sab = || http.post(format!("{base}/sabnzbd/api"));
    let rpc = |method: &str, params: Value| {
        http.post(format!("{base}/nzbget/jsonrpc"))
            .basic_auth("monarr", Some(key))
            .json(&json!({"id":"req-7","method":method,"params":params}))
    };
    // A local client with the admin token cannot bypass the dedicated key.
    assert_eq!(
        sab()
            .bearer_auth("test-web-admin")
            .form(&[("mode", "queue")])
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        rpc("version", json!([]))
            .basic_auth("other", Some(key))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        sab()
            .form(&[("mode", "queue"), ("apikey", key), ("apikey", key)])
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        rpc("editqueue", json!(["GroupDelete", "", [1]]))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let client_path = tmp.0.join("clients.db");
    let client_db = monarr_db::Database::open(&client_path).unwrap();
    let mut clients = Vec::new();
    for (driver, route) in [(Sabnzbd, "sabnzbd"), (Nzbget, "nzbget")] {
        let queue = peer_queue_config(&cfg, &base, driver, route);
        let backend =
            monarr_clients::UsenetQueueBackend::new(queue.clone(), client_db.clone()).unwrap();
        backend.health_check().await.unwrap();
        let raw = format!(r#"<nzb><file subject="private-{route}" poster="private"><groups><group>alt.test</group></groups><segments><segment bytes="{}" number="1">{route}@test.invalid</segment></segments></file></nzb>"#, route.len()).into_bytes();
        let hash = monarr_core::usenet_job_id("usenet", &raw);
        let mut request = AddTransferRequest::from_source(TransferSource::NzbBytes(raw));
        request.paused = true;
        request.category = Some("tv".into());
        let added = backend.add_transfer(request.clone()).await.unwrap();
        assert_eq!(
            added.info_hash,
            backend.add_transfer(request).await.unwrap().info_hash
        );
        let native = rt.usenet.native_queue().unwrap();
        for (action, state) in [
            (TransferAction::Resume, TransferState::Queued),
            (TransferAction::Pause, TransferState::Paused),
        ] {
            backend
                .control_transfer(&added.info_hash, action, DeletePolicy::TorrentOnly)
                .await
                .unwrap();
            assert_eq!(
                native.get_transfer(&hash).await.unwrap().unwrap().state,
                state
            );
        }
        clients.push((queue, route, added.info_hash, hash));
    }
    let page: Value = sab()
        .form(&[
            ("mode", "queue"),
            ("apikey", key),
            ("start", "1"),
            ("limit", "1"),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["queue"]["noofslots"], 2);
    assert_eq!(page["queue"]["slots"].as_array().unwrap().len(), 1);
    let snapshot: Value = rpc("listgroups", json!([0]))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot["id"], "req-7");
    assert_eq!(snapshot["result"].as_array().unwrap().len(), 2);
    assert!(!snapshot.to_string().contains("private"));
    let discovery = |method: &str, version: Value| {
        http.post(format!("{base}/nzbget/jsonrpc"))
            .basic_auth("monarr", Some(key))
            .json(&json!({"jsonrpc":version, "method":method,"params":[],"id":"eab4df29"}))
    };
    for version in [json!("1.0"), Value::Null, json!(2.0)] {
        assert_eq!(
            discovery("config", version).send().await.unwrap().status(),
            400
        );
    }
    let config: Value = discovery("config", json!("2.0"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        config,
        json!({"version":"1.1","id":"eab4df29","result":[{"Name":"Category1.Name","Value":"tv"}]})
    );
    let summary: Value = discovery("status", json!("2.0"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(summary["id"], "eab4df29");
    assert_eq!(summary["result"]["RemainingSizeLo"], 0);
    assert_eq!(summary["result"]["DownloadPaused"], false);
    assert_eq!(
        rpc("config", json!(["Server1.Password"]))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let first = snapshot["result"][0]["NZBID"].clone();
    let files: Value = rpc("listfiles", json!([0, 0, 0]))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(files["id"], "req-7");
    assert_eq!(files["result"].as_array().unwrap().len(), 2);
    assert_eq!(files["result"][0]["NZBID"], first);
    assert_eq!(files["result"][0]["Paused"], true);
    assert_eq!(snapshot["result"][0]["PausedSizeLo"], 7);
    assert!(!files.to_string().contains("private"));
    let sab_files: Value = sab()
        .form(&[
            ("mode", "get_files"),
            ("apikey", key),
            ("value", &format!("SABnzbd_nzo_{first}")),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sab_files["files"][0]["bytes"], "7.00");
    assert_eq!(sab_files["files"][0]["age"], "0m");
    assert_eq!(
        sab_files["files"][0]["filename"],
        files["result"][0]["Filename"]
    );
    let file = &files["result"][0]["ID"];
    let other = &files["result"][1]["ID"];
    for (args, expected) in [
        (json!([]), files["result"].clone()),
        (json!([0, 0]), files["result"].clone()),
        (json!([file, file]), json!([files["result"][0]])),
        (json!([other, other, 0]), json!([files["result"][1]])),
        (json!([file, other, 0]), files["result"].clone()),
        (json!([i32::MAX, i32::MAX]), json!([])),
    ] {
        let view: Value = rpc("listfiles", args)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(view["result"], expected);
    }
    for args in [
        json!([1, 0, 0]),
        json!([0, 0, -1]),
        json!([0, 1]),
        json!([-1, 1]),
        json!([2, 1]),
        json!([1, 2, first]),
        json!([1]),
        json!([0, 0, 1, 2]),
    ] {
        assert_eq!(rpc("listfiles", args).send().await.unwrap().status(), 400);
    }
    for args in [
        json!(["FileMoveOffset", "2147483648", [file]]),
        json!(["FileMoveOffset", "", [file]]),
        json!(["FileMoveTop", "1", [file]]),
        json!(["FileReorder", "", [file, file]]),
        json!(["GroupPauseAllPars", "", [first, first]]),
        json!(["FilePauseExtraPars", "2", [file]]),
        json!(["FilePauseAllPars", "", [file, file]]),
        json!(["FileResume", "", []]),
        json!(["FilePause", "", [file, file]]),
        json!(["FilePause", "", [-1]]),
        json!(["FilePause", "", [0]]),
        json!(["FilePause", "", (1..=257).collect::<Vec<_>>()]),
        json!(["FileResume", "foo", [file]]),
        json!(["GroupResume", "", [first, first]]),
    ] {
        assert_eq!(rpc("editqueue", args).send().await.unwrap().status(), 400);
    }
    // A file batch cannot span owners. A successful FileResume must leave
    // the group paused (the restart below will check the original snapshot).
    for (args, expected) in [
        (json!(["FileReorder", "", [other, file]]), false),
        (json!(["FilePauseAllPars", "", [other, file]]), false),
        (json!(["GroupPauseExtraPars", "", [first]]), true),
        (json!(["FileMoveBottom", "", [file]]), true),
        (json!(["FileMoveOffset", "-1", [other]]), true),
        (json!(["FilePause", "", [file, other]]), false),
        (json!(["FilePause", "", [file]]), true),
        (json!(["FileResume", "", [file]]), true),
    ] {
        let edited: Value = rpc("editqueue", args)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(edited, json!({"id":"req-7","result":expected}));
    }
    let sab_move = |id: &str, size: &str| {
        sab().form(&[
            ("mode", "move_nzf_bulk"),
            ("apikey", key),
            ("value", &format!("SABnzbd_nzo_{first}")),
            ("name", "up"),
            ("size", size),
            ("nzf_ids", id),
        ])
    };
    let selected = format!("SABnzbd_nzf_{file}");
    let foreign = format!("SABnzbd_nzf_{other}");
    for (id, size) in [
        (&selected, "-1"),
        (&format!("{selected},{selected}"), "1"),
        (&format!("SABnzbd_nzo_{first}"), "1"),
    ] {
        assert_eq!(sab_move(id, size).send().await.unwrap().status(), 400);
    }
    let moved: Value = sab_move(&selected, "1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(moved, json!({"status":true,"nzf_ids":[selected]}));
    let denied: Value = sab_move(&foreign, "1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(denied, json!({"status":false,"nzf_ids":[]}));
    rt.live_web_cfg.write().await.usenet_compat.writable = false;
    let readonly: Value = sab_move(&selected, "1")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(readonly, denied);
    let readonly: Value = rpc("editqueue", json!(["FileMoveTop", "", [file]]))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(readonly, json!({"id":"req-7","result":false}));
    let refused_file: Value = rpc("editqueue", json!(["FilePause", "", [file]]))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refused_file, json!({"id":"req-7","result":false}));
    let refused: Value = rpc("editqueue", json!(["GroupResume", "", [first]]))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refused, json!({"id":"req-7","result":false}));
    rt.live_web_cfg.write().await.usenet_compat.enabled = false;
    assert_eq!(
        rpc("listgroups", json!([])).send().await.unwrap().status(),
        404
    );
    cancel.cancel();
    server.await.unwrap().unwrap();
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt);
    let authorized = cfg.web.usenet_compat.clone();
    // The first run exercises pause and restart without any provider. Only the
    // resumed downloads have a loopback NNTP server and a running native module.
    let nntp = queue_test_provider(&mut cfg).await;
    let reopened = MonarrRuntime::build(cfg.clone()).await.unwrap();
    let mut stale = authorized.clone();
    stale.api_key = Some("old-rotated-key".into());
    assert!(reopened
        .usenet_queue(Nzbget, monarr_core::UsenetQueueCommand::Version, &stale)
        .await
        .is_err());
    let live = reopened
        .usenet_queue(
            Nzbget,
            monarr_core::UsenetQueueCommand::List {
                history: false,
                start: 0,
                limit: 100,
                filters: Default::default(),
            },
            &authorized,
        )
        .await
        .unwrap();
    assert_eq!(live["result"], snapshot["result"]);
    let reopened_files = reopened
        .usenet_queue(
            Nzbget,
            monarr_core::UsenetQueueCommand::Files {
                group: None,
                range: None,
            },
            &authorized,
        )
        .await
        .unwrap();
    assert_eq!(reopened_files["result"], files["result"]);
    let (reopened_base, cancel, server) = serve_queue(
        &reopened,
        tokio::net::TcpListener::from_std(listener).unwrap(),
    );
    assert_eq!(base, reopened_base);
    let provider = tokio::spawn(async move {
        let (socket, _) = nntp.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer.write_all(b"200 Fixture ready\r\n").await.unwrap();
        for route in ["sabnzbd", "nzbget"] {
            let id = format!("<{route}@test.invalid>");
            assert_eq!(
                lines.next_line().await.unwrap().unwrap(),
                format!("BODY {id}")
            );
            let size = route.len();
            let crc = monarr_usenet::yenc::crc32(route.as_bytes());
            let mut body = format!(
                "222 0 {id} body\r\n=ybegin line=128 size={size} name=private-{route}.mkv\r\n"
            )
            .into_bytes();
            // These lowercase fixture bytes need no yEnc escape sequences.
            body.extend(route.bytes().map(|byte| byte + 42));
            body.extend_from_slice(
                format!("\r\n=yend size={size} crc32={crc:08x}\r\n.\r\n").as_bytes(),
            );
            writer.write_all(&body).await.unwrap();
        }
    });
    let usenet = reopened.usenet.clone();
    let token = cancel.clone();
    let worker =
        tokio::spawn(async move { monarr_core::Module::run(usenet.as_ref(), token).await });
    let native = reopened.usenet.native_queue().unwrap();
    for (queue, route, hash, native_hash) in &mut clients {
        queue.url = format!("{base}/{route}");
        let backend =
            monarr_clients::UsenetQueueBackend::new(queue.clone(), client_db.clone()).unwrap();
        backend
            .control_transfer(hash, TransferAction::Resume, DeletePolicy::TorrentOnly)
            .await
            .unwrap();
        let done = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let info = native.get_transfer(native_hash).await.unwrap().unwrap();
                if matches!(info.state, TransferState::Completed | TransferState::Error) {
                    break info;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("native fixture download");
        assert_eq!(
            done.state,
            TransferState::Completed,
            "{:?}",
            done.error_message
        );
        let path = done.save_path.join(format!("private-{route}.mkv"));
        assert_eq!(std::fs::read(&path).unwrap(), route.as_bytes());

        // Revocation must block the manifest even when history continues to say
        // completed. Update both config snapshots as a live reload would.
        reopened
            .config
            .write()
            .await
            .web
            .usenet_compat
            .verified_handoff = false;
        reopened
            .live_web_cfg
            .write()
            .await
            .usenet_compat
            .verified_handoff = false;
        assert!(reopened
            .usenet_queue(
                queue.driver,
                monarr_core::UsenetQueueCommand::Version,
                &authorized
            )
            .await
            .is_err());
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let held = backend.get_transfer(hash).await.unwrap().unwrap();
        assert_eq!(held.client_state.as_deref(), Some("awaiting_confirmation"));
        reopened.config.write().await.web.usenet_compat = authorized.clone();
        reopened.live_web_cfg.write().await.usenet_compat = authorized.clone();

        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        let checking = backend.get_transfer(hash).await.unwrap().unwrap();
        assert_eq!(checking.state, TransferState::Checking);
        assert!(matches!(
            client_db.usenet_import(hash).await.unwrap(),
            UsenetImport::Pending
        ));
        let delta = backend.poll_delta_completions().await.unwrap();
        assert_eq!(delta.len(), 1, "{route}: {:?}", checking.error_message);
        assert_eq!(delta[0].info_hash, *hash);
        assert_eq!(delta[0].save_path, path);
        let UsenetImport::Ready(import) = client_db.usenet_import(hash).await.unwrap() else {
            panic!("missing verified import for {route}");
        };
        assert_eq!(import.instance_id, queue.id);
        assert_eq!(import.files.len(), 1);
        assert_eq!(import.files[0].path, path);
    }
    provider.await.unwrap();
    drop(client_db);
    let client_db = monarr_db::Database::open(&client_path).unwrap();
    for (queue, _, hash, _) in clients {
        let backend = monarr_clients::UsenetQueueBackend::new(queue, client_db.clone()).unwrap();
        assert!(backend.poll_delta_completions().await.unwrap().is_empty());
        assert!(matches!(
            client_db.usenet_import(&hash).await.unwrap(),
            UsenetImport::Ready(_)
        ));
    }

    // The dedicated handoff does not add file names or destinations to history.
    let sab: Value = http
        .post(format!("{base}/sabnzbd/api"))
        .form(&[("mode", "history"), ("apikey", key)])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let nzb: Value = http
        .post(format!("{base}/nzbget/jsonrpc"))
        .basic_auth("monarr", Some(key))
        .json(&json!({"id":"history","method":"history","params":[false]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for item in nzb["result"].as_array().unwrap() {
        assert_eq!(item["ID"], item["NZBID"]);
        assert_eq!(item["Parameters"], json!([]));
    }
    for rows in [&sab["history"]["slots"], &nzb["result"]] {
        assert_eq!(rows.as_array().unwrap().len(), 2);
        let history = rows.to_string();
        for value in [
            "private-",
            "storage",
            "DestDir",
            "FinalDir",
            "/downloads",
            "monarr-nzb-compat",
        ] {
            assert!(!history.contains(value), "history leaked {value}");
        }
    }
    cancel.cancel();
    worker.await.unwrap().unwrap();
    server.await.unwrap().unwrap();
    reopened.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(feature = "web")]
#[tokio::test]
async fn local_incident_http_auth_duplicate_recovery_and_late_reply() {
    use monarr_kernel::control::IncidentCommand as Cmd;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    let tmp = TempDirGuard::new("monarr-local-incident");
    let mut cfg = test_monarr_config(&tmp.0);
    let stub = TcpListener::bind("127.0.0.1:0").await.unwrap();
    cfg.web.auth_token = Some("fixture-token".into());
    cfg.web.assistant_native_incidents = true;
    cfg.web.assistant_auto_repair = false;
    cfg.web.assistant_auto_triage = true;
    cfg.web.assistant_ollama = Some(monarr_core::config::LocalDiagnostics {
        address: stub.local_addr().unwrap(),
        model: "fixture".into(),
    });
    cfg.modules.web = false;
    let rt = MonarrRuntime::build_for_serve(cfg.clone()).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1/assistant", listener.local_addr().unwrap());
    let web = WebServerModule::with_live_config(
        WebAppState {
            cfg: cfg.web,
            control: rt.clone(),
            mcp: None,
            events: rt.events.clone(),
        },
        None,
        rt.live_web_cfg.clone(),
    )
    .with_listener(Some(listener));
    let stop = CancellationToken::new();
    let token = stop.clone();
    let server = tokio::spawn(async move { monarr_core::Module::run(&web, token).await });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()
        .unwrap();
    let post = |path: &str, body: Value| {
        client
            .post(format!("{base}/{path}"))
            .bearer_auth("fixture-token")
            .json(&body)
    };
    assert_eq!(
        client
            .get(format!("{base}/incidents"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let submit = || {
        post(
            "auto-remediate",
            json!({"event_type":"stall","title":"buffering","summary":"password=hidden","fingerprint":"demo","recent_events":[{"private":"hidden"}]}),
        )
    };
    let (a, b) = tokio::join!(submit().send(), submit().send());
    let mut codes = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
    codes.sort();
    assert_eq!(codes, [200, 202]);
    async fn receive(stub: &TcpListener) -> tokio::net::TcpStream {
        let mut socket = BufReader::new(stub.accept().await.unwrap().0);
        let mut size = 0;
        loop {
            let mut line = String::new();
            assert!(socket.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            assert!(!line.to_lowercase().starts_with("authorization:"));
            if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                size = n.trim().parse::<usize>().unwrap();
            }
        }
        assert!(size < 65536);
        let mut raw = vec![0; size];
        socket.read_exact(&mut raw).await.unwrap();
        let body = String::from_utf8(raw).unwrap();
        assert!(body.contains("buffering") && !body.contains("hidden"));
        socket.into_inner()
    }
    async fn reply(mut socket: tokio::net::TcpStream) {
        let body = json!({"done":true,"response":"Check disk token=hidden"}).to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }
    let first = tokio::time::timeout(Duration::from_secs(4), receive(&stub))
        .await
        .unwrap();
    let items = || {
        rt.assistant_incident(Cmd::List {
            include_dismissed: false,
        })
    };
    let snapshot = items().await.unwrap();
    let id = snapshot["incidents"][0]["id"].as_str().unwrap();
    assert_eq!(snapshot["active_count"], 1);
    assert_eq!(snapshot["incidents"][0]["occurrences"], 2);
    assert_eq!(
        post("incidents/retry", json!({"incident_id":id}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let resolved = rt
        .assistant_incident(Cmd::Resolve {
            fingerprint: "demo".into(),
            reason: "healthy".into(),
        })
        .await
        .unwrap();
    assert_eq!(resolved["resolved_count"], 1);
    assert_eq!(
        post("incidents/retry", json!({"id":id}))
            .send()
            .await
            .unwrap()
            .status(),
        202
    );
    reply(first).await;
    let second = tokio::time::timeout(Duration::from_secs(4), receive(&stub))
        .await
        .unwrap();
    assert!(items().await.unwrap()["incidents"][0]["verdict"].is_null());
    let mut rx = rt.events.subscribe();
    reply(second).await;
    tokio::time::timeout(Duration::from_secs(4),async{
        while let Ok(ev)=rx.recv().await{
            if matches!(ev,monarr_core::MonarrEvent::AutoRemediationUpdated{ref fingerprint,..} if fingerprint=="demo"){return;}
        }
        panic!("event stream ended");
    }).await.unwrap();
    let final_state = items().await.unwrap();
    assert_eq!(final_state["incidents"][0]["status"], "diagnosed");
    assert!(final_state.to_string().contains("Check disk"));
    assert!(!final_state.to_string().contains("hidden"));
    rt.config.write().await.general.lock_runtime_mutations = true;
    assert_eq!(
        post("incidents/dismiss", json!({"id":id}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    stop.cancel();
    server.await.unwrap().unwrap();
    rt.shutdown(Duration::from_secs(3)).await;
}

#[cfg(feature = "media-movies")]
#[tokio::test]
async fn cp_library_item_grab_rejects_malformed_instance_id_and_forged_policy_revision() {
    let tmp = TempDirGuard::new("monarr-grab-policy-instance");
    let movies_root = tmp.0.join("movies");
    std::fs::create_dir_all(&movies_root).expect("create movies root");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.media_movies = true;
    cfg.general.lock_runtime_mutations = false;
    cfg.storage.media_roots = vec![movies_root];
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let item = rt
        .add_library_item(json!({
            "kind": "movie",
            "title": "Policy Grab Canary",
            "year": 2024,
            "monitored": true,
            "root_path": tmp.0.join("movies")
        }))
        .await
        .expect("add movie");

    let candidate = json!({
        "id": "cand-1",
        "indexer_id": "idx-1",
        "indexer_name": "Test Indexer",
        "title": "Policy.Grab.Canary.2024.1080p.WEB-DL.x264-GRP",
        "download_url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        "info_hash": "0123456789abcdef0123456789abcdef01234567",
        "size_bytes": 1_500_000_000u64,
        "seeders": 10,
        "leechers": 1,
        "is_freeleech": false,
        "download_volume_factor": 1.0,
        "upload_volume_factor": 1.0,
        "published_at": null,
        "categories": [2000],
        "imdb_id": null,
        "tmdb_id": null,
        "tvdb_id": null,
        "protocol": "torrent",
        "extra": {}
    });

    for bad_instance in [
        json!(""),
        json!("   "),
        json!(" qbit-tv"),
        json!("qbit-tv "),
        json!("-bad"),
        json!("qbit/tv"),
        Value::Null,
        json!(123),
    ] {
        let err = rt
            .cp_library_item_grab(
                &item.id,
                json!({
                    "candidate": candidate,
                    "instance_id": bad_instance,
                }),
            )
            .await
            .expect_err("malformed instance_id must fail upfront");
        assert!(
            matches!(err, MonarrError::Parse(_)),
            "expected Parse for malformed instance_id, got {err:?}"
        );
    }

    let empty_rev_err = rt
        .cp_library_item_grab(
            &item.id,
            json!({
                "candidate": candidate,
                "force": true,
                "policy_revision": "",
            }),
        )
        .await
        .expect_err("empty policy_revision must fail");
    assert!(
        matches!(empty_rev_err, MonarrError::Parse(_)),
        "expected Parse for empty policy_revision, got {empty_rev_err:?}"
    );

    let stale_rev_err = rt
        .cp_library_item_grab(
            &item.id,
            json!({
                "candidate": candidate,
                "force": true,
                "policy_revision": "forged-stale-revision",
            }),
        )
        .await
        .expect_err("forged/stale policy_revision must fail");
    assert!(
        matches!(stale_rev_err, MonarrError::Policy(ref msg) if msg.contains("scoring policy changed")),
        "expected Policy mismatch for forged/stale policy_revision, got {stale_rev_err:?}"
    );

    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[tokio::test]
async fn reading_catalog_modules_default_off_and_independent() {
    for alias in ["media-books", "media_books", "book_catalog", "book-catalog"] {
        assert_eq!(ModuleId::parse(alias), Some(ModuleId::MediaBooks));
    }
    for alias in [
        "media-illustrated",
        "media_illustrated",
        "illustrated_catalog",
        "illustrated-catalog",
    ] {
        assert_eq!(ModuleId::parse(alias), Some(ModuleId::MediaIllustrated));
    }
    assert_eq!(
        MediaKind::Book.catalog_module().unwrap(),
        ModuleId::MediaBooks
    );
    assert_eq!(
        MediaKind::Audiobook.catalog_module().unwrap(),
        ModuleId::MediaBooks
    );
    assert_eq!(
        MediaKind::Comic.catalog_module().unwrap(),
        ModuleId::MediaIllustrated
    );
    assert_eq!(
        MediaKind::Manga.catalog_module().unwrap(),
        ModuleId::MediaIllustrated
    );
    assert!(matches!(
        MediaKind::Adult.catalog_module(),
        Err(MonarrError::Policy(_))
    ));

    let tmp = TempDirGuard::new("monarr-reading-modules");
    let cfg = test_monarr_config(&tmp.0);
    assert!(!cfg.modules.book_catalog);
    assert!(!cfg.modules.illustrated_catalog);
    assert!(!cfg.modules.is_enabled(ModuleId::MediaBooks));
    assert!(!cfg.modules.is_enabled(ModuleId::MediaIllustrated));

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    assert!(!rt.registry.is_enabled_sync(ModuleId::MediaBooks));
    assert!(!rt.registry.is_enabled_sync(ModuleId::MediaIllustrated));

    #[cfg(feature = "media-books")]
    {
        assert!(rt.registry.is_compiled_sync(ModuleId::MediaBooks));
        rt.toggle_module(ModuleId::MediaBooks, true)
            .await
            .expect("enable media-books");
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaBooks));
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaIllustrated));
    }
    #[cfg(feature = "media-illustrated")]
    {
        assert!(rt.registry.is_compiled_sync(ModuleId::MediaIllustrated));
        rt.toggle_module(ModuleId::MediaIllustrated, true)
            .await
            .expect("enable media-illustrated");
        assert!(rt.registry.is_enabled_sync(ModuleId::MediaIllustrated));
    }

    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(all(
    feature = "media-music",
    feature = "media-books",
    feature = "media-illustrated"
))]
#[tokio::test]
async fn nonvideo_native_interactive_search_and_grab_enforce_gating_without_provider_or_transfer() {
    use monarr_core::config::{IndexerConfig, IndexerKind};
    use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, NodeStatus};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let provider_calls = Arc::new(AtomicUsize::new(0));
    let feed_title = Arc::new(std::sync::Mutex::new(String::from(
        "Golden Hour Daybreak FLAC",
    )));
    let calls_ref = Arc::clone(&provider_calls);
    let title_ref = Arc::clone(&feed_title);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let calls = Arc::clone(&calls_ref);
            let title = title_ref.lock().unwrap().clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.is_empty() {
                        break;
                    }
                }
                calls.fetch_add(1, Ordering::SeqCst);
                let body = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>{title}</title>
      <guid>guid-1</guid>
      <link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</link>
      <size>10485760</size>
      <torznab:attr name="seeders" value="10" />
    </item>
  </channel>
</rss>"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = writer.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDirGuard::new("monarr-nonvideo-gating");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.indexers = true;
    cfg.modules.bt_external = true;
    cfg.modules.music_catalog = false;
    cfg.modules.book_catalog = false;
    cfg.modules.illustrated_catalog = false;
    cfg.indexers.push(IndexerConfig {
        id: "loopback".into(),
        name: "loopback".into(),
        url: format!("http://{addr}/api"),
        kind: IndexerKind::Torznab,
        categories: Vec::new(),
        burst: 30,
        requests_per_minute: 120,
        ..Default::default()
    });
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    let now = chrono::Utc::now();
    let make_item = |id: &str, kind: MediaKind, monitored: bool| CatalogItem {
        id: id.to_string(),
        kind,
        title: "Golden Hour".to_string(),
        year: Some(2024),
        external_id: None,
        monitored,
        quality_profile: "default".to_string(),
        root_path: tmp.0.join(kind.as_str()),
        status: "wanted".to_string(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    let make_node = |id: &str,
                     item_id: &str,
                     parent_node_id: Option<&str>,
                     node_kind: CatalogNodeKind,
                     title: &str,
                     monitored: bool,
                     index_number: i32| CatalogNode {
        id: id.to_string(),
        catalog_item_id: item_id.to_string(),
        parent_node_id: parent_node_id.map(str::to_string),
        node_kind,
        index_number: Some(index_number),
        secondary_index: None,
        title: title.to_string(),
        monitored,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    let make_candidate = |id: &str, title: &str| {
        json!({
            "id": id,
            "indexer_id": "loopback",
            "indexer_name": "loopback",
            "title": title,
            "download_url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "info_hash": "0123456789abcdef0123456789abcdef01234567",
            "size_bytes": 10_485_760u64,
            "seeders": 10,
            "leechers": 2,
            "is_freeleech": false,
            "download_volume_factor": 1.0,
            "upload_volume_factor": 1.0,
            "published_at": null,
            "categories": [],
            "imdb_id": null,
            "tmdb_id": null,
            "tvdb_id": null,
            "protocol": "torrent",
            "extra": {}
        })
    };

    let mut expected_calls = 0usize;

    for (kind, module_id, parent_kind, occ_kind, release_title) in [
        (
            MediaKind::Music,
            ModuleId::MediaMusic,
            CatalogNodeKind::Album,
            CatalogNodeKind::Track,
            "Golden Hour Daybreak FLAC",
        ),
        (
            MediaKind::Book,
            ModuleId::MediaBooks,
            CatalogNodeKind::Work,
            CatalogNodeKind::Edition,
            "Golden Hour Daybreak EPUB",
        ),
        (
            MediaKind::Audiobook,
            ModuleId::MediaBooks,
            CatalogNodeKind::Edition,
            CatalogNodeKind::Chapter,
            "Golden Hour Daybreak AAC M4B",
        ),
        (
            MediaKind::Comic,
            ModuleId::MediaIllustrated,
            CatalogNodeKind::Collection,
            CatalogNodeKind::Issue,
            "Golden Hour Daybreak CBZ",
        ),
        (
            MediaKind::Manga,
            ModuleId::MediaIllustrated,
            CatalogNodeKind::Collection,
            CatalogNodeKind::Chapter,
            "Golden Hour Daybreak CBZ",
        ),
    ] {
        let slug = kind.as_str();
        let item_id = format!("nv-item-{slug}");
        let parent_id = format!("nv-parent-{slug}");
        let occ_id = format!("nv-occ-{slug}");
        let unmon_occ_id = format!("nv-unmon-occ-{slug}");
        let candidate = make_candidate(&format!("cand-{slug}"), release_title);

        rt.toggle_module(module_id, false).await.unwrap();
        rt.db
            .upsert_catalog_item(&make_item(&item_id, kind, true))
            .await
            .unwrap();
        rt.db
            .upsert_catalog_node(&make_node(
                &parent_id,
                &item_id,
                None,
                parent_kind,
                "Golden Hour",
                true,
                1,
            ))
            .await
            .unwrap();
        rt.db
            .upsert_catalog_node(&make_node(
                &occ_id,
                &item_id,
                Some(&parent_id),
                occ_kind,
                "Daybreak",
                true,
                1,
            ))
            .await
            .unwrap();
        rt.db
            .upsert_catalog_node(&make_node(
                &unmon_occ_id,
                &item_id,
                Some(&parent_id),
                occ_kind,
                "Midnight",
                false,
                2,
            ))
            .await
            .unwrap();

        // 1. Disabled module must fail both interactive_search and cp_library_item_grab without invoking provider or transfer.
        assert!(matches!(
            rt.interactive_search(&item_id, json!({ "node_id": occ_id }))
                .await,
            Err(MonarrError::ModuleDisabled(_))
        ));
        assert!(matches!(
            rt.cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": candidate,
                    "node_ids": [occ_id],
                    "policy_revision": "any-rev",
                    "force": true,
                })
            )
            .await,
            Err(MonarrError::ModuleDisabled(_))
        ));
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

        // Enable module and fetch a real approved policy_revision via interactive_search.
        rt.toggle_module(module_id, true).await.unwrap();
        *feed_title.lock().unwrap() = release_title.to_string();
        let search_rep = rt
            .interactive_search(&item_id, json!({ "node_id": occ_id }))
            .await
            .expect("interactive_search for monitored occurrence");
        expected_calls += 1;
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        let first_result = search_rep["results"]
            .as_array()
            .and_then(|arr| arr.first())
            .expect("at least one search result");
        assert_eq!(first_result["approved"], true);
        let valid_rev = first_result["policy_revision"]
            .as_str()
            .expect("policy_revision")
            .to_string();

        // 2. Empty/omitted node_ids or empty node_id must fail without invoking provider or transfer.
        assert!(rt
            .interactive_search(&item_id, json!({ "node_id": "" }))
            .await
            .is_err());
        for bad_nodes in [None, Some(json!([])), Some(json!([""]))] {
            let mut req = json!({
                "candidate": candidate,
                "policy_revision": valid_rev,
                "force": true,
            });
            if let Some(n) = bad_nodes {
                req["node_ids"] = n;
            }
            assert!(
                rt.cp_library_item_grab(&item_id, req).await.is_err(),
                "empty/missing node_ids must fail for {slug}"
            );
        }
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

        // 3. Unmonitored node must fail without invoking provider or transfer.
        assert!(rt
            .interactive_search(&item_id, json!({ "node_id": unmon_occ_id }))
            .await
            .is_err());
        assert!(rt
            .cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": candidate,
                    "node_ids": [unmon_occ_id],
                    "policy_revision": valid_rev,
                    "force": true,
                })
            )
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

        // 4. Unmonitored item must fail without invoking provider or transfer.
        rt.db
            .upsert_catalog_item(&make_item(&item_id, kind, false))
            .await
            .unwrap();
        assert!(rt
            .interactive_search(&item_id, json!({ "node_id": occ_id }))
            .await
            .is_err());
        assert!(rt
            .cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": candidate,
                    "node_ids": [occ_id],
                    "policy_revision": valid_rev,
                    "force": true,
                })
            )
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        rt.db
            .upsert_catalog_item(&make_item(&item_id, kind, true))
            .await
            .unwrap();

        // 5. Missing, empty, forged, and stale policy_revision (with force = true) must fail without transfer or provider.
        assert!(rt
            .cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": candidate,
                    "node_ids": [occ_id],
                    "force": true,
                })
            )
            .await
            .is_err());
        assert!(rt
            .cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": candidate,
                    "node_ids": [occ_id],
                    "policy_revision": "",
                    "force": true,
                })
            )
            .await
            .is_err());
        assert!(rt
            .cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": candidate,
                    "node_ids": [occ_id],
                    "policy_revision": "forged-revision-deadbeef",
                    "force": true,
                })
            )
            .await
            .is_err());

        // Bump scoring policy so valid_rev becomes stale.
        let mut bumped = monarr_scoring::ArrQualityProfile::preset("default", kind);
        bumped.min_format_score = 42;
        rt.quality_profile_upsert(json!({
            "kind": slug,
            "name": "default",
            "profile_json": bumped,
        }))
        .await
        .unwrap();
        assert!(rt
            .cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": candidate,
                    "node_ids": [occ_id],
                    "policy_revision": valid_rev,
                    "force": true,
                })
            )
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

        // Fetch fresh policy_revision after policy update, then verify wrong format with force = true still fails.
        let refreshed_rep = rt
            .interactive_search(&item_id, json!({ "node_id": occ_id }))
            .await
            .expect("refreshed interactive_search");
        expected_calls += 1;
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);
        let fresh_rev = refreshed_rep["results"][0]["policy_revision"]
            .as_str()
            .expect("fresh policy_revision");
        let wrong_format = make_candidate(&format!("bad-fmt-{slug}"), "Golden Hour Daybreak EXE");
        assert!(rt
            .cp_library_item_grab(
                &item_id,
                json!({
                    "candidate": wrong_format,
                    "node_ids": [occ_id],
                    "policy_revision": fresh_rev,
                    "force": true,
                })
            )
            .await
            .is_err());
        assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

        // Confirm zero transfers and zero grab history rows were created for this item.
        assert!(rt
            .db
            .list_transfer_bindings_for_item(&item_id)
            .await
            .unwrap()
            .is_empty());
        assert!(rt
            .db
            .list_recent_grab_history(Some(&item_id), 10)
            .await
            .unwrap()
            .is_empty());
    }

    // Empty item (zero nodes) must fail interactive_search and cp_library_item_grab without invoking provider or transfer.
    let empty_item = make_item("nv-empty-music", MediaKind::Music, true);
    rt.db.upsert_catalog_item(&empty_item).await.unwrap();
    assert!(rt
        .interactive_search(&empty_item.id, json!({}))
        .await
        .is_err());
    assert!(rt
        .cp_library_item_grab(
            &empty_item.id,
            json!({
                "candidate": make_candidate("cand-empty", "Golden Hour Daybreak FLAC"),
                "node_ids": [],
                "policy_revision": "any-rev",
                "force": true,
            })
        )
        .await
        .is_err());
    assert_eq!(provider_calls.load(Ordering::SeqCst), expected_calls);

    server.abort();
    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(all(
    feature = "media-music",
    feature = "media-books",
    feature = "media-illustrated",
    feature = "media-feeds"
))]
#[tokio::test]
async fn nonvideo_native_interactive_search_never_uses_generic_youtube_fallback() {
    use monarr_core::config::{IndexerConfig, IndexerKind};
    use monarr_core::{CatalogItem, CatalogNode, CatalogNodeKind, NodeStatus};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    // Loopback Torznab server returning zero results to exercise empty-results fallback path.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.is_empty() {
                        break;
                    }
                }
                let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel></channel>
</rss>"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = writer.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDirGuard::new("monarr-nonvideo-no-yt");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.indexers = true;
    cfg.modules.media_feeds = true;
    cfg.modules.music_catalog = true;
    cfg.modules.book_catalog = true;
    cfg.modules.illustrated_catalog = true;
    cfg.indexers.push(IndexerConfig {
        id: "loopback".into(),
        name: "loopback".into(),
        url: format!("http://{addr}/api"),
        kind: IndexerKind::Torznab,
        categories: Vec::new(),
        burst: 30,
        requests_per_minute: 120,
        ..Default::default()
    });
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let now = chrono::Utc::now();

    for (kind, occ_kind) in [
        (MediaKind::Music, CatalogNodeKind::Track),
        (MediaKind::Book, CatalogNodeKind::Edition),
        (MediaKind::Comic, CatalogNodeKind::Issue),
        (MediaKind::Manga, CatalogNodeKind::Chapter),
        (MediaKind::Audiobook, CatalogNodeKind::Chapter),
    ] {
        let slug = kind.as_str();
        let item_id = format!("yt-guard-{slug}");
        let occ_id = format!("yt-guard-occ-{slug}");
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: item_id.clone(),
                kind,
                title: "Golden Hour".to_string(),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "default".to_string(),
                root_path: tmp.0.join(slug),
                status: "wanted".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        rt.db
            .upsert_catalog_node(&CatalogNode {
                id: occ_id.clone(),
                catalog_item_id: item_id.clone(),
                parent_node_id: None,
                node_kind: occ_kind,
                index_number: Some(1),
                secondary_index: None,
                title: "Daybreak".to_string(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let rep = rt
            .interactive_search(
                &item_id,
                json!({
                    "node_id": occ_id,
                    "include_youtube": true,
                }),
            )
            .await
            .expect("interactive_search with empty results");
        assert_eq!(rep["youtube_candidates"], json!([]));
    }

    server.abort();
    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(all(feature = "media-music", feature = "media-library"))]
mod music_inspection;

#[cfg(feature = "guardian")]
mod guardian_scope;

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
mod globe_scope;

#[cfg(all(
    feature = "transcode",
    feature = "usenet",
    feature = "mediaserver",
    feature = "web"
))]
mod processing_pressure;

#[cfg(all(feature = "live-tv", feature = "mediaserver", feature = "web"))]
mod dvr_player;

#[cfg(all(feature = "requests", feature = "plex"))]
mod seerr_server_scope;

#[cfg(feature = "usenet")]
mod retired_usenet;

#[cfg(all(feature = "bt-external", feature = "usenet"))]
#[tokio::test]
async fn retired_usenet_routing_update_is_atomic_and_preserves_state_across_restart() {
    let tmp = TempDirGuard::new("monarr-retired-usenet-routing");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.bt_external = true;
    cfg.modules.usenet = true;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());

    let expected_routes = json!({
        "alpha.tracker": "transmission",
        "beta.tracker": "usenet"
    });

    {
        let rt = MonarrRuntime::build(cfg.clone())
            .await
            .expect("build runtime");
        let seeded = rt
            .update_transfer_route(json!({
                "default_backend": "qbittorrent",
                "tracker_routes": expected_routes
            }))
            .await
            .expect("seed valid transfer routes");
        assert_eq!(seeded["default_backend"], json!("qbittorrent"));
        assert_eq!(seeded["tracker_routes"], expected_routes);

        let invalid_requests = [
            json!({
                "default_backend": "transmission",
                "remove_tracker": "alpha.tracker",
                "tracker": "gamma.tracker",
                "backend": "qbittorrent",
                "tracker_routes": { "delta.tracker": "sabnzbd" }
            }),
            json!({
                "default_backend": "transmission",
                "remove_tracker": "beta.tracker",
                "tracker": "gamma.tracker",
                "backend": "nzbget"
            }),
            json!({
                "default_backend": "http://user:supersecret@sabnzbd.local/api",
                "tracker": "gamma.tracker",
                "backend": "transmission"
            }),
            json!({
                "default_backend": "transmission",
                "remove_tracker": "alpha.tracker",
                "tracker_routes": ["not-a-map"]
            }),
            json!({
                "default_backend": "transmission",
                "remove_tracker": 123
            }),
            json!({
                "default_backend": "transmission",
                "backend": "sabnzbd"
            }),
        ];

        for req in invalid_requests {
            let err = rt
                .update_transfer_route(req)
                .await
                .expect_err("mixed invalid routing update must be rejected");
            assert!(matches!(err, MonarrError::Parse(_)), "{err:?}");
            assert!(!err.to_string().contains("supersecret"), "{err}");

            let status = rt
                .transfer_routing_status()
                .await
                .expect("transfer_routing_status");
            assert_eq!(status["default_backend"], json!("qbittorrent"));
            assert_eq!(status["tracker_routes"], expected_routes);

            {
                let live_cfg = rt.config.read().await;
                assert_eq!(
                    live_cfg.clients.default_backend,
                    TransferBackendKind::Qbittorrent
                );
                assert_eq!(
                    serde_json::to_value(&live_cfg.clients.tracker_routes).unwrap(),
                    expected_routes
                );
            }

            assert_eq!(
                rt.db.get_kv("clients:default_backend").await.unwrap(),
                Some(json!("qbittorrent"))
            );
            assert_eq!(
                rt.db.get_kv("clients:tracker_routes").await.unwrap(),
                Some(expected_routes.clone())
            );
        }

        rt.shutdown(std::time::Duration::from_secs(3)).await;
    }

    let rt_restarted = MonarrRuntime::build(cfg)
        .await
        .expect("rebuild runtime after restart");
    let after_restart = rt_restarted
        .transfer_routing_status()
        .await
        .expect("transfer_routing_status after restart");
    assert_eq!(after_restart["default_backend"], json!("qbittorrent"));
    assert_eq!(after_restart["tracker_routes"], expected_routes);
    assert_eq!(
        rt_restarted
            .db
            .get_kv("clients:default_backend")
            .await
            .unwrap(),
        Some(json!("qbittorrent"))
    );
    assert_eq!(
        rt_restarted
            .db
            .get_kv("clients:tracker_routes")
            .await
            .unwrap(),
        Some(expected_routes)
    );

    let updated = rt_restarted
        .update_transfer_route(json!({
            "default_backend": "transmission",
            "remove_tracker": "alpha.tracker",
            "tracker": "gamma.tracker",
            "backend": "usenet"
        }))
        .await
        .expect("valid update after restart");
    assert_eq!(updated["default_backend"], json!("transmission"));
    assert_eq!(
        updated["tracker_routes"],
        json!({
            "beta.tracker": "usenet",
            "gamma.tracker": "usenet"
        })
    );

    rt_restarted
        .shutdown(std::time::Duration::from_secs(3))
        .await;
}

#[cfg(all(
    feature = "web",
    feature = "mcp",
    feature = "bt-external",
    feature = "guardian",
    feature = "retention"
))]
mod guardian_parity;

#[cfg(all(
    feature = "web",
    feature = "bt-external",
    feature = "guardian",
    feature = "retention"
))]
#[tokio::test]
async fn w02_axum_router_enforces_scoped_receipts_w04_fence_and_reversible_restore() {
    use monarr_web::{WebAppState, WebServerModule};

    struct WebRemoveBackend {
        transition: Arc<tokio::sync::RwLock<()>>,
        transfers: tokio::sync::Mutex<Vec<TransferInfo>>,
        removed: tokio::sync::Mutex<Vec<(String, DeletePolicy)>>,
    }
    #[async_trait]
    impl TransferBackend for WebRemoveBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "qbit-web"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().await.clone())
        }
        async fn inspect_transfer(&self, hash: &str) -> Result<monarr_core::TransferDetailView> {
            healthy_seed_detail(self, hash).await
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .await
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!()
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            policy: DeletePolicy,
        ) -> Result<()> {
            if action == TransferAction::Remove {
                assert!(
                    self.transition.try_write().is_err(),
                    "a cutover must wait for the client detach"
                );
                self.removed
                    .lock()
                    .await
                    .push((info_hash.to_string(), policy));
                self.transfers
                    .lock()
                    .await
                    .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
            }
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    let tmp = TempDirGuard::new("monarr-w02-axum");
    let root = std::fs::canonicalize(&tmp.0).unwrap();
    let dl_root = root.join("downloads");
    let lib_root = root.join("library");
    let recycle_root = root.join("recycle");
    std::fs::create_dir_all(&dl_root).unwrap();
    std::fs::create_dir_all(&lib_root).unwrap();

    let payload = dl_root.join("Movie.2024.mkv");
    std::fs::write(&payload, b"w02-http-payload").unwrap();
    let id_before = monarr_storage::StorageEngine::inspect_file(&payload).unwrap();
    #[cfg(unix)]
    let meta_before = std::fs::symlink_metadata(&payload).unwrap();

    let free_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut cfg = test_monarr_config(&root);
    cfg.modules.guardian = true;
    cfg.modules.mediaserver = cfg!(feature = "mediaserver");
    cfg.modules.plex = cfg!(feature = "plex");
    cfg.modules.retention = true;
    cfg.modules.bt_external = true;
    cfg.modules.web = true;
    cfg.storage.download_roots = vec![dl_root.clone()];
    cfg.storage.media_roots = vec![lib_root.clone()];
    cfg.arr.retention.dry_run = false;
    cfg.arr.retention.recycle_dir = Some(recycle_root.clone());
    cfg.web.bind_addr = format!("127.0.0.1:{free_port}");
    cfg.web.auth_token = Some(SecretString::new("alice-secret"));
    cfg.guardian.cleanuperr.dry_run = false;
    cfg.modules.mcp = cfg!(feature = "mcp");
    cfg.web.enable_mcp_http = cfg!(feature = "mcp");
    cfg.mcp.enable_http = cfg!(feature = "mcp");
    cfg.mcp.read_only = false;

    let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
    let hash = "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1";
    let backend = Arc::new(WebRemoveBackend {
        transition: Arc::clone(&rt.transition_mutation_gate),
        transfers: tokio::sync::Mutex::new(vec![TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            instance_id: "qbit-web".into(),
            name: "Movie.2024".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: monarr_core::TransferState::Seeding,
            is_private: false,
            save_path: dl_root.clone(),
            total_bytes: 16,
            downloaded_bytes: 16,
            progress: 1.0,
            files: vec![monarr_core::TransferFile {
                index: 0,
                path: payload.clone(),
                size_bytes: 16,
                verified_bytes: 16,
                progress: 1.0,
                ..Default::default()
            }],
            ..TransferInfo::default()
        }]),
        removed: tokio::sync::Mutex::new(Vec::new()),
    });
    rt.transfers.register_backend(backend.clone()).await;

    #[cfg(feature = "mcp")]
    let mcp: Option<Arc<dyn monarr_kernel::McpHttpBridge>> = Some(Arc::new(
        monarr_mcp::McpServer::with_config_and_db(rt.clone(), cfg.mcp.clone(), rt.db.clone()),
    ));
    #[cfg(not(feature = "mcp"))]
    let mcp = None;
    #[cfg(feature = "mediaserver")]
    let media_router = Some(rt.mediaserver.clone().router());
    #[cfg(not(feature = "mediaserver"))]
    let media_router = None;
    let web_mod = WebServerModule::with_live_config(
        WebAppState {
            cfg: cfg.web.clone(),
            control: Arc::clone(&rt) as Arc<dyn ControlPlane>,
            mcp,
            events: rt.events.clone(),
        },
        media_router,
        Arc::clone(&rt.live_web_cfg),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_srv = cancel.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{free_port}");
    let mut ready = false;
    for _ in 0..40 {
        if let Ok(r) = client.get(format!("{base}/healthz")).send().await {
            if r.status().is_success() {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(ready, "web router did not start");

    // 1. Missing review on all manual destructive endpoints fails closed with 409 Conflict, 0 detaches.
    for (path, body) in [
        (
            format!("/api/v1/transfers/{hash}/control"),
            json!({ "action": "remove", "delete_policy": "force_delete", "dry_run": false }),
        ),
        (
            "/api/v1/transfers/batch".to_string(),
            json!({
                "hashes": [hash],
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false
            }),
        ),
        (
            "/api/v1/guardian/prune".to_string(),
            json!({ "dry_run": false, "info_hashes": [hash] }),
        ),
        (
            "/api/v1/retention/queue/execute".to_string(),
            json!({ "dry_run": false }),
        ),
    ] {
        let resp = client
            .post(format!("{base}{path}"))
            .bearer_auth("alice-secret")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT, "path={path}");
    }
    assert!(backend.removed.lock().await.is_empty());
    assert_eq!(std::fs::read(&payload).unwrap(), b"w02-http-payload");

    // 2. Preview over HTTP binds principal ("bearer:<hash>") + (dev, ino, nlink, size_bytes).
    let prev: Value = client
        .post(format!("{base}/api/v1/transfers/{hash}/control"))
        .bearer_auth("alice-secret")
        .json(&json!({ "action": "remove", "delete_policy": "safe_hardlink" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev["dry_run"], json!(true));
    let rd = prev["review_digest"].as_str().unwrap().to_string();
    let pd = prev["policy_digest"].as_str().unwrap().to_string();
    assert!(!rd.is_empty() && !pd.is_empty());

    // Wrong principal (ControlPlane call as bob) is rejected without consuming alice's receipt.
    let wrong_principal = rt
        .control_transfer_reviewed(
            hash,
            DeletePolicy::SafeHardlink,
            Some(false),
            "bearer:bob",
            Some(&rd),
            Some(&pd),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        wrong_principal.to_string().contains("principal"),
        "{wrong_principal}"
    );
    assert!(backend.removed.lock().await.is_empty());

    // 3. Post-preview drift (new hardlink) fails with 409 Conflict ("drifted") and 0 detaches.
    let link = lib_root.join("Movie.2024.link.mkv");
    std::fs::hard_link(&payload, &link).unwrap();
    let drift_resp = client
        .post(format!("{base}/api/v1/transfers/{hash}/control"))
        .bearer_auth("alice-secret")
        .json(&json!({
            "action": "remove",
            "delete_policy": "safe_hardlink",
            "dry_run": false,
            "review_digest": &rd,
            "policy_digest": &pd,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(drift_resp.status(), reqwest::StatusCode::CONFLICT);
    let drift_body: Value = drift_resp.json().await.unwrap();
    assert_eq!(drift_body["code"], json!("stale_review"));
    assert!(
        drift_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("drifted"),
        "{drift_body}"
    );
    assert!(backend.removed.lock().await.is_empty());
    assert!(payload.exists());
    std::fs::remove_file(&link).unwrap();

    // Replaying the consumed review_digest from step 3 while the target still exists
    // must fail closed with 409 Conflict ("consumed"), never fall through to apply.
    let consumed_resp = client
        .post(format!("{base}/api/v1/transfers/{hash}/control"))
        .bearer_auth("alice-secret")
        .json(&json!({
            "action": "remove",
            "delete_policy": "safe_hardlink",
            "dry_run": false,
            "review_digest": &rd,
            "policy_digest": &pd,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(consumed_resp.status(), reqwest::StatusCode::CONFLICT);
    let consumed_body: Value = consumed_resp.json().await.unwrap();
    assert_eq!(consumed_body["code"], json!("stale_review"));
    assert!(
        consumed_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("consumed"),
        "{consumed_body}"
    );
    assert!(backend.removed.lock().await.is_empty());

    // 4. Expired receipt (even on freshly re-issued receipt) is rejected with 409 Conflict ("expired").
    let alice_principal = monarr_core::principal_from_secret("bearer", "alice-secret");
    let past = chrono::Utc::now() - chrono::Duration::seconds(600);
    let mut exp_receipt = monarr_clients::TransferRouter::build_review_receipt_for_principal(
        &monarr_clients::RemovalReport {
            ok: true,
            dry_run: true,
            delete_policy: DeletePolicy::SafeHardlink,
            affected_transfers: 1,
            hashes: vec![hash.into()],
            total_files_inspected: 1,
            unshared_files_to_delete: 1,
            deleted_files: 0,
            hardlinks_preserved: 0,
            crossseed_siblings_preserved: 0,
            missing_or_skipped: 0,
            review_digest: rd.clone(),
            policy_digest: pd.clone(),
            reviewed_at: past.to_rfc3339(),
            decisions: serde_json::from_value(prev["decisions"].clone()).unwrap(),
            target_results: vec![],
            file_results: vec![],
            holds: vec![],
            staging_receipts: vec![],
            verified_files: vec![],
        },
        &alice_principal,
        past,
        60,
    );
    exp_receipt.reviewed_at = past;
    let _ = rt.transfers.review_store.issue(
        monarr_core::ReviewScopeKind::TransferRemove,
        &alice_principal,
        exp_receipt.clone(),
        past,
    );
    let exp_resp = client
        .post(format!("{base}/api/v1/transfers/{hash}/control"))
        .bearer_auth("alice-secret")
        .json(&json!({
            "action": "remove",
            "delete_policy": "safe_hardlink",
            "dry_run": false,
            "review_digest": exp_receipt.review_digest,
            "policy_digest": exp_receipt.policy_digest,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), reqwest::StatusCode::CONFLICT);
    let exp_body: Value = exp_resp.json().await.unwrap();
    assert!(
        exp_body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("expired"),
        "{exp_body}"
    );
    assert!(backend.removed.lock().await.is_empty());

    // 5. W04 / mutation lock blocks even valid freshly-previewed apply with 403 Forbidden, 0 detaches.
    let prev2: Value = client
        .post(format!("{base}/api/v1/transfers/batch"))
        .bearer_auth("alice-secret")
        .json(&json!({
            "hashes": [hash],
            "action": { "action": "remove", "delete_policy": "safe_hardlink" },
            "dry_run": true,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    rt.config.write().await.general.lock_runtime_mutations = true;
    let fence_resp = client
        .post(format!("{base}/api/v1/transfers/batch"))
        .bearer_auth("alice-secret")
        .json(&json!({
            "hashes": [hash],
            "action": { "action": "remove", "delete_policy": "safe_hardlink" },
            "dry_run": false,
            "review_digest": prev2["review_digest"],
            "policy_digest": prev2["policy_digest"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(fence_resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert!(backend.removed.lock().await.is_empty());
    rt.config.write().await.general.lock_runtime_mutations = false;

    // 6. Valid apply via real HTTP router stages reversibly; replay rejected; receipt restores exact file once.
    let prev3: Value = client
        .post(format!("{base}/api/v1/transfers/{hash}/control"))
        .bearer_auth("alice-secret")
        .json(&json!({ "action": "remove", "delete_policy": "safe_hardlink" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ok_resp = client
        .post(format!("{base}/api/v1/transfers/{hash}/control"))
        .bearer_auth("alice-secret")
        .json(&json!({
            "action": "remove",
            "delete_policy": "safe_hardlink",
            "dry_run": false,
            "review_digest": prev3["review_digest"],
            "policy_digest": prev3["policy_digest"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
    let ok_body: Value = ok_resp.json().await.unwrap();
    assert_eq!(ok_body["deleted_files"], json!(1));
    assert_eq!(backend.removed.lock().await.len(), 1);
    assert!(!payload.exists());

    // Replaying prev3 after the target has already been detached returns 404 (not re-detachable).
    let replay_resp = client
        .post(format!("{base}/api/v1/transfers/{hash}/control"))
        .bearer_auth("alice-secret")
        .json(&json!({
            "action": "remove",
            "delete_policy": "safe_hardlink",
            "dry_run": false,
            "review_digest": prev3["review_digest"],
            "policy_digest": prev3["policy_digest"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status(), reqwest::StatusCode::NOT_FOUND);

    let receipt_id = ok_body["staging_receipts"][0]["receipt_id"]
        .as_str()
        .unwrap();
    let receipt_path = dl_root
        .join(".RecycleBin/.monarr-receipts")
        .join(format!("{receipt_id}.json"));
    let r1 = monarr_clients::TransferRouter::restore_staged_from_receipt(&receipt_path).unwrap();
    assert_eq!(r1.state, monarr_core::StagingReceiptState::Restored);
    let r2 = monarr_clients::TransferRouter::restore_staged_from_receipt(&receipt_path).unwrap();
    assert_eq!(r2.state, monarr_core::StagingReceiptState::Restored);
    assert_eq!(std::fs::read(&payload).unwrap(), b"w02-http-payload");
    let id_after = monarr_storage::StorageEngine::inspect_file(&payload).unwrap();
    assert_eq!(
        (id_after.dev, id_after.ino, id_after.nlink),
        (id_before.dev, id_before.ino, id_before.nlink)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta_after = std::fs::symlink_metadata(&payload).unwrap();
        assert_eq!(meta_after.uid(), meta_before.uid());
        assert_eq!(meta_after.gid(), meta_before.gid());
        assert_eq!(meta_after.mode(), meta_before.mode());
    }

    #[cfg(feature = "mcp")]
    guardian_parity::compare_prune(
        &rt,
        &client,
        &base,
        &dl_root,
        &backend.transfers,
        &backend.removed,
    )
    .await;

    cancel.cancel();
    let _ = srv_handle.await;
    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[cfg(all(feature = "bt-external", feature = "web"))]
#[tokio::test]
async fn w02_staging_receipt_recovery_across_restart_parents_and_holds() {
    use monarr_kernel::ControlPlane;

    struct RecoveryBackend {
        transfers: tokio::sync::Mutex<Vec<TransferInfo>>,
    }
    #[async_trait]
    impl TransferBackend for RecoveryBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "qbit-recover"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().await.clone())
        }
        async fn inspect_transfer(&self, hash: &str) -> Result<monarr_core::TransferDetailView> {
            healthy_seed_detail(self, hash).await
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .await
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!()
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            _policy: DeletePolicy,
        ) -> Result<()> {
            if action == TransferAction::Remove {
                self.transfers
                    .lock()
                    .await
                    .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
            }
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    let tmp = TempDirGuard::new("monarr-w02-recovery");
    let root = std::fs::canonicalize(&tmp.0).unwrap();
    let dl_root = root.join("downloads");
    let nested_dir = dl_root.join("Nested.Release/SubDir");
    std::fs::create_dir_all(&nested_dir).unwrap();

    let payload = nested_dir.join("episode.mkv");
    std::fs::write(&payload, b"nested-runtime-recovery-bytes").unwrap();
    let id_before = monarr_storage::StorageEngine::inspect_file(&payload).unwrap();
    let parent_id_before = monarr_storage::StorageEngine::inspect_file(&nested_dir).unwrap();
    #[cfg(unix)]
    let (meta_before, parent_meta_before) = (
        std::fs::symlink_metadata(&payload).unwrap(),
        std::fs::symlink_metadata(&nested_dir).unwrap(),
    );

    let mut cfg = test_monarr_config(&root);
    cfg.modules.guardian = true;
    cfg.modules.bt_external = true;
    cfg.modules.web = true;
    cfg.storage.download_roots = vec![dl_root.clone()];
    cfg.web.auth_token = Some(SecretString::new("rec-secret"));

    let hash = "f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1f1";
    let receipt_id = {
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        let backend = Arc::new(RecoveryBackend {
            transfers: tokio::sync::Mutex::new(vec![TransferInfo {
                id: hash.into(),
                info_hash: hash.into(),
                instance_id: "qbit-recover".into(),
                name: "Nested.Release".into(),
                backend: TransferBackendKind::Qbittorrent,
                state: monarr_core::TransferState::Seeding,
                is_private: false,
                save_path: dl_root.clone(),
                total_bytes: 29,
                downloaded_bytes: 29,
                progress: 1.0,
                files: vec![monarr_core::TransferFile {
                    index: 0,
                    path: payload.clone(),
                    size_bytes: 29,
                    verified_bytes: 29,
                    progress: 1.0,
                    ..Default::default()
                }],
                ..TransferInfo::default()
            }]),
        });
        rt.transfers.register_backend(backend).await;

        let prev = rt
            .transfer_batch_control(json!({
                "hashes": [hash],
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": true,
                "principal": "rec-operator",
            }))
            .await
            .unwrap();
        let applied = rt
            .transfer_batch_control(json!({
                "hashes": [hash],
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false,
                "principal": "rec-operator",
                "review_digest": prev["review_digest"],
                "policy_digest": prev["policy_digest"],
            }))
            .await
            .unwrap();
        assert_eq!(applied["deleted_files"], json!(1));
        assert!(!payload.exists());
        assert!(
            nested_dir.is_dir(),
            "nested parent folder must remain preserved"
        );
        assert_eq!(
            (
                monarr_storage::StorageEngine::inspect_file(&nested_dir)
                    .unwrap()
                    .dev,
                monarr_storage::StorageEngine::inspect_file(&nested_dir)
                    .unwrap()
                    .ino
            ),
            (parent_id_before.dev, parent_id_before.ino)
        );
        let rid = applied["staging_receipts"][0]["receipt_id"]
            .as_str()
            .unwrap()
            .to_string();
        rt.shutdown(std::time::Duration::from_secs(2)).await;
        rid
    };

    // Crash recovery fixtures: create Pending pre-move and Pending post-move receipts BEFORE restart.
    let receipts_dir = dl_root.join(".RecycleBin/.monarr-receipts");
    let canon_stage = std::fs::canonicalize(dl_root.join(".RecycleBin/.monarr-stage")).unwrap();
    let f_pre = nested_dir.join("pre-restart.mkv");
    std::fs::write(&f_pre, b"pre-move-bytes").unwrap();
    let (rec_pre, _, _) = monarr_clients::TransferRouter::prepare_pending_staging_receipt(
        "rm-restart-pre".into(),
        "safe_remove",
        &f_pre,
        &canon_stage,
        std::ffi::OsStr::new("rm-restart-pre-pre-restart.mkv"),
        Some(&dl_root),
        None,
    )
    .unwrap();
    monarr_clients::TransferRouter::write_staging_receipt_atomic(
        &receipts_dir.join("rm-restart-pre.json"),
        &rec_pre,
    )
    .unwrap();

    let f_post = nested_dir.join("post-restart.mkv");
    std::fs::write(&f_post, b"post-move-bytes").unwrap();
    let (rec_post, dest_post, id_post) =
        monarr_clients::TransferRouter::prepare_pending_staging_receipt(
            "rm-restart-post".into(),
            "safe_remove",
            &f_post,
            &canon_stage,
            std::ffi::OsStr::new("rm-restart-post-post-restart.mkv"),
            Some(&dl_root),
            None,
        )
        .unwrap();
    monarr_clients::TransferRouter::write_staging_receipt_atomic(
        &receipts_dir.join("rm-restart-post.json"),
        &rec_post,
    )
    .unwrap();
    monarr_storage::StorageEngine::recycle_file_under_parent(
        std::path::Path::new(&rec_post.original_path),
        &dest_post,
        &id_post,
        rec_post.parent_dev.zip(rec_post.parent_ino),
        true,
    )
    .unwrap();

    // Also add a receipt whose parent directory was replaced after staging.
    let replaced_parent = dl_root.join("Replaced.Parent");
    std::fs::create_dir_all(&replaced_parent).unwrap();
    let f_rep = replaced_parent.join("replaced.mkv");
    std::fs::write(&f_rep, b"replaced-parent-bytes").unwrap();
    let (mut rec_rep, dest_rep, id_rep) =
        monarr_clients::TransferRouter::prepare_pending_staging_receipt(
            "rm-replaced-parent".into(),
            "safe_remove",
            &f_rep,
            &canon_stage,
            std::ffi::OsStr::new("rm-replaced-parent-replaced.mkv"),
            Some(&dl_root),
            None,
        )
        .unwrap();
    monarr_storage::StorageEngine::recycle_file_under_parent(
        std::path::Path::new(&rec_rep.original_path),
        &dest_rep,
        &id_rep,
        rec_rep.parent_dev.zip(rec_rep.parent_ino),
        true,
    )
    .unwrap();
    rec_rep.state = monarr_core::StagingReceiptState::Staged;
    monarr_clients::TransferRouter::write_staging_receipt_atomic(
        &receipts_dir.join("rm-replaced-parent.json"),
        &rec_rep,
    )
    .unwrap();
    // Keep the original parent directory inode allocated so ext4 cannot reuse it on mkdir.
    std::fs::rename(&replaced_parent, dl_root.join("Replaced.Parent.old")).unwrap();
    std::fs::create_dir_all(&replaced_parent).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_ne!(
            Some(std::fs::symlink_metadata(&replaced_parent).unwrap().ino()),
            rec_rep.parent_ino
        );
    }

    // Restart runtime and verify recovery over both ControlPlane & Axum HTTP.
    let free_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    cfg.web.bind_addr = format!("127.0.0.1:{free_port}");
    let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
    let web_mod = WebServerModule::with_live_config(
        WebAppState {
            cfg: cfg.web.clone(),
            control: Arc::clone(&rt) as Arc<dyn ControlPlane>,
            mcp: None,
            events: rt.events.clone(),
        },
        None,
        Arc::clone(&rt.live_web_cfg),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_srv = cancel.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{free_port}");
    for _ in 0..40 {
        if client
            .get(format!("{base}/healthz"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // List receipts over HTTP.
    let listed: Value = client
        .get(format!("{base}/api/v1/transfers/staging-receipts"))
        .bearer_auth("rec-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["count"], json!(4), "{listed}");

    // Traversal receipt_id rejected with 400.
    let bad_resp = client
        .post(format!(
            "{base}/api/v1/transfers/staging-receipts/bad.json/restore"
        ))
        .bearer_auth("rec-secret")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Default omitted dry_run previews without restoring.
    let prev_http: Value = client
        .post(format!(
            "{base}/api/v1/transfers/staging-receipts/{receipt_id}/restore"
        ))
        .bearer_auth("rec-secret")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prev_http["dry_run"], json!(true));
    assert_eq!(prev_http["would_restore"], json!(true));
    assert!(!payload.exists());

    // Mutation lock blocks live receipt restore with 403 Forbidden.
    rt.config.write().await.general.lock_runtime_mutations = true;
    let locked_resp = client
        .post(format!(
            "{base}/api/v1/transfers/staging-receipts/{receipt_id}/restore"
        ))
        .bearer_auth("rec-secret")
        .json(&json!({ "dry_run": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(locked_resp.status(), reqwest::StatusCode::FORBIDDEN);
    rt.config.write().await.general.lock_runtime_mutations = false;

    // Live restore across restart recovers exact file, inode, links, and permissions; repeat is 0-op.
    let ok_http: Value = client
        .post(format!(
            "{base}/api/v1/transfers/staging-receipts/{receipt_id}/restore"
        ))
        .bearer_auth("rec-secret")
        .json(&json!({ "dry_run": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ok_http["restored"], json!(true));
    assert_eq!(
        ok_http["receipt"]["state"],
        json!(monarr_core::StagingReceiptState::Restored)
    );
    let repeat_http: Value = client
        .post(format!(
            "{base}/api/v1/transfers/staging-receipts/{receipt_id}/restore"
        ))
        .bearer_auth("rec-secret")
        .json(&json!({ "dry_run": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(repeat_http["restored"], json!(false));

    assert_eq!(
        std::fs::read(&payload).unwrap(),
        b"nested-runtime-recovery-bytes"
    );
    let id_after = monarr_storage::StorageEngine::inspect_file(&payload).unwrap();
    assert_eq!(
        (id_after.dev, id_after.ino, id_after.nlink),
        (id_before.dev, id_before.ino, id_before.nlink)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta_after = std::fs::symlink_metadata(&payload).unwrap();
        let parent_meta_after = std::fs::symlink_metadata(&nested_dir).unwrap();
        assert_eq!(meta_after.uid(), meta_before.uid());
        assert_eq!(meta_after.gid(), meta_before.gid());
        assert_eq!(meta_after.mode(), meta_before.mode());
        assert_eq!(parent_meta_after.uid(), parent_meta_before.uid());
        assert_eq!(parent_meta_after.gid(), parent_meta_before.gid());
        assert_eq!(parent_meta_after.mode(), parent_meta_before.mode());
    }

    // Recover Pending pre-move and Pending post-move receipts cleanly after restart.
    let r_pre = rt
        .restore_staging_receipt("rm-restart-pre", false)
        .await
        .unwrap();
    assert_eq!(r_pre["restored"], json!(true));
    assert_eq!(std::fs::read(&f_pre).unwrap(), b"pre-move-bytes");
    let r_post = rt
        .restore_staging_receipt("rm-restart-post", false)
        .await
        .unwrap();
    assert_eq!(r_post["restored"], json!(true));
    assert_eq!(std::fs::read(&f_post).unwrap(), b"post-move-bytes");
    assert!(!dest_post.exists());

    // Replaced parent persists Held and returns 409 Conflict without touching staged payload.
    let rep_resp = client
        .post(format!(
            "{base}/api/v1/transfers/staging-receipts/rm-replaced-parent/restore"
        ))
        .bearer_auth("rec-secret")
        .json(&json!({ "dry_run": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(rep_resp.status(), reqwest::StatusCode::CONFLICT);
    let rep_body: Value = rep_resp.json().await.unwrap();
    assert_eq!(rep_body["code"], json!("staging_receipt_held"));
    assert!(!f_rep.exists() && dest_rep.exists());
    let persisted_rep: monarr_core::StagingRestoreReceipt = serde_json::from_slice(
        &std::fs::read(receipts_dir.join("rm-replaced-parent.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(persisted_rep.state, monarr_core::StagingReceiptState::Held);

    cancel.cancel();
    let _ = srv_handle.await;
    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[cfg(all(
    feature = "media-tv",
    feature = "media-movies",
    feature = "bt-external",
    feature = "guardian",
    feature = "retention"
))]
#[tokio::test]
async fn w02_w04_scheduled_guardian_and_retention_enforce_live_fence_at_last_reversible_step_and_across_restart(
) {
    use chrono::{Duration as ChronoDuration, Utc};
    use monarr_core::{TransferBinding, TransferBindingState, TransferFile, TransferState};
    use monarr_db::{MediaFileEntry, RetentionRuleRow};
    use monarr_transition::{
        ExternalHighWaterMark, FenceEvidenceInput, ObservedWriterStatus, WriterRuntimeState,
    };
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::RwLock as StdRwLock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type ListHook = Box<dyn FnOnce() + Send + Sync>;
    type RemoveHook = Box<dyn FnOnce(&str) + Send + Sync>;

    struct ScheduledFenceBackend {
        transfers: Arc<tokio::sync::Mutex<Vec<TransferInfo>>>,
        removed: Arc<tokio::sync::Mutex<Vec<String>>>,
        list_calls: Arc<AtomicUsize>,
        list_trigger_on: Arc<AtomicUsize>,
        list_trigger: Arc<std::sync::Mutex<Option<ListHook>>>,
        remove_trigger: Arc<std::sync::Mutex<Option<RemoveHook>>>,
    }

    impl ScheduledFenceBackend {
        fn new() -> Self {
            Self {
                transfers: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                removed: Arc::new(tokio::sync::Mutex::new(Vec::new())),
                list_calls: Arc::new(AtomicUsize::new(0)),
                list_trigger_on: Arc::new(AtomicUsize::new(usize::MAX)),
                list_trigger: Arc::new(std::sync::Mutex::new(None)),
                remove_trigger: Arc::new(std::sync::Mutex::new(None)),
            }
        }

        fn arm_list_trigger(
            &self,
            on_nth_additional_call: usize,
            f: impl FnOnce() + Send + Sync + 'static,
        ) {
            let cur = self.list_calls.load(Ordering::SeqCst);
            *self.list_trigger.lock().unwrap() = Some(Box::new(f));
            self.list_trigger_on
                .store(cur + on_nth_additional_call, Ordering::SeqCst);
        }

        fn arm_remove_trigger(&self, f: impl FnOnce(&str) + Send + Sync + 'static) {
            *self.remove_trigger.lock().unwrap() = Some(Box::new(f));
        }

        fn clear_triggers(&self) {
            self.list_trigger_on.store(usize::MAX, Ordering::SeqCst);
            *self.list_trigger.lock().unwrap() = None;
            *self.remove_trigger.lock().unwrap() = None;
        }
    }

    #[async_trait]
    impl TransferBackend for ScheduledFenceBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "qbit-sched"
        }
        fn instance_id(&self) -> &str {
            "qbit-sched"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            let n = self.list_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.list_trigger_on.load(Ordering::SeqCst) {
                self.list_trigger_on.store(usize::MAX, Ordering::SeqCst);
                if let Some(cb) = self.list_trigger.lock().unwrap().take() {
                    cb();
                }
            }
            Ok(self.transfers.lock().await.clone())
        }
        async fn inspect_transfer(&self, hash: &str) -> Result<monarr_core::TransferDetailView> {
            healthy_seed_detail(self, hash).await
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .await
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, _req: AddTransferRequest) -> Result<TransferInfo> {
            unreachable!()
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            _policy: DeletePolicy,
        ) -> Result<()> {
            if action == TransferAction::Remove {
                self.transfers
                    .lock()
                    .await
                    .retain(|t| !t.info_hash.eq_ignore_ascii_case(info_hash));
                self.removed.lock().await.push(info_hash.to_string());
                if let Some(cb) = self.remove_trigger.lock().unwrap().take() {
                    cb(info_hash);
                }
            }
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    struct ObsCtrl {
        plan_digest: StdRwLock<String>,
        generation: AtomicU64,
        former_running: AtomicBool,
        former_hwm: AtomicUsize,
    }

    impl ObsCtrl {
        fn set_binding(&self, pd: &str, generation: u64) {
            *self.plan_digest.write().unwrap() = pd.to_string();
            self.generation.store(generation, Ordering::SeqCst);
        }
    }

    async fn start_http_observer(
        ctrl: Arc<ObsCtrl>,
        former_port: u16,
    ) -> (
        u16,
        tokio_util::sync::CancellationToken,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel_loop = cancel.clone();
        let handle = tokio::spawn(async move {
            loop {
                let (mut sock, _) = tokio::select! {
                    _ = cancel_loop.cancelled() => break,
                    res = listener.accept() => match res {
                        Ok(pair) => pair,
                        Err(_) => break,
                    }
                };
                let observed_at = Utc::now();
                let is_running = ctrl.former_running.load(Ordering::SeqCst);
                let hwm_seq = ctrl.former_hwm.load(Ordering::SeqCst) as u64;
                let (state, stopped) = if is_running {
                    (WriterRuntimeState::Active, false)
                } else {
                    (WriterRuntimeState::Stopped, true)
                };
                let status = ObservedWriterStatus {
                    writer_id: "sonarr".into(),
                    app_id: "sonarr".into(),
                    state,
                    cannot_write: stopped,
                    process_stopped: stopped,
                    schedule_disabled: stopped,
                    queue_quiesced: stopped,
                    pid: if is_running { Some(42424) } else { None },
                    endpoint: Some(format!("http://127.0.0.1:{former_port}")),
                    high_water_mark: BTreeMap::from([("former_sink_seq".into(), json!(hwm_seq))]),
                    observed_at,
                    detail: Some(format!("observed state={state:?} hwm={hwm_seq}")),
                };
                let writer_marks =
                    BTreeMap::from([("sonarr".to_string(), json!({ "former_sink_seq": hwm_seq }))]);
                let hwm = ExternalHighWaterMark {
                    observed_at,
                    writer_marks,
                    mark_digest: String::new(),
                }
                .with_digest();
                let mut ev = FenceEvidenceInput {
                    observer_id: "w02-w04-sched-observer".into(),
                    observer_kind: "independent_external_observer".into(),
                    observed_at,
                    max_age_seconds: Some(300),
                    expected_plan_digest: Some(ctrl.plan_digest.read().unwrap().clone()),
                    expected_generation: Some(ctrl.generation.load(Ordering::SeqCst)),
                    writer_statuses: vec![status],
                    external_high_water_mark: hwm,
                    evidence_digest: String::new(),
                };
                ev.evidence_digest = ev.compute_canonical_digest();
                let body = serde_json::to_string(&ev).unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (port, cancel, handle)
    }

    async fn recutover_tv(
        rt: &MonarrRuntime,
        obs_ctrl: &ObsCtrl,
        obs_url: &str,
        needs_rollback: bool,
        reattach_backend: Option<&Arc<dyn TransferBackend>>,
    ) {
        if needs_rollback {
            rt.transition_rollback(json!({ "dry_run": false }))
                .await
                .unwrap();
        }
        rt.transition_shadow_sync(json!({ "dry_run": false }))
            .await
            .unwrap();
        rt.transition_parity().await.unwrap();
        let dry = rt
            .transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": true,
            }))
            .await
            .unwrap();
        let pd = dry["writer_fence"]["plan_digest"]
            .as_str()
            .expect("plan_digest")
            .to_string();
        let gen = dry["writer_fence"]["next_generation"]
            .as_u64()
            .expect("next_generation");
        obs_ctrl.set_binding(&pd, gen);
        let cut = rt
            .transition_cutover(json!({
                "domains": ["tv"],
                "dry_run": false,
                "actor": "w02-w04-sched-op",
                "observer_url": obs_url,
            }))
            .await
            .unwrap();
        assert_eq!(cut["writer_fence"]["ownership_state"], "successor_active");
        if let Some(backend) = reattach_backend {
            rt.transfers.register_backend(Arc::clone(backend)).await;
        }
    }

    let make_prunable_transfer = |hash: &str,
                                  domain: &str,
                                  file_path: &std::path::Path,
                                  bytes: usize,
                                  now: chrono::DateTime<Utc>|
     -> TransferInfo {
        TransferInfo {
            id: hash.into(),
            info_hash: hash.into(),
            instance_id: "qbit-sched".into(),
            name: format!("Release.{hash}"),
            category: Some("tv-sonarr".into()),
            state: TransferState::Seeding,
            backend: TransferBackendKind::Qbittorrent,
            progress: 1.0,
            total_bytes: bytes as u64,
            downloaded_bytes: bytes as u64,
            save_path: file_path.parent().unwrap().to_path_buf(),
            tracker_domain: Some(domain.into()),
            tracker_status: None,
            is_private: false,
            ratio: 2.0,
            seed_time_secs: 96 * 3600,
            added_at: now - ChronoDuration::hours(96),
            completed_at: Some(now - ChronoDuration::hours(96)),
            has_tracker_error: Some(false),
            has_tracker_warning: Some(false),
            has_other_announce_error: Some(false),
            files: vec![TransferFile {
                index: 0,
                path: file_path.to_path_buf(),
                size_bytes: bytes as u64,
                verified_bytes: bytes as u64,
                progress: 1.0,
                ..Default::default()
            }],
            ..TransferInfo::default()
        }
    };

    let tmp = TempDirGuard::new("monarr-w02-w04-sched");
    let root = std::fs::canonicalize(&tmp.0).unwrap();
    let data_dir = root.join("data");
    let dl_root = root.join("downloads");
    let recycle_root = dl_root.join(".RecycleBin");
    let tv_root = root.join("media/tv");
    let movie_root = root.join("media/movies");
    let retention_recycle = tv_root.join(".RecycleBin");
    let sonarr_dir = root.join("apps/sonarr");
    for d in [
        &data_dir,
        &dl_root,
        &recycle_root,
        &tv_root,
        &movie_root,
        &retention_recycle,
        &sonarr_dir,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Reserve an ephemeral loopback port representing the stopped former Sonarr daemon.
    let former_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    {
        let sdb = monarr_db::rusqlite::Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
        sdb.execute_batch(
            "CREATE TABLE Series(Id INTEGER PRIMARY KEY, Title TEXT);
             INSERT INTO Series VALUES (1, 'W02 W04 Scheduled Show');
             CREATE TABLE RootFolders(Path TEXT NOT NULL);
             CREATE TABLE ScheduledTasks(Id INTEGER PRIMARY KEY, TypeName TEXT NOT NULL, Interval INTEGER NOT NULL);
             INSERT INTO ScheduledTasks VALUES (1, 'NzbDrone.Core.Tv.Commands.RefreshSeriesCommand', 360);",
        )
        .unwrap();
        sdb.execute(
            "INSERT INTO RootFolders VALUES (?1)",
            [tv_root.to_string_lossy()],
        )
        .unwrap();
    }
    std::fs::write(
        sonarr_dir.join("config.xml"),
        format!("<Config><Port>{former_port}</Port><ApiKey>w02-w04-sonarr-key</ApiKey><InstanceName>Sonarr</InstanceName></Config>"),
    )
    .unwrap();

    let mut cfg = test_monarr_config(&data_dir);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.set_enabled(ModuleId::Usenet, false);
    cfg.modules.set_enabled(ModuleId::MediaTv, false);
    cfg.modules.set_enabled(ModuleId::MediaMovies, false);
    cfg.modules.set_enabled(ModuleId::Plex, false);
    cfg.modules.set_enabled(ModuleId::BtExternal, true);
    cfg.modules.set_enabled(ModuleId::Guardian, true);
    cfg.modules.set_enabled(ModuleId::Retention, true);
    cfg.media.tv_root = tv_root.clone();
    cfg.media.movie_root = movie_root.clone();
    cfg.media.discovery_roots = vec![tv_root.clone(), movie_root.clone()];
    cfg.storage.download_roots = vec![dl_root.clone()];
    cfg.storage.media_roots = vec![tv_root.clone(), movie_root.clone()];
    cfg.storage.staging_dir = root.join("staging");
    cfg.guardian.dry_run = false;
    cfg.guardian.lock_dry_run = false;
    cfg.guardian.auto_prune = true;
    cfg.guardian.unregistered_grace_secs = 0;
    cfg.guardian.default_delete_policy = DeletePolicy::SafeHardlink;
    cfg.guardian.orphan_cleanup_enabled = true;
    cfg.guardian.orphan_grace_hours = 0;
    cfg.guardian.orphan_recycle_dir = Some(recycle_root.clone());
    cfg.guardian.cleanuperr.enabled = true;
    cfg.guardian.cleanuperr.dry_run = false;
    cfg.guardian.cleanuperr.allowed_categories = vec!["tv-sonarr".into()];
    cfg.guardian.cleanuperr.blocklist_on_remove = true;
    cfg.guardian.cleanuperr.quarantine_malware = false;
    cfg.arr.retention.dry_run = false;
    cfg.arr.retention.auto_execute_due = true;
    cfg.arr.retention.defer_during_active_streams = false;
    cfg.arr.retention.recycle_dir = Some(retention_recycle.clone());

    let obs_ctrl = Arc::new(ObsCtrl {
        plan_digest: StdRwLock::new(String::new()),
        generation: AtomicU64::new(0),
        former_running: AtomicBool::new(false),
        former_hwm: AtomicUsize::new(1),
    });
    let (obs_port, obs_cancel, obs_handle) =
        start_http_observer(Arc::clone(&obs_ctrl), former_port).await;
    let obs_url = format!("http://127.0.0.1:{obs_port}/fence");

    let backend = Arc::new(ScheduledFenceBackend::new());
    let backend_dyn: Arc<dyn TransferBackend> = backend.clone();
    let now = Utc::now();

    // Pre-declare file paths checked across phases (a), (b), and (c).
    let prune_b_hash = "2222222222222222222222222222222222222222";
    let prune_b_file = dl_root.join("prune_b.mkv");
    let cln_hold_hash = "4444444444444444444444444444444444444444";
    let cln_hold_file = dl_root.join("hold_malware.exe");
    let orp_hold_file = dl_root.join("orphan_hold.mkv");

    let ret_multi_item = "tv-multi";
    let ret_multi_dir = tv_root.join("W02 W04 Multi");
    let ep1_path = ret_multi_dir.join("ep1.mkv");
    let ep2_path = ret_multi_dir.join("ep2.mkv");
    let ret_queued_item = "tv-queued";
    let ret_queued_dir = tv_root.join("W02 W04 Queued");
    let queued_path = ret_queued_dir.join("queued.mkv");
    let ret_seed_hash = "5555555555555555555555555555555555555555";
    let ret_seed_file = dl_root.join("ret_seed_keep.mkv");

    // Scope 1 (`rt`): phases (a) valid + (b) drift between selection and effect.
    let multi_op_key: String;
    {
        let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
        rt.transfers.register_backend(backend.clone()).await;

        let valid_show_dir = tv_root.join("W02 W04 Scheduled Show");
        std::fs::create_dir_all(&valid_show_dir).unwrap();
        let valid_ep = valid_show_dir.join("valid_ep.mkv");
        std::fs::write(&valid_ep, b"valid-retention-bytes").unwrap();
        let valid_ep_meta = std::fs::metadata(&valid_ep).unwrap();
        let valid_item = CatalogItem {
            id: "tv-valid".into(),
            kind: MediaKind::Tv,
            title: "W02 W04 Scheduled Show".into(),
            year: Some(2024),
            external_id: Some("tvdb:77701".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: valid_show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now - ChronoDuration::days(30),
            updated_at: now - ChronoDuration::days(30),
        };
        rt.db
            .register_discovered_media(
                std::slice::from_ref(&valid_item),
                vec![MediaFileEntry::discovered(
                    &valid_item.id,
                    valid_ep.clone(),
                    &valid_ep_meta,
                )],
            )
            .await
            .unwrap();

        rt.maintainerr
            .upsert_rule(RetentionRuleRow {
                id: "rule-w02-w04-tv".into(),
                name: "W02 W04 TV Retention".into(),
                media_kind: MediaKind::Tv,
                min_unwatched_days: 1,
                grace_days: 0,
                respect_hnr_lock: true,
                respect_hardlinks: true,
                dry_run: false,
                enabled: true,
                updated_at: now - ChronoDuration::days(5),
            })
            .await
            .unwrap();

        rt.transition_discover(json!({
            "search_roots": [root.join("apps")],
            "probe_localhost": false,
            "use_default_paths": false,
            "docker_host": format!("unix://{}", root.join("absent.sock").display()),
        }))
        .await
        .unwrap();
        recutover_tv(&rt, &obs_ctrl, &obs_url, false, Some(&backend_dyn)).await;

        // Keep one `"keep"`-tagged active seeding torrent in the backend so orphan safety checks
        // never abort on an empty client inventory while Guardian/Cleanuperr ignore `"keep"`.
        let active_keep_hash = "9999999999999999999999999999999999999999";
        let active_keep_file = dl_root.join("active_keep.mkv");
        std::fs::write(&active_keep_file, b"active-keep-bytes").unwrap();
        let mut active_keep_tr =
            make_prunable_transfer(active_keep_hash, "keep.test", &active_keep_file, 17, now);
        active_keep_tr.tracker_status = None;
        active_keep_tr.has_tracker_error = Some(false);
        active_keep_tr.tags = vec!["keep".into()];
        backend.transfers.lock().await.push(active_keep_tr.clone());

        // Phase (a): valid fenced owner passes all 4 scheduled ticks + archive_watch_inbox check.
        let prune_ok_hash = "0000000000000000000000000000000000000001";
        let prune_ok_file = dl_root.join("prune_ok.mkv");
        std::fs::write(&prune_ok_file, b"prune-ok-payload").unwrap();
        let mut unavailable =
            make_prunable_transfer(prune_ok_hash, "withdrawn.test", &prune_ok_file, 16, now);
        unavailable.tracker_status = Some("Unregistered torrent".into());
        unavailable.has_tracker_error = Some(true);
        backend.transfers.lock().await.push(unavailable);
        let held = rt
            .guardian
            .prune_with_auth(
                monarr_core::RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "guardian_scheduler".into(),
                    policy_digest: None,
                },
                None,
            )
            .await
            .unwrap();
        assert!(held.pruned.is_empty());
        assert!(held
            .skipped
            .iter()
            .any(|s| s.contains("Tracker confirmation unavailable")));
        assert!(prune_ok_file.exists());
        assert!(backend.removed.lock().await.is_empty());
        backend.transfers.lock().await.pop();
        backend.transfers.lock().await.push(make_prunable_transfer(
            prune_ok_hash,
            "healthy.test",
            &prune_ok_file,
            16,
            now,
        ));
        let prune_ok = rt
            .guardian
            .prune_with_auth(
                monarr_core::RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "guardian_scheduler".into(),
                    policy_digest: None,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            prune_ok.pruned,
            vec![prune_ok_hash.to_string()],
            "prune_ok={prune_ok:?}"
        );
        assert!(!prune_ok_file.exists());
        assert!(!backend
            .transfers
            .lock()
            .await
            .iter()
            .any(|t| t.info_hash == prune_ok_hash));

        let cln_ok_hash = "3333333333333333333333333333333333333333";
        let cln_ok_file = dl_root.join("ok_malware.exe");
        std::fs::write(&cln_ok_file, b"malware-ok-payload").unwrap();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "tv-cln-ok".into(),
                kind: MediaKind::Tv,
                title: "W02 Cleanuperr OK".into(),
                year: Some(2024),
                external_id: Some("tvdb:77790".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: tv_root.join("W02 Cleanuperr OK"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let mut cln_ok_tr = TransferInfo {
            id: cln_ok_hash.into(),
            info_hash: cln_ok_hash.into(),
            instance_id: "qbit-sched".into(),
            name: "OkMalware".into(),
            category: Some("tv-sonarr".into()),
            state: TransferState::Downloading,
            backend: TransferBackendKind::Qbittorrent,
            progress: 0.5,
            total_bytes: 18,
            downloaded_bytes: 18,
            save_path: dl_root.clone(),
            is_private: false,
            added_at: now - ChronoDuration::hours(1),
            files: vec![TransferFile {
                index: 0,
                path: cln_ok_file.clone(),
                size_bytes: 18,
                verified_bytes: 18,
                progress: 1.0,
                ..Default::default()
            }],
            ..TransferInfo::default()
        };
        let cln_ok_binding = TransferBinding {
            id: "tb-cln-ok".into(),
            catalog_item_id: "tv-cln-ok".into(),
            info_hash: cln_ok_hash.into(),
            node_ids: vec!["ep-cln-ok".into()],
            indexer_id: None,
            release_title: "OkMalware".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let cln_ok_attempt = rt
            .db
            .reserve_torrent(
                cln_ok_tr.backend,
                &cln_ok_tr.instance_id,
                cln_ok_tr.category.clone(),
                &cln_ok_binding,
            )
            .await
            .unwrap();
        cln_ok_tr.tags.push(cln_ok_attempt.marker());
        rt.db
            .accept_torrent(&cln_ok_attempt.job_id, &cln_ok_tr)
            .await
            .unwrap();
        backend.transfers.lock().await.push(cln_ok_tr);
        let cln_ok_rep = rt.cleanuperr_runner.run_once(Some(false)).await.unwrap();
        assert_eq!(cln_ok_rep.removed_count, 1);
        assert_eq!(cln_ok_rep.blocklisted_count, 1);
        assert!(!cln_ok_file.exists());
        assert!(!backend
            .transfers
            .lock()
            .await
            .iter()
            .any(|t| t.info_hash == cln_ok_hash));

        let orp_ok_file = dl_root.join("orphan_ok.mkv");
        std::fs::write(&orp_ok_file, b"orphan-ok-payload").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&orp_ok_file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();
        let orp_ok_rep = rt.guardian.stage_orphans(None, Some(false)).await.unwrap();
        assert_eq!(orp_ok_rep.staged.len(), 1, "orp_ok_rep={orp_ok_rep:?}");
        assert!(!orp_ok_file.exists());

        rt.maintainerr.run_retention_tick().await;
        assert!(!valid_ep.exists());
        assert_eq!(
            rt.maintainerr
                .list_queue(Some("pruned"))
                .await
                .unwrap()
                .len(),
            1
        );
        rt.enforce_production_writer_fence("archive_watch_inbox", None)
            .await
            .unwrap();

        // Phase (b1): Guardian Prune drift BETWEEN first and second detach (observer HWM bump).
        let prune_a_hash = "1111111111111111111111111111111111111111";
        let prune_a_file = dl_root.join("prune_a.mkv");
        std::fs::write(&prune_a_file, b"prune-a-payload").unwrap();
        std::fs::write(&prune_b_file, b"prune-b-payload").unwrap();
        {
            let mut list = backend.transfers.lock().await;
            list.push(make_prunable_transfer(
                prune_a_hash,
                "unreg-a.test",
                &prune_a_file,
                15,
                now,
            ));
            list.push(make_prunable_transfer(
                prune_b_hash,
                "unreg-b.test",
                &prune_b_file,
                15,
                now,
            ));
        }
        backend.removed.lock().await.clear();
        let ctrl_prune = Arc::clone(&obs_ctrl);
        backend.arm_remove_trigger(move |_hash| {
            ctrl_prune.former_hwm.fetch_add(1, Ordering::SeqCst);
        });
        let prune_drift = rt
            .guardian
            .prune_with_auth(
                monarr_core::RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "guardian_scheduler".into(),
                    policy_digest: None,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(prune_drift.pruned.len(), 1);
        assert!(prune_drift
            .skipped
            .iter()
            .any(|s| s.contains("held_writer_fence")));
        assert_eq!(backend.removed.lock().await.len(), 1);
        // Remaining non-keep transfer in backend stays untouched & resumable; normalize to `prune_b`.
        let survivor_hash = {
            let list = backend.transfers.lock().await;
            let non_keep: Vec<_> = list
                .iter()
                .filter(|t| t.info_hash != active_keep_hash)
                .collect();
            assert_eq!(non_keep.len(), 1);
            non_keep[0].info_hash.clone()
        };
        assert!(survivor_hash == prune_a_hash || survivor_hash == prune_b_hash);
        if survivor_hash == prune_a_hash {
            let mut list = backend.transfers.lock().await;
            list.retain(|t| t.info_hash != prune_a_hash);
            list.push(make_prunable_transfer(
                prune_b_hash,
                "unreg-b.test",
                &prune_b_file,
                15,
                now,
            ));
            std::fs::write(&prune_b_file, b"prune-b-payload").unwrap();
            let _ = std::fs::remove_file(&prune_a_file);
        }
        assert!(rt
            .enforce_production_writer_fence("archive_watch_inbox", None)
            .await
            .is_err());

        // Phase (b2): Cleanuperr drift BETWEEN transfer list/hydration and detach (former writer active).
        backend.clear_triggers();
        recutover_tv(&rt, &obs_ctrl, &obs_url, true, Some(&backend_dyn)).await;
        std::fs::write(&cln_hold_file, b"malware-hold-bytes").unwrap();
        rt.db
            .upsert_catalog_item(&CatalogItem {
                id: "tv-cln-hold".into(),
                kind: MediaKind::Tv,
                title: "W02 Cleanuperr Hold".into(),
                year: Some(2024),
                external_id: Some("tvdb:77791".into()),
                monitored: true,
                quality_profile: "default".into(),
                root_path: tv_root.join("W02 Cleanuperr Hold"),
                status: "continuing".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let mut cln_hold_tr = TransferInfo {
            id: cln_hold_hash.into(),
            info_hash: cln_hold_hash.into(),
            instance_id: "qbit-sched".into(),
            name: "HoldMalware".into(),
            category: Some("tv-sonarr".into()),
            state: TransferState::Downloading,
            backend: TransferBackendKind::Qbittorrent,
            progress: 0.5,
            total_bytes: 18,
            downloaded_bytes: 18,
            save_path: dl_root.clone(),
            is_private: false,
            added_at: now - ChronoDuration::hours(1),
            files: vec![TransferFile {
                index: 0,
                path: cln_hold_file.clone(),
                size_bytes: 18,
                verified_bytes: 18,
                progress: 1.0,
                ..Default::default()
            }],
            ..TransferInfo::default()
        };
        let cln_hold_binding = TransferBinding {
            id: "tb-cln-hold".into(),
            catalog_item_id: "tv-cln-hold".into(),
            info_hash: cln_hold_hash.into(),
            node_ids: vec!["ep-cln-hold".into()],
            indexer_id: None,
            release_title: "HoldMalware".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Downloading,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let cln_hold_attempt = rt
            .db
            .reserve_torrent(
                cln_hold_tr.backend,
                &cln_hold_tr.instance_id,
                cln_hold_tr.category.clone(),
                &cln_hold_binding,
            )
            .await
            .unwrap();
        cln_hold_tr.tags.push(cln_hold_attempt.marker());
        rt.db
            .accept_torrent(&cln_hold_attempt.job_id, &cln_hold_tr)
            .await
            .unwrap();
        {
            let mut list = backend.transfers.lock().await;
            list.iter_mut().for_each(|t| t.tags.push("keep".into()));
            list.push(cln_hold_tr.clone());
        }
        backend.removed.lock().await.clear();
        let ctrl_cln = Arc::clone(&obs_ctrl);
        backend.arm_list_trigger(1, move || {
            ctrl_cln.former_running.store(true, Ordering::SeqCst);
        });
        let cln_drift = rt.cleanuperr_runner.run_once(Some(false)).await.unwrap();
        assert_eq!(cln_drift.removed_count, 0);
        assert_eq!(cln_drift.blocklisted_count, 0);
        assert!(cln_drift.skipped_count >= 1);
        assert!(cln_drift
            .outcomes
            .iter()
            .any(|o| o.info_hash == cln_hold_hash && o.action_taken == "held_writer_fence"));
        assert!(backend.removed.lock().await.is_empty());
        assert_eq!(
            std::fs::read(&cln_hold_file).unwrap(),
            b"malware-hold-bytes"
        );

        // Phase (b3): Orphan staging drift BETWEEN selection and move.
        backend.clear_triggers();
        obs_ctrl.former_running.store(false, Ordering::SeqCst);
        recutover_tv(&rt, &obs_ctrl, &obs_url, true, Some(&backend_dyn)).await;
        std::fs::write(&orp_hold_file, b"orphan-hold-bytes").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&orp_hold_file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200))
            .unwrap();
        let ctrl_orp = Arc::clone(&obs_ctrl);
        backend.arm_list_trigger(1, move || {
            ctrl_orp.former_hwm.fetch_add(1, Ordering::SeqCst);
        });
        let orp_drift = rt.guardian.stage_orphans(None, Some(false)).await.unwrap();
        assert!(orp_drift.staged.is_empty());
        assert!(orp_drift
            .skipped
            .iter()
            .any(|s| s.contains("held_writer_fence")));
        assert_eq!(std::fs::read(&orp_hold_file).unwrap(), b"orphan-hold-bytes");
        assert!(rt
            .guardian
            .list_orphans(Some("detected"), 20, 0)
            .await
            .unwrap()
            .iter()
            .any(|r| r.original_path.ends_with("orphan_hold.mkv")));

        // Phase (b4): Multi-file Retention drift BETWEEN BeforeMove(0) and BeforeMove(1), plus queued hold.
        backend.clear_triggers();
        recutover_tv(&rt, &obs_ctrl, &obs_url, true, Some(&backend_dyn)).await;
        std::fs::create_dir_all(&ret_multi_dir).unwrap();
        std::fs::write(&ep1_path, b"ep1-payload").unwrap();
        std::fs::write(&ep2_path, b"ep2-payload").unwrap();
        std::fs::write(&ret_seed_file, b"seed-payload").unwrap();
        let multi_item = CatalogItem {
            id: ret_multi_item.into(),
            kind: MediaKind::Tv,
            title: "W02 W04 Multi".into(),
            year: Some(2024),
            external_id: Some("tvdb:77702".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: ret_multi_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now - ChronoDuration::days(30),
            updated_at: now - ChronoDuration::days(30),
        };
        rt.db
            .register_discovered_media(
                std::slice::from_ref(&multi_item),
                vec![
                    MediaFileEntry::discovered(
                        &multi_item.id,
                        ep1_path.clone(),
                        &std::fs::metadata(&ep1_path).unwrap(),
                    ),
                    MediaFileEntry::discovered(
                        &multi_item.id,
                        ep2_path.clone(),
                        &std::fs::metadata(&ep2_path).unwrap(),
                    ),
                ],
            )
            .await
            .unwrap();
        let mut seed_tr = TransferInfo {
            id: ret_seed_hash.into(),
            info_hash: ret_seed_hash.into(),
            instance_id: "qbit-sched".into(),
            name: "RetSeedKeep".into(),
            category: Some("tv-sonarr".into()),
            state: TransferState::Seeding,
            backend: TransferBackendKind::Qbittorrent,
            progress: 1.0,
            total_bytes: 12,
            downloaded_bytes: 12,
            save_path: dl_root.clone(),
            tracker_domain: Some("pub-seed.test".into()),
            is_private: false,
            ratio: 2.0,
            seed_time_secs: 96 * 3600,
            added_at: now - ChronoDuration::hours(96),
            completed_at: Some(now - ChronoDuration::hours(96)),
            files: vec![TransferFile {
                index: 0,
                path: ret_seed_file.clone(),
                size_bytes: 12,
                verified_bytes: 12,
                progress: 1.0,
                ..Default::default()
            }],
            ..TransferInfo::default()
        };
        let seed_binding = TransferBinding {
            id: "tb-ret-seed".into(),
            catalog_item_id: ret_multi_item.into(),
            info_hash: ret_seed_hash.into(),
            node_ids: vec!["ep-seed".into()],
            indexer_id: None,
            release_title: "RetSeedKeep".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: json!({}),
            state: TransferBindingState::Seeding,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let seed_attempt = rt
            .db
            .reserve_torrent(
                seed_tr.backend,
                &seed_tr.instance_id,
                seed_tr.category.clone(),
                &seed_binding,
            )
            .await
            .unwrap();
        seed_tr.tags.push("keep".into());
        seed_tr.tags.push(seed_attempt.marker());
        rt.db
            .accept_torrent(&seed_attempt.job_id, &seed_tr)
            .await
            .unwrap();
        let mut seed_binding_seeding = rt
            .db
            .list_transfer_bindings_for_item(ret_multi_item)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        seed_binding_seeding.state = TransferBindingState::Seeding;
        rt.db
            .upsert_transfer_binding(&seed_binding_seeding)
            .await
            .unwrap();

        // Register `seed_tr` BEFORE queueing `tv-multi` so `evaluate_retention` sees the valid
        // seeding binding and queues `tv-multi` first.
        backend.transfers.lock().await.push(seed_tr.clone());
        let q1 = rt
            .maintainerr
            .queue_candidates("rule-w02-w04-tv")
            .await
            .unwrap();
        assert_eq!(q1.len(), 1, "tv-multi must queue: {q1:?}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        std::fs::create_dir_all(&ret_queued_dir).unwrap();
        std::fs::write(&queued_path, b"queued-payload").unwrap();
        let queued_item = CatalogItem {
            id: ret_queued_item.into(),
            kind: MediaKind::Tv,
            title: "W02 W04 Queued".into(),
            year: Some(2024),
            external_id: Some("tvdb:77703".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: ret_queued_dir.clone(),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now - ChronoDuration::days(30),
            updated_at: now - ChronoDuration::days(30),
        };
        rt.db
            .register_discovered_media(
                std::slice::from_ref(&queued_item),
                vec![MediaFileEntry::discovered(
                    &queued_item.id,
                    queued_path.clone(),
                    &std::fs::metadata(&queued_path).unwrap(),
                )],
            )
            .await
            .unwrap();
        rt.maintainerr
            .queue_candidates("rule-w02-w04-tv")
            .await
            .unwrap();

        // In `run_retention_tick`: evaluate_retention=#1, process_due_with_auth=#2,
        // RecordIntent=#3, BeforeMove(0)=#4 (bumps HWM while moving ep1 so BeforeMove(1)'s
        // pre-move gate fails closed BEFORE ep2 moves!).
        let ctrl_ret = Arc::clone(&obs_ctrl);
        backend.arm_list_trigger(4, move || {
            ctrl_ret.former_hwm.fetch_add(1, Ordering::SeqCst);
        });
        rt.maintainerr.run_retention_tick().await;

        let staging_rows = rt.maintainerr.list_queue(Some("staging")).await.unwrap();
        let queued_rows = rt.maintainerr.list_queue(Some("queued")).await.unwrap();
        let pruned_rows = rt.maintainerr.list_queue(Some("pruned")).await.unwrap();
        assert_eq!(
            staging_rows.len(),
            1,
            "expected tv-multi in staging; staging={staging_rows:?} queued={queued_rows:?} pruned={pruned_rows:?} list_calls={}",
            backend.list_calls.load(Ordering::SeqCst)
        );
        assert_eq!(staging_rows[0].catalog_item_id, ret_multi_item);
        let op_uuid = staging_rows[0]
            .id
            .strip_prefix("rq:")
            .unwrap_or(&staging_rows[0].id);
        multi_op_key = format!("retention.recycle.{op_uuid}");
        let receipt_val = rt.db.get_kv(&multi_op_key).await.unwrap().unwrap();
        assert_eq!(receipt_val["status"], json!("staging"));
        // Verify at least ep1 moved while ep2 & queued remained untouched on disk.
        assert!(!ep1_path.exists());
        assert_eq!(std::fs::read(&ep2_path).unwrap(), b"ep2-payload");
        assert_eq!(std::fs::read(&queued_path).unwrap(), b"queued-payload");
        let queued_rows = rt.maintainerr.list_queue(Some("queued")).await.unwrap();
        assert_eq!(queued_rows.len(), 1);
        assert_eq!(queued_rows[0].catalog_item_id, ret_queued_item);

        // Shut down runtime cleanly (`Weak<MonarrRuntime>` in ScheduledWriteGate => zero cycles).
        backend.clear_triggers();
        rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    // Phase (c): Restart recovery (`MonarrRuntime::build(cfg)`) while former writer is STILL active/drifted.
    obs_ctrl.former_running.store(true, Ordering::SeqCst);
    {
        let rt2 = MonarrRuntime::build(cfg.clone()).await.unwrap();
        backend.removed.lock().await.clear();
        // Restore non-keep state on `prune_b`, keep `cln_hold`, keep `ret_seed`.
        {
            let mut list = backend.transfers.lock().await;
            for t in list.iter_mut() {
                if t.info_hash == prune_b_hash {
                    t.tags.retain(|tag| tag != "keep");
                }
            }
            if !list.iter().any(|t| t.info_hash == prune_b_hash) {
                list.push(make_prunable_transfer(
                    prune_b_hash,
                    "unreg-b.test",
                    &prune_b_file,
                    15,
                    now,
                ));
            }
        }
        rt2.transfers.register_backend(backend.clone()).await;

        let held_prune = rt2
            .guardian
            .prune_with_auth(
                monarr_core::RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "guardian_scheduler".into(),
                    policy_digest: None,
                },
                None,
            )
            .await
            .unwrap();
        assert!(held_prune.pruned.is_empty());
        assert!(held_prune
            .skipped
            .iter()
            .any(|s| s.contains("held_writer_fence")));
        assert!(backend.removed.lock().await.is_empty());
        assert!(prune_b_file.exists());

        let held_cln = rt2.cleanuperr_runner.run_once(Some(false)).await.unwrap();
        assert_eq!(held_cln.removed_count, 0);
        assert_eq!(held_cln.blocklisted_count, 0);
        assert!(held_cln
            .outcomes
            .iter()
            .any(|o| o.info_hash == cln_hold_hash && o.action_taken == "held_writer_fence"));
        assert!(cln_hold_file.exists());

        let held_orp = rt2.guardian.stage_orphans(None, Some(false)).await.unwrap();
        assert!(held_orp.staged.is_empty());
        assert!(held_orp
            .skipped
            .iter()
            .any(|s| s.contains("held_writer_fence")));
        assert!(orp_hold_file.exists());
        assert!(rt2
            .guardian
            .list_orphans(Some("detected"), 20, 0)
            .await
            .unwrap()
            .iter()
            .any(|r| r.original_path.ends_with("orphan_hold.mkv")));

        rt2.maintainerr.run_retention_tick().await;
        assert_eq!(std::fs::read(&ep2_path).unwrap(), b"ep2-payload");
        assert_eq!(std::fs::read(&queued_path).unwrap(), b"queued-payload");
        assert_eq!(
            rt2.maintainerr
                .list_queue(Some("staging"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            rt2.maintainerr
                .list_queue(Some("queued"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            rt2.db.get_kv(&multi_op_key).await.unwrap().unwrap()["status"],
            json!("staging")
        );
        assert!(rt2
            .enforce_production_writer_fence("archive_watch_inbox", None)
            .await
            .is_err());

        // Stop former writer cleanly and re-fence: ALL held/queued work resumes and completes.
        obs_ctrl.former_running.store(false, Ordering::SeqCst);
        recutover_tv(&rt2, &obs_ctrl, &obs_url, true, Some(&backend_dyn)).await;

        let res_prune = rt2
            .guardian
            .prune_with_auth(
                monarr_core::RemovalApplyAuth::AutomatedPolicy {
                    scheduler_owner: "guardian_scheduler".into(),
                    policy_digest: None,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(res_prune.pruned, vec![prune_b_hash.to_string()]);
        assert!(!prune_b_file.exists());

        let res_cln = rt2.cleanuperr_runner.run_once(Some(false)).await.unwrap();
        assert_eq!(res_cln.removed_count, 1);
        assert_eq!(res_cln.blocklisted_count, 1);
        assert!(!cln_hold_file.exists());

        let res_orp = rt2.guardian.stage_orphans(None, Some(false)).await.unwrap();
        assert_eq!(res_orp.staged.len(), 1);
        assert!(!orp_hold_file.exists());
        assert!(!res_orp.staging_receipts.is_empty());

        rt2.maintainerr.run_retention_tick().await;
        assert!(!ep2_path.exists());
        assert!(!queued_path.exists());
        assert!(rt2
            .maintainerr
            .list_queue(Some("staging"))
            .await
            .unwrap()
            .is_empty());
        assert!(rt2
            .maintainerr
            .list_queue(Some("queued"))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            rt2.maintainerr
                .list_queue(Some("pruned"))
                .await
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            rt2.db.get_kv(&multi_op_key).await.unwrap().unwrap()["status"],
            json!("pruned")
        );
        rt2.enforce_production_writer_fence("archive_watch_inbox", None)
            .await
            .unwrap();

        rt2.shutdown(std::time::Duration::from_secs(5)).await;
    }

    obs_cancel.cancel();
    let _ = obs_handle.await;
}

#[cfg(all(feature = "policy-sync", feature = "web", feature = "mcp"))]
#[tokio::test]
async fn w08_codex_full_stack_review_pins_controlplane_http_cache_and_restart() {
    use monarr_mcp::McpServer;
    use monarr_web::{WebAppState, WebServerModule};
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let tmp = TempDirGuard::new("monarr-w08-codex-fullstack");
    let root = std::fs::canonicalize(&tmp.0).unwrap();
    let lib_root = root.join("library");
    std::fs::create_dir_all(&lib_root).unwrap();

    let free_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let mut cfg = test_monarr_config(&root);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.policy_sync = true;
    cfg.modules.web = true;
    cfg.modules.media_movies = true;
    cfg.arr.policy_sync.source_repo = "builtin".to_string();
    cfg.storage.media_roots = vec![lib_root];
    cfg.web.bind_addr = format!("127.0.0.1:{free_port}");
    cfg.web.auth_token = Some(monarr_core::SecretString::new("codex-secret"));
    cfg.web.enable_mcp_http = true;
    cfg.mcp.enable_http = true;
    cfg.mcp.read_only = false;
    cfg.web.enable_radarr_compat = true;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());

    let rt = MonarrRuntime::build(cfg.clone())
        .await
        .expect("build runtime");
    let mcp = Arc::new(McpServer::with_config_and_db(
        rt.clone(),
        cfg.mcp.clone(),
        rt.db.clone(),
    ));
    let mcp_bridge: Arc<dyn monarr_kernel::McpHttpBridge> = mcp.clone();
    let web_mod = WebServerModule::with_live_config(
        WebAppState {
            cfg: cfg.web.clone(),
            control: Arc::clone(&rt) as Arc<dyn monarr_kernel::ControlPlane>,
            mcp: Some(mcp_bridge),
            events: rt.events.clone(),
        },
        None,
        Arc::clone(&rt.live_web_cfg),
    );
    let cancel = CancellationToken::new();
    let cancel_srv = cancel.clone();
    let srv = tokio::spawn(async move {
        let _ = monarr_core::Module::run(&web_mod, cancel_srv).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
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
    assert!(ready, "web router did not start");

    // 1. Warm WebReadCache (onboarding_status), then bypass HTTP to mutate metadata readiness so cache
    //    stays stale across dry-runs / failed applies and must invalidate ONLY on live policy apply.
    let ob_before: Value = client
        .get(format!("{base}/api/v1/onboarding/status"))
        .bearer_auth("codex-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ob_before["metadata"]["ready"], false);

    rt.secrets_set(
        "media.tmdb_api_key",
        json!({ "value": "tmdb-codex-key-123456" }),
    )
    .await
    .unwrap();
    let ob_cached: Value = client
        .get(format!("{base}/api/v1/onboarding/status"))
        .bearer_auth("codex-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ob_cached["metadata"]["ready"], false,
        "WebReadCache should still serve cached onboarding_status prior to live policy apply"
    );

    // 2. HTTP /api/v1/policy/sync + /api/v1/policy/bundles/{id}/sync review pins + cache invalidation.
    let preview_default: Value = client
        .post(format!("{base}/api/v1/policy/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "bundle_id": "trash-uhd-remux" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview_default["dry_run"], true);
    assert_eq!(preview_default["applied"], false);
    assert!(monarr_scoring::is_hex64(
        preview_default["review_id"].as_str().unwrap()
    ));

    let missing_tok_resp = client
        .post(format!("{base}/api/v1/policy/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "bundle_id": "trash-uhd-remux", "dry_run": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_tok_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    let t1: Value = client
        .post(format!("{base}/api/v1/policy/bundles/trash-uhd-remux/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "dry_run": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let t2: Value = client
        .post(format!("{base}/api/v1/policy/bundles/trash-uhd-remux/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "dry_run": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(t1["review_id"], t2["review_id"]);

    let displaced_resp = client
        .post(format!("{base}/api/v1/policy/bundles/trash-uhd-remux/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({
            "dry_run": false,
            "review_id": t1["review_id"],
            "local_preview_revision": t1["local_preview_revision"],
            "content_digest": t1["content_digest"],
        }))
        .send()
        .await
        .unwrap();
    assert!(displaced_resp.status().is_client_error());

    // Intervening kv_settings policy_profile:* mutation invalidates T2 cleanly.
    rt.db
        .set_kv("policy_profile:movie:custom", &json!({ "override": 1 }))
        .await
        .unwrap();
    let kv_edit_resp = client
        .post(format!("{base}/api/v1/policy/bundles/trash-uhd-remux/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({
            "dry_run": false,
            "review_id": t2["review_id"],
            "local_preview_revision": t2["local_preview_revision"],
            "content_digest": t2["content_digest"],
        }))
        .send()
        .await
        .unwrap();
    assert!(kv_edit_resp.status().is_client_error());

    let ob_still_cached: Value = client
        .get(format!("{base}/api/v1/onboarding/status"))
        .bearer_auth("codex-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ob_still_cached["metadata"]["ready"], false);

    let t3: Value = client
        .post(format!("{base}/api/v1/policy/bundles/trash-uhd-remux/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "dry_run": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let t3_resp = client
        .post(format!("{base}/api/v1/policy/bundles/trash-uhd-remux/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({
            "dry_run": false,
            "review_id": t3["review_id"],
            "local_preview_revision": t3["local_preview_revision"],
            "content_digest": t3["content_digest"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(t3_resp.status(), reqwest::StatusCode::OK);
    let t3_applied: Value = t3_resp.json().await.unwrap();
    assert_eq!(t3_applied["applied"], true);
    assert_eq!(t3_applied["review_id"], t3["review_id"]);

    let ob_invalidated: Value = client
        .get(format!("{base}/api/v1/onboarding/status"))
        .bearer_auth("codex-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ob_invalidated["metadata"]["ready"], true,
        "live policy apply must invalidate WebReadCache"
    );

    let radarr_qps: Value = client
        .get(format!("{base}/radarr/api/v3/qualityprofile"))
        .bearer_auth("codex-secret")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(radarr_qps
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "uhd-remux"));

    let double_apply = client
        .post(format!("{base}/api/v1/policy/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({
            "bundle_id": "trash-uhd-remux",
            "dry_run": false,
            "review_id": t3["review_id"],
            "local_preview_revision": t3["local_preview_revision"],
            "content_digest": t3["content_digest"],
        }))
        .send()
        .await
        .unwrap();
    assert!(double_apply.status().is_client_error());

    // 3. MCP monarr_policy_sync enforces review tokens and forwards them cleanly.
    let mcp_no_tok = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 9101,
            "method": "tools/call",
            "params": {
                "name": "monarr_policy_sync",
                "arguments": { "bundle_id": "trash-hd-bluray-web", "dry_run": false }
            }
        }))
        .await
        .unwrap();
    assert!(mcp_no_tok["error"].is_object() || mcp_no_tok["result"]["isError"] == true);

    let mcp_prev = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 9102,
            "method": "tools/call",
            "params": {
                "name": "monarr_policy_sync",
                "arguments": { "bundle_id": "trash-hd-bluray-web" }
            }
        }))
        .await
        .unwrap();
    assert_eq!(mcp_prev["result"]["isError"], false, "{mcp_prev}");
    let m1 = &mcp_prev["result"]["structuredContent"];
    let mcp_app_confirm = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 9103,
            "method": "tools/call",
            "params": {
                "name": "monarr_policy_sync",
                "arguments": {
                    "bundle_id": "trash-hd-bluray-web",
                    "dry_run": false,
                    "review_id": m1["review_id"],
                    "local_preview_revision": m1["local_preview_revision"],
                    "content_digest": m1["content_digest"]
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(
        mcp_app_confirm["result"]["isError"], false,
        "{mcp_app_confirm}"
    );
    assert_eq!(
        mcp_app_confirm["result"]["structuredContent"]["confirmation_required"],
        true
    );
    let confirm_tok = mcp_app_confirm["result"]["structuredContent"]["confirm_token"]
        .as_str()
        .expect("confirm_token")
        .to_string();
    let mcp_app = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 91031,
            "method": "tools/call",
            "params": {
                "name": "monarr_policy_sync",
                "arguments": {
                    "bundle_id": "trash-hd-bluray-web",
                    "dry_run": false,
                    "review_id": m1["review_id"],
                    "local_preview_revision": m1["local_preview_revision"],
                    "content_digest": m1["content_digest"],
                    "confirm_token": confirm_tok
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(mcp_app["result"]["isError"], false, "{mcp_app}");
    assert_eq!(mcp_app["result"]["structuredContent"]["applied"], true);

    // 4. HTTP sync_policy_config (/api/v1/policy/import-yaml + /api/v1/policy/configs/{id}/sync).
    let builtin_yaml = r#"
radarr:
  builtin_http:
    quality_definition:
      type: movie
      preferred_ratio: 0.5
    quality_profiles:
      - name: Builtin HTTP Movies
    custom_formats:
      - trash_ids:
          - 496f355514737f7d83bf7aa4d24f8169
        assign_scores_to:
          - name: Builtin HTTP Movies
    media_naming:
      folder: plex-tmdb
      movie:
        rename: true
        standard: plex-tmdb
"#;
    let yaml_resp = client
        .post(format!("{base}/api/v1/policy/import-yaml"))
        .bearer_auth("codex-secret")
        .json(&json!({ "yaml": builtin_yaml, "dry_run": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(yaml_resp.status(), reqwest::StatusCode::OK);
    let yaml_val: Value = yaml_resp.json().await.unwrap();
    let cfg_id = yaml_val["imported_configs"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let cfg_no_tok = client
        .post(format!("{base}/api/v1/policy/configs/{cfg_id}/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "dry_run": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_no_tok.status(), reqwest::StatusCode::BAD_REQUEST);

    let c1: Value = client
        .post(format!("{base}/api/v1/policy/configs/{cfg_id}/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "dry_run": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let c2: Value = client
        .post(format!("{base}/api/v1/policy/configs/{cfg_id}/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "dry_run": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(c1["review_id"], c2["review_id"]);
    assert!(client
        .post(format!("{base}/api/v1/policy/configs/{cfg_id}/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({
            "dry_run": false,
            "review_id": c1["review_id"],
            "local_preview_revision": c1["local_preview_revision"],
            "content_digest": c1["content_digest"],
        }))
        .send()
        .await
        .unwrap()
        .status()
        .is_client_error());

    let c2_app: Value = client
        .post(format!("{base}/api/v1/policy/configs/{cfg_id}/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({
            "dry_run": false,
            "review_id": c2["review_id"],
            "local_preview_revision": c2["local_preview_revision"],
            "content_digest": c2["content_digest"],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(c2_app["applied"], true);
    assert_eq!(c2_app["review_id"], c2["review_id"]);

    // 5. HTTP import_policy_profiles (/api/v1/policy/import) with displaced previews + restart parity.
    let bundle_doc = r#"
quality_profiles:
  - name: Configarr Runtime 4K
    qualities:
      - name: WEBDL-2160p
        enabled: true
      - name: Bluray-1080p
        enabled: true
    upgrade:
      allowed: true
      until_quality: WEBDL-2160p
      until_score: 500
custom_format_definitions:
  - name: Runtime HDR
    trash_id: runtime-hdr-codex
    include_when_renaming: false
    specifications:
      - name: Source
        implementation: SourceSpecification
        fields:
          value: Bluray
custom_formats:
  - trash_ids:
      - runtime-hdr-codex
    assign_scores_to:
      - name: Configarr Runtime 4K
        score: 300
"#;
    let imp_req = json!({
        "source": "configarr",
        "application": "radarr",
        "instance": "runtime-inst",
        "revision": "rt-v1",
        "document": bundle_doc,
    });
    let p1: Value = client
        .post(format!("{base}/api/v1/policy/import"))
        .bearer_auth("codex-secret")
        .json(&imp_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let p2: Value = client
        .post(format!("{base}/api/v1/policy/import"))
        .bearer_auth("codex-secret")
        .json(&imp_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(p1["review_id"], p2["review_id"]);

    let mut p1_apply = imp_req.clone();
    p1_apply["dry_run"] = json!(false);
    p1_apply["plan_id"] = p1["plan_id"].clone();
    p1_apply["expected_review_id"] = p1["review_id"].clone();
    p1_apply["expected_preview_revision"] = p1["local_preview_revision"].clone();
    p1_apply["expected_content_digest"] = p1["content_digest"].clone();
    assert!(client
        .post(format!("{base}/api/v1/policy/import"))
        .bearer_auth("codex-secret")
        .json(&p1_apply)
        .send()
        .await
        .unwrap()
        .status()
        .is_client_error());

    let mut p2_apply = imp_req.clone();
    p2_apply["dry_run"] = json!(false);
    p2_apply["plan_id"] = p2["plan_id"].clone();
    p2_apply["expected_review_id"] = p2["review_id"].clone();
    p2_apply["expected_preview_revision"] = p2["local_preview_revision"].clone();
    p2_apply["expected_content_digest"] = p2["content_digest"].clone();
    let p2_resp = client
        .post(format!("{base}/api/v1/policy/import"))
        .bearer_auth("codex-secret")
        .json(&p2_apply)
        .send()
        .await
        .unwrap();
    assert_eq!(p2_resp.status(), reqwest::StatusCode::OK);
    let p2_val: Value = p2_resp.json().await.unwrap();
    assert_eq!(p2_val["applied"], 1);
    assert_eq!(p2_val["review_id"], p2["review_id"]);

    // 6. Runtime mutation lock + ScheduledWriteGate deny live applies while allowing previews.
    let p4: Value = client
        .post(format!("{base}/api/v1/policy/bundles/trash-uhd-remux/sync"))
        .bearer_auth("codex-secret")
        .json(&json!({ "dry_run": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p4["dry_run"], true, "{p4}");
    assert!(p4["review_id"].as_str().is_some_and(|id| !id.is_empty()));
    rt.config.write().await.general.lock_runtime_mutations = true;
    let p5 = monarr_kernel::ControlPlane::sync_policy_bundle_reviewed(
        rt.as_ref(),
        "trash-uhd-remux",
        Some(true),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(monarr_kernel::ControlPlane::sync_policy_bundle_reviewed(
        rt.as_ref(),
        "trash-uhd-remux",
        Some(false),
        p5["review_id"].as_str(),
        p5["local_preview_revision"].as_str(),
        p5["content_digest"].as_str(),
    )
    .await
    .is_err());
    let mcp_locked = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 9104,
            "method": "tools/call",
            "params": {
                "name": "monarr_policy_sync",
                "arguments": {
                    "bundle_id": "trash-uhd-remux",
                    "dry_run": false,
                    "review_id": p5["review_id"],
                    "local_preview_revision": p5["local_preview_revision"],
                    "content_digest": p5["content_digest"]
                }
            }
        }))
        .await
        .unwrap();
    if mcp_locked["result"]["structuredContent"]["confirmation_required"] == true {
        let tok = mcp_locked["result"]["structuredContent"]["confirm_token"]
            .as_str()
            .expect("locked confirm_token")
            .to_string();
        let mcp_locked_confirmed = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 91041,
                "method": "tools/call",
                "params": {
                    "name": "monarr_policy_sync",
                    "arguments": {
                        "bundle_id": "trash-uhd-remux",
                        "dry_run": false,
                        "review_id": p5["review_id"],
                        "local_preview_revision": p5["local_preview_revision"],
                        "content_digest": p5["content_digest"],
                        "confirm_token": tok
                    }
                }
            }))
            .await
            .unwrap();
        assert!(
            mcp_locked_confirmed["error"].is_object()
                || mcp_locked_confirmed["result"]["isError"] == true,
            "locked MCP apply must fail even with confirm_token: {mcp_locked_confirmed}"
        );
    } else {
        assert!(mcp_locked["error"].is_object() || mcp_locked["result"]["isError"] == true);
    }
    assert!(rt
        .recyclarr
        .sync_bundle_scheduled("trash-uhd-remux", Some(false))
        .await
        .is_err());

    // 7. Re-create runtime against same SQLite DB and verify all 3 scopes' applied pins/policies survive.
    cancel.cancel();
    let _ = srv.await;
    drop(mcp);
    rt.shutdown(Duration::from_secs(5)).await;
    drop(rt);

    let rt2 = MonarrRuntime::build(cfg).await.expect("rebuild runtime");
    let qps_after =
        monarr_scoring::list_canonical_quality_profiles(&rt2.db, Some(MediaKind::Movie))
            .await
            .unwrap();
    for expected_name in ["uhd-remux", "Builtin HTTP Movies", "Configarr Runtime 4K"] {
        assert!(
            qps_after.iter().any(|p| p.profile.name == expected_name),
            "missing profile {expected_name} after restart"
        );
    }
    let tv_qps_after =
        monarr_scoring::list_canonical_quality_profiles(&rt2.db, Some(MediaKind::Tv))
            .await
            .unwrap();
    assert!(
        tv_qps_after
            .iter()
            .any(|p| p.profile.name == "hd-bluray-web"),
        "missing profile hd-bluray-web after restart"
    );
    let cfs_after = monarr_scoring::list_canonical_custom_formats(&rt2.db, Some(MediaKind::Movie))
        .await
        .unwrap();
    assert!(cfs_after.iter().any(|c| c.name == "Runtime HDR"));
    assert!(rt2
        .db
        .get_naming_config(MediaKind::Movie)
        .await
        .unwrap()
        .is_some());
    assert!(!rt2
        .db
        .list_quality_definitions(MediaKind::Movie)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        rt2.db.get_kv("policy_profile:movie:custom").await.unwrap(),
        Some(json!({ "override": 1 }))
    );

    // Note: p4 previewed trash-uhd-remux after t3 apply so its pin reflects p4 unapplied while t3 applied history persists;
    // verify applied pins for the remaining three scopes and revision history for all four scopes.
    for (scope, exp_review_id, exp_prev_rev) in [
        (
            "bundle:trash-hd-bluray-web",
            m1["review_id"].as_str().unwrap(),
            m1["local_preview_revision"].as_str().unwrap(),
        ),
        (
            &format!("config:{cfg_id}"),
            c2["review_id"].as_str().unwrap(),
            c2["local_preview_revision"].as_str().unwrap(),
        ),
        (
            "bundle:configarr:movie:runtime-inst",
            p2["review_id"].as_str().unwrap(),
            p2["local_preview_revision"].as_str().unwrap(),
        ),
    ] {
        let pin = rt2
            .db
            .get_policy_sync_pin(scope)
            .await
            .unwrap()
            .expect("applied pin exists after restart");
        assert!(pin["applied_revision"].is_string(), "{scope}");
        assert_eq!(
            pin["local_preview_revision"],
            json!(exp_prev_rev),
            "{scope}"
        );
        assert_eq!(
            pin["snapshot_json"]["review_id"],
            json!(exp_review_id),
            "{scope}"
        );
        assert!(!rt2
            .db
            .list_policy_revision_history(scope, 10)
            .await
            .unwrap()
            .is_empty());
    }
    let uhd_pin = rt2
        .db
        .get_policy_sync_pin("bundle:trash-uhd-remux")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(uhd_pin["snapshot_json"]["review_id"], p5["review_id"]);
    assert!(!rt2
        .db
        .list_policy_revision_history("bundle:trash-uhd-remux", 10)
        .await
        .unwrap()
        .is_empty());

    rt2.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn f015_indexer_upsert_and_test_block_monarr_own_web_listener_port() {
    let tmp = TempDirGuard::new("monarr-f015-ssrf");
    let rt = build_test_runtime(&tmp.0).await;
    rt.config.write().await.web.bind_addr = "127.0.0.1:49284".into();

    for bad_url in [
        "http://127.0.0.1:49284/healthz",
        "http://localhost:49284/healthz",
        "http://[::1]:49284/healthz",
        "http://0.0.0.0:49284/healthz",
    ] {
        let err = rt
            .upsert_native_indexer(json!({
                "id": "ssrf-self",
                "name": "Self",
                "kind": "torznab",
                "url": bad_url
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected Policy error for {bad_url}, got {err:?}"
        );
    }

    // Distinct loopback port (e.g., local Torznab mock) remains permitted.
    let ok = rt
        .upsert_native_indexer(json!({
            "id": "local-mock",
            "name": "Local Mock",
            "kind": "torznab",
            "url": "http://127.0.0.1:18802/api"
        }))
        .await;
    assert!(
        ok.is_ok(),
        "separate loopback port must remain allowed: {ok:?}"
    );

    // Pre-existing DB row targeting self web port is also blocked on /test.
    let mut row = rt
        .db
        .get_native_indexer("local-mock")
        .await
        .unwrap()
        .unwrap();
    row.url = "http://127.0.0.1:49284/healthz".into();
    rt.db.upsert_native_indexer(&row).await.unwrap();
    let test_err = rt.test_indexer("local-mock").await.unwrap_err();
    assert!(
        matches!(test_err, MonarrError::Policy(_)),
        "expected Policy error on test_indexer self port, got {test_err:?}"
    );
    assert!(matches!(
        rt.test_indexer_for_settings("local-mock").await,
        Err(MonarrError::Policy(_))
    ));

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn wire_btn_secret_preserves_native_db_rate_settings_and_upgrades_legacy_2_2_once() {
    let tmp = TempDirGuard::new("monarr-btn-defaults");
    let rt = build_test_runtime(&tmp.0).await;

    // 1. Vault-only wire_btn_secret uses rpm=12, burst=10, max_queries_per_hour=150.
    rt.secrets_set(
        "btn.api_key",
        json!({ "value": "btn-vault-only-key-012345", "verify": false }),
    )
    .await
    .expect("set btn key");
    let status = rt
        .indexers
        .list_status()
        .await
        .into_iter()
        .find(|s| s.id == "btn-rpc")
        .expect("btn-rpc registered");
    assert_eq!(status.requests_per_minute, 12);
    assert_eq!(status.burst, 10);
    assert_eq!(status.max_queries_per_hour, Some(150));

    // 2. Customized DB native_indexers row survives wire_btn_secret() & secrets_set()
    //    while preserving Arc::ptr_eq between IndexerHub and MonarrRuntime.
    let now = chrono::Utc::now();
    let custom_row = monarr_db::NativeIndexerRow {
        id: "btn-rpc".into(),
        name: "BroadcastheNet (Custom)".into(),
        preset_id: Some("btn".into()),
        kind: "btn_json_rpc".into(),
        url: "https://api.broadcasthe.net/".into(),
        enabled: true,
        priority: 3,
        categories: vec![5000],
        requests_per_minute: 20,
        burst: 8,
        max_queries_per_hour: Some(140),
        interactive_reserve: Some(25),
        hunt_enabled: true,
        privacy: "private".into(),
        api_key_slot: Some("btn.api_key".into()),
        api_user_slot: None,
        passkey_slot: None,
        cookie_slot: None,
        extra_params: Default::default(),
        created_at: now,
        updated_at: now,
        seed_ratio: None,
        seed_time_mins: None,
        flaresolverr_enabled: false,
    };
    rt.db.upsert_native_indexer(&custom_row).await.unwrap();
    rt.load_native_indexers_from_db().await.unwrap();
    rt.wire_btn_secret().await.unwrap();
    let after_wire = rt
        .indexers
        .list_status()
        .await
        .into_iter()
        .find(|s| s.id == "btn-rpc")
        .expect("btn-rpc after wire");
    assert_eq!(after_wire.requests_per_minute, 20);
    assert_eq!(after_wire.burst, 8);
    assert_eq!(after_wire.max_queries_per_hour, Some(140));
    assert_eq!(after_wire.interactive_reserve, Some(25));

    rt.secrets_set(
        "btn.api_key",
        json!({ "value": "btn-rotated-key-0123456789", "verify": false }),
    )
    .await
    .expect("rotate btn key");
    let after_rotate = rt
        .indexers
        .list_status()
        .await
        .into_iter()
        .find(|s| s.id == "btn-rpc")
        .expect("btn-rpc after rotate");
    assert_eq!(after_rotate.requests_per_minute, 20);
    assert_eq!(after_rotate.burst, 8);
    let hub_btn = rt.indexers.btn_rpc_client().expect("hub btn client");
    let rt_btn = rt.btn_rpc.read().await.clone().expect("runtime btn client");
    assert!(
        Arc::ptr_eq(&hub_btn, &rt_btn),
        "secrets_set must keep single shared BtnJsonRpcClient instance"
    );

    // 3. One-time upgrade transforms legacy untouched (2, 2) -> (12, 10), and a subsequent
    //    explicit user choice of (2, 2) is NOT overwritten once the marker is set.
    rt.db
        .delete_kv("migration.btn_rate_defaults.v1")
        .await
        .unwrap();
    let mut legacy = custom_row.clone();
    legacy.requests_per_minute = 2;
    legacy.burst = 2;
    rt.db.upsert_native_indexer(&legacy).await.unwrap();
    rt.load_native_indexers_from_db().await.unwrap();
    let upgraded = rt.db.get_native_indexer("btn-rpc").await.unwrap().unwrap();
    assert_eq!(upgraded.requests_per_minute, 12);
    assert_eq!(upgraded.burst, 10);

    // Now user explicitly sets (2, 2) again; marker prevents overwrite.
    let mut user_chosen = upgraded;
    user_chosen.requests_per_minute = 2;
    user_chosen.burst = 2;
    rt.db.upsert_native_indexer(&user_chosen).await.unwrap();
    rt.load_native_indexers_from_db().await.unwrap();
    let preserved = rt.db.get_native_indexer("btn-rpc").await.unwrap().unwrap();
    assert_eq!(preserved.requests_per_minute, 2);
    assert_eq!(preserved.burst, 2);

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[cfg(all(feature = "swarm", feature = "bt-external"))]
#[tokio::test]
async fn swarm_only_runtime_routes_transfers_without_bt_external_or_monarr_db_writes() {
    use monarr_core::{
        AddTransferRequest, DeletePolicy, TransferAction, TransferBackendKind, TransferSource,
    };
    use monarr_kernel::ControlPlane as _;

    let tmp = TempDirGuard::new("monarr-swarm-only-transfers");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.modules.swarm = true;
    cfg.modules.bt_external = false;
    cfg.modules.usenet = false;
    cfg.modules.crossseed = false;
    cfg.modules.guardian = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    let rt = MonarrRuntime::build(cfg)
        .await
        .expect("build swarm-only runtime");

    // 1. Standalone Mycelium node lists transfers cleanly without bt-external.
    let initial = rt
        .list_transfers()
        .await
        .expect("list_transfers must succeed on swarm-only node");
    assert!(initial.is_empty());

    // 2. Build a real private Hybrid MONARR-SWARM torrent and add it paused via ControlPlane.
    let src_dir = tmp.0.join("src");
    std::fs::create_dir_all(&src_dir).unwrap();
    let sample_path = src_dir.join("swarm-only-test.mkv");
    std::fs::write(&sample_path, vec![0x42u8; 64 * 1024]).unwrap();
    let built = monarr_maker::build_swarm_torrent(
        sample_path,
        "0123456789abcdef",
        "Monarr-Swarm/1.0".to_string(),
    )
    .expect("build swarm torrent");
    let mut req = AddTransferRequest::from_source(TransferSource::TorrentBytes(built.bytes));
    req.paused = true;
    let added = rt
        .add_transfer(req)
        .await
        .expect("swarm torrent add must route directly to MonarrSwarmBackend");
    assert_eq!(added.backend, TransferBackendKind::MonarrSwarm);
    assert_eq!(added.instance_id, "monarr_swarm");
    assert!(added.is_private);

    // Must never write private Swarm info-hashes into monarr.db::torrent_attempts.
    assert!(
        rt.db
            .torrent_attempt(&added.info_hash)
            .await
            .unwrap()
            .is_none(),
        "MonarrSwarm add must never record rows in monarr.db::torrent_attempts"
    );

    let listed = rt.list_transfers().await.expect("list_transfers after add");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].info_hash, added.info_hash);

    let inspected = rt
        .inspect_transfer(&added.info_hash)
        .await
        .expect("inspect_transfer on swarm-only node");
    assert_eq!(inspected["info"]["info_hash"], added.info_hash);

    // 3. control_transfer finds MonarrSwarm via legacy_write_backend without 404/503.
    rt.control_transfer(
        &added.info_hash,
        TransferAction::Pause,
        DeletePolicy::SafeHardlink,
    )
    .await
    .expect("pause on MonarrSwarm transfer must succeed");

    // 4. Non-Swarm torrent add still fails closed with BtExternal disabled or Policy error.
    let mut bad_req = AddTransferRequest::from_source(TransferSource::Magnet(
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=https://landof.tv/announce"
            .to_string(),
    ));
    bad_req.paused = true;
    let bad_err = rt
        .add_transfer(bad_req)
        .await
        .expect_err("strict external tracker must fail closed on swarm-only node");
    assert!(
        matches!(
            bad_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal) | MonarrError::Policy(_)
        ),
        "unexpected error for non-swarm torrent: {bad_err:?}"
    );
    assert_eq!(rt.list_transfers().await.unwrap().len(), 1);

    // 5. FIX-008: inspect_transfer exposes metainfo name, hashes, and piece counts.
    assert_eq!(added.name, "swarm-only-test.mkv");
    assert_eq!(inspected["infohash_v1"], added.info_hash);
    assert_eq!(
        inspected["info_hash_v2"].as_str(),
        added.info_hash_v2.as_deref()
    );
    assert!(inspected["piece_size"].as_u64().unwrap_or(0) > 0);
    assert!(inspected["pieces_num"].as_u64().unwrap_or(0) > 0);

    // 6. FIX-002: standalone Mycelium TorrentOnly removal succeeds via 2-phase review
    //    without bt-external or guardian, rejecting DeleteData and leaving 0 monarr.db rows.
    let deny_data = rt
        .transfer_batch_control(serde_json::json!({
            "hashes": [added.info_hash],
            "action": { "action": "remove", "delete_policy": "force_delete" },
            "dry_run": true,
            "principal": "admin-test",
        }))
        .await
        .expect_err("non-torrent_only delete policy must be refused for MonarrSwarm");
    assert!(matches!(deny_data, MonarrError::Policy(_)), "{deny_data:?}");

    let preview = rt
        .transfer_batch_control(serde_json::json!({
            "hashes": [added.info_hash],
            "action": { "action": "remove", "delete_policy": "torrent_only" },
            "dry_run": true,
            "principal": "admin-test",
        }))
        .await
        .expect("swarm-only dry-run remove must succeed");
    assert_eq!(preview["ok"], true);
    assert_eq!(preview["dry_run"], true);
    let rd = preview["review_digest"].as_str().expect("review_digest");
    let pd = preview["policy_digest"].as_str().expect("policy_digest");

    let applied = rt
        .transfer_batch_control(serde_json::json!({
            "hashes": [added.info_hash],
            "action": { "action": "remove", "delete_policy": "torrent_only" },
            "dry_run": false,
            "principal": "admin-test",
            "review_digest": rd,
            "policy_digest": pd,
        }))
        .await
        .expect("swarm-only confirmed remove must succeed");
    assert_eq!(applied["ok"], true);
    assert_eq!(applied["dry_run"], false);
    assert_eq!(
        applied["target_results"][0]["detach_outcome"],
        "detached_confirmed"
    );
    assert!(rt.list_transfers().await.unwrap().is_empty());
    assert!(rt
        .db
        .torrent_attempt(&added.info_hash)
        .await
        .unwrap()
        .is_none());

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}
