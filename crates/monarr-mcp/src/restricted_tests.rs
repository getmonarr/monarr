use crate::{McpCallerPolicy, McpServer};
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::McpConfig;
use monarr_core::{
    CatalogItem, MediaKind, ModuleDescriptor, ModuleId, MonarrConfig, MonarrError, Result,
    SearchQuery, TransferBackendKind, TransferInfo, TransferState,
};
use monarr_db::{rusqlite::params, Database};
use monarr_kernel::{ControlPlane, McpHttpAuthContext, McpHttpBridge};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const PUBLIC_ID: &str = "tv-public-dummy-1";
const PUBLIC_TITLE: &str = "Public Dummy Series";
const RESTRICTED_ID: &str = "ad-restricted-dummy-1";
const RESTRICTED_CANARY_TITLE: &str = "Restricted Dummy Item Canary";
const RESTRICTED_CANARY_PATH: &str = "/restricted/dummy-canary-root";

fn sample_public_item() -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: PUBLIC_ID.into(),
        kind: MediaKind::Tv,
        title: PUBLIC_TITLE.into(),
        year: Some(2025),
        external_id: Some("tvdb:900001".into()),
        monitored: true,
        quality_profile: "uhd-remux".into(),
        root_path: PathBuf::from("/media/tv/public-dummy"),
        status: "continuing".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn sample_restricted_item() -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: RESTRICTED_ID.into(),
        kind: MediaKind::Adult,
        title: RESTRICTED_CANARY_TITLE.into(),
        year: Some(2025),
        external_id: Some("dummy:restricted-1".into()),
        monitored: false,
        quality_profile: "default".into(),
        root_path: PathBuf::from(RESTRICTED_CANARY_PATH),
        status: "wanted".into(),
        metadata_json: json!({ "note": "dummy restricted metadata" }),
        created_at: now,
        updated_at: now,
    }
}

struct RestrictedCatalogTestControl {
    items: Vec<CatalogItem>,
    transfers: Vec<TransferInfo>,
    mutations: AtomicUsize,
}

