use super::*;
use monarr_core::{ModuleId, ModuleState, MonarrConfig, MonarrError};
use monarr_kernel::ControlPlane;
use tempfile::tempdir;

fn make_test_cfg(dir: &std::path::Path) -> MonarrConfig {
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = dir.to_path_buf();
    cfg.general.db_path = Some(dir.join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg
}

#[tokio::test]
async fn w03_ecosystem_overview_and_module_lifecycle_expose_all_26_modules_and_rollback() {
    let tmp = tempdir().expect("tempdir");
    let mut cfg = make_test_cfg(tmp.path());
    cfg.modules.set_enabled(ModuleId::MediaMusic, true);
    cfg.modules.set_enabled(ModuleId::CrossSeed, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let mods = rt.list_modules().await;
    assert_eq!(mods.len(), 27);

    let eco = rt.ecosystem_overview().await.expect("ecosystem_overview");
    assert_eq!(eco["registry_total"], 27);
    assert_eq!(eco["total_modules"], 27);
    assert_eq!(eco["archetypes"].as_array().map(Vec::len), Some(6));

    // Exercise toggle off -> on for an independent module while leaving unrelated modules running.
    if rt.registry.is_compiled_sync(ModuleId::MediaMusic) {
        let off = rt
            .toggle_module(ModuleId::MediaMusic, false)
            .await
            .expect("disable media-music");
        assert!(!off.enabled);
        assert_eq!(off.state, ModuleState::Disabled);

        let on = rt
            .toggle_module(ModuleId::MediaMusic, true)
            .await
            .expect("re-enable media-music");
        assert!(on.enabled);
        assert_eq!(on.state, ModuleState::Running);
    }

    // Core `web` module cannot be disabled via runtime patch or toggle (requires daemon shutdown/boot config).
    let web_err = rt
        .patch_config(json!({ "modules": { "web": false } }))
        .await
        .expect_err("runtime disable of core web must fail closed");
    assert!(
        web_err.to_string().contains("web"),
        "expected web shutdown error, got: {web_err}"
    );
    assert!(rt.registry.is_enabled_sync(ModuleId::Web));

    // Patch rollback on invalid mixed module patch preserves prior state atomically.
    let prior_music = rt.registry.is_enabled_sync(ModuleId::MediaMusic);
    let rollback_err = rt
        .patch_config(json!({
            "modules": {
                "media-music": !prior_music,
                "web": false
            }
        }))
        .await
        .expect_err("mixed patch containing web=false must reject and roll back");
    assert!(rollback_err.to_string().contains("web"));
    assert_eq!(
        rt.registry.is_enabled_sync(ModuleId::MediaMusic),
        prior_music
    );

    // Static MCP route / token changes require restart and do not mutate live MCP config.
    let mcp_route_err = rt
        .patch_config(json!({ "mcp": { "http_path": "/changed-mcp" } }))
        .await
        .expect_err("MCP route change must require restart");
    assert!(mcp_route_err.to_string().contains("restarting the daemon"));

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}

#[cfg(all(feature = "bt-external", feature = "media-tv"))]
#[tokio::test]
async fn w03_disabling_bt_dependency_stops_pending_dispatch_preserves_ownership_and_keeps_unrelated_running(
) {
    use chrono::Utc;
    use monarr_core::{CatalogItem, MediaKind, TransferBackend, TransferSource};

    let tmp = tempdir().expect("tempdir");
    let mut cfg = make_test_cfg(tmp.path());
    cfg.modules.set_enabled(ModuleId::BtExternal, true);
    cfg.modules.set_enabled(ModuleId::MediaTv, true);
    cfg.modules.set_enabled(ModuleId::Horizon, true);

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    rt.registry.start_enabled().await;
    let now = Utc::now();
    let tv_item = CatalogItem {
        id: "tv-w03-dep".into(),
        kind: MediaKind::Tv,
        title: "Dependency Guard Show".into(),
        year: Some(2025),
        external_id: Some("tvdb:99001".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: tmp.path().join("tv"),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    rt.db
        .upsert_catalog_item(&tv_item)
        .await
        .expect("seed catalog item");
    let attempt = rt
        .db
        .reserve_manual_torrent(
            monarr_core::TransferBackendKind::Qbittorrent,
            "qbit-main",
            Some("tv".into()),
            "0123456789abcdef0123456789abcdef01234567",
        )
        .await
        .expect("seed pending attempt");
    assert_eq!(attempt.instance_id, "qbit-main");

    // Disable BtExternal dependency via runtime lifecycle.
    let toggled = rt
        .toggle_module(ModuleId::BtExternal, false)
        .await
        .expect("disable BtExternal");
    assert!(!toggled.enabled);
    assert_eq!(toggled.state, ModuleState::Disabled);

    // Pending dispatch fails closed with ModuleDisabled(BtExternal).
    let req = monarr_core::AddTransferRequest::from_source(TransferSource::Magnet(
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
    ));
    let dispatch_err = rt
        .transfers
        .add_transfer(req)
        .await
        .expect_err("disabling BtExternal must stop pending dispatch");
    assert!(
        matches!(
            dispatch_err,
            MonarrError::ModuleDisabled(ModuleId::BtExternal)
        ),
        "unexpected error: {dispatch_err:?}"
    );

    // Catalog item & pending attempt ownership are preserved, and unrelated modules stay running.
    assert!(rt.db.get_catalog_item(&tv_item.id).await.unwrap().is_some());
    assert_eq!(rt.db.pending_torrent_attempts().await.unwrap().len(), 1);
    assert!(rt.registry.is_enabled_sync(ModuleId::MediaTv));
    assert!(rt.registry.is_enabled_sync(ModuleId::Horizon));
    assert!(rt.registry.is_enabled_sync(ModuleId::Web));

    // Ecosystem view surfaces CrossSeed/Guardian dependency block while keeping unrelated modules healthy.
    let eco = rt.ecosystem_overview().await.expect("ecosystem_overview");
    let entries: Vec<&Value> = eco["archetypes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["modules"].as_array().unwrap().iter())
        .collect();
    let crossseed = entries.iter().find(|m| m["id"] == "cross-seed").unwrap();
    assert_eq!(crossseed["dependency_satisfied"], false);
    assert_eq!(crossseed["blocked_dependencies"], json!(["bt-external"]));
    let tv_mod = entries.iter().find(|m| m["id"] == "media-tv").unwrap();
    assert_eq!(tv_mod["healthy"], true);

    rt.shutdown(std::time::Duration::from_secs(2)).await;
}
