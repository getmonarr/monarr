use super::*;
use crate::{McpCallerPolicy, McpConfig};
use async_trait::async_trait;
use monarr_core::{ModuleDescriptor, ModuleId, TransferBackendKind, TransferInfo, TransferState};
use monarr_kernel::{control::JobMetrics, ControlPlane};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    Arc,
};

const TRANSFER: &str = "monarr_transfer_recovery";
const RETENTION: &str = "monarr_retention_recovery";
const QUEUE: &str = "monarr_retention_queue";
const BULK: &str = "monarr_library_bulk_delete";
const UPDATE: &str = "monarr_library_update";

#[derive(Default)]
struct Catalog {
    locked: AtomicBool,
    retention_disabled: AtomicBool,
    revision: AtomicUsize,
    writes: AtomicUsize,
}

#[async_trait]
impl ControlPlane for Catalog {
    async fn status_json(&self) -> Result<Value> {
        unreachable!()
    }
    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        if self.retention_disabled.load(SeqCst) {
            return vec![ModuleDescriptor {
                id: ModuleId::Retention,
                display_name: "Retention".into(),
                description: String::new(),
                compiled: true,
                enabled: false,
                state: monarr_core::ModuleState::Disabled,
                last_error: None,
            }];
        }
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
    async fn live_mcp_config(&self) -> Option<McpConfig> {
        Some(McpConfig {
            read_only: self.locked.load(SeqCst),
            require_explicit_confirm_for_destructive: true,
            ..Default::default()
        })
    }
    async fn job_metrics(&self) -> Result<JobMetrics> {
        Ok(JobMetrics { active: 2, held: 1 })
    }
    async fn list_staging_receipts(&self) -> Result<Value> {
        Ok(json!({"count":1, "receipts":[{"receipt_id":"abc"}]}))
    }
    async fn restore_staging_receipt(&self, id: &str, dry: bool) -> Result<Value> {
        assert_eq!(id, "abc");
        if !dry {
            self.writes.fetch_add(1, SeqCst);
        }
        Ok(
            json!({"dry_run":dry,"eligible":true,"would_restore":dry,"restored":!dry,
            "receipt":{"receipt_id":id,"revision":self.revision.load(SeqCst)}}),
        )
    }
    async fn retention_queue_list(&self, _: Option<&str>) -> Result<Value> {
        Ok(
            json!([{"id":"rq:aa","status":"pruned","verdict_json":{"raw":"never-return"}},{"id":"rq:bb","status":"queued"}]),
        )
    }
    async fn retention_queue_execute_reviewed(
        &self,
        dry: Option<bool>,
        principal: &str,
        rd: Option<&str>,
        pd: Option<&str>,
    ) -> Result<Value> {
        assert!(!self.retention_disabled.load(SeqCst));
        let dry = dry.unwrap();
        let review = monarr_core::compute_policy_digest(principal, None);
        let policy = format!("{:064x}", self.revision.load(SeqCst));
        if dry {
            assert_eq!((rd, pd), (None, None));
        } else {
            if rd != Some(&review) || pd != Some(&policy) {
                return Err(MonarrError::Policy("never-return".into()));
            }
            self.writes.fetch_add(1, SeqCst);
        }
        Ok(json!({
            "dry_run":dry, "review_digest":review, "policy_digest":policy,
            "evaluated":2, "pruned":usize::from(!dry), "would_prune":usize::from(dry),
            "blocked":1, "deferred_watched":0, "entries":[
                {"id":"rq:one", "catalog_item_id":"one", "outcome":"blocked", "reasons":["never-return"]},
                {"id":"rq:two", "catalog_item_id":"two", "outcome":if dry {"would_prune"} else {"pruned"}, "files":1, "files_removed":1}
            ]
        }))
    }
    async fn retention_queue_restore(&self, id: &str, dry: Option<bool>) -> Result<Value> {
        assert_eq!(id, "rq:aa");
        let dry = dry.unwrap();
        if !dry {
            self.writes.fetch_add(1, SeqCst);
        }
        Ok(
            json!({"dry_run":dry,"operation":"aa","would_restore":usize::from(dry),"restored":usize::from(!dry)}),
        )
    }
    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(vec![
            TransferInfo {
                instance_id: "usenet".into(),
                backend: TransferBackendKind::Usenet,
                name: "never-return".into(),
                state: TransferState::Error,
                info_hash: "a".repeat(40),
                save_path: std::env::temp_dir(),
                ..Default::default()
            },
            TransferInfo {
                instance_id: "other".into(),
                backend: TransferBackendKind::Qbittorrent,
                ..Default::default()
            },
        ])
    }
    async fn library_item_provenance(&self, id: &str) -> Result<Value> {
        Ok(
            json!({"item":{"id":id,"monitored":true,"updated_at":self.revision.load(SeqCst).to_string()}}),
        )
    }
    async fn update_library_item(&self, id: &str, patch: Value) -> Result<Value> {
        assert_eq!(id, "a");
        assert_eq!(patch, json!({"monitored":false}));
        self.writes.fetch_add(1, SeqCst);
        Ok(patch)
    }
    async fn bulk_catalog_delete_preview(&self, req: Value) -> Result<Value> {
        assert_eq!(req["item_ids"], json!(["a", "b"]));
        Ok(
            json!({"items":[{"catalog_item_id":"a"},{"catalog_item_id":"b"}],
            "disposition":"protected","db_only_allowed":true,"review_digest":self.revision.load(SeqCst).to_string()}),
        )
    }
    async fn bulk_delete_catalog_items(&self, req: Value) -> Result<Value> {
        assert_eq!(
            req["options"],
            json!({"delete_files":false,"add_import_exclusion":true})
        );
        assert_eq!(req["review_digest"], json!("0"));
        self.writes.fetch_add(1, SeqCst);
        Ok(json!({"failed_count":1,"deleted_count":1}))
    }
}

