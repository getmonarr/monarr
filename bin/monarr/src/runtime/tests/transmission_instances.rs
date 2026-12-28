use super::*;
use monarr_core::{AddTransferRequest, TransferSource};

#[tokio::test]
async fn transmission_instances_survive_reload_and_project_only_writable_routes() -> Result<()> {
    let tmp = TempDirGuard::new("transmission-named");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.bt_external = true;
    cfg.modules.indexers = true;
    let routes = json!([
        {"id":"archive","url":"http://127.0.0.1:1/rpc","read_only":true,"password":"archive-private"},
        {"id":"west","url":"http://127.0.0.1:2/rpc","password":"west-private"},
        {"id":"east","url":"http://127.0.0.1:3/rpc"}
    ]);
    cfg.apply_json_patch(&json!({"clients":{"transmission_instances":routes}}))?;
    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let catalogue = rt.cp_prowlarr_download_clients().await?;
    let by_name = |v: &Value| {
        v.as_array()
            .unwrap()
            .iter()
            .filter(|item| item["implementation"] == "Transmission")
            .map(|item| {
                (
                    item["name"].as_str().unwrap().to_owned(),
                    item["id"].as_i64().unwrap(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = by_name(&catalogue);
    assert_eq!(before.keys().cloned().collect::<Vec<_>>(), ["east", "west"]);
    assert_ne!(before["west"], before["east"]);
    assert!(!catalogue.to_string().contains("private"));
    assert!(rt.transfers.backend_for_instance("ARCHIVE").await.is_some());
    let mut request =
        AddTransferRequest::from_source(TransferSource::Magnet("magnet:?dn=fixture".into()));
    request.preferred_backend = Some(TransferBackendKind::Transmission);
    assert!(
        matches!(rt.transfers.prepare_transfer(&request).await,Err(MonarrError::Policy(s)) if s.contains("explicit instance"))
    );
    request.instance_id = Some("West".into());
    assert_eq!(
        rt.transfers.prepare_transfer(&request).await?.instance_id(),
        "west"
    );
    for patch in [
        json!([{"id":"west"},{"id":"WEST","url":"http://127.0.0.1:4/rpc"}]),
        json!([{"id":"east","url":"http://127.0.0.1:0/rpc"}]),
    ] {
        assert!(rt
            .cp_patch_config(json!({"clients":{"transmission_instances":patch}}))
            .await
            .is_err());
        assert_eq!(by_name(&rt.cp_prowlarr_download_clients().await?), before);
        assert_eq!(
            rt.config.read().await.clients.transmission_instances.len(),
            3
        );
    }
    // Persist full redacted rows as a real configuration form would do.
    // Ordinary setting names contain "private", so match the exact secrets.
    let assert_sealed = |value: &Value| {
        let text = value.to_string();
        for secret in ["archive-private", "west-private"] {
            assert!(!text.contains(secret), "{secret} leaked");
        }
    };
    let redacted_rows = |config: &Value| {
        config["clients"]["transmission_instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["id"].as_str().unwrap().to_owned(),
                    row["username"].clone(),
                    row["password"].clone(),
                    row["read_only"].as_bool().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    // The persisted overlay must hold neither a secret nor its placeholder.
    let overlay_ids = |overlay: &Value| {
        assert_sealed(overlay);
        overlay["clients"]["transmission_instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                assert!(row.get("password").is_none());
                row["id"].as_str().unwrap().to_owned()
            })
            .collect::<Vec<_>>()
    };
    let mut rows = cfg.to_redacted_json()?["clients"]["transmission_instances"].clone();
    rows.as_array_mut().unwrap().reverse();
    let redacted = rt
        .cp_patch_config(json!({"clients":{"transmission_instances":rows}}))
        .await?;
    assert_sealed(&redacted);
    assert_eq!(
        redacted_rows(&redacted),
        [
            ("east".to_owned(), Value::Null, Value::Null, false),
            ("west".to_owned(), Value::Null, json!("[REDACTED]"), false),
            ("archive".to_owned(), Value::Null, json!("[REDACTED]"), true),
        ]
    );
    assert_eq!(
        live_rows(&rt).await,
        [
            ("east".to_owned(), None, false),
            ("west".to_owned(), Some("west-private".to_owned()), false),
            (
                "archive".to_owned(),
                Some("archive-private".to_owned()),
                true
            ),
        ]
    );
    let catalogue = rt.cp_prowlarr_download_clients().await?;
    assert_sealed(&catalogue);
    assert_eq!(by_name(&catalogue), before);
    for id in ["archive", "west", "east"] {
        assert!(
            rt.transfers.backend_for_instance(id).await.is_some(),
            "{id}"
        );
    }
    assert_eq!(
        rt.transfers.prepare_transfer(&request).await?.instance_id(),
        "west"
    );
    let overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
    assert_eq!(overlay_ids(&overlay.unwrap()), ["east", "west", "archive"]);
    rows.as_array_mut().unwrap().remove(1);
    let removed = rt
        .cp_patch_config(json!({"clients":{"transmission_instances":rows}}))
        .await?;
    assert_sealed(&removed);
    assert_eq!(
        redacted_rows(&removed),
        [
            ("east".to_owned(), Value::Null, Value::Null, false),
            ("archive".to_owned(), Value::Null, json!("[REDACTED]"), true),
        ]
    );
    let survivors = [
        ("east".to_owned(), None, false),
        (
            "archive".to_owned(),
            Some("archive-private".to_owned()),
            true,
        ),
    ];
    assert_eq!(live_rows(&rt).await, survivors);
    let only_east = std::collections::BTreeMap::from([("east".to_owned(), before["east"])]);
    assert_eq!(
        by_name(&rt.cp_prowlarr_download_clients().await?),
        only_east
    );
    assert!(rt.transfers.prepare_transfer(&request).await.is_err());
    assert!(rt.transfers.backend_for_instance("west").await.is_none());
    assert!(rt.transfers.backend_for_instance("archive").await.is_some());
    let overlay = rt.db.get_kv("runtime:config_overlay").await.unwrap();
    assert_eq!(overlay_ids(&overlay.unwrap()), ["east", "archive"]);
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt);
    // Reopen from the original file rows. Only the persisted overlay may
    // remove west, and archive must keep its own password.
    let reopened = MonarrRuntime::build(cfg).await?;
    let catalogue = reopened.cp_prowlarr_download_clients().await?;
    assert_sealed(&catalogue);
    assert_eq!(by_name(&catalogue), only_east);
    assert_eq!(live_rows(&reopened).await, survivors);
    assert_sealed(&reopened.config.read().await.to_redacted_json()?);
    assert!(reopened
        .transfers
        .backend_for_instance("west")
        .await
        .is_none());
    for id in ["archive", "east"] {
        assert!(reopened.transfers.backend_for_instance(id).await.is_some());
    }
    assert!(reopened.transfers.prepare_transfer(&request).await.is_err());
    reopened.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}

async fn live_rows(rt: &MonarrRuntime) -> Vec<(String, Option<String>, bool)> {
    rt.config
        .read()
        .await
        .clients
        .transmission_instances
        .iter()
        .map(|row| {
            (
                row.id.clone(),
                row.config
                    .password
                    .as_ref()
                    .map(|p| p.expose_secret().to_owned()),
                row.config.read_only,
            )
        })
        .collect()
}

const PRIMARY_SLOT: &str = "clients.transmission.password";
const OVERLAY_KEY: &str = "runtime:config_overlay";
const A_SECRET: &str = "a-vault-secret";
const B_SECRET: &str = "b-fresh-secret";
const C_SECRET: &str = "c-fresh-secret";
const WEST_SECRET: &str = "west-own-secret";

type Primary = (String, Option<String>, Option<String>);
type Logins = Arc<tokio::sync::Mutex<Vec<String>>>;

/// P04-B. Primary A starts with only a vault password. An explicit null moves
/// it to peer B with no password, live and after reopening, although overlay
/// replay and vault hydration both run. A fresh password then moves it to
/// peer C and survives reopening without a plaintext overlay. The named route
/// and every unrelated setting stay unchanged throughout.
#[tokio::test]
async fn primary_transmission_vault_password_never_follows_a_cleared_or_rebound_route() -> Result<()>
{
    let (a_url, a_logins, a_peer) = login_peer().await?;
    let (b_url, b_logins, b_peer) = login_peer().await?;
    let (c_url, c_logins, c_peer) = login_peer().await?;
    let tmp = TempDirGuard::new("transmission-primary-vault");
    let cfg = primary_config(&tmp.0, &a_url)?;
    seal_primary_password(&cfg, A_SECRET).await?;
    let admin = Some("admin".to_owned());

    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let unrelated = unrelated_settings(&rt).await?;
    let vaulted = (a_url, admin.clone(), Some(A_SECRET.to_owned()));
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;

    let redacted = rt
        .cp_patch_config(json!({"clients":{"transmission":{"url":b_url,"password":null}}}))
        .await?;
    assert_no_secret(&redacted);
    assert_ne!(
        redacted["clients"]["transmission"]["password"],
        json!("[REDACTED]"),
        "a cleared password must not be reported as stored"
    );
    let cleared = (b_url.clone(), admin.clone(), None);
    assert_primary_state(&rt, &cleared, &b_logins, &unrelated).await?;
    let rt = reopen_runtime(rt, &cfg).await?;
    assert_primary_state(&rt, &cleared, &b_logins, &unrelated).await?;

    let redacted = rt
        .cp_patch_config(json!({"clients":{"transmission":{"url":c_url,"password":C_SECRET}}}))
        .await?;
    assert_no_secret(&redacted);
    assert_eq!(
        redacted["clients"]["transmission"]["password"],
        json!("[REDACTED]")
    );
    let fresh = (c_url.clone(), admin, Some(C_SECRET.to_owned()));
    assert_primary_state(&rt, &fresh, &c_logins, &unrelated).await?;
    let rt = reopen_runtime(rt, &cfg).await?;
    assert_primary_state(&rt, &fresh, &c_logins, &unrelated).await?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;

    // Background polls count too, so check every login each peer received.
    let misplaced = b_logins.lock().await.iter().any(|l| {
        [A_SECRET, C_SECRET, WEST_SECRET]
            .iter()
            .any(|s| l.contains(s))
    });
    assert!(!misplaced, "peer B received a password it was never given");
    let c_login = format!("admin:{C_SECRET}");
    assert!(
        c_logins.lock().await.iter().all(|l| *l == c_login),
        "peer C received another login"
    );
    for peer in [a_peer, b_peer, c_peer] {
        peer.abort();
    }
    Ok(())
}

#[tokio::test]
async fn primary_transmission_rehydration_checks_the_bound_route_and_snapshot() -> Result<()> {
    let tmp = TempDirGuard::new("transmission-restored-config");
    let mut cfg = primary_config(&tmp.0, "http://127.0.0.1:1/rpc")?;
    let rt = MonarrRuntime::build(cfg.clone()).await?;
    rt.transition_discover(json!({
        "search_roots": [tmp.0.join("empty")],
        "probe_localhost": false, "use_default_paths": false
    }))
    .await?;
    rt.transition_shadow_sync(json!({"dry_run": false})).await?;
    rt.cp_patch_config(json!({"clients": {"transmission": {"password": A_SECRET}}}))
        .await?;
    let saved = rt.db.get_kv(OVERLAY_KEY).await?;
    let mut other = cfg.clone();
    other.clients.transmission.as_mut().unwrap().url = "http://127.0.0.1:2/rpc".to_owned();
    crate::transition::hydrate_vault_secrets_into_config(&rt.db, &rt.vault, &mut other).await;
    assert!(other.clients.transmission.unwrap().password.is_none());
    cfg.clients.transmission.as_mut().unwrap().username = Some("different".into());
    crate::transition::hydrate_vault_secrets_into_config(&rt.db, &rt.vault, &mut cfg).await;
    assert!(cfg.clients.transmission.unwrap().password.is_none());
    for dry_run in [true, false] {
        let err = rt
            .transition_rollback(json!({"dry_run": dry_run}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Transmission"));
        assert_eq!(rt.db.get_kv(OVERLAY_KEY).await?, saved);
    }
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}

/// P04-B. A primary patch whose overlay write fails must be rejected before it
/// changes the live route, the routed client, the vault or the overlay. The
/// trigger follows the rollback regression in transition.rs.
#[tokio::test]
async fn primary_transmission_patch_rejected_by_overlay_failure_changes_nothing() -> Result<()> {
    let (a_url, a_logins, a_peer) = login_peer().await?;
    let (b_url, b_logins, b_peer) = login_peer().await?;
    let tmp = TempDirGuard::new("transmission-overlay-denied");
    let cfg = primary_config(&tmp.0, &a_url)?;
    seal_primary_password(&cfg, A_SECRET).await?;
    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let unrelated = unrelated_settings(&rt).await?;
    let vaulted = (a_url, Some("admin".to_owned()), Some(A_SECRET.to_owned()));
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;
    let overlay = rt.db.get_kv(OVERLAY_KEY).await?;
    rt.db
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER deny_overlay_insert BEFORE INSERT ON kv_settings WHEN new.key='runtime:config_overlay' BEGIN SELECT RAISE(ABORT, 'overlay denied'); END;
                 CREATE TRIGGER deny_overlay_update BEFORE UPDATE ON kv_settings WHEN new.key='runtime:config_overlay' BEGIN SELECT RAISE(ABORT, 'overlay denied'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    let plex_snapshot = rt.db.get_kv("plex:runtime_config").await?;
    let racer_snapshot = rt.db.get_kv("racer.listen_only").await?;
    let hold = rt.config.read().await.racer.listen_only;
    let plex_enabled = rt.config.read().await.plex.enabled;
    assert!(rt.registry.is_enabled_sync(ModuleId::BtExternal));
    let mixed = json!({
        "clients":{"transmission":{"url":b_url,"password":B_SECRET}},
        "modules":{"bt_external":false},
        "plex":{"enabled":!plex_enabled},
        "racer":{"listen_only":!hold}
    });
    let err = rt.cp_patch_config(mixed).await.unwrap_err();
    assert!(err.to_string().contains("overlay denied"), "{err}");
    assert_eq!(rt.db.get_kv("plex:runtime_config").await?, plex_snapshot);
    assert_eq!(rt.db.get_kv("racer.listen_only").await?, racer_snapshot);
    assert!(rt.registry.is_enabled_sync(ModuleId::BtExternal));
    assert!(rt.config.read().await.modules.bt_external);
    assert_eq!(rt.config.read().await.plex.enabled, plex_enabled);
    assert_eq!(rt.config.read().await.racer.listen_only, hold);
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;
    for update in [
        json!({"url":b_url,"password":null}),
        json!({"url":b_url,"password":B_SECRET}),
        json!({"username":"other","password":null}),
        Value::Null,
    ] {
        let err = rt
            .cp_patch_config(json!({"clients":{"transmission":update}}))
            .await
            .expect_err("a patch that cannot persist must be rejected");
        assert_no_secret(&Value::String(err.to_string()));
        assert!(err.to_string().contains("overlay denied"), "{err}");
        assert_eq!(rt.db.get_kv(OVERLAY_KEY).await?, overlay);
        let sealed = rt.open_vault_secret_opt(PRIMARY_SLOT).await?;
        assert_eq!(
            sealed.map(|s| s.expose_secret().to_owned()),
            Some(A_SECRET.to_owned())
        );
        assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;
        assert!(
            b_logins.lock().await.is_empty(),
            "peer B received a rejected route"
        );
    }
    rt.db
        .with_conn(|conn| {
            conn.execute_batch(
                "DROP TRIGGER deny_overlay_insert; DROP TRIGGER deny_overlay_update;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    // Reopening proves no rejected patch reached persisted state.
    let rt = reopen_runtime(rt, &cfg).await?;
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;
    assert!(
        b_logins.lock().await.is_empty(),
        "peer B received a rejected route"
    );
    // The same rebinding succeeds once the overlay can persist again, so the
    // rejections above came from the failed write and not from validation.
    let redacted = rt
        .cp_patch_config(json!({"clients":{"transmission":{"url":b_url,"password":B_SECRET}}}))
        .await?;
    assert_no_secret(&redacted);
    probe_primary(&rt).await;
    let b_login = format!("admin:{B_SECRET}");
    {
        let logins = b_logins.lock().await;
        assert!(!logins.is_empty() && logins.iter().all(|l| *l == b_login));
    }
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    for peer in [a_peer, b_peer] {
        peer.abort();
    }
    Ok(())
}

/// P04-B. Secret set/delete on `clients.transmission.password` must route
/// through the atomic binding path, keep vault metadata honest, update the
/// live route without leaking to other peers, and survive reopening.
#[tokio::test]
async fn primary_transmission_secret_set_delete_and_reopen() -> Result<()> {
    let (a_url, a_logins, a_peer) = login_peer().await?;
    let (_b_url, b_logins, b_peer) = login_peer().await?;
    let tmp = TempDirGuard::new("transmission-secret-rotate-delete");
    let cfg = primary_config(&tmp.0, &a_url)?;
    seal_primary_password(&cfg, A_SECRET).await?;
    let admin = Some("admin".to_owned());

    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let unrelated = unrelated_settings(&rt).await?;
    let vaulted = (a_url.clone(), admin.clone(), Some(A_SECRET.to_owned()));
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;

    let stored = rt
        .cp_secrets_set(
            PRIMARY_SLOT,
            json!({"value": B_SECRET, "label": "Primary Transmission"}),
        )
        .await?;
    assert_no_secret(&stored);
    assert_eq!(stored["status"], json!("stored"));
    assert_eq!(stored["wired"], json!(true));
    assert_eq!(stored["label"], json!("Primary Transmission"));
    let expected_hint = monarr_core::mask_secret_hint(B_SECRET);
    assert_eq!(stored["hint"], json!(expected_hint));

    let list = rt.cp_secrets_list().await?;
    assert_no_secret(&list);
    let entry = list["secrets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["key"] == PRIMARY_SLOT)
        .expect("primary transmission slot listed");
    assert_eq!(entry["configured"], json!(true));
    assert_eq!(entry["label"], json!("Primary Transmission"));
    assert_eq!(entry["hint"], json!(expected_hint));

    let rotated = (a_url.clone(), admin.clone(), Some(B_SECRET.to_owned()));
    assert_primary_state(&rt, &rotated, &a_logins, &unrelated).await?;
    let rt = reopen_runtime(rt, &cfg).await?;
    assert_primary_state(&rt, &rotated, &a_logins, &unrelated).await?;

    let deleted = rt.cp_secrets_delete(PRIMARY_SLOT).await?;
    assert_eq!(deleted["status"], json!("deleted"));
    assert_eq!(deleted["deleted"], json!(true));
    assert!(rt.open_vault_secret_opt(PRIMARY_SLOT).await?.is_none());

    let cleared = (a_url, admin, None);
    assert_primary_state(&rt, &cleared, &a_logins, &unrelated).await?;
    let missing = rt.cp_secrets_delete(PRIMARY_SLOT).await?;
    assert_eq!(missing["status"], json!("not_found"));
    assert_eq!(missing["deleted"], json!(false));

    let rt = reopen_runtime(rt, &cfg).await?;
    assert_primary_state(&rt, &cleared, &a_logins, &unrelated).await?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;

    assert!(b_logins.lock().await.is_empty());
    assert!(a_logins
        .lock()
        .await
        .iter()
        .all(|l| !l.contains(C_SECRET) && !l.contains(WEST_SECRET)));
    for peer in [a_peer, b_peer] {
        peer.abort();
    }
    Ok(())
}

/// P04-B. Secret set/delete on `clients.transmission.password` must refuse an
/// absent primary and leave vault, overlay and live route untouched on a
/// rejected write.
#[tokio::test]
async fn primary_transmission_secret_rejects_absent_primary_and_failed_write() -> Result<()> {
    let absent_tmp = TempDirGuard::new("transmission-secret-absent");
    let mut absent_cfg = test_monarr_config(&absent_tmp.0);
    absent_cfg.globe.enabled = false;
    absent_cfg.general.lock_runtime_mutations = false;
    absent_cfg.modules.bt_external = true;
    let absent_rt = MonarrRuntime::build(absent_cfg).await?;
    let set_err = absent_rt
        .cp_secrets_set(PRIMARY_SLOT, json!({"value": A_SECRET}))
        .await
        .expect_err("absent primary must reject secret set");
    assert!(matches!(set_err, MonarrError::Config(_)), "{set_err}");
    assert_no_secret(&Value::String(set_err.to_string()));
    assert!(primary_route(&absent_rt).await.is_none());
    assert!(absent_rt
        .transfers
        .backend_for_instance("transmission")
        .await
        .is_none());
    assert!(absent_rt
        .open_vault_secret_opt(PRIMARY_SLOT)
        .await?
        .is_none());
    assert!(absent_rt.db.get_kv(OVERLAY_KEY).await?.is_none());
    let del_err = absent_rt
        .cp_secrets_delete(PRIMARY_SLOT)
        .await
        .expect_err("absent primary must reject secret delete");
    assert!(matches!(del_err, MonarrError::Config(_)), "{del_err}");
    assert!(primary_route(&absent_rt).await.is_none());
    assert!(absent_rt
        .transfers
        .backend_for_instance("transmission")
        .await
        .is_none());
    assert!(absent_rt
        .open_vault_secret_opt(PRIMARY_SLOT)
        .await?
        .is_none());
    assert!(absent_rt.db.get_kv(OVERLAY_KEY).await?.is_none());
    absent_rt.shutdown(std::time::Duration::from_secs(5)).await;

    let (a_url, a_logins, a_peer) = login_peer().await?;
    let (_b_url, b_logins, b_peer) = login_peer().await?;
    let tmp = TempDirGuard::new("transmission-secret-overlay-denied");
    let cfg = primary_config(&tmp.0, &a_url)?;
    seal_primary_password(&cfg, A_SECRET).await?;
    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let unrelated = unrelated_settings(&rt).await?;
    let vaulted = (a_url, Some("admin".to_owned()), Some(A_SECRET.to_owned()));
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;
    let overlay = rt.db.get_kv(OVERLAY_KEY).await?;
    rt.db
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER deny_overlay_insert BEFORE INSERT ON kv_settings WHEN new.key='runtime:config_overlay' BEGIN SELECT RAISE(ABORT, 'overlay denied'); END;
                 CREATE TRIGGER deny_overlay_update BEFORE UPDATE ON kv_settings WHEN new.key='runtime:config_overlay' BEGIN SELECT RAISE(ABORT, 'overlay denied'); END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

    let set_err = rt
        .cp_secrets_set(PRIMARY_SLOT, json!({"value": B_SECRET}))
        .await
        .expect_err("failed overlay write must reject secret set");
    assert_no_secret(&Value::String(set_err.to_string()));
    assert!(set_err.to_string().contains("overlay denied"), "{set_err}");

    let del_err = rt
        .cp_secrets_delete(PRIMARY_SLOT)
        .await
        .expect_err("failed overlay write must reject secret delete");
    assert!(del_err.to_string().contains("overlay denied"), "{del_err}");

    assert_eq!(rt.db.get_kv(OVERLAY_KEY).await?, overlay);
    let sealed = rt.open_vault_secret_opt(PRIMARY_SLOT).await?;
    assert_eq!(
        sealed.map(|s| s.expose_secret().to_owned()),
        Some(A_SECRET.to_owned())
    );
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;
    assert!(b_logins.lock().await.is_empty());

    rt.db
        .with_conn(|conn| {
            conn.execute_batch(
                "DROP TRIGGER deny_overlay_insert; DROP TRIGGER deny_overlay_update;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    let rt = reopen_runtime(rt, &cfg).await?;
    assert_primary_state(&rt, &vaulted, &a_logins, &unrelated).await?;
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    for peer in [a_peer, b_peer] {
        peer.abort();
    }
    Ok(())
}

/// P04-B. Removing the primary route concurrently with `cp_secrets_set` or
/// `cp_secrets_delete` must never synthesize a new primary route, and
/// `lock_runtime_mutations` must still reject both calls.
#[tokio::test]
async fn primary_transmission_secret_respects_lock_and_concurrent_removal() -> Result<()> {
    let locked_tmp = TempDirGuard::new("transmission-secret-locked");
    let mut locked_cfg = test_monarr_config(&locked_tmp.0);
    locked_cfg.globe.enabled = false;
    locked_cfg.general.lock_runtime_mutations = true;
    locked_cfg.modules.bt_external = true;
    let locked_rt = MonarrRuntime::build(locked_cfg).await?;
    let set_err = locked_rt
        .cp_secrets_set(PRIMARY_SLOT, json!({"value": A_SECRET}))
        .await
        .expect_err("locked runtime must reject secret set");
    assert!(matches!(set_err, MonarrError::Policy(_)), "{set_err}");
    let del_err = locked_rt
        .cp_secrets_delete(PRIMARY_SLOT)
        .await
        .expect_err("locked runtime must reject secret delete");
    assert!(matches!(del_err, MonarrError::Policy(_)), "{del_err}");
    assert!(primary_route(&locked_rt).await.is_none());
    assert!(locked_rt
        .open_vault_secret_opt(PRIMARY_SLOT)
        .await?
        .is_none());
    assert!(locked_rt.db.get_kv(OVERLAY_KEY).await?.is_none());
    locked_rt.shutdown(std::time::Duration::from_secs(5)).await;

    let (a_url, _a_logins, a_peer) = login_peer().await?;
    let tmp = TempDirGuard::new("transmission-secret-race");
    let cfg = primary_config(&tmp.0, &a_url)?;
    seal_primary_password(&cfg, A_SECRET).await?;
    let rt = MonarrRuntime::build(cfg).await?;
    let (remove_res, set_res, del_res) = tokio::join!(
        rt.cp_patch_config(json!({"clients": {"transmission": Value::Null}})),
        rt.cp_secrets_set(PRIMARY_SLOT, json!({"value": B_SECRET})),
        rt.cp_secrets_delete(PRIMARY_SLOT),
    );
    remove_res?;
    for res in [set_res, del_res] {
        if let Err(err) = res {
            assert!(matches!(err, MonarrError::Config(_)), "{err}");
        }
    }
    assert!(primary_route(&rt).await.is_none());
    assert!(rt
        .transfers
        .backend_for_instance("transmission")
        .await
        .is_none());
    assert!(rt.open_vault_secret_opt(PRIMARY_SLOT).await?.is_none());
    let overlay = rt
        .db
        .get_kv(OVERLAY_KEY)
        .await?
        .expect("removal persisted overlay");
    assert_no_secret(&overlay);
    assert!(overlay["clients"]["transmission"].is_null());
    assert_eq!(overlay.as_object().map(|o| o.len()), Some(1));
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    a_peer.abort();
    Ok(())
}

/// Primary at `url` with a username and no file password, beside a named route
/// that must never change.
fn primary_config(dir: &std::path::Path, url: &str) -> Result<MonarrConfig> {
    let mut cfg = test_monarr_config(dir);
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.bt_external = true;
    cfg.clients.transmission = Some(monarr_core::config::TransmissionConfig {
        url: url.to_owned(),
        username: Some("admin".into()),
        password: None,
        read_only: false,
        path_mappings: Vec::new(),
    });
    let west = json!([{"id":"west","url":"http://127.0.0.1:2/rpc","password":WEST_SECRET}]);
    cfg.apply_json_patch(&json!({"clients":{"transmission_instances":west}}))?;
    Ok(cfg)
}

/// P04-A/P04-B. Legacy vault records lacking an explicit endpoint binding must
/// fail closed for both the primary route and named Transmission instances.
#[tokio::test]
async fn legacy_unbound_transmission_vault_records_are_rejected_for_primary_and_named_instances(
) -> Result<()> {
    let (primary_url, primary_logins, primary_peer) = login_peer().await?;
    let (west_url, west_logins, west_peer) = login_peer().await?;
    let tmp = TempDirGuard::new("transmission-legacy-unbound");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.bt_external = true;
    cfg.clients.transmission = Some(monarr_core::config::TransmissionConfig {
        url: primary_url.clone(),
        username: Some("admin".into()),
        password: None,
        read_only: false,
        path_mappings: Vec::new(),
    });
    cfg.apply_json_patch(&json!({
        "clients": {
            "transmission_instances": [
                { "id": "west", "url": west_url, "username": "west-user" }
            ]
        }
    }))?;

    // Seed raw vault blobs WITHOUT writing endpoint bindings (legacy pre-binding state).
    {
        let seed_rt = MonarrRuntime::build(cfg.clone()).await?;
        for (slot, secret) in [
            (PRIMARY_SLOT, A_SECRET),
            ("clients.transmission.west.password", WEST_SECRET),
        ] {
            let (ct, nonce) = seed_rt.vault.seal(slot, secret)?;
            seed_rt
                .db
                .upsert_vault_secret(slot, &ct, &nonce, "Legacy Transmission", "••••")
                .await?;
        }
        seed_rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    let rt = MonarrRuntime::build(cfg.clone()).await?;
    assert!(
        primary_route(&rt).await.and_then(|p| p.2).is_none(),
        "legacy unbound primary vault secret must not hydrate"
    );
    assert_eq!(
        live_rows(&rt).await,
        [("west".to_owned(), None, false)],
        "legacy unbound named vault secret must not hydrate"
    );

    probe_primary(&rt).await;
    let west_backend = rt
        .transfers
        .backend_for_instance("west")
        .await
        .expect("named west route registered");
    assert!(west_backend.client_version().await.unwrap().reachable);

    let mut check_cfg = cfg.clone();
    crate::transition::hydrate_vault_secrets_into_config(&rt.db, &rt.vault, &mut check_cfg).await;
    assert!(check_cfg.clients.transmission.unwrap().password.is_none());
    assert!(check_cfg.clients.transmission_instances[0]
        .config
        .password
        .is_none());

    rt.shutdown(std::time::Duration::from_secs(5)).await;
    assert!(
        primary_logins
            .lock()
            .await
            .iter()
            .all(|l| !l.contains(A_SECRET) && !l.contains(WEST_SECRET)),
        "primary peer must never receive an unbound legacy secret"
    );
    assert!(
        west_logins
            .lock()
            .await
            .iter()
            .all(|l| !l.contains(A_SECRET) && !l.contains(WEST_SECRET)),
        "named peer must never receive an unbound legacy secret"
    );
    for peer in [primary_peer, west_peer] {
        peer.abort();
    }
    Ok(())
}

/// P04-A/P04-B. Named `transmission_instances` vault rehydration, `should_force_key`
/// rotation via `transition_submit_secrets`, restart persistence, and endpoint-rebind
/// isolation across two named instances plus the primary route.
#[tokio::test]
async fn named_transmission_vault_rehydration_rotation_and_endpoint_isolation() -> Result<()> {
    const NORTH_V1: &str = "north-vault-v1";
    const NORTH_V2: &str = "north-vault-v2";
    const SOUTH_V1: &str = "south-vault-v1";

    let (primary_url, primary_logins, primary_peer) = login_peer().await?;
    let (north_url, north_logins, north_peer) = login_peer().await?;
    let (south_url, south_logins, south_peer) = login_peer().await?;
    let tmp = TempDirGuard::new("transmission-named-vault-rotation");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.globe.enabled = false;
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.bt_external = true;
    cfg.clients.transmission = Some(monarr_core::config::TransmissionConfig {
        url: primary_url.clone(),
        username: Some("admin".into()),
        password: None,
        read_only: false,
        path_mappings: Vec::new(),
    });
    cfg.apply_json_patch(&json!({
        "clients": {
            "transmission_instances": [
                { "id": "north", "url": north_url, "username": "north-user" },
                { "id": "south", "url": south_url, "username": "south-user", "read_only": true }
            ]
        }
    }))?;

    // Seed bound vault secrets for primary, north, and south before the runtime boots.
    {
        let seed_rt = MonarrRuntime::build(cfg.clone()).await?;
        seed_rt
            .transition_submit_secrets(json!({
                "secrets": [
                    { "key": PRIMARY_SLOT, "value": A_SECRET, "label": "Primary Transmission" },
                    { "key": "clients.transmission.north.password", "value": NORTH_V1, "label": "North Transmission" },
                    { "key": "clients.transmission.south.password", "value": SOUTH_V1, "label": "South Transmission" }
                ]
            }))
            .await?;
        seed_rt.shutdown(std::time::Duration::from_secs(5)).await;
    }

    let assert_sealed_all = |value: &Value| {
        let text = value.to_string();
        for secret in [A_SECRET, NORTH_V1, NORTH_V2, SOUTH_V1] {
            assert!(!text.contains(secret), "{secret} leaked");
        }
    };

    let rt = MonarrRuntime::build(cfg.clone()).await?;
    assert_eq!(
        primary_route(&rt).await,
        Some((
            primary_url.clone(),
            Some("admin".into()),
            Some(A_SECRET.into())
        ))
    );
    assert_eq!(
        live_rows(&rt).await,
        [
            ("north".to_owned(), Some(NORTH_V1.to_owned()), false),
            ("south".to_owned(), Some(SOUTH_V1.to_owned()), true),
        ]
    );
    assert_sealed_all(&rt.config.read().await.to_redacted_json()?);

    for (id, peer, expected_login) in [
        ("transmission", &primary_logins, format!("admin:{A_SECRET}")),
        ("north", &north_logins, format!("north-user:{NORTH_V1}")),
        ("south", &south_logins, format!("south-user:{SOUTH_V1}")),
    ] {
        let seen = peer.lock().await.len();
        let backend = rt.transfers.backend_for_instance(id).await.unwrap();
        assert!(backend.client_version().await.unwrap().reachable);
        let logins = peer.lock().await;
        assert!(logins.len() > seen, "{id} missed its peer");
        assert!(logins[seen..].iter().all(|l| *l == expected_login));
    }

    // Reject unconfigured or malformed named Transmission secret submissions.
    let unconfigured_err = rt
        .transition_submit_secrets(json!({
            "secrets": [{ "key": "clients.transmission.ghost.password", "value": "ghost-secret" }]
        }))
        .await
        .expect_err("unconfigured named instance must be rejected");
    assert!(matches!(unconfigured_err, MonarrError::Config(_)));
    let bad_case_err = rt
        .transition_submit_secrets(json!({
            "secrets": [{ "key": "clients.transmission.North.password", "value": "bad-case-secret" }]
        }))
        .await
        .expect_err("non-canonical named key must be rejected");
    assert!(matches!(bad_case_err, MonarrError::Policy(_)));

    // Rotate north live via transition_submit_secrets (should_force_key path).
    let rotated = rt
        .transition_submit_secrets(json!({
            "secrets": [
                { "key": "clients.transmission.north.password", "value": NORTH_V2, "label": "North Rotated" }
            ]
        }))
        .await?;
    assert_sealed_all(&rotated);
    assert_eq!(
        live_rows(&rt).await,
        [
            ("north".to_owned(), Some(NORTH_V2.to_owned()), false),
            ("south".to_owned(), Some(SOUTH_V1.to_owned()), true),
        ]
    );
    {
        let seen = north_logins.lock().await.len();
        let north_backend = rt.transfers.backend_for_instance("north").await.unwrap();
        assert!(north_backend.client_version().await.unwrap().reachable);
        let logins = north_logins.lock().await;
        assert!(logins.len() > seen);
        assert!(logins[seen..]
            .iter()
            .all(|l| *l == format!("north-user:{NORTH_V2}")));
    }

    // Reopen from secret-free config and confirm rotated north + unchanged south survive.
    let rt = reopen_runtime(rt, &cfg).await?;
    assert_eq!(
        live_rows(&rt).await,
        [
            ("north".to_owned(), Some(NORTH_V2.to_owned()), false),
            ("south".to_owned(), Some(SOUTH_V1.to_owned()), true),
        ]
    );
    if let Some(overlay) = rt.db.get_kv(OVERLAY_KEY).await? {
        assert_sealed_all(&overlay);
    }
    for (id, peer, expected_login) in [
        ("transmission", &primary_logins, format!("admin:{A_SECRET}")),
        ("north", &north_logins, format!("north-user:{NORTH_V2}")),
        ("south", &south_logins, format!("south-user:{SOUTH_V1}")),
    ] {
        let seen = peer.lock().await.len();
        let backend = rt.transfers.backend_for_instance(id).await.unwrap();
        assert!(backend.client_version().await.unwrap().reachable);
        let logins = peer.lock().await;
        assert!(logins.len() > seen);
        assert!(logins[seen..].iter().all(|l| *l == expected_login));
    }

    // Changing north's endpoint or username must refuse hydrating north's vault secret
    // while south's bound secret still hydrates cleanly.
    let mut moved_url = cfg.clone();
    moved_url.clients.transmission_instances[0].config.url = "http://127.0.0.1:19099/rpc".into();
    crate::transition::hydrate_vault_secrets_into_config(&rt.db, &rt.vault, &mut moved_url).await;
    assert!(moved_url.clients.transmission_instances[0]
        .config
        .password
        .is_none());
    assert_eq!(
        moved_url.clients.transmission_instances[1]
            .config
            .password
            .as_ref()
            .map(|p| p.expose_secret()),
        Some(SOUTH_V1)
    );

    let mut moved_user = cfg.clone();
    moved_user.clients.transmission_instances[0].config.username = Some("different-user".into());
    crate::transition::hydrate_vault_secrets_into_config(&rt.db, &rt.vault, &mut moved_user).await;
    assert!(moved_user.clients.transmission_instances[0]
        .config
        .password
        .is_none());
    assert_eq!(
        moved_user.clients.transmission_instances[1]
            .config
            .password
            .as_ref()
            .map(|p| p.expose_secret()),
        Some(SOUTH_V1)
    );

    rt.shutdown(std::time::Duration::from_secs(5)).await;
    assert!(primary_logins
        .lock()
        .await
        .iter()
        .all(|l| !l.contains(NORTH_V1) && !l.contains(NORTH_V2) && !l.contains(SOUTH_V1)));
    assert!(north_logins
        .lock()
        .await
        .iter()
        .all(|l| !l.contains(A_SECRET) && !l.contains(SOUTH_V1)));
    assert!(south_logins
        .lock()
        .await
        .iter()
        .all(|l| !l.contains(A_SECRET) && !l.contains(NORTH_V1) && !l.contains(NORTH_V2)));
    for peer in [primary_peer, north_peer, south_peer] {
        peer.abort();
    }
    Ok(())
}

/// Seal the primary password in this data directory's vault before the
/// runtime under test boots, with its endpoint binding recorded alongside,
/// so only boot hydration can supply it.
async fn seal_primary_password(cfg: &MonarrConfig, secret: &str) -> Result<()> {
    let rt = MonarrRuntime::build(cfg.clone()).await?;
    let (ciphertext, nonce) = rt.vault.seal(PRIMARY_SLOT, secret)?;
    rt.db
        .upsert_vault_secret(PRIMARY_SLOT, &ciphertext, &nonce, "Transmission", "••••")
        .await?;
    if let Some(tr) = cfg.clients.transmission.as_ref() {
        rt.db
            .set_kv(
                OVERLAY_KEY,
                &json!({ PRIMARY_TRANSMISSION_BINDING_KEY: primary_transmission_binding("sealed", tr) }),
            )
            .await?;
    }
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}

async fn reopen_runtime(rt: Arc<MonarrRuntime>, cfg: &MonarrConfig) -> Result<Arc<MonarrRuntime>> {
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    drop(rt);
    MonarrRuntime::build(cfg.clone()).await
}

async fn primary_route(rt: &MonarrRuntime) -> Option<Primary> {
    let cfg = rt.config.read().await;
    cfg.clients.transmission.as_ref().map(|t| {
        (
            t.url.clone(),
            t.username.clone(),
            t.password
                .as_ref()
                .map(|p| p.expose_secret().to_owned())
                .filter(|p| !p.is_empty()),
        )
    })
}

/// The redacted configuration without the primary route under test.
async fn unrelated_settings(rt: &MonarrRuntime) -> Result<Value> {
    let mut value = rt.config.read().await.to_redacted_json()?;
    value["clients"]["transmission"] = Value::Null;
    Ok(value)
}

fn assert_no_secret(value: &Value) {
    let text = value.to_string();
    for secret in [A_SECRET, B_SECRET, C_SECRET, WEST_SECRET] {
        assert!(!text.contains(secret), "{secret} leaked");
    }
}

async fn probe_primary(rt: &MonarrRuntime) {
    let backend = rt
        .transfers
        .backend_for_instance("transmission")
        .await
        .expect("primary route registered");
    let info = backend.client_version().await.expect("version reply");
    assert!(info.reachable, "primary route unreachable");
}

/// Check the live route, the exact login its own peer receives, the named
/// route, every unrelated setting and the persisted overlay.
async fn assert_primary_state(
    rt: &MonarrRuntime,
    expected: &Primary,
    peer: &Logins,
    unrelated: &Value,
) -> Result<()> {
    assert_eq!(primary_route(rt).await.as_ref(), Some(expected));
    assert_eq!(&unrelated_settings(rt).await?, unrelated);
    assert_eq!(
        live_rows(rt).await,
        [("west".to_owned(), Some(WEST_SECRET.to_owned()), false)]
    );
    assert_no_secret(&rt.config.read().await.to_redacted_json()?);
    if let Some(overlay) = rt.db.get_kv(OVERLAY_KEY).await? {
        assert_no_secret(&overlay);
    }
    let login = format!(
        "{}:{}",
        expected.1.as_deref().unwrap_or_default(),
        expected.2.as_deref().unwrap_or_default()
    );
    let seen = peer.lock().await.len();
    probe_primary(rt).await;
    let logins = peer.lock().await;
    assert!(logins.len() > seen, "the primary route missed its own peer");
    assert!(
        logins[seen..].iter().all(|l| *l == login),
        "the primary route sent another login"
    );
    Ok(())
}

/// A loopback Transmission peer that records every decoded Basic login.
async fn login_peer() -> Result<(String, Logins, tokio::task::JoinHandle<()>)> {
    use base64::Engine as _;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/transmission/rpc", listener.local_addr()?);
    let logins = Logins::default();
    let seen = logins.clone();
    let server = tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let mut sock = BufReader::new(sock);
            let (mut line, mut login, mut length) = (String::new(), String::new(), 0);
            while sock.read_line(&mut line).await.unwrap_or(0) > 0 && line != "\r\n" {
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap_or(0).min(65536);
                } else if lower.starts_with("authorization:") {
                    let encoded = line.trim_end().rsplit(' ').next().unwrap_or_default();
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .unwrap_or_default();
                    login = String::from_utf8_lossy(&raw).into_owned();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            let _ = sock.read_exact(&mut body).await;
            seen.lock().await.push(login);
            let reply = r#"{"result":"success","arguments":{"version":"4.0.6"}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
        }
    });
    Ok((url, logins, server))
}
