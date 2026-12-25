use super::*;
use monarr_core::{UsenetJobEdit, UsenetJobOperation as Op};
use monarr_kernel::McpHttpAuthContext;
use std::collections::HashMap;
use std::sync::{Mutex as StdMutex, OnceLock};

const READ: &str = "monarr_usenet_job";
const EDIT: &str = "monarr_usenet_job_edit";
const HASH: &str = "1234567890123456789012345678901234567890";
const WHEN: &str = "2026-12-10T15:20:00.123456789Z";
const RESUME_AT: &str = "2026-12-10T16:00:00Z";
const SECRET: &str = "privateFixtureValue";

#[derive(Clone)]
struct FixtureState {
    state: TransferState,
    priority: i32,
    resume_at: Option<DateTime<Utc>>,
    space_blocked: bool,
    editable: bool,
}

impl Default for FixtureState {
    fn default() -> Self {
        Self {
            state: TransferState::Paused,
            priority: 0,
            resume_at: None,
            space_blocked: false,
            editable: true,
        }
    }
}

fn fixture_states() -> &'static StdMutex<HashMap<usize, FixtureState>> {
    static STATES: OnceLock<StdMutex<HashMap<usize, FixtureState>>> = OnceLock::new();
    STATES.get_or_init(|| StdMutex::new(HashMap::new()))
}

pub(super) async fn fixture(
    ctrl: &DummyControl,
    instance: &str,
    hash: &str,
    edit: Option<UsenetJobEdit>,
) -> Result<Value> {
    if instance != "usenet" || hash != HASH {
        return Err(MonarrError::Policy(SECRET.into()));
    }
    let locked = ctrl.cfg.read().await.general.lock_runtime_mutations;
    let key = std::ptr::from_ref(ctrl) as usize;
    let mut guard = fixture_states().lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.entry(key).or_default();
    if let Some(cmd) = edit {
        ctrl.control_calls.fetch_add(1, Ordering::SeqCst);
        assert!(!locked);
        assert!(cmd.remote_id.is_none());
        assert_eq!(cmd.generation, WHEN.parse::<DateTime<Utc>>().unwrap());
        match cmd.operation {
            Op::Schedule {
                priority,
                resume_at,
            } => {
                if priority == -999 {
                    return Err(MonarrError::Policy(SECRET.into()));
                }
                st.priority = priority;
                st.resume_at = resume_at;
            }
            Op::Pause => st.state = TransferState::Paused,
            Op::Resume => st.state = TransferState::Queued,
            _ => panic!("unexpected native queue edit"),
        }
    }
    let actions = if locked || !st.editable {
        json!([])
    } else {
        match st.state {
            TransferState::Queued => json!(["schedule", "pause", "unknown_future_operation"]),
            TransferState::Paused => json!(["schedule", "resume", "unknown_future_operation"]),
            _ => json!([]),
        }
    };
    Ok(json!({
        "instance_id": instance,
        "info_hash": hash,
        "generation": WHEN,
        "actions": actions,
        "schedule": {
            "info_hash": hash,
            "added_at": WHEN,
            "priority": st.priority,
            "resume_at": st.resume_at,
            "eligible_at": st.resume_at,
            "space_blocked": st.space_blocked,
            "editable": st.editable,
            "state": st.state,
            "untrusted_detail": SECRET
        },
        "untrusted_detail": SECRET
    }))
}

fn target() -> Value {
    json!({"instance_id":"usenet","info_hash":HASH})
}

fn edit() -> Value {
    let mut args = target();
    args["generation"] = json!(WHEN);
    args["operation"] = json!({"action":"schedule","priority":1,"resume_at":null});
    args
}

fn message(name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})
}

async fn call(mcp: &McpServer, name: &str, args: Value) -> Value {
    let reply = mcp.handle_jsonrpc(message(name, args)).await.unwrap();
    assert!(!reply.to_string().contains(SECRET));
    reply["result"].clone()
}