impl RestrictedCatalogTestControl {
    fn new(public_root: PathBuf, restricted_root: PathBuf) -> Self {
        let now = Utc::now();
        Self {
            items: vec![sample_public_item(), sample_restricted_item()],
            transfers: vec![
                TransferInfo {
                    id: "tr-public-1".into(),
                    info_hash: "aaaa1111bbbb2222cccc3333dddd4444eeee5555".into(),
                    name: "Public.Dummy.Release.S01E01".into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "qbit-main".into(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("tracker.example".into()),
                    save_path: public_root.join("Public.Dummy.Release.S01E01"),
                    total_bytes: 1024,
                    downloaded_bytes: 1024,
                    progress: 1.0,
                    added_at: now,
                    ..Default::default()
                },
                TransferInfo {
                    id: "tr-restricted-1".into(),
                    info_hash: "9999888877776666555544443333222211110000".into(),
                    name: RESTRICTED_CANARY_TITLE.into(),
                    backend: TransferBackendKind::Qbittorrent,
                    instance_id: "qbit-main".into(),
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("tracker.example".into()),
                    save_path: restricted_root.join("restricted-dummy-file"),
                    total_bytes: 2048,
                    downloaded_bytes: 2048,
                    progress: 1.0,
                    added_at: now,
                    ..Default::default()
                },
            ],
            mutations: AtomicUsize::new(0),
        }
    }

    fn find_item(&self, id: &str) -> Option<&CatalogItem> {
        self.items.iter().find(|it| it.id == id)
    }
}

#[async_trait]
impl ControlPlane for RestrictedCatalogTestControl {
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "status": "ok" }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        Vec::new()
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        Ok(ModuleDescriptor {
            id,
            display_name: id.as_str().into(),
            description: String::new(),
            compiled: true,
            enabled,
            state: monarr_core::ModuleState::Running,
            last_error: None,
        })
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        MonarrConfig::default().to_redacted_json()
    }

    async fn patch_config(&self, _patch: Value) -> Result<Value> {
        Ok(json!({}))
    }

    async fn list_library(&self, kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
        Ok(self
            .items
            .iter()
            .filter(|it| kind.is_none_or(|k| it.kind == k))
            .cloned()
            .collect())
    }

    async fn add_library_item(&self, _req: Value) -> Result<CatalogItem> {
        self.mutations.fetch_add(1, Ordering::SeqCst);
        Ok(sample_public_item())
    }

    async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
        let items: Vec<Value> = self
            .items
            .iter()
            .filter(|it| it.kind == kind)
            .map(|it| serde_json::to_value(it).unwrap_or(Value::Null))
            .collect();
        Ok(json!({
            "kind": kind.as_str(),
            "count": items.len(),
            "items": items
        }))
    }

    async fn search_indexers(&self, _query: SearchQuery) -> Result<Value> {
        Ok(json!({
            "count": 2,
            "results": [
                {
                    "id": "rel-public-1",
                    "kind": "tv",
                    "title": "Public.Dummy.Series.S01E01.1080p"
                },
                {
                    "id": "rel-restricted-1",
                    "kind": "adult",
                    "title": RESTRICTED_CANARY_TITLE
                }
            ]
        }))
    }

    async fn interactive_search(&self, item_id: &str, _req: Value) -> Result<Value> {
        let item = self
            .find_item(item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{item_id}' not found")))?;
        Ok(json!({
            "item": item,
            "candidates": []
        }))
    }

    async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
        let item = self
            .find_item(item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{item_id}' not found")))?;
        Ok(serde_json::to_value(item).unwrap_or(Value::Null))
    }

    async fn movie_detail(&self, item_id: &str) -> Result<Value> {
        let item = self
            .find_item(item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{item_id}' not found")))?;
        Ok(serde_json::to_value(item).unwrap_or(Value::Null))
    }

    async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
        let item = self
            .find_item(item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{item_id}' not found")))?;
        Ok(json!({
            "catalog_item": item,
            "transfers": []
        }))
    }

    async fn catalog_delete_preview(&self, item_id: &str) -> Result<Value> {
        let item = self
            .find_item(item_id)
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{item_id}' not found")))?;
        Ok(json!({
            "item_id": item.id,
            "kind": item.kind.as_str(),
            "title": item.title,
            "files": []
        }))
    }

    async fn delete_catalog_item(&self, item_id: &str, _opts: Value) -> Result<Value> {
        self.mutations.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "deleted": true, "item_id": item_id }))
    }

    async fn wanted_missing(&self, kind: Option<MediaKind>) -> Result<Value> {
        let items: Vec<Value> = self
            .items
            .iter()
            .filter(|it| kind.is_none_or(|k| it.kind == k))
            .map(|it| serde_json::to_value(it).unwrap_or(Value::Null))
            .collect();
        Ok(json!({ "count": items.len(), "items": items }))
    }

    async fn list_import_lists(&self, kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!({ "kind": kind.map(|k| k.as_str()), "items": [] }))
    }

    async fn quality_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([]))
    }

    async fn custom_formats_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([]))
    }

    async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([]))
    }

    async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([]))
    }

    async fn naming_config_get(&self, _kind: MediaKind) -> Result<Value> {
        Ok(json!({}))
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.transfers.clone())
    }

    async fn ecosystem_overview(&self) -> Result<Value> {
        Ok(json!({
            "catalog": {
                "count": 2,
                "items": [
                    serde_json::to_value(sample_public_item()).unwrap_or(Value::Null),
                    serde_json::to_value(sample_restricted_item()).unwrap_or(Value::Null),
                ]
            },
            "queue": [
                {
                    "id": "eco-q-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE
                },
                {
                    "id": "eco-q-res-1",
                    "item": {
                        "id": RESTRICTED_ID,
                        "media_kind": "xxx",
                        "title": RESTRICTED_CANARY_TITLE,
                        "root_path": RESTRICTED_CANARY_PATH
                    }
                }
            ],
            "job_counts": {
                "total": 2,
                "records": [
                    {
                        "id": "eco-job-pub-1",
                        "kind": "tv",
                        "title": PUBLIC_TITLE,
                        "status": "completed"
                    },
                    {
                        "id": "eco-job-res-1",
                        "catalogItem": {
                            "id": RESTRICTED_ID,
                            "kind": "adult",
                            "title": RESTRICTED_CANARY_TITLE,
                            "root_path": RESTRICTED_CANARY_PATH
                        },
                        "status": "completed"
                    }
                ]
            }
        }))
    }

    async fn telemetry_summary(&self) -> Result<Value> {
        Ok(json!({
            "count": 2,
            "entries": [
                {
                    "id": "tel-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE
                },
                {
                    "id": "tel-res-1",
                    "mediaKind": "  XxX ",
                    "title": RESTRICTED_CANARY_TITLE,
                    "root_path": RESTRICTED_CANARY_PATH
                }
            ]
        }))
    }

    async fn activity_queue(&self) -> Result<Value> {
        Ok(json!({
            "count": 3,
            "queue": [
                {
                    "id": "q-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE
                },
                {
                    "id": "q-res-legacy",
                    "kind": "xxx",
                    "title": RESTRICTED_CANARY_TITLE
                },
                {
                    "id": "q-res-nested",
                    "catalog_item": {
                        "id": RESTRICTED_ID,
                        "mediaKind": "  AdUlT ",
                        "title": RESTRICTED_CANARY_TITLE,
                        "root_path": RESTRICTED_CANARY_PATH
                    }
                }
            ]
        }))
    }

    async fn blocklist_list(&self, _item_id: Option<&str>) -> Result<Value> {
        Ok(json!({
            "count": 2,
            "blocklist": [
                {
                    "id": "bl-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE
                },
                {
                    "id": "bl-res-1",
                    "catalogItem": {
                        "id": RESTRICTED_ID,
                        "media_kind": "XxX",
                        "title": RESTRICTED_CANARY_TITLE,
                        "root_path": RESTRICTED_CANARY_PATH
                    }
                }
            ]
        }))
    }

    async fn list_requests(&self) -> Result<Value> {
        Ok(json!({
            "count": 3,
            "total": 3,
            "requests": [
                {
                    "id": "req-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE
                },
                {
                    "id": "req-res-legacy",
                    "media_kind": "xxx",
                    "title": RESTRICTED_CANARY_TITLE
                },
                {
                    "id": "req-res-nested",
                    "request": {
                        "id": RESTRICTED_ID,
                        "kind": "  ADULT ",
                        "title": RESTRICTED_CANARY_TITLE,
                        "root_path": RESTRICTED_CANARY_PATH
                    }
                }
            ]
        }))
    }

    async fn seerr_list_issues(&self, _filter: Value) -> Result<Value> {
        Ok(json!({
            "count": 2,
            "issues": [
                {
                    "id": "iss-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE
                },
                {
                    "id": "iss-res-1",
                    "item": {
                        "id": RESTRICTED_ID,
                        "kind": "adult",
                        "title": RESTRICTED_CANARY_TITLE,
                        "root_path": RESTRICTED_CANARY_PATH
                    }
                }
            ]
        }))
    }

    async fn cleanuperr_history(&self, _limit: usize) -> Result<Value> {
        Ok(json!({
            "count": 2,
            "returned": 2,
            "records": [
                {
                    "id": "cl-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE,
                    "action": "removed"
                },
                {
                    "id": "cl-res-1",
                    "catalog_item": {
                        "id": RESTRICTED_ID,
                        "mediaKind": "adult",
                        "title": RESTRICTED_CANARY_TITLE,
                        "root_path": RESTRICTED_CANARY_PATH
                    },
                    "action": "removed"
                }
            ]
        }))
    }

    async fn postprocess_list_jobs(&self, _status: Option<&str>, _limit: usize) -> Result<Value> {
        Ok(json!({
            "count": 2,
            "total": 2,
            "records": [
                {
                    "id": "pp-pub-1",
                    "kind": "tv",
                    "title": PUBLIC_TITLE,
                    "status": "completed"
                },
                {
                    "id": "pp-res-1",
                    "catalog_item": {
                        "id": RESTRICTED_ID,
                        "kind": "adult",
                        "title": RESTRICTED_CANARY_TITLE,
                        "root_path": RESTRICTED_CANARY_PATH
                    },
                    "status": "completed"
                }
            ]
        }))
    }
}

