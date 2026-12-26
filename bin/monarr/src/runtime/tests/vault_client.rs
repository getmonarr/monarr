use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn vault_qbit_distinguishes_anonymous_access_and_tests_only_the_selected_key() {
    const SLOT: &str = "clients.qbittorrent.api_key";
    const GOOD: &str = "qbt_1234567890123456789012345678";
    const BAD: &str = "qbt_0000000000000000000000000000";

    let tmp = TempDirGuard::new("monarr-vault-client");
    let rt = build_test_runtime(&tmp.0).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    rt.config.write().await.clients.qbittorrent = Some(monarr_core::config::QbittorrentConfig {
        url: format!("http://{}", listener.local_addr().unwrap()),
        api_key: Some(SecretString::new(GOOD)),
        ..Default::default()
    });

    let server = tokio::spawn(async move {
        for (expected, allowed) in [
            (None, true),
            (None, false),
            (Some(GOOD), true),
            (None, false),
            (Some(BAD), false),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            let request = lines.next_line().await.unwrap().unwrap();
            assert!(request.starts_with("GET /api/v2/app/version "));
            let mut authorization = None;
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        authorization = Some(value.trim().to_owned());
                    }
                }
            }
            assert_eq!(authorization, expected.map(|key| format!("Bearer {key}")));
            let (status, body) = if allowed {
                ("200 OK", "v5.3.1")
            } else {
                ("403 Forbidden", BAD)
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let missing = rt
        .verify_vault_secret_live("clients.qbittorrent.unknown.api_key")
        .await
        .unwrap();
    assert_eq!(missing["ok"], false);
    let anonymous = rt.secrets_test(SLOT).await.unwrap();
    assert_eq!(anonymous["ok"], false);
    assert_eq!(anonymous["status"], "not_needed");
    let accepted = rt.secrets_test(SLOT).await.unwrap();
    assert_eq!(accepted["ok"], true);
    assert_eq!(accepted["status"], "verified");
    assert_eq!(entry(&rt, SLOT).await["status"], "verified");
    assert!(!accepted.to_string().contains(GOOD));

    // A stale, working config key must not rescue the rejected vault key.
    let (cipher, nonce) = rt.vault.seal(SLOT, BAD).unwrap();
    rt.db
        .upsert_vault_secret(SLOT, &cipher, &nonce, "test", "")
        .await
        .unwrap();
    assert_eq!(entry(&rt, SLOT).await["status"], "untested");
    let rejected = rt.secrets_test(SLOT).await.unwrap();
    assert_eq!(rejected["ok"], false);
    assert_eq!(entry(&rt, SLOT).await["status"], "attention");
    assert!(rejected["error"].is_string());
    assert!(!rejected.to_string().contains(BAD));
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

async fn entry(rt: &MonarrRuntime, key: &str) -> Value {
    let v = rt.secrets_list().await.unwrap();
    let mut items = v["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["key"] == key);
    let row = items.next().expect("listed once").clone();
    assert!(items.next().is_none());
    row
}

#[tokio::test]
async fn vault_checks_survive_reload_without_leaking_and_expire_on_rotation() {
    let tmp = TempDirGuard::new("monarr-vault-checks");
    let rt = build_test_runtime(&tmp.0).await;
    let key = "web.seerr_compat_api_key";
    let custom = "custom.private.password";
    let value = "synthetic-access-value";
    rt.secrets_set(key, json!({"value":value})).await.unwrap();
    assert_eq!(entry(&rt, key).await["status"], "untested");
    let result = rt.secrets_test(key).await.unwrap();
    assert_eq!(result["status"], "verified");
    assert!(!result.to_string().contains(value));
    let local = rt
        .secrets_set(custom, json!({"value":value,"verify":true}))
        .await
        .unwrap();
    assert_eq!(local["verify_result"]["status"], "local");
    let checks = rt.db.get_kv("vault:checks:v1").await.unwrap().unwrap();
    assert!(!checks.to_string().contains(value));
    assert!(!checks.to_string().contains("••••"));
    *rt.vault_checks.lock().await = None;
    let stored = entry(&rt, key).await;
    assert_eq!(stored["tested_at"], result["tested_at"]);
    assert_eq!(stored["status"], "verified");
    assert!(stored.get("version").is_none());
    assert_eq!(entry(&rt, custom).await["status"], "local");

    // A runtime-only change invalidates the prior comparison even before a write to the vault.
    rt.config.write().await.web.seerr_compat_api_key = Some(SecretString::new("changed"));
    assert_eq!(entry(&rt, key).await["status"], "untested");
    assert_eq!(rt.secrets_test(key).await.unwrap()["status"], "attention");
    rt.secrets_set(key, json!({"value":"rotated"}))
        .await
        .unwrap();
    let fresh = entry(&rt, key).await;
    assert_eq!(fresh["status"], "untested");
    assert!(fresh.get("tested_at").is_none());
    rt.secrets_delete(key).await.unwrap();
    assert_eq!(entry(&rt, key).await["status"], "optional");

    rt.config.write().await.general.lock_runtime_mutations = true;
    let prior = rt.db.get_kv("vault:checks:v1").await.unwrap();
    rt.secrets_test(custom).await.unwrap();
    assert_eq!(prior, rt.db.get_kv("vault:checks:v1").await.unwrap());
}

#[cfg(feature = "media-subtitles")]
#[tokio::test]
async fn vault_opensubtitles_plan_is_scoped_to_the_key_and_never_verifies_it() {
    let tmp = TempDirGuard::new("monarr-vault-os-plan");
    let rt = build_test_runtime(&tmp.0).await;
    rt.config.write().await.modules.media_subtitles = true;
    let api = "media.opensubtitles_api_key";
    let user = "media.opensubtitles_username";
    let mut label = json!({"action":"set_api_plan", "api_plan":"paid", "updated_at":null});
    assert!(rt.secrets_set(api, label.clone()).await.is_err());
    rt.secrets_set(api, json!({"value":"first-test-key"}))
        .await
        .unwrap();
    let original = entry(&rt, api).await;
    assert_eq!(original["api_plan"], "unknown");
    label["updated_at"] = original["updated_at"].clone();
    assert!(rt.secrets_set(user, label.clone()).await.is_err());
    let mut invalid = label.clone();
    invalid["api_plan"] = json!("vip");
    assert!(rt.secrets_set(api, invalid).await.is_err());
    let mut mixed = label.clone();
    mixed["value"] = json!("cannot-replace-via-label");
    assert!(rt.secrets_set(api, mixed).await.is_err());
    rt.secrets_set(api, label.clone()).await.unwrap();
    *rt.vault_checks.lock().await = None;
    let saved = entry(&rt, api).await;
    assert_eq!(saved["api_plan"], "paid");
    assert_eq!(saved["updated_at"], original["updated_at"]);
    assert_eq!(saved["status"], "untested");
    assert!(saved["consumer_vip"].is_null());
    assert!(entry(&rt, user).await["account_vip"].is_null());
    rt.config.write().await.general.lock_runtime_mutations = true;
    let mut free = label.clone();
    free["api_plan"] = json!("free");
    assert!(rt.secrets_set(api, free.clone()).await.is_err());
    rt.config.write().await.general.lock_runtime_mutations = false;
    rt.secrets_set(api, free).await.unwrap();
    assert_eq!(entry(&rt, api).await["api_plan"], "free");
    rt.secrets_set(api, json!({"value":"second-test-key"}))
        .await
        .unwrap();
    assert_eq!(entry(&rt, api).await["api_plan"], "unknown");
    assert!(rt.secrets_set(api, label).await.is_err());
}

#[cfg(feature = "media-subtitles")]
#[tokio::test]
async fn vault_subtitles_keep_key_independent_and_clear_stale_pair_failures() {
    let tmp = TempDirGuard::new("monarr-vault-subtitle-catalog");
    let rt = build_test_runtime(&tmp.0).await;
    let api = "media.opensubtitles_api_key";
    let user = "media.opensubtitles_username";
    let pass = "media.opensubtitles_password";
    rt.config.write().await.modules.media_subtitles = true;
    assert_eq!(entry(&rt, user).await["status"], "optional");
    rt.subtitles_handle_upsert_provider(&json!({"provider":"opensubtitles","enabled":true}))
        .await
        .unwrap();
    assert_eq!(entry(&rt, api).await["status"], "attention");
    rt.secrets_set(user, json!({"value":"fixture-username"}))
        .await
        .unwrap();
    assert_eq!(entry(&rt, pass).await["test_blocked"], true);
    assert_eq!(
        rt.secrets_test(user).await.unwrap()["verify_result"]["missing_credential"],
        api
    );
    rt.secrets_set(api, json!({"value":"fixture-key"}))
        .await
        .unwrap();
    let incomplete = rt.secrets_test(user).await.unwrap();
    assert_eq!(incomplete["ok"], false);
    assert_eq!(incomplete["status"], "untested");
    assert_eq!(incomplete["verify_result"]["missing_credential"], pass);
    assert!(incomplete["tested_at"].is_null());
    let saved = entry(&rt, user).await;
    assert_eq!(saved["status"], "untested");
    assert_eq!(saved["test_blocked"], true);
    assert!(saved.get("tested_at").is_none());
    assert!(!saved["status_detail"]
        .as_str()
        .unwrap()
        .contains("password"));
    assert_eq!(entry(&rt, api).await["status"], "untested");
    let missing = entry(&rt, pass).await;
    assert_eq!(missing["status"], "attention");
    assert!(missing["status_detail"]
        .as_str()
        .unwrap()
        .contains("password"));
    assert_eq!(missing["test_blocked"], false);
    rt.secrets_set(pass, json!({"value":"fixture-password"}))
        .await
        .unwrap();
    for key in [api, user, pass] {
        let row = entry(&rt, key).await;
        assert_eq!(row["service"], "OpenSubtitles");
        assert_eq!(row["test_kind"], "service");
        assert_eq!(row["status"], "untested");
        assert_ne!(row["test_blocked"], true);
        assert!(row.get("tested_at").is_none());
    }
    rt.secrets_delete(user).await.unwrap();
    assert_eq!(entry(&rt, pass).await["status"], "untested");
    assert_eq!(entry(&rt, pass).await["test_blocked"], true);
    assert_eq!(entry(&rt, user).await["status"], "attention");
    assert_eq!(
        rt.secrets_test(pass).await.unwrap()["verify_result"]["missing_credential"],
        user
    );
    rt.subtitles_handle_upsert_provider(&json!({"provider":"opensubtitles","enabled":false}))
        .await
        .unwrap();
    assert_eq!(entry(&rt, api).await["status"], "not_needed");
    assert_eq!(
        rt.secrets_list().await.unwrap()["subtitle_providers"]["opensubtitles"],
        false
    );
}

#[tokio::test]
async fn retired_prowlarr_vault_slot_is_omitted_and_never_sends_network_traffic() {
    let tmp = TempDirGuard::new("monarr-vault-retired-prowlarr");
    let rt = build_test_runtime(&tmp.0).await;

    // Clean DB must omit retired prowlarr.api_key from the catalog.
    let clean = rt.secrets_list().await.unwrap();
    assert!(
        clean["secrets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["key"] != "prowlarr.api_key"),
        "clean secrets_list must omit retired prowlarr.api_key"
    );

    // Even with an enabled legacy [[arr_sync]] Prowlarr source pointing at a loopback listener
    // and stored legacy rows, probing must return not_needed without opening any TCP connection.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let probe_url = format!("http://{}", listener.local_addr().unwrap());
    const LEGACY_SECRET: &str = "synthetic-retired-prowlarr-key";
    rt.config
        .write()
        .await
        .arr_sync
        .push(monarr_core::config::ArrSourceConfig {
            id: "legacy-prowlarr".into(),
            name: "Legacy Prowlarr".into(),
            kind: ArrAppKind::Prowlarr,
            url: probe_url,
            api_key: SecretString::new(LEGACY_SECRET),
            enabled: true,
            sync_indexers: true,
            sync_library: false,
        });
    let (cipher, nonce) = rt.vault.seal("prowlarr.api_key", LEGACY_SECRET).unwrap();
    rt.db
        .upsert_vault_secret("prowlarr.api_key", &cipher, &nonce, "Legacy Prowlarr", "")
        .await
        .unwrap();

    let listed = rt.secrets_list().await.unwrap();
    assert!(!listed.to_string().contains(LEGACY_SECRET));
    let row = entry(&rt, "prowlarr.api_key").await;
    assert_eq!(row["configured"], true);
    assert!(row["description"]
        .as_str()
        .is_some_and(|d| d.to_ascii_lowercase().contains("retired")));

    let direct = rt
        .verify_vault_secret_live("prowlarr.api_key")
        .await
        .unwrap();
    assert_eq!(direct["ok"], false);
    assert_eq!(direct["not_needed"], true);
    assert!(!direct.to_string().contains(LEGACY_SECRET));

    let direct_sync = rt
        .verify_vault_secret_live("arr_sync.prowlarr.api_key")
        .await
        .unwrap();
    assert_eq!(direct_sync["ok"], false);
    assert_eq!(direct_sync["not_needed"], true);
    assert!(!direct_sync.to_string().contains(LEGACY_SECRET));

    let tested = rt.secrets_test("prowlarr.api_key").await.unwrap();
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["status"], "not_needed");
    assert_eq!(tested["verify_result"]["not_needed"], true);
    assert!(!tested.to_string().contains(LEGACY_SECRET));

    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), listener.accept())
            .await
            .is_err(),
        "retired Prowlarr vault probe must never connect to legacy arr_sync URL"
    );

    let deleted = rt.secrets_delete("prowlarr.api_key").await.unwrap();
    assert_eq!(deleted["deleted"], true);
    let after = rt.secrets_list().await.unwrap();
    assert!(
        after["secrets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["key"] != "prowlarr.api_key"),
        "deleted legacy prowlarr.api_key must disappear from secrets_list"
    );
}

#[tokio::test]
async fn dynamic_vault_slots_have_descriptive_guidance() {
    let tmp = TempDirGuard::new("monarr-vault-dynamic-guidance");
    let rt = build_test_runtime(&tmp.0).await;

    let fixtures = [
        ("youtube.oauth.tokens.yt-primary", "synthetic-yt-oauth-tok"),
        ("livetv.source.src-test", "synthetic-livetv-cred-val"),
        ("irc.ann-1.nickserv_password", "synthetic-irc-nick-pass"),
    ];
    for (key, secret) in fixtures {
        let (cipher, nonce) = rt.vault.seal(key, secret).unwrap();
        rt.db
            .upsert_vault_secret(key, &cipher, &nonce, key, "")
            .await
            .unwrap();
    }

    let list = rt.secrets_list().await.unwrap();
    let serialized = list.to_string();
    for (key, secret) in fixtures {
        assert!(!serialized.contains(secret), "secret leaked for {key}");
        let row = entry(&rt, key).await;
        let desc = row["description"].as_str().unwrap_or("");
        let hint = row["setup_hint"].as_str().unwrap_or("");
        assert!(!desc.is_empty(), "empty description for {key}");
        assert!(!hint.is_empty(), "empty setup_hint for {key}");
        assert_ne!(desc, "Custom vault credential", "generic desc for {key}");
        assert_ne!(
            hint, "Referenced via `${secret:<key>}` or API.",
            "generic hint for {key}"
        );
        assert_ne!(desc, hint, "identical desc and hint for {key}");
    }
}
