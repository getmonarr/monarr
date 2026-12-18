use super::*;
use crate::operations::OPERATIONS;

#[tokio::test]
async fn operations_validate_each_signature_without_effects_or_claimed_identity() {
    let ctrl = Arc::new(DummyControl::new(MonarrConfig::default()));
    let server = McpServer::new(ctrl.clone());
    let entries = OPERATIONS.as_object().unwrap();
    let tools = crate::tools::all_tool_definitions();
    let routes: Vec<[String; 4]> =
        serde_json::from_str(include_str!("../../workflows.json")).unwrap();
    for [kind, target, methods, _] in routes {
        if kind == "tool" {
            assert!(
                tools
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == target),
                "{target}"
            );
        }
        for method in methods.split_whitespace() {
            assert!(!entries.contains_key(method));
        }
    }
    for (name, schema) in entries {
        let mut input = json!({});
        for field in schema["arguments"].as_array().unwrap() {
            let key = field["name"].as_str().unwrap();
            assert!(!matches!(
                key,
                "principal" | "principal_key" | "is_privileged" | "actor_user_id" | "include_adult"
            ));
            if field["required"] == false {
                continue;
            }
            input[key] = match field["type"].as_str().unwrap() {
                "bool" => json!(false),
                "u64" | "i64" | "i32" | "u32" | "usize" | "f64" | "u8" => json!(1),
                "String" | "&str" => json!("fixture"),
                "MediaKind" => json!("tv"),
                "Value"
                | "monarr_core::IndexerStatsQuery"
                | "monarr_core::IndexerHistoryQuery"
                | "monarr_core::VideoHistoryQuery" => json!({}),
                "IncidentCommand" => json!({"list":{"include_dismissed":false}}),
                "monarr_core::IndexerResource" => json!("tag"),
                "monarr_core::IndexerResourceAction" => json!("list"),
                "std::ops::Range<usize>" => json!({"start":0,"end":5}),
                "SearchQuery" => json!({"categories":[],"indexer_ids":[]}),
                "&[String]" | "Vec<String>" => json!(["fixture"]),
                "Vec<(u64,Value)>" => json!([[1, {}]]),
                "Vec<u8>" | "Vec<usize>" | "Vec<i64>" => json!([1]),
                kind => panic!("provide validation fixture for {name}.{key} of {kind}"),
            };
        }
        server
            .native_operation(name, &input, true)
            .await
            .unwrap_or_else(|e| panic!("invalid {name} signature: {e}"));
    }
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ctrl.prune_calls.load(Ordering::SeqCst), 0);
    assert!(entries.keys().all(|n| !matches!(
        n.as_str(),
        "guardian_prune"
            | "patch_config"
            | "control_transfer"
            | "delete_catalog_item"
            | "qbit_rotate_api_key"
            | "secrets_set"
            | "plex_server_settings"
    )));
}

#[tokio::test]
async fn operations_deny_ambient_calls_wildcards_and_nested_overrides() {
    let mut mcp = McpServer::new(Arc::new(DummyControl::new(MonarrConfig::default())));
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"monarr_query","arguments":{"operation":"list_buckets"}}});
    let wildcard = McpCallerPolicy {
        allowed_tools: vec!["*".into()],
        allow_destructive: true,
        ..Default::default()
    };
    let res = mcp
        .handle_jsonrpc_with_policy(req.clone(), Some(&wildcard))
        .await
        .unwrap();
    assert_eq!(res["result"]["structuredContent"]["code"], "POLICY_BLOCKED");
    for nested in [
        json!({"actor_user_id":"untrusted"}),
        json!({"includeAdult":true}),
        json!({"nested":[{"password":"test"}]}),
    ] {
        assert!(crate::operations::validate_input(&nested).is_err());
    }
    mcp.http_request = true;
    let res = mcp.handle_jsonrpc(req).await.unwrap();
    assert_eq!(res["result"]["structuredContent"]["code"], "POLICY_BLOCKED");
}