#[tokio::test]
async fn mcp_usenet_edit_binds_confirmation_and_rechecks_lock_before_dispatch() {
    let mut cfg = MonarrConfig::default();
    cfg.mcp.read_only = false;
    let ctrl = Arc::new(DummyControl::new(cfg.clone()).with_live_mcp());
    let db = Database::open_in_memory().unwrap();
    let mcp = McpServer::with_config_and_db(ctrl.clone(), cfg.mcp, db.clone());
    let inspected = call(&mcp, READ, target()).await;
    let view = &inspected["structuredContent"];
    assert_eq!(view["instance_id"], "usenet");
    assert_eq!(view["info_hash"], HASH);
    assert_eq!(view["generation"], WHEN);
    assert_eq!(view["actions"], json!(["schedule", "resume"]));
    assert_eq!(view["schedule"]["info_hash"], HASH);
    assert_eq!(view["schedule"]["added_at"], WHEN);
    assert_eq!(view["schedule"]["priority"], 0);
    assert!(view["schedule"]["resume_at"].is_null());
    assert!(view["schedule"]["eligible_at"].is_null());
    assert_eq!(view["schedule"]["space_blocked"], false);
    assert_eq!(view["schedule"]["editable"], true);
    assert_eq!(view["schedule"]["state"], "paused");
    assert_eq!(view["untrusted_external_data"], true);
    assert!(!view.to_string().contains("unknown_future_operation"));
    assert!(!view.to_string().contains("remote_id"));
    let mut args = edit();
    let preview = call(&mcp, EDIT, args.clone()).await;
    let token = preview["structuredContent"]["confirm_token"]
        .as_str()
        .unwrap();
    args["confirm_token"] = json!(token);
    let mut wrong = args.clone();
    wrong["operation"]["priority"] = json!(2);
    assert_eq!(call(&mcp, EDIT, wrong).await["isError"], true);
    ctrl.cfg.write().await.general.lock_runtime_mutations = true;
    let locked = call(&mcp, READ, target()).await;
    assert_eq!(locked["structuredContent"]["actions"], json!([]));
    assert_eq!(call(&mcp, EDIT, args.clone()).await["isError"], true);
    ctrl.cfg.write().await.general.lock_runtime_mutations = false;
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 0);
    let result = call(&mcp, EDIT, args.clone()).await;
    assert_eq!(result["structuredContent"]["schedule"]["priority"], 1);
    assert_eq!(result["structuredContent"]["schedule"]["state"], "paused");
    assert_eq!(call(&mcp, EDIT, args).await["isError"], true);
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 1);
    let audit = db.list_mcp_audit(100).await.unwrap();
    assert!(audit
        .iter()
        .any(|e| e.tool == EDIT && e.confirmed && e.outcome == "ok"));
    assert!(audit
        .iter()
        .all(|e| !e.action.contains(token) && !e.detail.contains(token)));
}

#[tokio::test]
async fn mcp_usenet_rejects_stale_ambiguous_and_unsupported_edits_without_leaking_errors() {
    let ctrl = Arc::new(DummyControl::new(MonarrConfig::default()));
    let db = Database::open_in_memory().unwrap();
    let mcp = McpServer::with_config_and_db(
        ctrl.clone(),
        McpConfig {
            read_only: false,
            require_explicit_confirm_for_destructive: false,
            fence_untrusted_data: false,
            ..Default::default()
        },
        db.clone(),
    );
    for (key, value) in [
        ("instance_id", json!("external-1")),
        ("instance_id", json!("sabnzbd-1")),
        ("instance_id", json!("Usenet")),
        ("instance_id", json!("other")),
        ("remote_id", json!("29")),
        ("remote_id", Value::Null),
        ("generation", json!("2026-12-10T15:20:00.123456788Z")),
        ("password", json!(SECRET)),
        ("operation", json!({"action":"redownload"})),
        ("operation", json!({"action":"retry_processing"})),
        ("operation", json!({"action":"priority","value":1})),
        ("operation", json!({"action":"category","value":"tv"})),
        ("operation", json!({"action":"move","position":"top"})),
        (
            "operation",
            json!({"action":"move_file","position":"top","file_id":"42"}),
        ),
        ("operation", json!({"action":"pause_file","file_id":"42"})),
        ("operation", json!({"action":"resume_file","file_id":"42"})),
        ("operation", json!({"action":"pause","file_id":"42"})),
        ("operation", json!({"action":"resume","extra":SECRET})),
        ("operation", json!({"action":"schedule","priority":0})),
        (
            "operation",
            json!({"action":"schedule","priority":0,"resume_at":null,"extra":SECRET}),
        ),
    ] {
        let mut args = edit();
        args[key] = value;
        assert_eq!(call(&mcp, EDIT, args).await["isError"], true);
    }
    for bad_read in [
        json!({"instance_id":"external-1","info_hash":HASH}),
        json!({"instance_id":"usenet","info_hash":HASH,"remote_id":"29"}),
        edit(),
    ] {
        assert_eq!(call(&mcp, READ, bad_read).await["isError"], true);
    }
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 0);
    let mut args = edit();
    args["operation"] = json!({"action":"schedule","priority":-999,"resume_at":null});
    assert_eq!(call(&mcp, EDIT, args).await["isError"], true);
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 1);
    let audit = db.list_mcp_audit(100).await.unwrap();
    assert!(audit.iter().any(|e| e.outcome == "unconfirmed"));
    assert!(!json!(audit).to_string().contains(SECRET));
}