async fn seed_db_with_public_and_restricted_rows(db: &Database) {
    let public_item = sample_public_item();
    db.upsert_catalog_item(&public_item).await.unwrap();

    // MediaKind::Adult is rejected by upsert_catalog_item; seed legacy restricted row directly.
    let restricted = sample_restricted_item();
    db.with_conn(move |conn| {
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                restricted.id,
                restricted.kind.as_str(),
                restricted.title,
                restricted.year.map(i64::from),
                restricted.external_id,
                i64::from(restricted.monitored),
                restricted.quality_profile,
                restricted.root_path.to_string_lossy().into_owned(),
                restricted.status,
                restricted.metadata_json.to_string(),
                restricted.created_at.to_rfc3339(),
                restricted.updated_at.to_rfc3339(),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn restricted_catalog_rows_are_blocked_across_lists_search_and_guessed_ids() {
    assert!(MediaKind::Adult.is_restricted());
    assert!(MediaKind::Adult.ensure_public_catalog().is_err());

    let db = Database::open_in_memory().unwrap();
    seed_db_with_public_and_restricted_rows(&db).await;

    // DB-level catalog gates also hide the seeded restricted row while keeping public rows visible.
    let db_items = db.list_catalog_items(None).await.unwrap();
    assert_eq!(db_items.len(), 1);
    assert_eq!(db_items[0].id, PUBLIC_ID);
    assert!(db.get_catalog_item(RESTRICTED_ID).await.unwrap().is_none());

    let ctrl = Arc::new(RestrictedCatalogTestControl::new(
        PathBuf::from("/tmp/monarr-public-dummy"),
        PathBuf::from("/tmp/monarr-restricted-dummy"),
    ));
    let mcp = McpServer::with_config_and_db(
        ctrl.clone(),
        McpConfig {
            read_only: false,
            require_explicit_confirm_for_destructive: true,
            fence_untrusted_data: true,
            ..Default::default()
        },
        db,
    );

    // 1. Lists: unfiltered monarr_library_list and monarr_wanted_list strip restricted rows and adjust count.
    for (id, tool, args) in [
        (1, "monarr_library_list", json!({})),
        (2, "monarr_wanted_list", json!({ "mode": "missing" })),
    ] {
        let resp = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }))
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false, "{tool}: {resp}");
        let sc = &resp["result"]["structuredContent"];
        assert_eq!(sc["count"], 1, "{tool} must not leak restricted row count");
        let items = sc["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], PUBLIC_ID);
        let serialized = resp.to_string();
        assert!(!serialized.contains(RESTRICTED_ID));
        assert!(!serialized.contains(RESTRICTED_CANARY_TITLE));
        assert!(!serialized.contains(RESTRICTED_CANARY_PATH));
    }

    // Explicit restricted kind ("adult" or "xxx") fails closed with POLICY_BLOCKED and no canary content.
    for (idx, (tool, kind_arg)) in [
        ("monarr_library_list", "adult"),
        ("monarr_library_list", "xxx"),
        ("monarr_library_wall", "adult"),
        ("monarr_wanted_list", "adult"),
        ("monarr_import_lists", "adult"),
        ("monarr_profiles_list", "adult"),
        ("monarr_scoring_explain", "adult"),
        ("monarr_library_add", "adult"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = json!({ "kind": kind_arg });
        if tool == "monarr_scoring_explain" || tool == "monarr_library_add" {
            args["title"] = json!("Dummy.Release.2025.1080p");
        }
        let resp = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 100 + idx,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }))
            .await
            .unwrap();
        assert_eq!(
            resp["result"]["isError"], true,
            "{tool}({kind_arg}) must fail"
        );
        assert_eq!(
            resp["result"]["structuredContent"]["code"],
            "POLICY_BLOCKED"
        );
        let serialized = resp.to_string();
        assert!(!serialized.contains(RESTRICTED_CANARY_TITLE));
        assert!(!serialized.contains(RESTRICTED_CANARY_PATH));
    }
    assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);

    // 2. Search: monarr_search filters out restricted hits while retaining public hits.
    let search_resp = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "tools/call",
            "params": { "name": "monarr_search", "arguments": { "text": "Dummy" } }
        }))
        .await
        .unwrap();
    assert_eq!(search_resp["result"]["isError"], false, "{search_resp}");
    let results = search_resp["result"]["structuredContent"]["results"]
        .as_array()
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["id"], "rel-public-1");
    assert_eq!(search_resp["result"]["structuredContent"]["count"], 1);
    assert!(!search_resp.to_string().contains(RESTRICTED_CANARY_TITLE));

    // 3. Guessed ID / context: nonrestricted ID succeeds, guessed restricted ID fails closed without canary leak.
    let explain_pub = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 300,
            "method": "tools/call",
            "params": {
                "name": "monarr_scoring_explain",
                "arguments": {
                    "title": "Public.Dummy.Series.S01E01.2160p.UHD.BluRay.REMUX-GRP",
                    "item_id": PUBLIC_ID
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(explain_pub["result"]["isError"], false, "{explain_pub}");
    assert_eq!(
        explain_pub["result"]["structuredContent"]["profile"],
        "uhd-remux"
    );

    let explain_res = mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 301,
            "method": "tools/call",
            "params": {
                "name": "monarr_scoring_explain",
                "arguments": {
                    "title": "Dummy.Release.2025.1080p",
                    "item_id": RESTRICTED_ID
                }
            }
        }))
        .await
        .unwrap();
    assert_eq!(explain_res["result"]["isError"], true);
    assert_eq!(
        explain_res["result"]["structuredContent"]["code"],
        "NOT_FOUND"
    );
    assert!(!explain_res.to_string().contains(RESTRICTED_CANARY_TITLE));
    assert!(!explain_res.to_string().contains(RESTRICTED_CANARY_PATH));

    for (idx, (tool, args)) in [
        (
            "monarr_tv_series_detail",
            json!({ "item_id": RESTRICTED_ID }),
        ),
        ("monarr_movie_detail", json!({ "item_id": RESTRICTED_ID })),
        (
            "monarr_item_provenance",
            json!({ "item_id": RESTRICTED_ID }),
        ),
        ("monarr_delete_preview", json!({ "item_id": RESTRICTED_ID })),
        (
            "monarr_interactive_search",
            json!({ "item_id": RESTRICTED_ID }),
        ),
        (
            "monarr_delete_catalog_item",
            json!({ "item_id": RESTRICTED_ID, "dry_run": true }),
        ),
        (
            "monarr_delete_catalog_item",
            json!({ "item_id": RESTRICTED_ID, "dry_run": false }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let resp = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 310 + idx,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }))
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true, "{tool} must fail closed");
        assert_eq!(
            resp["result"]["structuredContent"]["code"],
            "POLICY_BLOCKED"
        );
        let s = resp.to_string();
        assert!(!s.contains(RESTRICTED_CANARY_TITLE), "{tool} leaked title");
        assert!(!s.contains(RESTRICTED_CANARY_PATH), "{tool} leaked path");
    }
    assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restricted_catalog_privilege_downgrade_disabled_access_and_resources() {
    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(label: &str) -> Self {
            use rand::RngCore;
            let mut r = [0u8; 8];
            rand::thread_rng().fill_bytes(&mut r);
            let dir = std::env::temp_dir().join(format!(
                "monarr_restricted_{label}_{}_{}",
                std::process::id(),
                hex::encode(r)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &PathBuf {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let tmp_public = TempDirGuard::new("public");
    let tmp_restricted = TempDirGuard::new("restricted");

    let db = Database::open_in_memory().unwrap();
    seed_db_with_public_and_restricted_rows(&db).await;

    let ctrl = Arc::new(RestrictedCatalogTestControl::new(
        tmp_public.path().clone(),
        tmp_restricted.path().clone(),
    ));
    let mcp = McpServer::with_config_and_db(
        ctrl.clone(),
        McpConfig {
            read_only: false,
            fence_untrusted_data: true,
            ..Default::default()
        },
        db.clone(),
    );

    // 1. Privilege downgrade via McpCallerPolicy: narrow allowed_tools and allowed_download_roots.
    let downgraded_policy = McpCallerPolicy {
        actor_id: "cap:tok-downgraded:viewer".into(),
        token_id: "tok-downgraded".into(),
        allowed_tools: vec!["monarr_status".into(), "monarr_transfers_list".into()],
        allow_destructive: false,
        allowed_download_roots: vec![tmp_public.path().clone()],
        ..Default::default()
    };

    for (idx, tool) in [
        "monarr_library_list",
        "monarr_search",
        "monarr_delete_catalog_item",
    ]
    .into_iter()
    .enumerate()
    {
        let resp = mcp
            .handle_jsonrpc_with_policy(
                json!({
                    "jsonrpc": "2.0",
                    "id": 400 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": {} }
                }),
                Some(&downgraded_policy),
            )
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert_eq!(
            resp["result"]["structuredContent"]["code"],
            "CAPABILITY_SCOPE_DENIED"
        );
    }

    // Downgraded policy with monarr_delete_catalog_item allowed but allow_destructive=false still denies live delete.
    let non_destructive_media = McpCallerPolicy {
        actor_id: "cap:tok-ro:viewer".into(),
        token_id: "tok-ro".into(),
        allowed_tools: vec!["monarr_delete_catalog_item".into()],
        allow_destructive: false,
        ..Default::default()
    };
    let dest_denied = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 410,
                "method": "tools/call",
                "params": {
                    "name": "monarr_delete_catalog_item",
                    "arguments": { "item_id": PUBLIC_ID, "dry_run": false }
                }
            }),
            Some(&non_destructive_media),
        )
        .await
        .unwrap();
    assert_eq!(dest_denied["result"]["isError"], true);
    assert_eq!(
        dest_denied["result"]["structuredContent"]["code"],
        "CAPABILITY_DESTRUCTIVE_DENIED"
    );

    // 2. Resources isolation: monarr://transfers filters out outside-root transfers; forbidden resources fail closed.
    let res_list = mcp
        .handle_jsonrpc_with_policy(
            json!({ "jsonrpc": "2.0", "id": 420, "method": "resources/list" }),
            Some(&downgraded_policy),
        )
        .await
        .unwrap();
    let uris: Vec<&str> = res_list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["uri"].as_str())
        .collect();
    assert!(uris.contains(&"monarr://transfers"));
    assert!(!uris.contains(&"monarr://config"));

    let transfers_res = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 421,
                "method": "resources/read",
                "params": { "uri": "monarr://transfers" }
            }),
            Some(&downgraded_policy),
        )
        .await
        .unwrap();
    let transfers_txt = transfers_res["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    assert!(transfers_txt.contains("Public.Dummy.Release.S01E01"));
    assert!(!transfers_txt.contains(RESTRICTED_CANARY_TITLE));

    let config_denied = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 422,
                "method": "resources/read",
                "params": { "uri": "monarr://config" }
            }),
            Some(&downgraded_policy),
        )
        .await
        .unwrap();
    assert_eq!(config_denied["error"]["code"], -32003);

    // 3. Unknown HTTP auth context fails closed (-32001) instead of falling back to admin.
    let req_bytes = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 430,
        "method": "tools/call",
        "params": { "name": "monarr_library_list", "arguments": {} }
    }))
    .unwrap();
    let bad_auth = McpHttpAuthContext::new("unexpected-context-type".to_string());
    let auth_err = mcp
        .handle_jsonrpc_bytes_with_auth(&req_bytes, Some(bad_auth))
        .await
        .unwrap();
    assert_eq!(auth_err["error"]["code"], -32001);
    assert!(auth_err.get("result").is_none());
    let auth_err_s = auth_err.to_string();
    assert!(!auth_err_s.contains(RESTRICTED_CANARY_TITLE));
    assert!(!auth_err_s.contains(RESTRICTED_CANARY_PATH));
    assert!(!auth_err_s.contains(PUBLIC_TITLE));

    // Valid scoped HTTP auth context enforces McpCallerPolicy instead of falling back to admin.
    let scoped_auth = McpHttpAuthContext::new(downgraded_policy.clone());
    let scoped_denied = mcp
        .handle_jsonrpc_bytes_with_auth(&req_bytes, Some(scoped_auth))
        .await
        .unwrap();
    assert_eq!(scoped_denied["result"]["isError"], true);
    assert_eq!(
        scoped_denied["result"]["structuredContent"]["code"],
        "CAPABILITY_SCOPE_DENIED"
    );
    let scoped_denied_s = scoped_denied.to_string();
    assert!(!scoped_denied_s.contains(RESTRICTED_CANARY_TITLE));
    assert!(!scoped_denied_s.contains(RESTRICTED_CANARY_PATH));

    // 4. Disabled access: toolsets=["core"] disables media tools; read_only=true blocks mutations.
    let disabled_mcp = McpServer::with_config_and_db(
        ctrl.clone(),
        McpConfig {
            read_only: true,
            toolsets: vec!["core".into()],
            ..Default::default()
        },
        db,
    );
    let disabled_resp = disabled_mcp
        .handle_jsonrpc(json!({
            "jsonrpc": "2.0",
            "id": 440,
            "method": "tools/call",
            "params": { "name": "monarr_library_list", "arguments": {} }
        }))
        .await
        .unwrap();
    assert_eq!(disabled_resp["result"]["isError"], true);
    assert_eq!(
        disabled_resp["result"]["structuredContent"]["code"],
        "TOOLSET_DISABLED"
    );
    assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restricted_tool_visibility_and_roles_enforce_viewer_vs_admin() {
    let db = Database::open_in_memory().unwrap();
    seed_db_with_public_and_restricted_rows(&db).await;

    let ctrl = Arc::new(RestrictedCatalogTestControl::new(
        PathBuf::from("/tmp/monarr-public-dummy"),
        PathBuf::from("/tmp/monarr-restricted-dummy"),
    ));
    let mcp = McpServer::with_config_and_db(
        ctrl.clone(),
        McpConfig {
            read_only: false,
            require_explicit_confirm_for_destructive: true,
            fence_untrusted_data: true,
            ..Default::default()
        },
        db,
    );

    // Constrained viewer/non-admin policy: even if allowed_tools names unconditionally
    // destructive tools alongside read-only tools, allow_destructive=false hides them in tools/list.
    let viewer_policy = McpCallerPolicy {
        actor_id: "cap:tok-viewer:nonadmin".into(),
        token_id: "tok-viewer".into(),
        allowed_tools: vec![
            "monarr_status".into(),
            "monarr_library_list".into(),
            "monarr_queue_list".into(),
            "monarr_blocklist_list".into(),
            "monarr_requests_list".into(),
            "monarr_issues_list".into(),
            "monarr_cleanuperr_history".into(),
            "monarr_postprocess_jobs".into(),
            "monarr_ecosystem_overview".into(),
            "monarr_telemetry_summary".into(),
            "monarr_delete_catalog_item".into(),
            "monarr_config_patch".into(),
        ],
        allow_destructive: false,
        ..Default::default()
    };

    let viewer_list = mcp
        .handle_jsonrpc_with_policy(
            json!({ "jsonrpc": "2.0", "id": 500, "method": "tools/list" }),
            Some(&viewer_policy),
        )
        .await
        .unwrap();
    let viewer_names: Vec<&str> = viewer_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "monarr_status",
        "monarr_library_list",
        "monarr_queue_list",
        "monarr_blocklist_list",
        "monarr_requests_list",
        "monarr_issues_list",
        "monarr_cleanuperr_history",
        "monarr_postprocess_jobs",
        "monarr_ecosystem_overview",
        "monarr_telemetry_summary",
    ] {
        assert!(
            viewer_names.contains(&expected),
            "viewer tools/list must include permitted read-only tool {expected}"
        );
    }
    for hidden in [
        "monarr_delete_catalog_item",
        "monarr_config_patch",
        "monarr_search",
        "monarr_library_add",
    ] {
        assert!(
            !viewer_names.contains(&hidden),
            "viewer tools/list must hide {hidden}"
        );
    }

    // Viewer cannot invoke unpermitted tools or unconditionally destructive tools.
    let scope_denied = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 501,
                "method": "tools/call",
                "params": { "name": "monarr_search", "arguments": { "text": "Dummy" } }
            }),
            Some(&viewer_policy),
        )
        .await
        .unwrap();
    assert_eq!(
        scope_denied["result"]["structuredContent"]["code"],
        "CAPABILITY_SCOPE_DENIED"
    );

    let patch_denied = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 502,
                "method": "tools/call",
                "params": { "name": "monarr_config_patch", "arguments": { "patch": {} } }
            }),
            Some(&viewer_policy),
        )
        .await
        .unwrap();
    assert_eq!(
        patch_denied["result"]["structuredContent"]["code"],
        "CAPABILITY_DESTRUCTIVE_DENIED"
    );

    // Viewer with monarr_delete_catalog_item in allowed_tools can preview PUBLIC_ID (dry_run=true),
    // is denied live delete on PUBLIC_ID (dry_run=false), and is policy-blocked on RESTRICTED_ID.
    let dry_pub = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 503,
                "method": "tools/call",
                "params": {
                    "name": "monarr_delete_catalog_item",
                    "arguments": { "item_id": PUBLIC_ID, "dry_run": true }
                }
            }),
            Some(&viewer_policy),
        )
        .await
        .unwrap();
    assert_eq!(dry_pub["result"]["isError"], false, "{dry_pub}");
    assert_eq!(dry_pub["result"]["structuredContent"]["dry_run"], true);
    assert_eq!(dry_pub["result"]["structuredContent"]["item_id"], PUBLIC_ID);

    let live_pub_denied = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 504,
                "method": "tools/call",
                "params": {
                    "name": "monarr_delete_catalog_item",
                    "arguments": { "item_id": PUBLIC_ID, "dry_run": false }
                }
            }),
            Some(&viewer_policy),
        )
        .await
        .unwrap();
    assert_eq!(
        live_pub_denied["result"]["structuredContent"]["code"],
        "CAPABILITY_DESTRUCTIVE_DENIED"
    );

    let dry_res_blocked = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 505,
                "method": "tools/call",
                "params": {
                    "name": "monarr_delete_catalog_item",
                    "arguments": { "item_id": RESTRICTED_ID, "dry_run": true }
                }
            }),
            Some(&viewer_policy),
        )
        .await
        .unwrap();
    assert_eq!(
        dry_res_blocked["result"]["structuredContent"]["code"],
        "POLICY_BLOCKED"
    );
    assert!(!dry_res_blocked
        .to_string()
        .contains(RESTRICTED_CANARY_TITLE));
    assert!(!dry_res_blocked.to_string().contains(RESTRICTED_CANARY_PATH));

    // Broad admin policy exposes destructive and unrestricted tools in tools/list,
    // yet still fails closed on restricted catalog targets.
    let admin_policy = McpCallerPolicy {
        actor_id: "cap:tok-admin:admin".into(),
        token_id: "tok-admin".into(),
        allowed_tools: vec!["*".into()],
        allow_destructive: true,
        ..Default::default()
    };
    let admin_list = mcp
        .handle_jsonrpc_with_policy(
            json!({ "jsonrpc": "2.0", "id": 510, "method": "tools/list" }),
            Some(&admin_policy),
        )
        .await
        .unwrap();
    let admin_names: Vec<&str> = admin_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "monarr_delete_catalog_item",
        "monarr_search",
        "monarr_library_add",
        "monarr_postprocess_jobs",
        "monarr_cleanuperr_history",
    ] {
        assert!(
            admin_names.contains(&expected),
            "admin tools/list must include {expected}"
        );
    }
    assert!(
        !admin_names.contains(&"monarr_config_patch"),
        "scoped caller policy must never see operator-only monarr_config_patch"
    );

    let admin_res_blocked = mcp
        .handle_jsonrpc_with_policy(
            json!({
                "jsonrpc": "2.0",
                "id": 511,
                "method": "tools/call",
                "params": {
                    "name": "monarr_delete_catalog_item",
                    "arguments": { "item_id": RESTRICTED_ID, "dry_run": false }
                }
            }),
            Some(&admin_policy),
        )
        .await
        .unwrap();
    assert_eq!(
        admin_res_blocked["result"]["structuredContent"]["code"],
        "POLICY_BLOCKED"
    );
    assert!(!admin_res_blocked
        .to_string()
        .contains(RESTRICTED_CANARY_TITLE));
    assert!(!admin_res_blocked
        .to_string()
        .contains(RESTRICTED_CANARY_PATH));
    assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restricted_canary_legacy_and_nested_media_types_are_stripped_across_summaries_and_job_lists(
) {
    let db = Database::open_in_memory().unwrap();
    seed_db_with_public_and_restricted_rows(&db).await;

    let ctrl = Arc::new(RestrictedCatalogTestControl::new(
        PathBuf::from("/tmp/monarr-public-dummy"),
        PathBuf::from("/tmp/monarr-restricted-dummy"),
    ));
    let mcp = McpServer::with_config_and_db(
        ctrl.clone(),
        McpConfig {
            read_only: false,
            fence_untrusted_data: true,
            ..Default::default()
        },
        db,
    );

    let viewer_policy = McpCallerPolicy {
        actor_id: "cap:tok-viewer:nonadmin".into(),
        token_id: "tok-viewer".into(),
        allowed_tools: vec![
            "monarr_queue_list".into(),
            "monarr_blocklist_list".into(),
            "monarr_requests_list".into(),
            "monarr_issues_list".into(),
            "monarr_cleanuperr_history".into(),
            "monarr_postprocess_jobs".into(),
            "monarr_ecosystem_overview".into(),
            "monarr_telemetry_summary".into(),
        ],
        allow_destructive: false,
        ..Default::default()
    };
    let admin_policy = McpCallerPolicy {
        actor_id: "cap:tok-admin:admin".into(),
        token_id: "tok-admin".into(),
        allowed_tools: vec!["*".into()],
        allow_destructive: true,
        ..Default::default()
    };

    for (role_label, policy) in [("viewer", &viewer_policy), ("admin", &admin_policy)] {
        for (idx, (tool, array_key, expected_id, count_keys)) in [
            ("monarr_queue_list", "queue", "q-pub-1", &["count"][..]),
            (
                "monarr_blocklist_list",
                "blocklist",
                "bl-pub-1",
                &["count"][..],
            ),
            (
                "monarr_requests_list",
                "requests",
                "req-pub-1",
                &["count", "total"][..],
            ),
            ("monarr_issues_list", "issues", "iss-pub-1", &["count"][..]),
            (
                "monarr_cleanuperr_history",
                "records",
                "cl-pub-1",
                &["count", "returned"][..],
            ),
            (
                "monarr_postprocess_jobs",
                "records",
                "pp-pub-1",
                &["count", "total"][..],
            ),
            (
                "monarr_telemetry_summary",
                "entries",
                "tel-pub-1",
                &["count"][..],
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let resp = mcp
                .handle_jsonrpc_with_policy(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 600 + idx,
                        "method": "tools/call",
                        "params": { "name": tool, "arguments": {} }
                    }),
                    Some(policy),
                )
                .await
                .unwrap();
            assert_eq!(
                resp["result"]["isError"], false,
                "{role_label}/{tool}: {resp}"
            );
            let sc = &resp["result"]["structuredContent"];
            for ck in count_keys {
                assert_eq!(
                    sc[ck], 1,
                    "{role_label}/{tool} must adjust {ck} after stripping restricted canary rows"
                );
            }
            let arr = sc[array_key].as_array().unwrap();
            assert_eq!(
                arr.len(),
                1,
                "{role_label}/{tool} must keep only public row"
            );
            assert_eq!(arr[0]["id"], expected_id);

            let serialized = resp.to_string();
            assert!(
                !serialized.contains(RESTRICTED_ID),
                "{role_label}/{tool} leaked RESTRICTED_ID"
            );
            assert!(
                !serialized.contains(RESTRICTED_CANARY_TITLE),
                "{role_label}/{tool} leaked RESTRICTED_CANARY_TITLE"
            );
            assert!(
                !serialized.contains(RESTRICTED_CANARY_PATH),
                "{role_label}/{tool} leaked RESTRICTED_CANARY_PATH"
            );
        }

        let eco = mcp
            .handle_jsonrpc_with_policy(
                json!({
                    "jsonrpc": "2.0",
                    "id": 700,
                    "method": "tools/call",
                    "params": { "name": "monarr_ecosystem_overview", "arguments": {} }
                }),
                Some(policy),
            )
            .await
            .unwrap();
        assert_eq!(
            eco["result"]["isError"], false,
            "{role_label}/ecosystem: {eco}"
        );
        let sc = &eco["result"]["structuredContent"];
        assert_eq!(sc["catalog"]["count"], 1);
        assert_eq!(sc["catalog"]["items"].as_array().unwrap().len(), 1);
        assert_eq!(sc["catalog"]["items"][0]["id"], PUBLIC_ID);
        assert_eq!(sc["queue"].as_array().unwrap().len(), 1);
        assert_eq!(sc["queue"][0]["id"], "eco-q-pub-1");
        assert_eq!(sc["job_counts"]["total"], 1);
        assert_eq!(sc["job_counts"]["records"].as_array().unwrap().len(), 1);
        assert_eq!(sc["job_counts"]["records"][0]["id"], "eco-job-pub-1");

        let eco_s = eco.to_string();
        assert!(!eco_s.contains(RESTRICTED_ID));
        assert!(!eco_s.contains(RESTRICTED_CANARY_TITLE));
        assert!(!eco_s.contains(RESTRICTED_CANARY_PATH));
    }
    assert_eq!(ctrl.mutations.load(Ordering::SeqCst), 0);
}
