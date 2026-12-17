//! Review the due retention batch. The runtime owns expiry, single-use receipts,
//! file identity checks, and the authority check immediately before staging.
use crate::{recovery, McpServer};
use monarr_core::{MonarrError, Result};
use serde_json::{json, Value};

pub(super) fn definition() -> Value {
    let digest = json!({"type":"string","pattern":"^[0-9a-f]{64}$"});
    json!({
        "name":"monarr_retention_queue",
        "description":"Preview all due retention proposals, including held items. To stage eligible files in the recycle directory, send dry_run=false with both digests from this queue preview. If prompted, check the current preview and repeat with confirm_token. Inspect actual pruned and blocked counts. Use monarr_retention_recovery to restore.",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "dry_run":{"type":"boolean","default":true},
            "review_digest":digest,"policy_digest":digest,
            "confirm_token":{"type":"string","minLength":1}
        }}
    })
}

fn held() -> MonarrError {
    MonarrError::Policy(
        "Retention queue held or review expired. Inspect a new queue preview before retrying."
            .into(),
    )
}

fn digest(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| monarr_scoring::is_hex64(s))
        .ok_or_else(held)
}

// Backend errors and per-file reasons can include private paths and identifiers.
// Return the specific outcome and counts without copying raw diagnostics.
fn report(raw: Value, dry: bool) -> Result<Value> {
    if raw["dry_run"] != dry {
        return Err(held());
    }
    let rows = raw["entries"].as_array().ok_or_else(held)?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        if crate::is_restricted_catalog_entry(row) {
            return Err(held());
        }
        let mut entry = json!({
            "id":row["id"].as_str().ok_or_else(held)?,
            "catalog_item_id":row["catalog_item_id"].as_str().ok_or_else(held)?,
        });
        match row["outcome"].as_str() {
            Some("would_prune") => {
                entry["files"] = json!(row["files"].as_u64().ok_or_else(held)?)
            }
            Some("pruned") if !dry => {
                entry["files_removed"] = json!(row["files_removed"].as_u64().ok_or_else(held)?)
            }
            Some("blocked" | "deferred_watched") => {}
            _ => return Err(held()),
        }
        entry["outcome"] = row["outcome"].clone();
        entries.push(entry);
    }
    let mut result = json!({"dry_run":dry, "entries":entries,
        "review_digest":digest(&raw["review_digest"])?,
        "policy_digest":digest(&raw["policy_digest"])?});
    for key in [
        "evaluated",
        "would_prune",
        "pruned",
        "blocked",
        "deferred_watched",
    ] {
        result[key] = json!(raw[key].as_u64().ok_or_else(held)?);
    }
    Ok(result)
}

impl McpServer {
    pub(super) async fn retention_queue(&self, name: &str, args: Value) -> Result<Value> {
        recovery::require_unrestricted_roots()?;
        let dry = recovery::dry_run(&args)?;
        if args.as_object().is_none_or(|obj| {
            obj.keys().any(|k| {
                k != "dry_run"
                    && (dry
                        || !matches!(
                            k.as_str(),
                            "review_digest" | "policy_digest" | "confirm_token"
                        ))
            })
        }) || args.get("confirm_token").is_some_and(|v| !v.is_string())
        {
            return Err(MonarrError::Parse(
                "invalid retention queue arguments".into(),
            ));
        }
        let principal = self.mcp_principal();
        let mut pending = None;
        let mut review = None;
        let mut policy = None;
        if !dry {
            self.check_read_only(name, "retention_queue").await?;
            let rd = digest(&args["review_digest"])?;
            let pd = digest(&args["policy_digest"])?;
            let binding =
                monarr_core::compute_policy_digest(&format!("{principal}:{rd}:{pd}"), None);
            let action = format!("retention_queue:{binding}");
            pending = self.enforce_confirm_or_preview(
                name, &action, &args,
                "Check this queue preview, then repeat with the same two digests and confirm_token to stage eligible files.",
            ).await?;
            if pending.is_none() {
                self.check_read_only(name, "retention_queue").await?;
                review = Some(rd);
                policy = Some(pd);
            }
        }
        // Re-preview only to prepare a pending confirmation. Re-previewing on
        // final submission would silently renew an expired or consumed receipt.
        let preview = dry || pending.is_some();
        let result = self
            .control
            .retention_queue_execute_reviewed(Some(preview), &principal, review, policy)
            .await
            .map_err(|e| match e {
                MonarrError::ModuleDisabled(_) | MonarrError::ModuleNotCompiled(_) => e,
                MonarrError::Policy(_) => held(),
                _ => MonarrError::Policy("Could not verify retention results. Check queue and recovery status before retrying.".into()),
            })
            .and_then(|raw| report(raw, preview));
        let result = self
            .audit_and_fence(
                name,
                "retention_queue",
                preview,
                !preview,
                "due retention queue",
                result,
            )
            .await?;
        if let Some(mut confirmation) = pending {
            if result["review_digest"] != args["review_digest"]
                || result["policy_digest"] != args["policy_digest"]
                || !result["would_prune"].as_u64().is_some_and(|n| n > 0)
            {
                return Err(held());
            }
            self.bind_preview_review_digest(
                confirmation.as_object_mut().ok_or_else(held)?,
                &result,
            );
            confirmation["preview"] = result;
            return Ok(confirmation);
        }
        Ok(result)
    }
}
