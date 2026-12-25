use super::*;
use crate::McpCallerPolicy;
use async_trait::async_trait;
use monarr_core::{ModuleDescriptor, ModuleId, ModuleState};
use monarr_kernel::ControlPlane;
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};

#[test]
fn advertised_qbit_patch_accepts_every_safe_key_together() {
    let schema = patch_schema();
    let mut sample = json!({});
    for &key in QBIT_MCP_WRITABLE_PREF_ALLOWLIST {
        let field = &schema["properties"][key];
        sample[key] = match field["type"].as_str().unwrap() {
            _ if !field["const"].is_null() => field["const"].clone(),
            "boolean" => json!(false),
            "integer" => json!(1),
            "number" => json!(0.5),
            "string" if field["enum"].is_array() => field["enum"][0].clone(),
            "string" => json!("/tmp/example"),
            unexpected => panic!("unexpected schema type {unexpected}"),
        };
    }
    let validated = validate_mcp_qbit_preferences_json(&sample).unwrap();
    assert_eq!(json!(validated), sample);
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(
        schema["properties"].as_object().unwrap().len(),
        QBIT_MCP_WRITABLE_PREF_ALLOWLIST.len()
    );
    for &forbidden in monarr_core::QBIT_MCP_FORBIDDEN_PREF_KEYS {
        assert!(
            schema["properties"].get(forbidden).is_none(),
            "MCP patch_schema must omit forbidden key '{forbidden}'"
        );
        assert!(
            validate_mcp_qbit_preferences_json(&json!({ forbidden: "" })).is_err(),
            "MCP validator must reject forbidden key '{forbidden}'"
        );
    }
}

#[derive(Default)]
struct Backend {
    speed: AtomicUsize,
    writes: AtomicUsize,
    category_limits: std::sync::atomic::AtomicBool,
    added: std::sync::Mutex<Vec<monarr_core::AddTransferRequest>>,
}

#[async_trait]
impl ControlPlane for Backend {
    async fn status_json(&self) -> Result<Value> {
        unreachable!()
    }
    async fn get_redacted_config(&self) -> Result<Value> {
        unreachable!()
    }
    async fn patch_config(&self, _: Value) -> Result<Value> {
        unreachable!()
    }
    async fn toggle_module(&self, _: ModuleId, _: bool) -> Result<ModuleDescriptor> {
        unreachable!()
    }
    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        vec![ModuleDescriptor {
            id: ModuleId::BtExternal,
            display_name: "qBittorrent".into(),
            description: String::new(),
            compiled: true,
            enabled: true,
            state: ModuleState::Running,
            last_error: None,
        }]
    }
    async fn add_transfer(
        &self,
        req: monarr_core::AddTransferRequest,
    ) -> Result<monarr_core::TransferInfo> {
        self.added.lock().unwrap().push(req);
        Ok(monarr_core::TransferInfo::default())
    }
    async fn qbit_instances_list(&self) -> Result<Value> {
        let supported = self.category_limits.load(SeqCst);
        Ok(json!({"instances":[
            {"instance_id":"other","capabilities":{"supports_category_share_limits":!supported}},
            {"instance_id":"TestBox","capabilities":{"supports_category_share_limits":supported}},
        ]}))
    }
    async fn bt_upsert_category_with_options(
        &self,
        _: Option<&str>,
        _: &str,
        opts: monarr_core::QbitCategoryOptions,
    ) -> Result<Value> {
        self.writes.fetch_add(1, SeqCst);
        Ok(json!({"options":opts}))
    }
    async fn add_transfer_with_options(
        &self,
        req: monarr_core::AddTransferRequest,
        opts: monarr_core::QbitAddOptions,
    ) -> Result<monarr_core::TransferInfo> {
        assert!(matches!(req.source, monarr_core::TransferSource::Magnet(_)));
        assert_eq!(req.instance_id.as_deref(), Some("testbox"));
        assert_eq!(opts.forced, Some(false));
        assert_eq!(opts.share_limits_mode.as_deref(), Some("MatchAll"));
        assert_eq!(opts.downloader.as_deref(), Some("manual"));
        self.writes.fetch_add(1, SeqCst);
        Ok(monarr_core::TransferInfo::default())
    }
    async fn qbit_instance_preferences_get(&self, _: &str) -> Result<Value> {
        Ok(json!({"banned_ips":"", "dht":false, "web_ui_password":"never-return"}))
    }
    async fn qbit_instance_test(&self, req: Value) -> Result<Value> {
        assert_eq!(req, json!({"instance_id":"testbox"}));
        Ok(json!({"authenticated":true,"error":"never-return","api_key":"never-return"}))
    }
    async fn qbit_instance_network_interfaces(&self, _: &str) -> Result<Value> {
        Ok(json!({"interfaces":[{"id":"wg0"}]}))
    }
    async fn qbit_free_space_at_path(&self, _: &str, path: &str) -> Result<Value> {
        assert_eq!(path, "/downloads");
        Ok(json!({"free_bytes":123}))
    }
    async fn transfer_global_limits_for_instance(
        &self,
        id: Option<&str>,
        update: Option<Value>,
    ) -> Result<Value> {
        assert_eq!(id, Some("testbox"));
        if let Some(v) = update {
            assert_eq!(v, json!({"download_limit_bps":42}));
            self.writes.fetch_add(1, SeqCst);
        }
        Ok(json!({"download_limit_bps":self.speed.load(SeqCst)}))
    }
    async fn transfer_routing_status(&self) -> Result<Value> {
        Ok(json!({"revision":self.speed.load(SeqCst)}))
    }
    async fn update_transfer_route(&self, v: Value) -> Result<Value> {
        assert_eq!(v, json!({"default_backend":"transmission"}));
        self.writes.fetch_add(1, SeqCst);
        Ok(json!({"ok":true}))
    }
    async fn qbit_speed_limits_v2(&self, _: &str, update: Option<Value>) -> Result<Value> {
        if let Some(v) = update {
            assert_eq!(v["expected_current"]["dl_limit"], self.speed.load(SeqCst));
            self.writes.fetch_add(1, SeqCst);
            self.speed
                .store(v["dl_limit"].as_u64().unwrap() as usize, SeqCst);
        }
        Ok(
            json!({"dl_limit":self.speed.load(SeqCst),"up_limit":0,"alt_dl_limit":0,"alt_up_limit":0}),
        )
    }
    async fn qbit_rotate_api_key(&self, _: &str) -> Result<Value> {
        self.writes.fetch_add(1, SeqCst);
        Ok(json!({"ok":true,"rotated":true,"vault_key":"never-return","raw_key":"never-return"}))
    }
}