#[test]
fn operations_reject_hidden_probes_credential_rebinding_and_unreviewed_removal() {
    use crate::operations::validate_operation;
    for (name, args) in [
        (
            "upsert_native_indexer",
            json!({"req":{"preset_id":"btn","verify":true}}),
        ),
        (
            "upsert_native_indexer",
            json!({"req":{"preset_id":"btn","url":"https://example.invalid"}}),
        ),
        (
            "patch_runtime_indexer",
            json!({"patch":{"extra_params":{"pid":"secret"}}}),
        ),
        (
            "patch_runtime_indexer",
            json!({"patch":{"url":"https://example.invalid"}}),
        ),
        (
            "racer_upsert_network",
            json!({"req":{"vault_secret_key":"private"}}),
        ),
        (
            "notification_upsert_channel",
            json!({"req":{"id":"old","target":"https://example.invalid"}}),
        ),
        (
            "seerr_create_user",
            json!({"req":{"__action":"import_plex_friends"}}),
        ),
        (
            "seerr_add_issue_comment",
            json!({"req":{"user_id":"someone"}}),
        ),
        (
            "guardian_stage_orphans_reviewed",
            json!({"ids":[],"dry_run":true}),
        ),
        (
            "guardian_stage_orphans_reviewed",
            json!({"ids":["orphan"],"dry_run":false}),
        ),
        ("livetv_dvr_delete_recording", json!({"delete_file":true})),
        ("rss_prune_retention", json!({"apply":true})),
        ("guardian_purge_orphans", json!({"dry_run":false})),
        ("guardian_purge_orphans", json!({})),
        (
            "delete_media_file",
            json!({"opts":{"delete_from_disk":true}}),
        ),
        (
            "delete_media_file",
            json!({"opts":{"delete_from_disk":false,"force_delete_protected":true}}),
        ),
        (
            "detach_catalog_item_files_reviewed",
            json!({"expected_file_ids":["a","a"]}),
        ),
        (
            "onboarding_configure_irc_bridge",
            json!({"body":{"imap_host":"other.invalid"}}),
        ),
        (
            "onboarding_configure_irc_bridge",
            json!({"body":{"require_dkim_or_spf_pass":false}}),
        ),
        (
            "livetv_endpoints_preview",
            json!({"base_url":"https://other.invalid"}),
        ),
        (
            "secrets_visibility_set",
            json!({"req":{"action":"reset","id":"private"}}),
        ),
        ("secrets_delete", json!({"key":"unknown.private"})),
        (
            "subtitles_download",
            json!({"req":{"action":" Delete_Track "}}),
        ),
    ] {
        assert!(validate_operation(name, &args).is_err(), "{name}");
    }
    assert!(
        validate_operation("upsert_native_indexer", &json!({"req":{"preset_id":"btn"}})).is_ok()
    );
    assert!(validate_operation("patch_runtime_indexer", &json!({"patch":{"priority":10}})).is_ok());
    assert!(validate_operation("guardian_purge_orphans", &json!({"dry_run":true})).is_ok());
    assert!(validate_operation(
        "onboarding_configure_irc_bridge",
        &json!({"body":{"poll_interval_secs":120}})
    )
    .is_ok());
    assert!(validate_operation(
        "detach_catalog_item_files_reviewed",
        &json!({"expected_file_ids":["one","two"]})
    )
    .is_ok());
}

#[test]
fn operator_responses_omit_signed_links_history_and_delivery_credentials() {
    use crate::operations::project_output;
    let mut result = json!({"items":[{"signed_artwork_url":"private","poster":"/api/v1/artwork/1?exp=10&sig=private",
        "plex":{"matched":true,"view_count":4,"last_viewed_at":"private","signed_poster_url":"private"}}]});
    project_output("calendar_events", &mut result);
    assert_eq!(
        result,
        json!({"items":[{"poster":null,"plex":{"matched":true}}]})
    );
    let mut result = json!({"items":[{"target":"private","config_json":{"Authorization":"private"},"vault_secret_key":"private","id":"1"}]});
    project_output("notification_list_channels", &mut result);
    assert_eq!(result, json!({"items":[{"id":"1"}]}));
    let mut result = json!({"ok":true,"verify_result":{"path":"private"}});
    project_output("secrets_test", &mut result);
    assert_eq!(result, json!({"ok":true}));
    let mut result = json!({"client":{"token_hash":"private"},"hdhr_url":"private","endpoints":{"xc":"private"}});
    project_output("livetv_endpoints_preview", &mut result);
    assert!(!result.to_string().contains("private"));
    assert_eq!(result["client_found"], true);
    let mut result = json!({"ok":true,"config":{"name":"private"},"test":{"error":"private"}});
    project_output("onboarding_configure_irc_bridge", &mut result);
    assert_eq!(result, json!({"saved":true,"connection_ok":false}));
}