#[tokio::test]
async fn mcp_usenet_honors_http_context_capability_and_live_read_only() {
    let mut cfg = MonarrConfig::default();
    cfg.mcp.read_only = false;
    let ctrl = Arc::new(DummyControl::new(cfg).with_live_mcp());
    let mcp = McpServer::new(ctrl.clone());
    let raw = serde_json::to_vec(&message(EDIT, edit())).unwrap();
    assert!(mcp.authorize_http_token("invalid").await.unwrap().is_none());
    let unknown = mcp
        .handle_jsonrpc_bytes_with_auth(&raw, Some(McpHttpAuthContext::new(SECRET)))
        .await
        .unwrap();
    assert_eq!(unknown["error"]["code"], -32001);
    assert!(!unknown.to_string().contains(SECRET));
    let mut policy = McpCallerPolicy::default();
    for expected in ["CAPABILITY_SCOPE_DENIED", "CAPABILITY_DESTRUCTIVE_DENIED"] {
        let ctx = McpHttpAuthContext::new(policy.clone());
        let denied = mcp
            .handle_jsonrpc_bytes_with_auth(&raw, Some(ctx))
            .await
            .unwrap();
        assert_eq!(denied["result"]["isError"], true);
        assert!(denied.to_string().contains(expected));
        policy.allowed_tools = vec!["*".into()];
    }
    let list = mcp
        .handle_jsonrpc_with_policy(
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            Some(&policy),
        )
        .await
        .unwrap();
    let defs = list["result"]["tools"].as_array().unwrap();
    let read_def = defs.iter().find(|t| t["name"] == READ).unwrap();
    assert_eq!(read_def["annotations"]["readOnlyHint"], true);
    assert_eq!(
        read_def["inputSchema"]["properties"]["instance_id"]["enum"],
        json!(["usenet"])
    );
    assert!(!read_def.to_string().contains("remote_id"));
    assert!(!defs.iter().any(|t| t["name"] == EDIT));
    let inspected = mcp
        .handle_jsonrpc_with_policy(message(READ, target()), Some(&policy))
        .await
        .unwrap();
    assert_eq!(
        inspected["result"]["structuredContent"]["actions"],
        json!([])
    );
    policy.allow_destructive = true;
    policy
        .allowed_download_roots
        .push(PathBuf::from("/approved"));
    let restricted = mcp
        .handle_jsonrpc_with_policy(message(EDIT, edit()), Some(&policy))
        .await
        .unwrap();
    assert_eq!(restricted["result"]["isError"], true);
    ctrl.cfg.write().await.mcp.read_only = true;
    assert_eq!(
        call(&mcp, READ, target()).await["structuredContent"]["actions"],
        json!([])
    );
    assert_eq!(call(&mcp, EDIT, edit()).await["isError"], true);
    ctrl.cfg.write().await.mcp.toolsets = vec!["media".into()];
    assert_eq!(call(&mcp, READ, target()).await["isError"], true);
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 0);
}

async fn confirm_edit(mcp: &McpServer, mut args: Value) -> Value {
    let preview = call(mcp, EDIT, args.clone()).await;
    assert_eq!(preview["isError"], false);
    assert_eq!(preview["structuredContent"]["confirmation_required"], true);
    assert_eq!(preview["structuredContent"]["dry_run"], true);
    let token = preview["structuredContent"]["confirm_token"]
        .as_str()
        .unwrap();
    assert!(!token.is_empty());
    args["confirm_token"] = json!(token);
    call(mcp, EDIT, args).await
}

