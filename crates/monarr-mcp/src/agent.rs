//! Agent credentials are intentionally narrower than the daemon's admin token.
//! Keep this list explicit. A new tool or readOnlyHint cannot confer privileges.
use super::{McpCallerPolicy, McpConfig};

fn observer_tool(name: &str) -> bool {
    matches!(
        name,
        "monarr_status"
            | "monarr_modules_list"
            | "monarr_telemetry_summary"
            | "monarr_transfers_list"
            | "monarr_qbit_instances"
            | "monarr_queue_list"
            | "monarr_guardian_audit"
            | "monarr_guardian_rules"
            | "monarr_blocklist_list"
            | "monarr_wanted_list"
            | "monarr_library_list"
            | "monarr_movie_detail"
            | "monarr_tv_series_detail"
            | "monarr_transition_status"
            | "monarr_recovery_status"
            | "monarr_indexer_diagnose"
            | "monarr_maintenance_triage"
            | "monarr_usenet_queue"
            | "monarr_usenet_job"
    )
}

impl McpCallerPolicy {
    /// Validate exactly one named grant. Neither a wildcard nor a mixed read/write
    /// tool is valid here. Rotating a credential changes its audit identity.
    pub fn observer(cfg: &McpConfig, token: &str) -> Option<Self> {
        let mut matching = cfg.agents.iter().filter(|a| a.matches_token(token));
        let agent = matching.next()?;
        if matching.next().is_some()
            || agent.actor_id.is_empty()
            || agent.actor_id.len() > 48
            || !agent
                .actor_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            || agent.allowed_tools.is_empty()
            || !agent.allowed_tools.iter().all(|n| observer_tool(n))
        {
            return None;
        }
        Some(Self {
            actor_id: agent.actor_id.clone(),
            token_id: format!("observer-{}", &agent.token_sha256[..16]),
            allowed_tools: agent.allowed_tools.clone(),
            allow_destructive: false,
            ..Self::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{config::McpAgent, MonarrConfig};

    #[test]
    fn agent_grants_reject_ambiguous_scope_and_online_edits() {
        let bearer = format!("cap1.{}", "a".repeat(64));
        let mut cfg = MonarrConfig::default();
        cfg.mcp.agents.push(McpAgent {
            actor_id: "test-observer".into(),
            token_sha256: "0cf103c3fca031af44163511be4e3585f0659e229471c1290f0096d0fe7369fe".into(),
            allowed_tools: vec!["monarr_status".into()],
        });
        let policy = McpCallerPolicy::observer(&cfg.mcp, &bearer).unwrap();
        assert!(policy.permits_tool("monarr_status"));
        assert!(!policy.permits_tool("monarr_config_get"));
        assert!(!policy.allow_destructive);
        assert!(McpCallerPolicy::observer(&cfg.mcp, &format!("cap1.{}", "b".repeat(64))).is_none());
        assert!(cfg
            .apply_json_patch(&serde_json::json!({"mcp":{"agents":[]}}))
            .is_err());
        cfg.apply_json_patch(&serde_json::json!({"mcp":{"read_only":true}}))
            .unwrap();
        assert_eq!(cfg.mcp.agents.len(), 1);
        cfg.mcp.agents.push(cfg.mcp.agents[0].clone());
        assert!(McpCallerPolicy::observer(&cfg.mcp, &bearer).is_none());
        cfg.mcp.agents.pop();
        for name in [
            "*",
            "monarr_library_add",
            "monarr_indexer_test",
            "monarr_config_patch",
        ] {
            cfg.mcp.agents[0].allowed_tools = vec![name.into()];
            assert!(McpCallerPolicy::observer(&cfg.mcp, &bearer).is_none());
        }
    }
}
