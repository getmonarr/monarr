use super::*;
use crate::SwarmConfig;
use monarr_core::EventBus;
use std::{path::Path, sync::Arc};

mod mail {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/support/mail.rs"
    ));
}

fn module_at(root: &Path) -> SwarmModule {
    SwarmModule::new(
        SwarmConfig {
            enabled: true,
            data_dir: root.join("runtime"),
            ..Default::default()
        },
        EventBus::new(4),
    )
}

fn assert_private(status: &Value) {
    if let Some(fields) = status.as_object() {
        for key in fields.keys().filter(|k| k.starts_with("capmail_")) {
            assert!(
                matches!(
                    key.as_str(),
                    "capmail_connected"
                        | "capmail_peer_count"
                        | "capmail_last_poll_at"
                        | "capmail_last_beacon_at"
                        | "capmail_has_error"
                        | "capmail_wire_version"
                ),
                "unreviewed CAPMail field {key}"
            );
        }
    }
    let text = status.to_string();
    for marker in [
        "@",
        "mail.example.test",
        "127.0.0.1",
        "private-marker",
        "mbx_node",
    ] {
        assert!(!text.contains(marker), "leaked {marker}");
    }
}

#[tokio::test]
async fn inactive_bridge_hides_persisted_routes_and_legacy_errors_on_all_status_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let module = module_at(tmp.path());
    let backend = module.ensure_opened().await.unwrap();
    backend.swarm_db().call_conn(|conn| {
        conn.execute_batch(
            "UPDATE swarm_capmail_state SET server_url='https://private-marker.example',
                server_domain='private-marker.example',server_pubkey_b64='private-marker-key',
                last_error='delivery failed for private-marker@mail.example.test',
                last_poll_at='2026-01-01T00:00:00Z',last_beacon_at='private-marker' WHERE singleton=1;
             INSERT INTO swarm_capmail_peers(member_id,node_pubkey_b64,p2p_addr,last_seen_at)
             VALUES ('private-marker-id','private-marker-peer','127.0.0.1:23456','2026-01-01T00:00:00Z');"
        ).map_err(db_err)
    }).await.unwrap();
    for action in ["standing", "diagnostics", "status"] {
        let status = module
            .dispatch(action, json!({}), None, None)
            .await
            .unwrap();
        assert_private(&status);
        assert_eq!(status["capmail_connected"], false);
        assert_eq!(status["capmail_peer_count"], 1);
        assert!(status["capmail_last_poll_at"].is_string());
        assert!(status["capmail_last_beacon_at"].is_null());
        assert_eq!(status["capmail_has_error"], true);
    }
}

#[tokio::test]
async fn sync_and_ping_use_configured_routes_without_returning_them() {
    let server = SwarmSigningKey::generate().unwrap().public_key_b64();
    let (url, hub) = mail::spawn_mock_hub(server.clone()).await;
    let (_fixture, bridge) = crate::capmail_bridge::tests::control_fixture(&url).await;
    let wire = bridge.wire_version();
    let tmp = tempfile::tempdir().unwrap();
    let module = module_at(tmp.path());
    module.ensure_opened().await.unwrap();
    module.attach_capmail_bridge(Arc::new(bridge)).await;
    let request = |action, body| module.dispatch(action, body, None, None);

    assert_eq!(
        request("capmail_sync", json!({})).await.unwrap(),
        json!({"dry_run":true,"address_configured":true,"configured_peer_count":1,
            "known_peers":0,"unconfigured_certificates":0,"withheld_routes":0,"capmail_wire_version":wire})
    );
    let target = "node-b@mail.example.test";
    for preview in [json!({}), json!({"to":target})] {
        assert_eq!(
            request("capmail_ping", preview).await.unwrap(),
            json!({"dry_run":true,"target_count":1})
        );
    }
    // Neither invalid selectors nor unconfigured peers can turn into broadcasts.
    for invalid in [
        json!(null),
        json!(" "),
        json!([target]),
        json!("other@mail.example.test"),
    ] {
        let err = request("capmail_ping", json!({"dry_run":false,"to":invalid}))
            .await
            .unwrap_err();
        assert_private(&json!(err.to_string()));
    }
    assert!(hub.calls.lock().unwrap().is_empty());

    assert_eq!(
        request("capmail_sync", json!({"dry_run":false}))
            .await
            .unwrap(),
        json!({"dry_run":false,"beacons_sent":1,"messages_processed":0,
            "capmail_peer_count":0,"capmail_wire_version":wire})
    );
    let ping = request("capmail_ping", json!({"dry_run":false,"to":target}))
        .await
        .unwrap();
    let receipt = ping["pings"][0]["ping_id"].as_str().unwrap();
    assert!(Uuid::parse_str(receipt).is_ok());
    assert_eq!(
        ping,
        json!({"dry_run":false,"target_count":1,"pings":[{"ping_id":receipt}]})
    );
    assert_eq!(hub.inboxes.lock().unwrap()[target].len(), 2);
    for action in ["standing", "diagnostics", "status"] {
        let status = request(action, json!({})).await.unwrap();
        assert_private(&status);
        assert!(!status.to_string().contains(&server));
        assert_eq!(status["capmail_connected"], true);
        assert_eq!(status["capmail_has_error"], false);
        assert_eq!(status["capmail_wire_version"], wire);
    }
}
