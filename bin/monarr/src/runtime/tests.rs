use super::*;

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

    cancel.cancel();
    let _ = srv.await;
    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
}

#[tokio::test]
async fn onboarding_status_reports_full_stack_readiness() {
    let tmp = TempDirGuard::new("monarr-onboard");
    let rt = build_test_runtime(&tmp.0).await;

    let initial = rt.onboarding_status().await.expect("onboarding_status");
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
            "root_path": "/tmp/movies"
        }))
        .await
        .expect("adding movie must respect allow_movie_mutations_in_shadow");
    assert_eq!(movie_item.kind, MediaKind::Movie);

    let err_tv = rt
        .add_library_item(json!({
            "kind": "tv",
            "title": "Locked Series",
            "monitored": true,
            "root_path": "/tmp/tv"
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

    let qbit = disc["apps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "qbittorrent")
        .expect("qbittorrent app entry");
    assert_eq!(qbit["configured"], true);
    assert_eq!(qbit["reachable"], true);
    assert_eq!(qbit["port"], addr.port());
    assert_eq!(qbit["version"], "v5.2.3");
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
    let rt = build_test_runtime(&tmp.0).await;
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

    // Manual upload -> blacklist -> delete lifecycle.
    let uploaded = rt
        .subtitles_download(json!({
            "action": "manual_upload",
            "media_file_id": mf_id,
            "language": "en",
            "content": "1\n00:00:01,000 --> 00:00:03,000\nHello world\n"
        }))
        .await
        .expect("manual subtitle upload");
    let track_id = uploaded["id"].as_str().unwrap().to_string();
    assert!(std::path::Path::new(uploaded["path"].as_str().unwrap()).exists());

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

    let bl = rt
        .subtitles_download(json!({
            "action": "blacklist_track",
            "track_id": track_id,
            "reason": "out of sync"
        }))
        .await
        .expect("blacklist track");
    assert_eq!(bl["reason"], json!("out of sync"));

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
        .seerr_authenticate_local(
            "__plex_pin__",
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

    // Seed a catalog item so watch_events FK constraint is satisfied.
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
            root_path: std::path::PathBuf::from("/movies"),
            status: "released".to_string(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed catalog item");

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
    assert_eq!(ModuleId::ALL.len(), 23);
    assert_eq!(modules.len(), 23);
    let _compiled_count = modules.iter().filter(|m| m.compiled).count();
    #[cfg(feature = "full")]
    assert_eq!(
        _compiled_count, 23,
        "full build must compile all 23 ModuleIds"
    );
    #[cfg(all(feature = "nas-mediacenter", not(feature = "full")))]
    assert_eq!(
        _compiled_count, 17,
        "nas-mediacenter build must compile exactly 17 ModuleIds"
    );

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

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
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

    struct SafeHlMockBackend {
        transfers: tokio::sync::Mutex<Vec<TransferInfo>>,
        removed_policies: tokio::sync::Mutex<Vec<(String, DeletePolicy)>>,
    }
    #[async_trait]
    impl TransferBackend for SafeHlMockBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "safe_hl_mock_qbit"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().await.clone())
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
    assert!(unshared_file.exists());
    assert!(shared_file.exists());

    // Live control_transfer(Remove, SafeHardlink) removes torrent with TorrentOnly (deleteFiles=false),
    // preserves nlink==2 file, and unlinks verified nlink==1 file!
    rt.control_transfer(hash, TransferAction::Remove, DeletePolicy::SafeHardlink)
        .await
        .expect("safe_hardlink control_transfer");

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

    let _ = rt.shutdown(std::time::Duration::from_secs(5)).await;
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
    let rt = build_test_runtime(&tmp.0).await;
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
    let rt = build_test_runtime(&tmp.0).await;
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

    resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;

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
