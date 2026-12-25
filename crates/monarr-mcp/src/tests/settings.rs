use super::*;
use std::collections::BTreeMap;

fn request(tool: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":tool,"arguments":arguments}})
}

async fn call(mcp: &McpServer, tool: &str, args: Value) -> Value {
    mcp.handle_jsonrpc(request(tool, args)).await.unwrap()["result"].take()
}

#[tokio::test]
async fn settings_browse_unset_defaults_nested_lists_and_private_values() {
    let mut cfg = MonarrConfig::default();
    cfg.mcp.toolsets = vec!["core".into()];
    cfg.mcp.agents.push(monarr_core::config::McpAgent {
        actor_id: "private-agent".into(),
        token_sha256: "private-digest".into(),
        allowed_tools: vec!["monarr_status".into()],
    });
    cfg.apply_json_patch(&json!({
        "general":{"instance_name":"disposable"},
        "web":{"dashboard_token_sha256":"private-hash"},
        "media":{"tmdb_api_key":"private-metadata-key"},
        "indexers":[
            {"id":"one","name":"one","kind":"torznab","url":"http://127.0.0.1:9","extra_params":{"custom":"private-param"}},
            {"id":"two","name":"two","kind":"newznab","url":"http://127.0.0.1:9","proxy_url":"socks5h://user:private-proxy@proxy.example:1080"}
        ],
        "arr":{"notifications":{"channels":[{"name":"a","target":"https://example.test/private-hook"}]}}
    })).unwrap();
    let stock = MonarrConfig::default().to_redacted_json().unwrap();
    let mcp = McpServer::new(Arc::new(DummyControl::new(cfg).with_live_mcp()));
    let mut rows = BTreeMap::new();
    let mut offset = 0;
    loop {
        let r = call(
            &mcp,
            "monarr_settings",
            json!({"offset":offset,"limit":100}),
        )
        .await;
        assert_eq!(r["isError"], false, "{r}");
        assert!(!r.to_string().contains("private-"));
        let page = &r["structuredContent"];
        let sections = page["sections"].as_array().unwrap();
        assert_eq!(sections.len(), stock.as_object().unwrap().len());
        for section in stock.as_object().unwrap().keys() {
            assert!(sections.contains(&json!(section)));
        }
        for row in page["fields"].as_array().unwrap() {
            let path = row["path"].as_str().unwrap();
            assert!(row["type"].is_string() && row["change"].is_string());
            assert!(rows.insert(path.to_owned(), row.clone()).is_none());
        }
        if let Some(next) = page["next_offset"].as_u64() {
            assert_eq!(next, offset + 100);
            offset = next;
        } else {
            assert_eq!(page["total"], rows.len());
            break;
        }
    }
    assert!(rows.len() > 700);
    assert_eq!(rows["general.instance_name"]["current"], "disposable");
    assert_eq!(
        rows["general.instance_name"]["default"],
        stock["general"]["instance_name"]
    );
    assert_eq!(
        rows["indexers.kind"]["current"],
        json!(["torznab", "newznab"])
    );
    assert!(rows["indexers.kind"]["choices"]
        .as_array()
        .unwrap()
        .contains(&json!("newznab")));
    assert_eq!(
        rows["clients.qbittorrent.audit_concurrency"]["default"],
        monarr_core::config::QbittorrentConfig::default().audit_concurrency
    );
    assert_eq!(
        rows["clients.qbittorrent.audit_concurrency"]["current"],
        Value::Null
    );
    assert_eq!(rows["clients.transmission_instances.url"]["required"], true);
    assert_eq!(rows["mcp.agents.token_sha256"]["change"], "offline_grants");
    assert_eq!(
        rows["web.assistant_ollama.address"]["change"],
        "edit_file_and_restart"
    );
    assert_eq!(rows["plex.token"]["change"], "vault");
    for key in ["plex.url", "media.plex_refresh_url"] {
        assert!(rows[key]["restriction"]
            .as_str()
            .unwrap()
            .contains("offline"));
    }
    assert_eq!(
        rows["mcp.require_explicit_confirm_for_destructive"]["change"],
        "enable_only"
    );
    assert_eq!(rows["mcp.fence_untrusted_data"]["change"], "enable_only");
    for (path, change) in [
        ("storage.import_mode", "patch"),
        ("storage.staging_dir", "patch_then_restart"),
        ("arr.live_tv.max_active_channels", "patch_then_restart"),
        ("arr.live_tv.vod_auto_plex_scan", "patch"),
        ("arr.notifications.dry_run", "patch"),
        ("indexers.url", "patch_then_restart"),
        ("storage.delete_policy", "unused"),
        ("crossseed.skip_hash_check_on_verified", "unused"),
    ] {
        assert_eq!(rows[path]["change"], change, "{path}");
    }
    assert_eq!(rows["storage.delete_policy"]["patch_supported"], false);
    assert_eq!(rows["usenet.download_dir"]["patch_supported"], false);
    assert_eq!(
        rows["clients.qbittorrent.read_only"]["patch_supported"],
        true
    );
    for name in [
        "mcp.agents",
        "web.dashboard_token_sha256",
        "media.tmdb_api_key",
        "indexers.extra_params",
        "arr.notifications.channels.target",
    ] {
        assert_eq!(rows[name]["current"], "[REDACTED]");
    }
    for r in [
        call(&mcp,"monarr_config_get",json!({})).await,
        mcp.handle_jsonrpc(json!({"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"monarr://config"}})).await.unwrap(),
    ] {
        assert!(r.to_string().contains("disposable"));
        assert!(!r.to_string().contains("private-"));
    }
}

#[tokio::test]
async fn settings_reject_typos_before_confirmation_and_preserve_policy_and_binding() {
    let mut cfg = MonarrConfig::default();
    cfg.mcp.read_only = false;
    let control = Arc::new(DummyControl::new(cfg).with_live_mcp());
    let mcp = McpServer::new(control.clone());
    let patch = json!({"patch":{"general":{"instance_name":"disposable"},"media":{"tmdb_api_key":"private-first"}}});
    for bad in [
        json!({"patch":{}}),
        json!({"patch":{"clients":{"qbittorrent":{"read_ony":true}}}}),
        json!({"patch":{"clients.qbittorrent":{"read_only":true}}}),
        json!({"patch":{"clients":{"transmission_instances":[{"id":"one","urll":"https://example.test"}]}}}),
        json!({"patch":{"general":{"instance_name":"ignored","log_levle":"debug"}}}),
        json!({"patch":{"mcp":{"agents":[]}}}),
        json!({"patch":{"plex":{"history_links":[]}}}),
        json!({"patch":{"racer":{"irc_bridge":{"imap_tls":false}}}}),
        json!({"patch":{"racer":{"irc_bridge":{"require_dkim_or_spf_pass":false}}}}),
        json!({"patch":{"email":{"smtp_host":"bad.invalid"}}}),
        json!({"patch":{"guardian":{"default_delete_policy":"unknown"}}}),
        json!({"patch":{"mcp":{"read_only":"false"}}}),
        json!({"patch":{"mcp":{"read_only":true}},"dry_run":true}),
    ] {
        let r = call(&mcp, "monarr_config_patch", bad).await;
        assert_eq!(r["isError"], true, "{r}");
        assert!(r["structuredContent"]["confirm_token"].is_null());
    }
    let alias = call(&mcp,"monarr_config_patch",json!({"patch":{"modules":{"cross-seed":true},"clients":{"tracker_routes":{"tracker.example":"qbittorrent"}}}})).await;
    assert_eq!(
        alias["structuredContent"]["confirmation_required"], true,
        "{alias}"
    );
    let preview = call(&mcp, "monarr_config_patch", patch.clone()).await;
    assert!(!preview.to_string().contains("private-"));
    assert_eq!(
        preview["structuredContent"]["confirmation_required"], true,
        "{preview}"
    );
    let mut confirm = patch;
    confirm["confirm_token"] = preview["structuredContent"]["confirm_token"].clone();
    let mut tamper = confirm.clone();
    tamper["patch"]["media"]["tmdb_api_key"] = json!("private-other");
    assert_eq!(
        call(&mcp, "monarr_config_patch", tamper).await["isError"],
        true
    );
    assert_ne!(control.cfg.read().await.general.instance_name, "disposable");
    let applied = call(&mcp, "monarr_config_patch", confirm.clone()).await;
    assert_eq!(applied["isError"], false, "{applied}");
    assert!(!applied.to_string().contains("private-"));
    let current = call(
        &mcp,
        "monarr_settings",
        json!({"prefix":"general.instance_name"}),
    )
    .await;
    assert_eq!(current["structuredContent"]["total"], 1);
    assert_eq!(
        current["structuredContent"]["fields"][0]["current"],
        "disposable"
    );
    assert_eq!(
        call(&mcp, "monarr_config_patch", confirm).await["isError"],
        true
    );
    control.cfg.write().await.mcp.read_only = true;
    let locked = call(&mcp, "monarr_settings", json!({"prefix":"mcp"})).await;
    assert_eq!(locked["structuredContent"]["mutation_locked"], true);
    assert_eq!(
        call(
            &mcp,
            "monarr_config_patch",
            json!({"patch":{"mcp":{"read_only":false}}})
        )
        .await["isError"],
        true
    );
}

#[tokio::test]
async fn mail_credentials_and_rerouting_fail_before_confirmations() {
    let mcp = McpServer::new(Arc::new(DummyControl::new(MonarrConfig::default())));
    for (tool, args) in [
        ("monarr_email_configure", json!({"smtp_host":"bad.invalid"})),
        (
            "monarr_email_configure",
            json!({"notify_to":["other@example.invalid"]}),
        ),
        (
            "monarr_email_provision_muddlemail",
            json!({"address":"a@test.invalid","password":"pw_secret_value"}),
        ),
        (
            "monarr_email_provision_muddlemail",
            json!({"address":"a@test.invalid","muddlemail_url":"https://other.invalid"}),
        ),
    ] {
        let r = call(&mcp, tool, args).await;
        assert_eq!(r["isError"], true);
        assert!(r["structuredContent"]["confirm_token"].is_null());
        assert!(!r.to_string().contains("pw_secret_value"));
    }
}

#[tokio::test]
async fn settings_require_operator_even_for_wildcard_agents_or_ambient_http() {
    let mut mcp = McpServer::new(Arc::new(DummyControl::new(MonarrConfig::default())));
    let policy = McpCallerPolicy {
        allowed_tools: vec!["*".into()],
        allow_destructive: true,
        ..Default::default()
    };
    let r = mcp
        .handle_jsonrpc_with_policy(request("monarr_settings", json!({})), Some(&policy))
        .await
        .unwrap();
    assert_eq!(r["result"]["structuredContent"]["code"], "POLICY_BLOCKED");
    mcp.http_request = true;
    for (name, args) in [
        ("monarr_settings", json!({})),
        (
            "monarr_config_patch",
            json!({"patch":{"general":{"instance_name":"denied"}}}),
        ),
    ] {
        let r = call(&mcp, name, args).await;
        assert_eq!(r["structuredContent"]["code"], "POLICY_BLOCKED", "{r}");
    }
    mcp.cfg.auth_token = Some(SecretString::new("disposable-admin-token"));
    assert_eq!(
        call(&mcp, "monarr_settings", json!({"prefix":"plex"})).await["isError"],
        false
    );
}
