//! Preview-only by default. The owning service identifies files and rechecks
//! eligibility. No caller-supplied source or destination reaches a restore.
use crate::{active_caller_policy, McpServer};
use monarr_core::{is_valid_staging_receipt_id, MonarrError, Result};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) fn definitions() -> [Value; 5] {
    let dry = json!({"type":"boolean","default":true});
    let token = json!({"type":"string","minLength":1});
    let text = json!({"type":"string","minLength":1,"maxLength":256});
    let restore = |name: &str, description: &str, key: &str| {
        let mut props = json!({
            "action":{"type":"string","enum":["list","restore"]},
            "dry_run":dry, "confirm_token":token
        });
        props[key] = text.clone();
        json!({"name":name,"description":description,
            "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],"properties":props}})
    };
    [
        json!({"name":"monarr_recovery_status",
            "description":"Count active and held background jobs across post-processing, retention and transfer resolution.",
            "inputSchema":{"type":"object","properties":{},"additionalProperties":false}}),
        restore("monarr_transfer_recovery", "List staging receipts or restore one receipt_id to its recorded location. Preview by default. Recheck the preview before confirming dry_run=false.", "receipt_id"),
        restore("monarr_retention_recovery", "List recycle operations or restore one operation from the retention queue. Preview by default. Recheck the preview before confirming dry_run=false.", "operation"),
        json!({"name":"monarr_library_update",
            "description":"Preview or change an item's monitoring and quality profile without changing paths. Supply dry_run=false and confirm the current item to apply.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["item_id"],"properties":{
                "item_id":text,"monitored":{"type":"boolean"},"quality_profile":text,
                "dry_run":dry,"confirm_token":token
            }}}),
        json!({"name":"monarr_library_bulk_delete",
            "description":"Preview removal for one to 200 ordered catalog IDs. Files stay on disk by default. For execution echo review_digest with dry_run=false, then confirm the same options. Check failed_count for partial results.",
            "inputSchema":{"type":"object","additionalProperties":false,"required":["item_ids"],"properties":{
                "item_ids":{"type":"array","minItems":1,"maxItems":200,"uniqueItems":true,"items":text},
                "delete_files":{"type":"boolean","default":false},"add_exclusion":{"type":"boolean","default":false},
                "review_digest":token,"dry_run":dry,"confirm_token":token
            }}})
    ]
}

fn invalid() -> MonarrError {
    MonarrError::Parse("invalid recovery or library operation".into())
}

fn valid_text(s: &str) -> bool {
    !s.is_empty() && s.trim() == s && s.len() <= 256 && !s.chars().any(char::is_control)
}

pub(super) fn dry_run(args: &Value) -> Result<bool> {
    match args.get("dry_run") {
        None | Some(Value::Bool(true)) if args.get("confirm_token").is_none() => Ok(true),
        Some(Value::Bool(false)) => Ok(false),
        _ => Err(invalid()),
    }
}

