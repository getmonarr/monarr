//! Passive, local observations only. Never forward raw errors, configuration,
//! unscoped queue entries or an executable instruction to an investigator.
use crate::McpServer;
use chrono::Utc;
use monarr_core::{ModuleState, MonarrError, Result};
use serde_json::{json, Value};

pub(super) fn indexer_id(args: &Value) -> Result<&str> {
    args.get("indexer_id")
        .and_then(Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        })
        .ok_or_else(|| MonarrError::Parse("expected a valid indexer_id".into()))
}

impl McpServer {
    pub(super) async fn maintenance_triage(&self, args: Value) -> Result<Value> {
        if args != json!({}) {
            return Err(MonarrError::Parse(
                "maintenance_triage accepts no arguments".into(),
            ));
        }
        let modules = self.control.list_modules().await;
        let mut findings = Vec::new();
        let mut gaps = Vec::new();
        let mut checked = 0;
        for module in modules.iter().filter(|m| m.compiled && m.enabled) {
            checked += 1;
            let (code, guidance) = match module.state {
                ModuleState::Running => continue,
                ModuleState::Failed => (
                    "module_failed",
                    "Check dependencies and the supervisor's recovery state before intervening.",
                ),
                ModuleState::Degraded => (
                    "module_degraded",
                    "Compare the next supervisor observation with recent dependency health.",
                ),
                ModuleState::Starting | ModuleState::Stopping => (
                    "module_transition",
                    "Wait for the transition to finish and recheck the module.",
                ),
                ModuleState::NotCompiled | ModuleState::Disabled => (
                    "module_state_conflict",
                    "Check the effective module configuration and build capabilities.",
                ),
            };
            findings.push(json!({"code":code, "module":module.id.as_str(),
                                 "state":module.state, "guidance":guidance}));
        }
        if checked == 0 {
            gaps.push("no_enabled_modules_observed");
        }

        // JobMetrics is already filtered for catalog visibility. It is not a
        // per-download-root projection. Do not disclose global counts to one root.
        let queues = if crate::active_caller_policy()
            .is_some_and(|p| !p.allowed_download_roots.is_empty())
        {
            gaps.push("queue_scope_unavailable");
            Value::Null
        } else {
            match self.control.job_metrics().await {
                Ok(metrics) => {
                    if metrics.held > 0 {
                        findings.push(json!({
                            "code":"jobs_held", "count":metrics.held,
                            "guidance":"Review the owning queue and hold reason. A safety hold can be intentional. Do not retry or release it from aggregate counts."
                        }));
                    }
                    json!({"active":metrics.active, "held":metrics.held})
                }
                Err(_) => {
                    gaps.push("queue_snapshot_unavailable");
                    Value::Null
                }
            }
        };
        let status = if !findings.is_empty() {
            "review"
        } else if gaps.is_empty() {
            "no_findings"
        } else {
            "incomplete"
        };
        Ok(json!({
            "observed_at": Utc::now(), "status":status, "modules_checked":checked,
            "queue_scope":["postprocess_jobs","retention_queue","transfer_resolution_holds"],
            "queues":queues, "findings":findings, "evidence_gaps":gaps,
            "recovery_verified":false
        }))
    }

