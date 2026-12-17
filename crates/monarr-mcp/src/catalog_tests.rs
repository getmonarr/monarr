use super::*;
use crate::{McpCallerPolicy, McpConfig};
use async_trait::async_trait;
use monarr_core::{ModuleDescriptor, ModuleId, ModuleState};
use monarr_kernel::ControlPlane;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    Arc,
};

#[derive(Default)]
struct Library {
    disabled: AtomicBool,
    revision: AtomicUsize,
    writes: AtomicUsize,
}

#[async_trait]
impl ControlPlane for Library {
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
        [
            ModuleId::MediaBooks,
            ModuleId::MediaIllustrated,
            ModuleId::MediaMusic,
        ]
        .map(|id| {
            let enabled = id != ModuleId::MediaBooks || !self.disabled.load(SeqCst);
            ModuleDescriptor {
                id,
                display_name: id.as_str().into(),
                description: String::new(),
                compiled: true,
                enabled,
                state: if enabled {
                    ModuleState::Running
                } else {
                    ModuleState::Disabled
                },
                last_error: None,
            }
        })
        .into()
    }
    async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        let kind = kind.expect("typed lookup");
        Ok(vec![CatalogItem {
            id: kind.as_str().into(),
            kind,
            title: "Sample".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "lossless".into(),
            root_path: "/never-return".into(),
            status: "wanted".into(),
            metadata_json: json!({"secret":"never-return"}),
            created_at: chrono::DateTime::UNIX_EPOCH,
            updated_at: chrono::DateTime::UNIX_EPOCH,
        }])
    }
    async fn library_item_nodes(&self, id: &str) -> Result<Value> {
        Ok(
            json!([{"id":"ed","catalog_item_id":id,"node_kind":"edition","updated_at":self.revision.load(SeqCst),
            "domain_meta":{"language":"en","private":"never-return"}}]),
        )
    }
    async fn library_item_provenance(&self, id: &str) -> Result<Value> {
        Ok(
            json!({"item":{"id":id,"kind":id},"coverage":{"complete":false,"missing":["ed"]},"transfers":["never-return"]}),
        )
    }
    async fn update_library_item(&self, _: &str, req: Value) -> Result<Value> {
        assert_eq!(req, json!({"monitored":false}));
        self.writes.fetch_add(1, SeqCst);
        Ok(req)
    }
    async fn library_node_monitor(&self, _: &str, node: &str, monitored: bool) -> Result<Value> {
        self.writes.fetch_add(1, SeqCst);
        Ok(json!({"id":node,"monitored":monitored}))
    }
    async fn add_library_node(&self, id: &str, mut req: Value) -> Result<Value> {
        assert!(req.get("id").is_none());
        self.writes.fetch_add(1, SeqCst);
        req["id"] = json!("new");
        req["catalog_item_id"] = json!(id);
        Ok(req)
    }
    async fn music_retag_preview(
        &self,
        artist: Option<&str>,
        album: Option<&str>,
    ) -> Result<Value> {
        Ok(json!({"artist":artist,"album":album}))
    }
}

async fn call(m: &McpServer, name: &str, args: Value, p: Option<&McpCallerPolicy>) -> Value {
    let reply = m
        .handle_jsonrpc_with_policy(
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}}),
            p,
        )
        .await
        .unwrap();
    assert!(!reply.to_string().contains("never-return"));
    reply["result"].clone()
}

#[tokio::test]
async fn catalogs_scope_reads_and_validate_music_filters() {
    let m = McpServer::new(Arc::new(Library::default()));
    let p = McpCallerPolicy {
        allowed_tools: vec!["*".into()],
        ..Default::default()
    };
    for (tool, kind) in [
        (BOOKS, "book"),
        (BOOKS, "audiobook"),
        (COMICS, "comic"),
        (COMICS, "manga"),
        (MUSIC, "music"),
    ] {
        let list = call(&m, tool, json!({"kind":kind,"action":"list"}), Some(&p)).await;
        assert_eq!(
            list["structuredContent"]["items"][0]["item_id"], kind,
            "{list}"
        );
        let nodes = call(
            &m,
            tool,
            json!({"kind":kind,"action":"nodes","item_id":kind}),
            Some(&p),
        )
        .await;
        assert_eq!(nodes["structuredContent"]["nodes"][0]["language"], "en");
        let coverage = call(
            &m,
            tool,
            json!({"kind":kind,"action":"coverage","item_id":kind}),
            Some(&p),
        )
        .await;
        assert_eq!(
            coverage["structuredContent"]["coverage"]["missing"][0],
            "ed"
        );
    }
    for args in [
        json!({"action":"list","kind":"manga"}),
        json!({"action":"nodes","kind":"book","item_id":"comic"}),
        json!({"action":"add_node","kind":"book","item_id":"book","node":{"node_kind":"edition","title":"test","id":"existing"}}),
        json!({"action":"add_node","kind":"book","item_id":"book","node":{"node_kind":"issue","title":"test"}}),
        json!({"action":"add_node","kind":"book","item_id":"book","node":{"node_kind":"edition","title":"test","parent_node_id":"another-owner"}}),
    ] {
        assert_eq!(call(&m, BOOKS, args, None).await["isError"], true);
    }
    let retag = call(
        &m,
        MUSIC,
        json!({"action":"retag_preview","artist_id":10,"album_id":"a"}),
        Some(&p),
    )
    .await;
    assert_eq!(retag["structuredContent"]["artist"], "10");
    assert_eq!(retag["structuredContent"]["album"], "a");
    for args in [
        json!({"action":"retag_preview","album_id":false}),
        json!({"action":"monitor_albums","album_ids":[2,"2"],"monitored":true}),
        json!({"action":"history","album_id":-3}),
        json!({"action":"snapshot","artist_id":1.5}),
    ] {
        let r = call(&m, MUSIC, args, None).await;
        assert_eq!(r["isError"], true, "{r}");
        assert_eq!(r["structuredContent"]["category"], "validation", "{r}");
    }
}

