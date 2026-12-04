use monarr_core::{MonarrError, Result};
use serde_json::{json, Value};

pub fn prompts_list() -> Value {
    json!({
        "prompts": [
            {
                "name": "diagnose_bt_performance",
                "description": "Walk through live native_bt bottleneck diagnosis, causal telemetry windows, and safe dial tuning.",
                "arguments": [
                    {
                        "name": "focus",
                        "description": "Optional focus area (throughput, memory, disk, waste, seeding)",
                        "required": false
                    }
                ]
            },
            {
                "name": "tune_seedbox_dials",
                "description": "Inspect the 48-dial Discounted UCB1 contextual bandit RL state and tune or reset long-horizon seedbox contexts safely.",
                "arguments": [
                    {
                        "name": "context",
                        "description": "Optional RL context (large_fast, small_swarm, slow_rare, seeding)",
                        "required": false
                    }
                ]
            },
            {
                "name": "audit_hnr_safety",
                "description": "Audit active private-tracker transfers for HnR obligations, hardlink sharing, and safe prune readiness.",
                "arguments": [
                    {
                        "name": "tracker",
                        "description": "Optional tracker domain filter",
                        "required": false
                    }
                ]
            }
        ]
    })
}

pub fn get_prompt(name: &str, args: &Value) -> Result<Value> {
    match name {
        "diagnose_bt_performance" => {
            let focus = args
                .get("focus")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("overall throughput, RSS, and waste");
            Ok(json!({
                "description": "Native BitTorrent bottleneck diagnosis workflow",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Diagnose native_bt performance focusing on {focus}.\n\
                             1. Call `monarr_bt_diagnose` first to identify active bottlenecks.\n\
                             2. Call `monarr_bt_telemetry_windows` and `monarr_bt_dials_get` to inspect recent 5s deltas, RL bandit Q-tables, and the 6 config-leashed caps.\n\
                             3. Only propose bounded dial changes via `monarr_bt_dials_tune` (using a canary lease) or inspect `rl_bandit_state` before mutating anything."
                        )
                    }
                }]
            }))
        }
        "tune_seedbox_dials" => {
            let ctx = args
                .get("context")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("all contexts (large_fast, small_swarm, slow_rare, seeding)");
            Ok(json!({
                "description": "Seedbox 48-dial contextual bandit RL review workflow",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Review native_bt contextual bandit RL tuning for {ctx}.\n\
                             1. Call `monarr_bt_dials_get` or `monarr_bt_rl_control` (action='status') to inspect `reward_ema`, `best_dials`, and kept vs rolled-back trials.\n\
                             2. Check seeding upload dials (`max_unchoked_peers`, `max_pending_uploads_per_peer`, `choke_rotation_secs`) alongside EFT convergence/preemption dials.\n\
                             3. Confirm the 6 `CONFIG_LEASHED_DIAL_KEYS` remain strictly respected; use `monarr_bt_rl_control` (reset_context / set_enabled) only when warranted."
                        )
                    }
                }]
            }))
        }
        "audit_hnr_safety" => {
            let tracker = args
                .get("tracker")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("all configured trackers");
            Ok(json!({
                "description": "Private-tracker HnR & hardlink safety audit workflow",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!(
                            "Perform a read-only HnR & hardlink safety audit across {tracker}.\n\
                             1. Call `monarr_bt_telemetry` to confirm `compliance_audit.overall_compliant == true`.\n\
                             2. Call `monarr_guardian_audit` to inspect HnR locks, shared hardlinks (`nlink`), and unregistered torrents.\n\
                             3. Preview with `monarr_guardian_prune` (`dry_run=true`) before suggesting any removal, and always honor `safe_hardlink`."
                        )
                    }
                }]
            }))
        }
        other => Err(MonarrError::NotFound(format!(
            "unknown MCP prompt '{other}'"
        ))),
    }
}