#[tokio::test]
async fn mcp_usenet_schedule_and_pause_resume_preserve_state_and_gates() {
    let mut cfg = MonarrConfig::default();
    cfg.mcp.read_only = false;
    let ctrl = Arc::new(DummyControl::new(cfg).with_live_mcp());
    let mcp = McpServer::new(ctrl.clone());

    let initial = call(&mcp, READ, target()).await;
    assert_eq!(initial["isError"], false);
    assert_eq!(initial["structuredContent"]["schedule"]["state"], "paused");
    assert_eq!(
        initial["structuredContent"]["actions"],
        json!(["schedule", "resume"])
    );

    let mut sched_args = target();
    sched_args["generation"] = json!(WHEN);
    sched_args["operation"] = json!({"action":"schedule","priority":5,"resume_at":RESUME_AT});
    let scheduled = confirm_edit(&mcp, sched_args).await;
    assert_eq!(scheduled["isError"], false);
    assert_eq!(scheduled["structuredContent"]["schedule"]["priority"], 5);
    assert_eq!(
        scheduled["structuredContent"]["schedule"]["resume_at"],
        RESUME_AT
    );
    assert_eq!(
        scheduled["structuredContent"]["schedule"]["eligible_at"],
        RESUME_AT
    );
    assert_eq!(
        scheduled["structuredContent"]["schedule"]["state"],
        "paused"
    );
    assert_eq!(
        scheduled["structuredContent"]["actions"],
        json!(["schedule", "resume"])
    );
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 1);

    let mut pause_while_paused = target();
    pause_while_paused["generation"] = json!(WHEN);
    pause_while_paused["operation"] = json!({"action":"pause"});
    assert_eq!(call(&mcp, EDIT, pause_while_paused).await["isError"], true);
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 1);

    let mut resume_args = target();
    resume_args["generation"] = json!(WHEN);
    resume_args["operation"] = json!({"action":"resume"});
    let resumed = confirm_edit(&mcp, resume_args).await;
    assert_eq!(resumed["isError"], false);
    assert_eq!(resumed["structuredContent"]["schedule"]["state"], "queued");
    assert_eq!(
        resumed["structuredContent"]["actions"],
        json!(["schedule", "pause"])
    );
    assert_eq!(resumed["structuredContent"]["schedule"]["priority"], 5);
    assert_eq!(
        resumed["structuredContent"]["schedule"]["resume_at"],
        RESUME_AT
    );
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 2);

    let after_resume = call(&mcp, READ, target()).await;
    assert_eq!(after_resume["isError"], false);
    assert_eq!(
        after_resume["structuredContent"]["schedule"]["state"],
        "queued"
    );
    assert_eq!(after_resume["structuredContent"]["schedule"]["priority"], 5);
    assert_eq!(
        after_resume["structuredContent"]["schedule"]["resume_at"],
        RESUME_AT
    );
    assert_eq!(
        after_resume["structuredContent"]["actions"],
        json!(["schedule", "pause"])
    );

    let mut resume_while_queued = target();
    resume_while_queued["generation"] = json!(WHEN);
    resume_while_queued["operation"] = json!({"action":"resume"});
    assert_eq!(call(&mcp, EDIT, resume_while_queued).await["isError"], true);
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 2);

    let mut pause_args = target();
    pause_args["generation"] = json!(WHEN);
    pause_args["operation"] = json!({"action":"pause"});
    let paused = confirm_edit(&mcp, pause_args).await;
    assert_eq!(paused["isError"], false);
    assert_eq!(paused["structuredContent"]["schedule"]["state"], "paused");
    assert_eq!(
        paused["structuredContent"]["actions"],
        json!(["schedule", "resume"])
    );
    assert_eq!(paused["structuredContent"]["schedule"]["priority"], 5);
    assert_eq!(
        paused["structuredContent"]["schedule"]["resume_at"],
        RESUME_AT
    );
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 3);

    let after_pause = call(&mcp, READ, target()).await;
    assert_eq!(after_pause["isError"], false);
    assert_eq!(
        after_pause["structuredContent"]["schedule"]["state"],
        "paused"
    );
    assert_eq!(after_pause["structuredContent"]["schedule"]["priority"], 5);
    assert_eq!(
        after_pause["structuredContent"]["schedule"]["resume_at"],
        RESUME_AT
    );
    assert_eq!(
        after_pause["structuredContent"]["actions"],
        json!(["schedule", "resume"])
    );

    let mut clear_args = target();
    clear_args["generation"] = json!(WHEN);
    clear_args["operation"] = json!({"action":"schedule","priority":0,"resume_at":null});
    let cleared = confirm_edit(&mcp, clear_args).await;
    assert_eq!(cleared["isError"], false);
    assert_eq!(cleared["structuredContent"]["schedule"]["priority"], 0);
    assert!(cleared["structuredContent"]["schedule"]["resume_at"].is_null());
    assert!(cleared["structuredContent"]["schedule"]["eligible_at"].is_null());
    assert_eq!(cleared["structuredContent"]["schedule"]["state"], "paused");
    assert_eq!(
        cleared["structuredContent"]["actions"],
        json!(["schedule", "resume"])
    );
    assert_eq!(ctrl.control_calls.load(Ordering::SeqCst), 4);
}
