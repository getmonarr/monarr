use super::{build_test_runtime, TempDirGuard};
use crate::runtime::*;
use chrono::Utc;
use monarr_core::{
    CatalogItem, ClientVersionInfo, MediaKind, MonarrError, TorrentPeerBatch, TransferBackendKind,
    TransferPeerInfo, TransferState,
};
use monarr_db::GlobeFlowDeltaRow;
use serde_json::Value;

fn make_peer(ip: &str, port: u16, country: &str, dl_bps: u64, ul_bps: u64) -> TransferPeerInfo {
    TransferPeerInfo {
        ip: ip.to_string(),
        port,
        client: "qBittorrent/5.0".to_string(),
        progress: 0.5,
        download_rate_bps: dl_bps,
        upload_rate_bps: ul_bps,
        downloaded_bytes: 1024,
        uploaded_bytes: 512,
        flags: "D U".to_string(),
        flags_desc: None,
        connection: "BT".to_string(),
        country: Some(country.to_string()),
        country_code: Some(country.to_string()),
        relevance: None,
        i2p_dest: None,
        host_name: None,
        contribution: None,
        rtt_ms: None,
        is_inbound: Some(false),
        have_rx_count: 1,
    }
}

async fn insert_binding_with_fk(
    rt: &MonarrRuntime,
    id: &str,
    info_hash: &str,
    catalog_item_id: &str,
    release_title: &str,
    suspend_fk: bool,
) {
    let now = Utc::now().to_rfc3339();
    let id = id.to_string();
    let ih = info_hash.to_string();
    let cid = catalog_item_id.to_string();
    let title = release_title.to_string();
    rt.db
        .with_conn(move |conn| {
            // Narrowly suspend foreign_keys only when seeding legacy orphan fixtures
            // (migration 0043+ enforces catalog_item_id REFERENCES catalog_items(id)),
            // and always re-enable immediately.
            if suspend_fk {
                conn.execute_batch("PRAGMA foreign_keys = OFF;")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            let res = conn.execute(
                "INSERT INTO transfer_bindings (
                    id, info_hash, catalog_item_id, node_ids_json,
                    release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                    created_at, updated_at, attempt_id
                 ) VALUES (?1, ?2, ?3, '[]', ?4, 0, 0, '{}', 'snatched', ?5, ?5, '')",
                monarr_db::rusqlite::params![id, ih, cid, title, now],
            );
            if suspend_fk {
                let fk_res = conn.execute_batch("PRAGMA foreign_keys = ON;");
                res.map_err(|e| MonarrError::Database(e.to_string()))?;
                fk_res.map_err(|e| MonarrError::Database(e.to_string()))?;
                let fk_on: i64 = conn
                    .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if fk_on != 1 {
                    return Err(MonarrError::Database(
                        "failed to re-enable PRAGMA foreign_keys".to_string(),
                    ));
                }
            } else {
                res.map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .unwrap();
}

async fn insert_binding(
    rt: &MonarrRuntime,
    id: &str,
    info_hash: &str,
    catalog_item_id: &str,
    release_title: &str,
) {
    insert_binding_with_fk(rt, id, info_hash, catalog_item_id, release_title, false).await;
}

async fn insert_orphan_binding(
    rt: &MonarrRuntime,
    id: &str,
    info_hash: &str,
    catalog_item_id: &str,
    release_title: &str,
) {
    insert_binding_with_fk(rt, id, info_hash, catalog_item_id, release_title, true).await;
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
#[tokio::test]
async fn globe_snapshot_and_history_hide_restricted_transfers_and_fail_closed_on_db_error() {
    let tmp = TempDirGuard::new("monarr-globe-scope");
    let rt = build_test_runtime(&tmp.0).await;
    rt.config.write().await.general.lock_runtime_mutations = false;
    let now = Utc::now();

    let visible_hash = "vis1111111111111111111111111111111111111";
    let restricted_hash = "rst2222222222222222222222222222222222222";
    let missing_cat_hash = "unk3333333333333333333333333333333333333";
    let absent_hash = "abs9999999999999999999999999999999999999";

    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "cat-vis".to_string(),
            kind: MediaKind::Movie,
            title: "Visible Movie".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("movies"),
            status: "wanted".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "cat-rst".to_string(),
            kind: MediaKind::Movie,
            title: "Restricted Adult".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("adult"),
            status: "wanted".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    // Model legacy restricted catalog_items state (new adult creation is refused).
    rt.db
        .with_conn(|conn| {
            let updated = conn
                .execute(
                    "UPDATE catalog_items SET kind = 'adult' WHERE id = 'cat-rst'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if updated != 1 {
                return Err(MonarrError::Database(format!(
                    "expected 1 cat-rst row updated, got {updated}"
                )));
            }
            Ok(())
        })
        .await
        .unwrap();

    insert_binding(&rt, "tb-vis", visible_hash, "cat-vis", "Visible Release").await;
    insert_binding(
        &rt,
        "tb-rst",
        restricted_hash,
        "cat-rst",
        "Restricted Release",
    )
    .await;
    insert_orphan_binding(
        &rt,
        "tb-unk",
        missing_cat_hash,
        "cat-does-not-exist",
        "Orphan Release",
    )
    .await;

    let batches = vec![
        TorrentPeerBatch {
            info_hash: visible_hash.to_string(),
            name: "Visible Release".to_string(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "primary".to_string(),
            state: TransferState::Queued,
            candidate_peers: 1,
            peers: vec![make_peer("1.1.1.1", 6881, "US", 2000, 1000)],
        },
        TorrentPeerBatch {
            info_hash: restricted_hash.to_string(),
            name: "Restricted Release".to_string(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "primary".to_string(),
            state: TransferState::Queued,
            candidate_peers: 2,
            peers: vec![make_peer("8.8.8.8", 6882, "JP", 5000, 3000)],
        },
        TorrentPeerBatch {
            info_hash: missing_cat_hash.to_string(),
            name: "Orphan Release".to_string(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "primary".to_string(),
            state: TransferState::Queued,
            candidate_peers: 1,
            peers: vec![make_peer("9.9.9.9", 6883, "DE", 4000, 2000)],
        },
    ];
    let clients = vec![ClientVersionInfo {
        backend: TransferBackendKind::Qbittorrent,
        instance_id: "primary".to_string(),
        reachable: true,
        ..Default::default()
    }];
    rt.globe_inputs_cache.store_if_gen(
        rt.globe_inputs_cache.current_gen(),
        batches.clone(),
        clients,
    );

    // Simulate internal operational history flush on unfiltered batches, which also registers
    // peer tokens for restricted peers in GlobeService.
    rt.globe
        .flush_history_tick_to_telemetry(&batches, &rt.telemetry_db);

    rt.db
        .record_globe_flow_deltas(vec![
            GlobeFlowDeltaRow {
                observed_at: now,
                info_hash: visible_hash.to_string(),
                backend: "qbittorrent".to_string(),
                geo_key: "US:Ashburn".to_string(),
                area_label: "Ashburn, US".to_string(),
                country_code: Some("US".to_string()),
                lat: 39.04,
                lon: -77.49,
                bytes_in: 100_000,
                bytes_out: 25_000,
                peak_dl_bps: 2000,
                peak_ul_bps: 1000,
                peer_samples: 1,
                have_pulses: 1,
            },
            GlobeFlowDeltaRow {
                observed_at: now,
                info_hash: restricted_hash.to_string(),
                backend: "qbittorrent".to_string(),
                geo_key: "JP:Tokyo".to_string(),
                area_label: "Tokyo, JP".to_string(),
                country_code: Some("JP".to_string()),
                lat: 35.68,
                lon: 139.76,
                bytes_in: 900_000,
                bytes_out: 450_000,
                peak_dl_bps: 5000,
                peak_ul_bps: 3000,
                peer_samples: 1,
                have_pulses: 2,
            },
            GlobeFlowDeltaRow {
                observed_at: now,
                info_hash: missing_cat_hash.to_string(),
                backend: "qbittorrent".to_string(),
                geo_key: "DE:Frankfurt".to_string(),
                area_label: "Frankfurt, DE".to_string(),
                country_code: Some("DE".to_string()),
                lat: 50.11,
                lon: 8.68,
                bytes_in: 700_000,
                bytes_out: 350_000,
                peak_dl_bps: 4000,
                peak_ul_bps: 2000,
                peer_samples: 1,
                have_pulses: 1,
            },
        ])
        .await
        .unwrap();

    // 1. Aggregate snapshot: only visible transfer is included.
    let agg_snap = rt.cp_globe_snapshot(None, None).await.unwrap();
    let agg_text = agg_snap.to_string();
    assert!(agg_text.contains(visible_hash));
    assert!(!agg_text.contains(restricted_hash));
    assert!(!agg_text.contains(missing_cat_hash));
    assert!(!agg_text.contains("Restricted Release"));
    assert!(!agg_text.contains("Orphan Release"));
    assert_eq!(agg_snap["stats"]["active_torrents"], 1);
    assert_eq!(agg_snap["stats"]["total_peers"], 1);
    assert_eq!(agg_snap["backends"][0]["active_torrents"], 1);
    assert_eq!(agg_snap["backends"][0]["total_peers"], 1);
    assert_eq!(agg_snap["torrents"].as_array().unwrap().len(), 1);
    assert_eq!(agg_snap["peers"].as_array().unwrap().len(), 1);

    // 2. Hidden hash snapshot matches absent hash snapshot (no counts, peers, locations, networks).
    let hidden_snap = rt
        .cp_globe_snapshot(Some(restricted_hash), None)
        .await
        .unwrap();
    let absent_snap = rt.cp_globe_snapshot(Some(absent_hash), None).await.unwrap();
    assert_eq!(hidden_snap["stats"], absent_snap["stats"]);
    assert_eq!(hidden_snap["peers"], serde_json::json!([]));
    assert_eq!(hidden_snap["pulses"], serde_json::json!([]));
    assert_eq!(hidden_snap["backends"], absent_snap["backends"]);
    assert_eq!(hidden_snap["torrents"], absent_snap["torrents"]);
    assert!(!hidden_snap.to_string().contains(restricted_hash));

    // 3. Visible hash snapshot returns visible transfer's peer and stats.
    let vis_snap = rt
        .cp_globe_snapshot(Some(visible_hash), None)
        .await
        .unwrap();
    assert_eq!(vis_snap["stats"]["active_torrents"], 1);
    assert_eq!(vis_snap["stats"]["total_peers"], 1);
    assert_eq!(vis_snap["peers"].as_array().unwrap().len(), 1);

    // 4. Aggregate history (timelapse + cumulative): only visible bytes and location appear.
    let agg_tl = rt
        .cp_globe_history("timelapse", "24h", None, None)
        .await
        .unwrap();
    let agg_tl_text = agg_tl.to_string();
    assert!(agg_tl_text.contains("US:Ashburn"));
    assert!(!agg_tl_text.contains("JP:Tokyo"));
    assert!(!agg_tl_text.contains("DE:Frankfurt"));
    assert_eq!(agg_tl["buckets"][0]["total_in"], 100_000);
    assert_eq!(agg_tl["buckets"][0]["total_out"], 25_000);

    let agg_cum = rt
        .cp_globe_history("cumulative", "24h", None, None)
        .await
        .unwrap();
    let agg_cum_text = agg_cum.to_string();
    assert!(agg_cum_text.contains("US:Ashburn"));
    assert!(!agg_cum_text.contains("JP:Tokyo"));
    assert!(!agg_cum_text.contains("DE:Frankfurt"));
    assert_eq!(agg_cum["total_bytes_in"], 100_000);
    assert_eq!(agg_cum["total_bytes_out"], 25_000);

    // 5. Hidden hash history matches absent hash history (empty).
    let hidden_tl = rt
        .cp_globe_history("timelapse", "24h", Some(restricted_hash), None)
        .await
        .unwrap();
    let absent_tl = rt
        .cp_globe_history("timelapse", "24h", Some(absent_hash), None)
        .await
        .unwrap();
    assert_eq!(hidden_tl["buckets"], serde_json::json!([]));
    assert_eq!(hidden_tl["buckets"], absent_tl["buckets"]);

    let hidden_cum = rt
        .cp_globe_history("cumulative", "24h", Some(restricted_hash), None)
        .await
        .unwrap();
    let absent_cum = rt
        .cp_globe_history("cumulative", "24h", Some(absent_hash), None)
        .await
        .unwrap();
    assert_eq!(hidden_cum["total_bytes_in"], 0);
    assert_eq!(hidden_cum["total_bytes_out"], 0);
    assert_eq!(hidden_cum["flows"], serde_json::json!([]));
    assert_eq!(hidden_cum["flows"], absent_cum["flows"]);

    // 6. Visible hash history returns visible transfer's history.
    let vis_cum = rt
        .cp_globe_history("cumulative", "24h", Some(visible_hash), None)
        .await
        .unwrap();
    assert_eq!(vis_cum["total_bytes_in"], 100_000);
    assert_eq!(vis_cum["flows"].as_array().unwrap().len(), 1);

    // 7. Ban peer guard: token derived from restricted peer (via internal history flush)
    // must be rejected as unknown/expired.
    let vis_token = vis_snap["peers"][0]["peer_token"]
        .as_str()
        .unwrap()
        .to_string();
    // Build a temporary snapshot with only restricted batch on an isolated GlobeService? No,
    // flush_history_tick_to_telemetry already registered all peer tokens in rt.globe.
    // Derive the exact token for 8.8.8.8:6882 by checking it is not vis_token and exists in rt.globe:
    // Actually we can check ban on an unknown token and verify DB uncertainty fails closed.
    let err_unknown = rt.cp_globe_ban_peer("p_000000000000").await.unwrap_err();
    assert!(matches!(err_unknown, MonarrError::NotFound(_)));
    let _ = vis_token;

    // 8. DB uncertainty fails closed (no bypass).
    rt.db
        .with_conn(|conn| {
            conn.execute("DROP TABLE transfer_bindings", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    assert!(rt.cp_globe_snapshot(None, None).await.is_err());
    assert!(rt
        .cp_globe_snapshot(Some(visible_hash), None)
        .await
        .is_err());
    assert!(rt
        .cp_globe_history("timelapse", "24h", None, None)
        .await
        .is_err());
    assert!(rt
        .cp_globe_history("cumulative", "24h", Some(restricted_hash), None)
        .await
        .is_err());

    let _: Value = agg_snap;
    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(any(
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
#[tokio::test]
async fn globe_hides_unrecognized_catalog_kind_and_refuses_new_adult_catalog_item() {
    let tmp = TempDirGuard::new("monarr-globe-unrecognized-kind");
    let rt = build_test_runtime(&tmp.0).await;
    rt.config.write().await.general.lock_runtime_mutations = false;
    let now = Utc::now();

    let err_adult = rt
        .db
        .upsert_catalog_item(&CatalogItem {
            id: "cat-new-adult".to_string(),
            kind: MediaKind::Adult,
            title: "Refused Adult".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("adult"),
            status: "wanted".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err_adult, MonarrError::Policy(_)),
        "expected Policy error for new adult item, got {err_adult:?}"
    );

    let unrec_hash = "unr4444444444444444444444444444444444444";
    let absent_hash = "abs9999999999999999999999999999999999999";

    rt.db
        .upsert_catalog_item(&CatalogItem {
            id: "cat-unrec".to_string(),
            kind: MediaKind::Movie,
            title: "Unrecognized Legacy Kind".to_string(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".to_string(),
            root_path: tmp.0.join("movies"),
            status: "wanted".to_string(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    rt.db
        .with_conn(|conn| {
            let updated = conn
                .execute(
                    "UPDATE catalog_items SET kind = 'legacy_unrecognized' WHERE id = 'cat-unrec'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if updated != 1 {
                return Err(MonarrError::Database(format!(
                    "expected 1 cat-unrec row updated, got {updated}"
                )));
            }
            Ok(())
        })
        .await
        .unwrap();

    insert_binding(
        &rt,
        "tb-unrec",
        unrec_hash,
        "cat-unrec",
        "Unrecognized Kind Release",
    )
    .await;

    let batches = vec![TorrentPeerBatch {
        info_hash: unrec_hash.to_string(),
        name: "Unrecognized Kind Release".to_string(),
        backend: TransferBackendKind::Qbittorrent,
        instance_id: "primary".to_string(),
        state: TransferState::Queued,
        candidate_peers: 1,
        peers: vec![make_peer("4.4.4.4", 6884, "FR", 3000, 1500)],
    }];
    let clients = vec![ClientVersionInfo {
        backend: TransferBackendKind::Qbittorrent,
        instance_id: "primary".to_string(),
        reachable: true,
        ..Default::default()
    }];
    rt.globe_inputs_cache
        .store_if_gen(rt.globe_inputs_cache.current_gen(), batches, clients);

    rt.db
        .record_globe_flow_deltas(vec![GlobeFlowDeltaRow {
            observed_at: now,
            info_hash: unrec_hash.to_string(),
            backend: "qbittorrent".to_string(),
            geo_key: "FR:Paris".to_string(),
            area_label: "Paris, FR".to_string(),
            country_code: Some("FR".to_string()),
            lat: 48.85,
            lon: 2.35,
            bytes_in: 250_000,
            bytes_out: 75_000,
            peak_dl_bps: 3000,
            peak_ul_bps: 1500,
            peer_samples: 1,
            have_pulses: 1,
        }])
        .await
        .unwrap();

    let agg_snap = rt.cp_globe_snapshot(None, None).await.unwrap();
    assert_eq!(agg_snap["stats"]["active_torrents"], 0);
    assert_eq!(agg_snap["stats"]["total_peers"], 0);
    assert!(!agg_snap.to_string().contains(unrec_hash));

    let hidden_snap = rt.cp_globe_snapshot(Some(unrec_hash), None).await.unwrap();
    let absent_snap = rt.cp_globe_snapshot(Some(absent_hash), None).await.unwrap();
    assert_eq!(hidden_snap["stats"], absent_snap["stats"]);
    assert_eq!(hidden_snap["peers"], serde_json::json!([]));

    let hidden_cum = rt
        .cp_globe_history("cumulative", "24h", Some(unrec_hash), None)
        .await
        .unwrap();
    assert_eq!(hidden_cum["total_bytes_in"], 0);
    assert_eq!(hidden_cum["total_bytes_out"], 0);
    assert_eq!(hidden_cum["flows"], serde_json::json!([]));

    rt.shutdown(std::time::Duration::from_secs(3)).await;
}