#[tokio::test]
async fn catalog_confirmation_rechecks_permissions_generation_and_module() {
    let c = Arc::new(Library::default());
    let m = McpServer::new(c.clone());
    let mut p = McpCallerPolicy {
        allowed_tools: vec![BOOKS.into()],
        actor_id: "operator".into(),
        token_id: "grant".into(),
        allow_destructive: true,
        ..Default::default()
    };
    let mut args =
        json!({"action":"monitor_item","kind":"book","item_id":"book","monitored":false});
    p.allowed_download_roots.push("/downloads".into());
    let root_limited = call(&m, BOOKS, args.clone(), Some(&p)).await;
    assert_eq!(root_limited["structuredContent"]["code"], "POLICY_BLOCKED");
    p.allowed_download_roots.clear();
    let preview = call(&m, BOOKS, args.clone(), Some(&p)).await;
    assert_eq!(
        preview["structuredContent"]["preview"]["change"]["monitored"],
        false
    );
    assert_eq!(
        preview["structuredContent"]["confirmation_required"], true,
        "{preview}"
    );
    args["confirm_token"] = preview["structuredContent"]["confirm_token"].clone();
    p.allow_destructive = false;
    let denied = call(&m, BOOKS, args.clone(), Some(&p)).await;
    assert_eq!(
        denied["structuredContent"]["code"],
        "CAPABILITY_DESTRUCTIVE_DENIED"
    );
    for (name, args) in [
        (
            "monarr_library_add",
            json!({"kind":"book","title":"Sample"}),
        ),
        (MUSIC, json!({"action":"MONITOR_ALBUMS"})),
        (
            "monarr_transition_offline_import",
            json!({"action":"comics_stage"}),
        ),
    ] {
        let restricted = McpCallerPolicy {
            allowed_tools: vec![name.into()],
            ..Default::default()
        };
        assert_eq!(
            call(&m, name, args, Some(&restricted)).await["structuredContent"]["code"],
            "CAPABILITY_DESTRUCTIVE_DENIED"
        );
    }
    p.allow_destructive = true;
    c.disabled.store(true, SeqCst);
    let tools = m
        .handle_jsonrpc(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .await
        .unwrap();
    let names = tools["result"]["tools"].as_array().unwrap();
    assert!(!names.iter().any(|d| d["name"] == BOOKS));
    assert!(names.iter().any(|d| d["name"] == COMICS));
    assert_eq!(
        call(&m, BOOKS, args.clone(), Some(&p)).await["isError"],
        true
    );
    c.disabled.store(false, SeqCst);
    c.revision.fetch_add(1, SeqCst);
    assert_eq!(
        call(&m, BOOKS, args.clone(), Some(&p)).await["isError"],
        true
    );
    args.as_object_mut().unwrap().remove("confirm_token");
    let ro = McpServer::with_config(
        c.clone(),
        McpConfig {
            read_only: true,
            ..Default::default()
        },
    );
    assert_eq!(call(&ro, BOOKS, args.clone(), None).await["isError"], true);
    assert_eq!(c.writes.load(SeqCst), 0);
    for (name, mut args) in [
        (BOOKS, args),
        (
            COMICS,
            json!({"action":"monitor_node","kind":"manga","item_id":"manga","node_id":"ed","monitored":true}),
        ),
        (
            MUSIC,
            json!({"action":"add_node","item_id":"music","node":{"title":"First","node_kind":"track","parent_node_id":"ed","index_number":1}}),
        ),
    ] {
        let prev = call(&m, name, args.clone(), None).await;
        args["confirm_token"] = prev["structuredContent"]["confirm_token"].clone();
        let applied = call(&m, name, args.clone(), None).await;
        assert_eq!(applied["isError"], false, "{applied}");
        assert_eq!(call(&m, name, args, None).await["isError"], true);
    }
    assert_eq!(c.writes.load(SeqCst), 3);
}
