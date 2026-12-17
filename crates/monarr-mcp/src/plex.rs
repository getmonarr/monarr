//! MCP operations for the configured Plex server. Tokens, signed artwork,
//! credential overrides and arbitrary upstream request paths are never accepted.
use crate::{recovery::require_unrestricted_roots, McpServer};
use monarr_core::{MonarrError, Result};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) fn definitions() -> [Value; 5] {
    let text = json!({"type":"string","minLength":1});
    [
        json!({"name":"monarr_plex_settings",
        "description":"Operator only. Discover supported Plex Media Server preferences with list or read a setting with get and id. Preview changes, then supply the returned revision with action=apply, the same changes and confirmation when prompted. Verifies the configured server and reads the changes back.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],"properties":{
            "action":{"type":"string","enum":["list","get","preview","apply"]},"id":text,
            "changes":{"type":"object","minProperties":1,"additionalProperties":{"type":["boolean","integer","string"]}},
            "revision":text,"confirm_token":text
        }}}),
        json!({"name":"monarr_plex_test",
            "description":"Check the configured Plex connection and path mappings. No URL or credential overrides.",
            "inputSchema":{"type":"object","additionalProperties":false,"properties":{}}}),
        json!({"name":"monarr_plex_sync",
        "description":"Operator only. Refresh the configured Plex library snapshot and watch history. Defaults to a non-writing connection check. Confirm dry_run=false to synchronize.",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "dry_run":{"type":"boolean","default":true},"confirm_token":text
        }}}),
        json!({"name":"monarr_plex_library_enrichment",
            "description":"Inspect the Plex match for one visible catalog ID. Does not return signed artwork URLs.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["item_id"],"properties":{"item_id":text}}}),
        json!({"name":"monarr_plex_history",
        "description":"Admin-only aggregate counts for one account and library section. Combined history also requires the server's explicit account link. Never pass a principal ID.",
        "inputSchema":{"type":"object","additionalProperties":false,"required":["account_id","section_key"],"properties":{
            "account_id":text,"section_key":text,"combined":{"type":"boolean","default":false}
        }}}),
    ]
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Settings {
    List {},
    Get { id: String },
    Preview { changes: Value },
    Apply { changes: Value, revision: String },
}
fn invalid() -> MonarrError {
    MonarrError::Parse(
        "invalid Plex arguments. Use the configured server and supported settings only".into(),
    )
}

fn inaccessible() -> MonarrError {
    MonarrError::Policy("Plex operation unavailable for this server or caller".into())
}

impl McpServer {
    pub(super) async fn plex_settings(&self, name: &str, args: Value) -> Result<Value> {
        self.require_operator()?;
        let mut input = args.clone();
        let token = input
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove("confirm_token");
        let parsed: Settings = serde_json::from_value(input).map_err(|_| invalid())?;
        if token.is_some() && !matches!(parsed, Settings::Apply { .. }) {
            return Err(invalid());
        }
        let (changes, revision, id) = match parsed {
            Settings::List {} => (json!({}), None, None),
            Settings::Get { id } => (json!({}), None, Some(id)),
            Settings::Preview { changes } => (changes, None, None),
            Settings::Apply { changes, revision } => {
                self.check_read_only(name, "plex_settings").await?;
                (changes, Some(revision), None)
            }
        };
        if !changes.is_object() || (args.get("changes").is_some() && changes == json!({})) {
            return Err(invalid());
        }
        let view = self
            .control
            .plex_server_settings(changes.clone(), None)
            .await?;
        if let Some(id) = id {
            let setting = view["settings"].get(&id).ok_or_else(inaccessible)?;
            return Ok(self
                .fence_payload_live(json!({"id":id,"setting":setting}))
                .await);
        }
        let Some(expected) = revision else {
            return Ok(self.fence_payload_live(view).await);
        };
        if expected.is_empty()
            || view["revision"] != expected
            || view["changes"] != changes
            || view["dry_run"] != true
        {
            return Err(MonarrError::Policy(
                "Plex preview changed. Review current settings again".into(),
            ));
        }
        if let Some(confirmation) = self.confirm_review(name, &args, &view).await? {
            return Ok(confirmation);
        }
        let res = self
            .control
            .plex_server_settings(changes, Some(&expected))
            .await;
        self.audit_and_fence(
            name,
            "plex_settings",
            false,
            true,
            "verified preference patch",
            res,
        )
        .await
    }

    pub(super) async fn plex_connection(
        &self,
        name: &str,
        args: Value,
        sync: bool,
    ) -> Result<Value> {
        require_unrestricted_roots()?;
        let preview = if sync {
            if args
                .as_object()
                .ok_or_else(invalid)?
                .keys()
                .any(|s| !matches!(s.as_str(), "dry_run" | "confirm_token"))
            {
                return Err(invalid());
            }
            crate::recovery::dry_run(&args)?
        } else {
            if args != json!({}) {
                return Err(invalid());
            }
            true
        };
        self.require_operator()?;
        self.check_read_only(name, if sync { "plex_sync" } else { "plex_test" })
            .await?;
        let test = self
            .control
            .plex_test(json!({}))
            .await
            .map_err(|_| inaccessible())?;
        let machine = test["identity"]["machine_identifier"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(inaccessible)?;
        let sections = test["sections"].as_array().ok_or_else(inaccessible)?;
        let result = json!({"ok":test["ok"]==true,"dry_run":true,"section_count":sections.len(),
            "server_scope":monarr_core::usenet_job_id("mcp-plex-server",machine.as_bytes()),
            "mapping_count":test["path_previews"].as_array().map_or(0, Vec::len)});
        if preview {
            return Ok(result);
        }
        if result["ok"] != true {
            return Err(inaccessible());
        }
        if let Some(confirmation) = self.confirm_review(name, &args, &result).await? {
            return Ok(confirmation);
        }
        let res = self.control.plex_sync().await.map_err(|_| inaccessible());
        self.audit_and_fence(name, "plex_sync", false, true, "configured server", res)
            .await
    }

    pub(super) async fn plex_scan(&self, name: &str, args: Value) -> Result<Value> {
        require_unrestricted_roots()?;
        let dry_run = crate::recovery::dry_run(&args)?;
        if args
            .as_object()
            .ok_or_else(invalid)?
            .iter()
            .any(|(key, value)| match key.as_str() {
                "section_key" | "path" => value
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.chars().any(char::is_control)),
                "dry_run" | "confirm_token" => false,
                _ => true,
            })
        {
            return Err(invalid());
        }
        if !dry_run {
            self.require_operator()?;
            self.check_read_only(name, "plex_scan").await?;
        }
        let mut request =
            json!({"section_key":args["section_key"],"path":args["path"],"dry_run":true});
        let mut preview = self
            .control
            .plex_scan(request.clone())
            .await
            .map_err(|_| inaccessible())?;
        let section = preview["section_key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(inaccessible)?;
        request["section_key"] = json!(section);
        if preview["dry_run"] != true {
            return Err(inaccessible());
        }
        if dry_run {
            return Ok(self.fence_payload_live(preview).await);
        }
        // The preview timestamp changes on every call. Bind the confirmation
        // to the resolved library and path, never to a clock reading.
        preview
            .as_object_mut()
            .ok_or_else(inaccessible)?
            .remove("at");
        if let Some(confirmation) = self.confirm_review(name, &args, &preview).await? {
            return Ok(confirmation);
        }
        request["dry_run"] = json!(false);
        let res = self
            .control
            .plex_scan(request)
            .await
            .map_err(|_| inaccessible());
        self.audit_and_fence(name, "plex_scan", false, true, "resolved library", res)
            .await
    }

    pub(super) async fn plex_enrichment(&self, args: Value) -> Result<Value> {
        require_unrestricted_roots()?;
        let id = args["item_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(invalid)?;
        if args.as_object().is_none_or(|m| m.len() != 1) {
            return Err(invalid());
        }
        let view = self.control.plex_library_enrichment().await?;
        let row = view["items"].get(id).ok_or_else(inaccessible)?;
        Ok(self.fence_payload_live(json!({"item_id":id,"matched":row["matched"]==true,
            "match_confidence":row["match_confidence"],"section_key":row["section_key"],"rating_key":row["rating_key"],
            "artwork_available":row["signed_artwork_url"].is_string()})).await)
    }

    pub(super) async fn plex_history(&self, args: Value) -> Result<Value> {
        self.require_operator()?;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Query {
            account_id: String,
            section_key: String,
            #[serde(default)]
            combined: bool,
        }
        let q: Query = serde_json::from_value(args).map_err(|_| invalid())?;
        if [&q.account_id, &q.section_key].iter().any(|id| {
            id.trim().is_empty()
                || id.trim() != id.as_str()
                || id.len() > 128
                || id.chars().any(char::is_control)
        }) {
            return Err(invalid());
        }
        // Combined history is explicitly linked to a stable operator identity.
        // The ordinary per-session principal changes on restart and cannot be
        // linked ahead of time. Neither identity can be selected by a caller.
        let principal = if self.http_request {
            "mcp-owner:http"
        } else {
            "mcp-owner:stdio"
        };
        let view = if q.combined {
            self.control
                .plex_combined_history(principal, &q.account_id, &q.section_key)
                .await
        } else {
            self.control
                .plex_history_aggregate(principal, &q.account_id, &q.section_key)
                .await
        }
        .map_err(|_| inaccessible())?;
        let mut out = json!({"observed_count":view["observed_count"].as_u64().ok_or_else(inaccessible)?,
            "completeness":if view["completeness"]=="complete"{"complete"}else{"unknown"}});
        if out["completeness"] == "complete" {
            out["total_count"] = json!(view["total_count"].as_u64());
        }
        if q.combined {
            out["plex_observed"] =
                json!(view["plex_observed"].as_u64().ok_or_else(inaccessible)?);
            out["local_stops"] = json!(view["local_stops"].as_u64().ok_or_else(inaccessible)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{McpCallerPolicy, McpConfig};
    use async_trait::async_trait;
    use monarr_core::{ModuleDescriptor, ModuleId};
    use monarr_kernel::ControlPlane;
    use std::sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    };

    #[derive(Default)]
    struct Server(AtomicUsize);
    #[async_trait]
    impl ControlPlane for Server {
        async fn status_json(&self) -> Result<Value> {
            unreachable!()
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _: ModuleId, _: bool) -> Result<ModuleDescriptor> {
            unreachable!()
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            unreachable!()
        }
        async fn patch_config(&self, _: Value) -> Result<Value> {
            unreachable!()
        }
        async fn plex_server_settings(
            &self,
            changes: Value,
            expected: Option<&str>,
        ) -> Result<Value> {
            if let Some(id) = expected {
                assert_eq!(id, "r1");
                assert_eq!(changes, json!({"ScannerLowPriority":true}));
                self.0.fetch_add(1, SeqCst);
                return Ok(json!({"verified":true,"values":changes,"dry_run":false}));
            }
            Ok(
                json!({"settings":{"ScannerLowPriority":{"type":"bool","value":false}},
                "changes":changes,"revision":"r1","dry_run":true}),
            )
        }
        async fn plex_test(&self, req: Value) -> Result<Value> {
            assert_eq!(req, json!({}));
            Ok(
                json!({"ok":true,"identity":{"machine_identifier":"private-machine"},"sections":[{"title":"private-library"}],"path_previews":["private-path"]}),
            )
        }
        async fn plex_sync(&self) -> Result<Value> {
            self.0.fetch_add(1, SeqCst);
            Ok(json!({"sections_synced":1}))
        }
        async fn plex_scan(&self, req: Value) -> Result<Value> {
            if req["dry_run"] != true {
                assert_eq!(req["section_key"], "1");
                self.0.fetch_add(1, SeqCst);
            }
            Ok(
                json!({"section_key":"1","plex_path":req["path"],"at":chrono::Utc::now(),"dry_run":req["dry_run"]}),
            )
        }
        async fn plex_history_aggregate(&self, p: &str, a: &str, s: &str) -> Result<Value> {
            assert_eq!(p, "mcp-owner:stdio");
            assert_eq!((a, s), ("account", "1"));
            Ok(
                json!({"observed_count":3,"total_count":100,"completeness":"unknown","title":"private-title"}),
            )
        }
        async fn plex_combined_history(&self, p: &str, a: &str, s: &str) -> Result<Value> {
            assert_eq!((p, a, s), ("mcp-owner:http", "account", "1"));
            Ok(
                json!({"observed_count":3,"plex_observed":1,"local_stops":2,"total_count":3,"completeness":"complete","title":"private-title"}),
            )
        }
        async fn plex_library_enrichment(&self) -> Result<Value> {
            Ok(
                json!({"items":{"test":{"signed_artwork_url":"private-art","matched":true,"section_key":"1"}}}),
            )
        }
    }

    async fn call(
        m: &McpServer,
        name: &str,
        args: Value,
        policy: Option<&McpCallerPolicy>,
    ) -> Value {
        let out = m
            .handle_jsonrpc_with_policy(
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}}),
                policy,
            )
            .await
            .unwrap();
        assert!(!out.to_string().contains("private-"), "{out}");
        out["result"].clone()
    }

    #[tokio::test]
    async fn settings_and_sync_bind_preview_confirmations_to_owner_and_changes() {
        let c = Arc::new(Server::default());
        let mut m = McpServer::with_config(
            c.clone(),
            McpConfig {
                read_only: false,
                require_explicit_confirm_for_destructive: true,
                ..Default::default()
            },
        );
        let scoped = McpCallerPolicy {
            allowed_tools: vec!["*".into()],
            allow_destructive: true,
            ..Default::default()
        };
        let tool = "monarr_plex_settings";
        let changes = json!({"ScannerLowPriority":true});
        let read = call(
            &m,
            tool,
            json!({"action":"get","id":"ScannerLowPriority"}),
            None,
        )
        .await;
        assert_eq!(
            read["structuredContent"]["setting"]["value"], false,
            "{read}"
        );
        let preview = call(
            &m,
            tool,
            json!({"action":"preview","changes":changes}),
            None,
        )
        .await;
        assert_eq!(preview["structuredContent"]["revision"], "r1", "{preview}");
        for bad in [
            json!({"action":"apply","revision":"stale","changes":changes}),
            json!({"action":"list","url":"example"}),
            json!({"action":"preview","changes":{}}),
        ] {
            assert_eq!(call(&m, tool, bad, None).await["isError"], true);
        }
        for (name, mut request) in [
            (
                tool,
                json!({"action":"apply","changes":changes,"revision":"r1"}),
            ),
            ("monarr_plex_sync", json!({"dry_run":false})),
            (
                "monarr_plex_scan",
                json!({"path":"/library/example","dry_run":false}),
            ),
        ] {
            let before = c.0.load(SeqCst);
            let preview = call(&m, name, request.clone(), None).await;
            request["confirm_token"] = preview["structuredContent"]["confirm_token"].clone();
            assert!(request["confirm_token"].is_string(), "{preview}");
            assert_eq!(
                call(&m, name, request.clone(), Some(&scoped)).await["isError"],
                true
            );
            m.cfg.read_only = true;
            assert_eq!(call(&m, name, request.clone(), None).await["isError"], true);
            m.cfg.read_only = false;
            assert_eq!(c.0.load(SeqCst), before);
            assert_eq!(
                call(&m, name, request.clone(), None).await["isError"],
                false
            );
            assert_eq!(call(&m, name, request, None).await["isError"], true);
            assert_eq!(c.0.load(SeqCst), before + 1);
        }
        m.http_request = true;
        assert_eq!(
            call(&m, tool, json!({"action":"list"}), None).await["isError"],
            true
        );
    }

    #[tokio::test]
    async fn connection_and_history_return_scoped_summaries_only() {
        let mut m = McpServer::new(Arc::new(Server::default()));
        m.cfg.read_only = true;
        for name in ["monarr_plex_test", "monarr_plex_sync"] {
            assert_eq!(call(&m, name, json!({}), None).await["isError"], true);
        }
        m.cfg.read_only = false;
        let check = call(&m, "monarr_plex_test", json!({}), None).await;
        assert_eq!(check["structuredContent"]["section_count"], 1, "{check}");
        assert_eq!(
            call(&m, "monarr_plex_test", json!({"url":"example"}), None).await["isError"],
            true
        );
        let item = call(
            &m,
            "monarr_plex_library_enrichment",
            json!({"item_id":"test"}),
            None,
        )
        .await;
        assert_eq!(item["structuredContent"]["artwork_available"], true);
        let mut args = json!({"section_key":"1","account_id":"account"});
        let history = call(&m, "monarr_plex_history", args.clone(), None).await;
        assert_eq!(
            history["structuredContent"],
            json!({"observed_count":3,"completeness":"unknown"})
        );
        args["principal_id"] = json!("spoof");
        assert_eq!(
            call(&m, "monarr_plex_history", args, None).await["isError"],
            true
        );
        m.http_request = true;
        let combined = json!({"section_key":"1","account_id":"account","combined":true});
        assert_eq!(
            call(&m, "monarr_plex_history", combined.clone(), None).await["isError"],
            true
        );
        m.cfg.auth_token = Some(monarr_core::SecretString::new("fixture"));
        let out = call(&m, "monarr_plex_history", combined, None).await;
        assert_eq!(out["structuredContent"]["local_stops"], 2, "{out}");
    }
}