async fn call(
    m: &McpServer,
    tool: &str,
    mut args: Value,
    policy: Option<&McpCallerPolicy>,
    error: bool,
) -> Value {
    args["instance_id"] = json!("testbox");
    let reply = m
        .handle_jsonrpc_with_policy(
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":tool,"arguments":args}}),
            policy,
        )
        .await
        .unwrap();
    assert!(!reply.to_string().contains("never-return"));
    assert_eq!(reply["result"]["isError"], error, "{reply}");
    reply["result"]["structuredContent"].clone()
}

#[tokio::test]
async fn transfer_settings_require_fresh_reviews_and_never_forward_confirmation_fields() {
    let backend = Arc::new(Backend::default());
    let mut m = McpServer::new(backend.clone());
    m.cfg.read_only = false;
    for (name, mut args) in [
        (
            "monarr_transfer_limits",
            json!({"instance_id":"testbox","download_limit_bps":42}),
        ),
        (
            "monarr_transfer_route",
            json!({"default_backend":"transmission"}),
        ),
    ] {
        let request = |input: &Value| json!({"id":1,"jsonrpc":"2.0","method":"tools/call","params":{"name":name,"arguments":input}});
        let start = backend.writes.load(SeqCst);
        let preview = m.handle_jsonrpc(request(&args)).await.unwrap();
        assert_eq!(
            preview["result"]["structuredContent"]["dry_run"], true,
            "{preview}"
        );
        args["dry_run"] = json!(false);
        let ticket = m.handle_jsonrpc(request(&args)).await.unwrap();
        args["confirm_token"] = ticket["result"]["structuredContent"]["confirm_token"].clone();
        assert!(args["confirm_token"].is_string(), "{ticket}");
        backend.speed.fetch_add(1, SeqCst);
        let stale = m.handle_jsonrpc(request(&args)).await.unwrap();
        assert_eq!(stale["result"]["isError"], true, "{stale}");
        assert_eq!(backend.writes.load(SeqCst), start);
        args.as_object_mut().unwrap().remove("confirm_token");
        let ticket = m.handle_jsonrpc(request(&args)).await.unwrap();
        args["confirm_token"] = ticket["result"]["structuredContent"]["confirm_token"].clone();
        let applied = m.handle_jsonrpc(request(&args)).await.unwrap();
        assert_eq!(applied["result"]["isError"], false, "{applied}");
        assert_eq!(backend.writes.load(SeqCst), start + 1);
        assert_eq!(
            m.handle_jsonrpc(request(&args)).await.unwrap()["result"]["isError"],
            true
        );
    }
}