    pub(super) async fn indexer_diagnosis(&self, args: Value) -> Result<Value> {
        let id = indexer_id(&args)?;
        if args.as_object().is_none_or(|o| o.len() != 1) {
            return Err(MonarrError::Parse("expected only indexer_id".into()));
        }
        let diagnosis = self.control.diagnose_indexer(id).await?;
        Ok(self.fence_payload_live(diagnosis).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{McpCallerPolicy, McpConfig};
    use async_trait::async_trait;
    use monarr_core::{ModuleDescriptor, ModuleId};
    use monarr_kernel::{control::JobMetrics, ControlPlane};
    use std::sync::Arc;

    struct LocalObservations {
        indexers: bool,
        queues: Option<JobMetrics>,
    }

    #[async_trait]
    impl ControlPlane for LocalObservations {
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![ModuleDescriptor {
                id: ModuleId::Indexers,
                enabled: self.indexers,
                compiled: true,
                state: if self.indexers {
                    ModuleState::Degraded
                } else {
                    ModuleState::Disabled
                },
                last_error: Some("sensitive free text".into()),
                display_name: "private display name".into(),
                description: String::new(),
            }]
        }
        async fn job_metrics(&self) -> Result<JobMetrics> {
            self.queues
                .ok_or_else(|| MonarrError::Database("sensitive table name".into()))
        }
        async fn diagnose_indexer(&self, id: &str) -> Result<Value> {
            assert!(self.indexers);
            assert_eq!(id, "local");
            Ok(json!({"finding":"authentication_failed","recovery_verified":false}))
        }
        async fn status_json(&self) -> Result<Value> {
            panic!("no broad status lookup")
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
        async fn test_indexer(&self, _: &str) -> Result<String> {
            panic!("no provider probes")
        }
    }

    fn server(indexers: bool, queues: Option<JobMetrics>) -> McpServer {
        McpServer::with_config(
            Arc::new(LocalObservations { indexers, queues }),
            McpConfig {
                read_only: true,
                ..Default::default()
            },
        )
    }

    fn call(tool: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}})
    }

    #[tokio::test]
    async fn maintenance_triage_reports_holds_and_gaps_without_private_text_or_false_recovery() {
        let request = call("monarr_maintenance_triage", json!({}));
        let mcp = server(true, Some(JobMetrics { active: 8, held: 2 }));
        let reply = mcp.handle_jsonrpc(request.clone()).await.unwrap();
        let result = &reply["result"]["structuredContent"];
        assert_eq!(result["status"], "review");
        assert_eq!(result["queues"]["held"], 2);
        assert_eq!(result["findings"][0]["code"], "module_degraded");
        assert_eq!(result["findings"][1]["code"], "jobs_held");
        assert_eq!(result["recovery_verified"], false);
        assert!(!reply.to_string().contains("sensitive"));
        assert!(!reply.to_string().contains("private display"));
        let scoped = McpCallerPolicy {
            allowed_tools: vec!["monarr_maintenance_triage".into()],
            allowed_download_roots: vec!["/one".into()],
            ..Default::default()
        };
        let reply = mcp
            .handle_jsonrpc_with_policy(request.clone(), Some(&scoped))
            .await
            .unwrap();
        let result = &reply["result"]["structuredContent"];
        assert!(result["queues"].is_null());
        assert_eq!(result["evidence_gaps"], json!(["queue_scope_unavailable"]));
        assert_eq!(result["findings"].as_array().unwrap().len(), 1);
        let reply = server(false, None).handle_jsonrpc(request).await.unwrap();
        let result = &reply["result"]["structuredContent"];
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["findings"], json!([]));
        assert!(result["queues"].is_null());
        assert!(!reply.to_string().contains("sensitive"));
    }

    #[tokio::test]
    async fn observer_discovery_dispatch_and_prompt_keep_diagnosis_passive() {
        let mcp = server(true, None);
        let mut policy = McpCallerPolicy {
            allowed_tools: vec![
                "monarr_maintenance_triage".into(),
                "monarr_indexer_diagnose".into(),
            ],
            ..Default::default()
        };
        let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
        let reply = mcp
            .handle_jsonrpc_with_policy(list.clone(), Some(&policy))
            .await
            .unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        for t in tools {
            assert_eq!(t["annotations"]["readOnlyHint"], true);
            assert_eq!(t["annotations"]["openWorldHint"], false);
            assert_eq!(t["annotations"]["destructiveHint"], false);
            assert_eq!(t["inputSchema"]["additionalProperties"], false);
        }
        let req = call("monarr_indexer_diagnose", json!({"indexer_id":"local"}));
        let reply = mcp
            .handle_jsonrpc_with_policy(req.clone(), Some(&policy))
            .await
            .unwrap();
        assert_eq!(
            reply["result"]["structuredContent"]["finding"],
            "authentication_failed"
        );
        let off = server(false, None);
        let reply = off
            .handle_jsonrpc_with_policy(list, Some(&policy))
            .await
            .unwrap();
        assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            off.handle_jsonrpc(req.clone()).await.unwrap()["result"]["isError"],
            true
        );
        policy.allowed_tools.pop();
        for req in [
            req,
            call("monarr_maintenance_triage", json!({"apply":true})),
        ] {
            assert_eq!(
                mcp.handle_jsonrpc_with_policy(req, Some(&policy))
                    .await
                    .unwrap()["result"]["isError"],
                true
            );
        }
        for args in [
            json!({}),
            json!({"indexer_id":" "}),
            json!({"indexer_id":"local","probe":true}),
        ] {
            assert_eq!(
                mcp.handle_jsonrpc(call("monarr_indexer_diagnose", args))
                    .await
                    .unwrap()["result"]["isError"],
                true
            );
        }
        let prompt = mcp
            .handle_jsonrpc(json!({"jsonrpc":"2.0","id":2,"method":"prompts/get",
            "params":{"name":"maintenance_triage"}}))
            .await
            .unwrap();
        let text = prompt["result"]["messages"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(
            text.contains("monarr_maintenance_triage") && text.contains("monarr_indexer_diagnose")
        );
    }
}