// These operations act on catalog or recycle roots. A download-only root grant
// cannot authorize arbitrary media roots or the other side of a staged move.
pub(super) fn require_unrestricted_roots() -> Result<()> {
    if active_caller_policy().is_some_and(|p| !p.allowed_download_roots.is_empty()) {
        return Err(MonarrError::Policy(
            "operation cannot be confined to the caller's download roots".into(),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    item_ids: Vec<String>,
    #[serde(default)]
    delete_files: bool,
    #[serde(default)]
    add_exclusion: bool,
    review_digest: Option<String>,
}

impl McpServer {
    pub(super) async fn recovery_status(&self, args: Value) -> Result<Value> {
        require_unrestricted_roots()?;
        if args != json!({}) {
            return Err(invalid());
        }
        let status = self.control.job_metrics().await?;
        Ok(json!({"active":status.active,"held":status.held}))
    }

    // Bind the confirmation to both the exact request and a fresh service
    // preview, so a changed receipt or item invalidates a pending token.
    pub(super) async fn confirm_review(
        &self,
        name: &str,
        args: &Value,
        evidence: &Value,
    ) -> Result<Option<Value>> {
        let mut intent = args.clone();
        intent
            .as_object_mut()
            .ok_or_else(invalid)?
            .remove("confirm_token");
        let encoded =
            serde_json::to_vec(&(self.mcp_principal(), intent, evidence)).map_err(|_| invalid())?;
        let key = monarr_core::usenet_job_id("mcp-reviewed-operation", &encoded);
        let mut response = self
            .guard_live_mutation(
                name,
                &key,
                args,
                "Verify this current preview before confirming the exact same operation.",
            )
            .await?;
        if let Some(ref mut preview) = response {
            preview["preview"] = self.fence_payload_live(evidence.clone()).await;
        }
        if response.is_none() {
            self.check_read_only(name, &key).await?;
        }
        Ok(response)
    }

    pub(super) async fn recover_files(
        &self,
        name: &str,
        args: Value,
        retention: bool,
    ) -> Result<Value> {
        require_unrestricted_roots()?;
        let preview_only = dry_run(&args)?;
        let key = if retention { "operation" } else { "receipt_id" };
        let keys = args.as_object().ok_or_else(invalid)?.keys();
        match args["action"].as_str() {
            Some("list")
                if preview_only
                    && keys
                        .clone()
                        .all(|k| matches!(k.as_str(), "action" | "dry_run")) =>
            {
                let rows = if retention {
                    let queue = self.control.retention_queue_list(None).await?;
                    let operations: Vec<_> = queue.as_array().ok_or_else(invalid)?.iter()
                        .filter(|r| matches!(r["status"].as_str(), Some("staging"|"pruned"|"restoring"|"restored")))
                        .map(|r|json!({"operation":r["id"],"status":r["status"],"updated_at":r["updated_at"]})).collect();
                    json!({"count":operations.len(),"operations":operations})
                } else {
                    self.control.list_staging_receipts().await?
                };
                return Ok(self.fence_payload_live(rows).await);
            }
            Some("restore")
                if keys.clone().all(|k| {
                    k == key || matches!(k.as_str(), "action" | "dry_run" | "confirm_token")
                }) => {}
            _ => return Err(invalid()),
        }
        let id = args[key]
            .as_str()
            .filter(|s| valid_text(s))
            .ok_or_else(invalid)?;
        if !retention && !is_valid_staging_receipt_id(id) {
            return Err(invalid());
        }
        let review = if retention {
            self.control.retention_queue_restore(id, Some(true)).await?
        } else {
            self.control.restore_staging_receipt(id, true).await?
        };
        if preview_only {
            return Ok(self.fence_payload_live(review).await);
        }
        let eligible = if retention {
            review["operation"].as_str() == Some(id.strip_prefix("rq:").unwrap_or(id))
                && review["would_restore"].as_u64().is_some_and(|n| n > 0)
        } else {
            review["receipt"]["receipt_id"].as_str() == Some(id)
                && review["eligible"] == true
                && review["would_restore"] == true
        };
        if !eligible || review["dry_run"] != true {
            return Err(MonarrError::Policy(
                "restore held or already completed, inspect the current receipt".into(),
            ));
        }
        if let Some(confirm) = self.confirm_review(name, &args, &review).await? {
            return Ok(confirm);
        }
        let result = if retention {
            self.control.retention_queue_restore(id, Some(false)).await
        } else {
            self.control.restore_staging_receipt(id, false).await
        };
        self.audit_and_fence(name, "restore", false, true, id, result)
            .await
    }

    pub(super) async fn library_update(&self, name: &str, args: Value) -> Result<Value> {
        require_unrestricted_roots()?;
        let preview_only = dry_run(&args)?;
        let id = args["item_id"]
            .as_str()
            .filter(|s| valid_text(s))
            .ok_or_else(invalid)?;
        let mut patch = json!({});
        for (k, v) in args.as_object().ok_or_else(invalid)? {
            match k.as_str() {
                "item_id" | "dry_run" | "confirm_token" => (),
                "monitored" if v.is_boolean() => patch[k] = v.clone(),
                "quality_profile" if v.as_str().is_some_and(valid_text) => patch[k] = v.clone(),
                _ => return Err(invalid()),
            }
        }
        if patch == json!({}) {
            return Err(invalid());
        }
        let item = self.control.library_item_provenance(id).await?;
        let old = &item["item"];
        if old["id"].as_str() != Some(id)
            || !old["updated_at"].is_string()
            || crate::is_restricted_catalog_entry(old)
        {
            return Err(MonarrError::Policy("catalog item unavailable".into()));
        }
        let preview = json!({"dry_run":true, "item_id":id,"updated_at":old["updated_at"],
            "current":{"monitored":old["monitored"], "quality_profile":old["quality_profile"]},"changes":patch});
        if preview_only {
            return Ok(self.fence_payload_live(preview).await);
        }
        if let Some(confirm) = self.confirm_review(name, &args, &preview).await? {
            return Ok(confirm);
        }
        let result = self.control.update_library_item(id, patch).await;
        self.audit_and_fence(name, "library_update", false, true, id, result)
            .await
    }

    pub(super) async fn library_bulk_delete(&self, name: &str, args: Value) -> Result<Value> {
        require_unrestricted_roots()?;
        let preview_only = dry_run(&args)?;
        let mut input = args.clone();
        let obj = input.as_object_mut().ok_or_else(invalid)?;
        obj.remove("dry_run");
        obj.remove("confirm_token");
        let selection: Selection = serde_json::from_value(input).map_err(|_| invalid())?;
        let ids = &selection.item_ids;
        if !(1..=200).contains(&ids.len())
            || !ids.iter().all(|id| valid_text(id))
            || ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len()
        {
            return Err(invalid());
        }
        let mut review = self
            .control
            .bulk_catalog_delete_preview(json!({"item_ids":ids}))
            .await?;
        let rows = review["items"].as_array().ok_or_else(invalid)?;
        if rows.len() != ids.len()
            || rows.iter().zip(ids).any(|(r, id)| {
                r["catalog_item_id"].as_str() != Some(id) || crate::is_restricted_catalog_entry(r)
            })
        {
            return Err(MonarrError::Policy(
                "catalog review does not match selected items".into(),
            ));
        }
        review["dry_run"] = json!(true);
        review["delete_files"] = json!(selection.delete_files);
        review["add_exclusion"] = json!(selection.add_exclusion);
        if preview_only {
            return Ok(self.fence_payload_live(review).await);
        }
        let digest = selection
            .review_digest
            .as_deref()
            .filter(|x| !x.is_empty())
            .ok_or_else(invalid)?;
        if review["review_digest"].as_str() != Some(digest)
            || review["db_only_allowed"] != true
            || !(review["disposition"] == "known_safe"
                || (!selection.delete_files && review["disposition"] == "protected"))
        {
            return Err(MonarrError::Policy(
                "catalog review changed or blocked, preview again".into(),
            ));
        }
        if let Some(confirm) = self.confirm_review(name, &args, &review).await? {
            return Ok(confirm);
        }
        let result = self.control.bulk_delete_catalog_items(json!({
            "item_ids":ids,"review_digest":digest,
            "options":{"delete_files":selection.delete_files,"add_import_exclusion":selection.add_exclusion}
        })).await;
        self.audit_and_fence(
            name,
            "library_bulk_delete",
            false,
            true,
            "reviewed removal",
            result,
        )
        .await
    }
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