#[tokio::test]
async fn qbit_instance_discovery_is_scoped_and_does_not_proxy_urls_or_secrets() {
    let m = McpServer::new(Arc::new(Backend::default()));
    let prefs = call(
        &m,
        "monarr_qbit_preferences_get",
        json!({"include_schema":true}),
        None,
        false,
    )
    .await;
    assert_eq!(prefs["available_keys"], json!(["dht", "banned_IPs"]));
    assert!(
        prefs["patch_schema"]["properties"].get("dht").is_none(),
        "dht must be read-only in MCP patch_schema"
    );
    assert_eq!(
        prefs["patch_schema"]["properties"]["banned_IPs"]["type"],
        "string"
    );
    assert_eq!(prefs["banned_ips"], prefs["banned_IPs"]);
    assert!(prefs.get("web_ui_password").is_none());
    const T: &str = "monarr_qbit_instance";
    for args in [
        json!({"action":"test","url":"https://example.invalid"}),
        json!({"action":"test","password":"x"}),
        json!({"action":"free_space","path":"../private"}),
    ] {
        call(&m, T, args, None, true).await;
    }
    assert_eq!(
        call(&m, T, json!({"action":"test"}), None, false).await["authenticated"],
        true
    );
    assert_eq!(
        call(&m, T, json!({"action":"network_interfaces"}), None, false).await["interfaces"][0]
            ["id"],
        "wg0"
    );
    assert_eq!(
        call(
            &m,
            T,
            json!({"action":"free_space","path":"/downloads"}),
            None,
            false
        )
        .await["free_bytes"],
        123
    );
}

#[tokio::test]
async fn qbit_speed_changes_require_current_review_and_rotation_requires_operator() {
    const SPEED: &str = "monarr_qbit_speed_limits";
    const ROTATE: &str = "monarr_qbit_rotate_api_key";
    let ctrl = Arc::new(Backend::default());
    let m = McpServer::new(ctrl.clone());
    let mut p = McpCallerPolicy {
        allowed_tools: vec!["*".into()],
        ..Default::default()
    };
    let mut args = json!({"limits":{"dl_limit":500,"up_limit":0,"alt_dl_limit":0,"alt_up_limit":0},"dry_run":false});
    assert_eq!(
        call(&m, SPEED, json!({}), Some(&p), false).await["dl_limit"],
        0
    );
    call(&m, SPEED, args.clone(), Some(&p), true).await;
    p.allow_destructive = true;
    p.allowed_download_roots.push("/downloads".into());
    call(&m, SPEED, args.clone(), Some(&p), true).await;
    p.allowed_download_roots.clear();
    call(&m, ROTATE, json!({"dry_run":false}), Some(&p), true).await;
    for invalid in [
        json!({"limits":{"dl_limit":1}}),
        json!({"dry_run":"false"}),
        json!({"limits":{"dl_limit":-1,"up_limit":0,"alt_dl_limit":0,"alt_up_limit":0}}),
    ] {
        call(&m, SPEED, invalid, None, true).await;
    }
    let preview = call(&m, SPEED, args.clone(), None, false).await;
    ctrl.speed.store(100, SeqCst);
    let mut stale = args.clone();
    stale["confirm_token"] = preview["confirm_token"].clone();
    call(&m, SPEED, stale, None, true).await;
    assert_eq!(ctrl.writes.load(SeqCst), 0);
    args["confirm_token"] =
        call(&m, SPEED, args.clone(), None, false).await["confirm_token"].clone();
    assert_eq!(
        call(&m, SPEED, args, None, false).await["limits"]["dl_limit"],
        500
    );
    assert_eq!(
        call(&m, ROTATE, json!({}), None, false).await["dry_run"],
        true
    );
    assert_eq!(ctrl.writes.load(SeqCst), 1);
    let preview = call(&m, ROTATE, json!({"dry_run":false}), None, false).await;
    let arg = json!({"dry_run":false,"confirm_token":preview["confirm_token"]});
    assert_eq!(
        call(&m, ROTATE, arg.clone(), None, false).await["rotated"],
        true
    );
    call(&m, ROTATE, arg, None, true).await;
    assert_eq!(ctrl.writes.load(SeqCst), 2);
}