async fn rpc(m: &McpServer, name: &str, args: Value, p: &McpCallerPolicy) -> Value {
    let reply = m
        .handle_jsonrpc_with_policy(
            json!({"jsonrpc":"2.0","id":17,"method":"tools/call",
        "params":{"name":name,"arguments":args}}),
            Some(p),
        )
        .await
        .unwrap();
    assert!(!reply.to_string().contains("never-return"));
    reply["result"].clone()
}

fn caller() -> McpCallerPolicy {
    McpCallerPolicy {
        allowed_tools: vec!["*".into()],
        actor_id: "agent".into(),
        token_id: "fixture".into(),
        allow_destructive: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn retention_queue_requires_current_caller_review_and_masks_holds() {
    let c = Arc::new(Catalog::default());
    let m = McpServer::new(c.clone());
    let mut p = caller();
    c.retention_disabled.store(true, SeqCst);
    assert_eq!(rpc(&m, QUEUE, json!({}), &p).await["isError"], true);
    c.retention_disabled.store(false, SeqCst);
    p.allowed_download_roots = vec![std::env::temp_dir()];
    assert_eq!(rpc(&m, QUEUE, json!({}), &p).await["isError"], true);
    p.allowed_download_roots.clear();
    for bad in [
        json!({"dry_run":false}),
        json!({"dry_run":"false"}),
        json!({"operation":"rq:two"}),
        json!({"principal":"other"}),
        json!({"dry_run":false,"policy_digest":"a".repeat(64)}),
    ] {
        assert_eq!(rpc(&m, QUEUE, bad, &p).await["isError"], true);
    }
    p.allow_destructive = false;
    let preview = rpc(&m, QUEUE, json!({}), &p).await;
    let plan = &preview["structuredContent"];
    assert_eq!(plan["would_prune"], 1, "{preview}");
    assert_eq!(plan["blocked"], 1);
    assert!(plan["confirm_token"].is_null());
    let apply = json!({"dry_run":false, "review_digest":plan["review_digest"],"policy_digest":plan["policy_digest"]});
    assert_eq!(
        rpc(&m, QUEUE, apply.clone(), &p).await["structuredContent"]["code"],
        "CAPABILITY_DESTRUCTIVE_DENIED"
    );
    p.allow_destructive = true;
    let pending = rpc(&m, QUEUE, apply.clone(), &p).await;
    assert_eq!(pending["structuredContent"]["preview"]["would_prune"], 1);
    let mut submit = apply.clone();
    submit["confirm_token"] = pending["structuredContent"]["confirm_token"].clone();
    assert!(submit["confirm_token"].is_string());
    for key in ["review_digest", "policy_digest"] {
        let mut changed = submit.clone();
        changed[key] = json!("e".repeat(64));
        assert_eq!(rpc(&m, QUEUE, changed, &p).await["isError"], true);
    }
    p.token_id = "new-grant".into();
    assert_eq!(rpc(&m, QUEUE, submit.clone(), &p).await["isError"], true);
    p = caller();
    c.locked.store(true, SeqCst);
    assert_eq!(rpc(&m, QUEUE, submit.clone(), &p).await["isError"], true);
    c.locked.store(false, SeqCst);
    c.revision.store(1, SeqCst);
    assert_eq!(rpc(&m, QUEUE, submit.clone(), &p).await["isError"], true);
    assert_eq!(rpc(&m, QUEUE, apply.clone(), &p).await["isError"], true);
    assert_eq!(c.writes.load(SeqCst), 0);
    c.revision.store(0, SeqCst);
    let next = rpc(&m, QUEUE, apply, &p).await;
    submit["confirm_token"] = next["structuredContent"]["confirm_token"].clone();
    assert_eq!(
        rpc(&m, QUEUE, submit.clone(), &p).await["structuredContent"]["pruned"],
        1
    );
    assert_eq!(rpc(&m, QUEUE, submit, &p).await["isError"], true);
    assert_eq!(c.writes.load(SeqCst), 1);
}

#[tokio::test]
async fn recovery_permissions_and_restart_invalidate_pending_restore() {
    let c = Arc::new(Catalog::default());
    let m = McpServer::new(c.clone());
    let mut p = caller();
    assert_eq!(
        rpc(&m, "monarr_recovery_status", json!({}), &p).await["structuredContent"]["held"],
        1
    );
    for (tool, mut args) in [
        (TRANSFER, json!({"action":"restore","receipt_id":"abc"})),
        (RETENTION, json!({"action":"restore","operation":"rq:aa"})),
    ] {
        assert_eq!(
            rpc(&m, tool, json!({"action":"list"}), &p).await["structuredContent"]["count"],
            1
        );
        let preview = rpc(&m, tool, args.clone(), &p).await;
        assert_eq!(preview["structuredContent"]["dry_run"], true, "{preview}");
        args["dry_run"] = json!(false);
        let confirm = rpc(&m, tool, args.clone(), &p).await;
        args["confirm_token"] = confirm["structuredContent"]["confirm_token"].clone();
        assert!(args["confirm_token"].is_string(), "{confirm}");
        p.allow_destructive = false;
        assert_eq!(
            rpc(&m, tool, args.clone(), &p).await["structuredContent"]["code"],
            "CAPABILITY_DESTRUCTIVE_DENIED"
        );
        p.allow_destructive = true;
        c.locked.store(true, SeqCst);
        assert_eq!(rpc(&m, tool, args.clone(), &p).await["isError"], true);
        c.locked.store(false, SeqCst);
        let reopened = McpServer::new(c.clone());
        assert_eq!(
            rpc(&reopened, tool, args.clone(), &p).await["isError"],
            true
        );
        assert_eq!(rpc(&m, tool, args.clone(), &p).await["isError"], false);
        assert_eq!(rpc(&m, tool, args, &p).await["isError"], true);
    }
    assert_eq!(c.writes.load(SeqCst), 2);
}

#[tokio::test]
async fn stale_receipts_and_changed_library_reviews_cannot_apply() {
    let c = Arc::new(Catalog::default());
    let m = McpServer::new(c.clone());
    let mut p = caller();
    for (tool, mut args) in [
        (
            TRANSFER,
            json!({"action":"restore","receipt_id":"abc","dry_run":false}),
        ),
        (
            UPDATE,
            json!({"item_id":"a","monitored":false,"dry_run":false}),
        ),
        (
            BULK,
            json!({"item_ids":["a","b"],"dry_run":false,"review_digest":"0","add_exclusion":true}),
        ),
    ] {
        let confirmation = rpc(&m, tool, args.clone(), &p).await;
        args["confirm_token"] = confirmation["structuredContent"]["confirm_token"].clone();
        assert!(args["confirm_token"].is_string(), "{confirmation}");
        c.revision.store(1, SeqCst);
        assert_eq!(rpc(&m, tool, args.clone(), &p).await["isError"], true);
        c.revision.store(0, SeqCst);
        p.token_id = "different".into();
        assert_eq!(rpc(&m, tool, args.clone(), &p).await["isError"], true);
        p.token_id = "fixture".into();
        let done = rpc(&m, tool, args, &p).await;
        assert_eq!(done["isError"], false, "{done}");
        if tool == BULK {
            assert_eq!(done["structuredContent"]["failed_count"], 1);
        }
    }
    for (tool, args) in [
        (TRANSFER, json!({"action":"restore","receipt_id":"../bad"})),
        (
            TRANSFER,
            json!({"action":"restore","receipt_id":"abc","path":"/bad"}),
        ),
        (
            UPDATE,
            json!({"item_id":"a","monitored":true,"root_path":"/bad"}),
        ),
        (
            BULK,
            json!({"item_ids":["a","b"],"dry_run":false,"review_digest":"0","delete_files":true}),
        ),
        (BULK, json!({"item_ids":["a","b"],"dry_run":false})),
        (BULK, json!({"item_ids":["a","b"],"dry_run":null})),
    ] {
        assert_eq!(rpc(&m, tool, args, &p).await["isError"], true);
    }
    assert_eq!(c.writes.load(SeqCst), 3);
}

#[tokio::test]
async fn native_queue_and_policy_edits_respect_capability_scope() {
    let m = McpServer::new(Arc::new(Catalog::default()));
    let mut p = caller();
    p.allow_destructive = false;
    let page = rpc(&m, "monarr_usenet_queue", json!({"state":"error"}), &p).await;
    assert_eq!(page["structuredContent"]["total"], 1, "{page}");
    assert_eq!(
        page["structuredContent"]["jobs"][0]["instance_id"],
        "usenet"
    );
    p.allowed_download_roots = vec![std::env::temp_dir().join("unrelated-scope")];
    assert_eq!(
        rpc(&m, "monarr_usenet_queue", json!({}), &p).await["structuredContent"]["total"],
        0
    );
    assert_eq!(
        rpc(&m, "monarr_transfers_list", json!({}), &p).await["structuredContent"]["total"],
        0
    );
    assert_eq!(
        rpc(&m, TRANSFER, json!({"action":"list"}), &p).await["isError"],
        true
    );
    for (tool, args) in [
        ("monarr_usenet_policy", json!({"action":"Pause"})),
        (
            "monarr_library_files_edit",
            json!({"action":"edit","updates":[{"id":1}]}),
        ),
        (
            UPDATE,
            json!({"item_id":"a","monitored":false,"dry_run":false}),
        ),
        (BULK, json!({"item_ids":["a"],"dry_run":false})),
    ] {
        assert_eq!(
            rpc(&m, tool, args, &p).await["structuredContent"]["code"],
            "CAPABILITY_DESTRUCTIVE_DENIED"
        );
    }
    for args in [
        json!({"action":"speed_limit"}),
        json!({"action":"speed_limit","bytes_per_second":"unlimited"}),
        json!({"action":"resume","clear_manual":"true"}),
    ] {
        assert_eq!(
            rpc(&m, "monarr_usenet_policy", args, &caller()).await["isError"],
            true
        );
    }
}