#[tokio::test]
async fn qbit_add_options_require_exact_confirmed_torrent_and_permission() {
    const ADD: &str = "monarr_transfer_add";
    let ctrl = Arc::new(Backend::default());
    let m = McpServer::new(ctrl.clone());
    let p = McpCallerPolicy {
        allowed_tools: vec![ADD.into()],
        ..Default::default()
    };
    let mut args = json!({"magnet":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567","share_limits_mode":"MatchAll","forced":false,"downloader":"manual"});
    let blocked = call(&m, ADD, args.clone(), Some(&p), true).await;
    assert_eq!(blocked["code"], "CAPABILITY_DESTRUCTIVE_DENIED");
    for bad in [
        json!({"nzb_base64":"YWJj","forced":true}),
        json!({"magnet":"test","share_limits_mode":"unsupported"}),
        json!({"magnet":"test","forced":1}),
        json!({"magnet":"test","downloader":" "}),
    ] {
        call(&m, ADD, bad, None, true).await;
    }
    let preview = call(&m, ADD, args.clone(), None, false).await;
    assert_eq!(preview["preview"]["options"]["forced"], false);
    assert!(!preview.to_string().contains("magnet:"));
    args["confirm_token"] = preview["confirm_token"].clone();
    let mut altered = args.clone();
    altered["forced"] = json!(true);
    call(&m, ADD, altered, None, true).await;
    call(
        &m,
        ADD,
        json!({"magnet":"test","confirm_token":args["confirm_token"]}),
        None,
        true,
    )
    .await;
    assert_eq!(ctrl.writes.load(SeqCst), 0);
    call(&m, ADD, args.clone(), None, false).await;
    call(&m, ADD, args, None, true).await;
    assert_eq!(ctrl.writes.load(SeqCst), 1);
}

#[tokio::test]
async fn transfer_add_passes_on_the_limits_it_advertises() {
    const ADD: &str = "monarr_transfer_add";
    let ctrl = Arc::new(Backend::default());
    let m = McpServer::new(ctrl.clone());
    let args = json!({
        "magnet":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
        "ratio_limit":1.5, "seeding_time_limit_mins":60, "inactive_seeding_time_limit_mins":-1,
        "download_limit_bps":1000, "upload_limit_bps":2000
    });
    call(&m, ADD, args, None, false).await;
    {
        let added = ctrl.added.lock().unwrap();
        assert_eq!(added[0].ratio_limit, Some(1.5));
        assert_eq!(added[0].seeding_time_limit_mins, Some(60));
        assert_eq!(added[0].inactive_seeding_time_limit_mins, Some(-1));
        assert_eq!(added[0].dl_limit_bps, Some(1000));
        assert_eq!(added[0].up_limit_bps, Some(2000));
    }
    for bad in [
        json!({"magnet":"test","ratio_limit":"1.5"}),
        json!({"magnet":"test","ratio_limit":-0.5}),
        json!({"magnet":"test","seeding_time_limit_mins":1.5}),
        json!({"magnet":"test","inactive_seeding_time_limit_mins":-3}),
        json!({"magnet":"test","download_limit_bps":-1}),
        json!({"nzb_base64":"YWJj","upload_limit_bps":1}),
    ] {
        call(&m, ADD, bad, None, true).await;
    }
    assert_eq!(ctrl.added.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn category_upsert_refuses_limits_that_would_not_be_applied() {
    const CATEGORIES: &str = "monarr_qbit_categories";
    let ctrl = Arc::new(Backend::default());
    let m = McpServer::new(ctrl.clone());
    let limits =
        json!({"action":"upsert","name":"tv","ratio_limit":2,"seeding_time_limit_mins":60});
    let refused = call(&m, CATEGORIES, limits.clone(), None, true).await;
    assert_eq!(refused["code"], "POLICY_BLOCKED");
    ctrl.category_limits.store(true, SeqCst);
    for bad in [
        json!({"action":"upsert","name":"tv","download_limit_bps":1000}),
        json!({"action":"upsert","name":"tv","upload_limit_bps":1000}),
        json!({"action":"upsert","name":"tv","ratio_limit":"2"}),
        json!({"action":"upsert","name":"tv","seeding_time_limit":"60"}),
    ] {
        call(&m, CATEGORIES, bad, None, true).await;
    }
    assert_eq!(ctrl.writes.load(SeqCst), 0);
    let preview = call(&m, CATEGORIES, limits.clone(), None, false).await;
    assert_eq!(preview["confirmation_required"], true);
    assert_eq!(ctrl.writes.load(SeqCst), 0);
    let mut confirmed = limits;
    confirmed["confirm_token"] = preview["confirm_token"].clone();
    let saved = call(&m, CATEGORIES, confirmed, None, false).await;
    assert_eq!(saved["options"]["ratio_limit"], 2.0);
    assert_eq!(saved["options"]["seeding_time_limit"], 60);
}
